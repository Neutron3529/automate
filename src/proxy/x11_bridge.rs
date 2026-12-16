// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! x11_bridge.rs —— 独立 Xwayland 进程管理（见 DESIGN.md 3.5）。
//!
//! 双路全开时 bridge 是「proxy seat 的 X11 客户端」：它自己用
//! `WAYLAND_DISPLAY=proxy socket` 连 proxy seat，作为 proxy 的一个普通 app
//! 连接；X11 应用再连 bridge 的 `DISPLAY=:N`（DESIGN.md 1.1 / 8.4）。
//!
//! 为什么必须独立起（DESIGN.md 8.4）：KWin XWayland（:0）是 KWin 的
//! Wayland 客户端，X11 应用连它完全绕过 proxy；bridge 用 proxy seat 的
//! socket 起，proxy 才能 MITM 到它。
//!
//! socket 方案 B（DESIGN.md 8.8，主人裁定）：bridge X server 的 socket 实体放
//! `socket_dir`（如 consts::X11_SOCKET_DIR = /me/fakehome/automate/x11，0700
//! 归 neutron 可控），再建 symlink `/tmp/.X11-unix/X<N>` -> socket 实体。
//! X 客户端按默认路径 /tmp/.X11-unix/X<N> 找 socket，symlink 实际指向 fakehome。
//!
//! 复用边界：本模块只依赖 wayland-*/libc/std（DESIGN.md 2），不引用 automate
//! 专属类型；socket_dir 路径由调用方传入，不在 proxy 内读 consts。

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::types::{ProxyError, Result};
use super::ProxySeat;

/// X11 标准 socket 目录（X 协议约定，非 automate 专属常量，故不引用 consts）。
const X11_UNIX_DIR: &str = "/tmp/.X11-unix";

/// X socket 权限模式（socket_dir 与 socket 实体均 0700 归 neutron，DESIGN.md 8.8）。
const SOCKET_DIR_MODE: u32 = 0o700;

/// Xwayland 启动等待超时（-displayfd 回写 + 初始化；实测 2s 内，留足余量）。
const SPAWN_TIMEOUT: Duration = Duration::from_secs(15);

/// display 号探测上限（0/1 通常被 KWin XWayland 占用，从 2 开始扫）。
const MAX_DISPLAY: u32 = 32;

/// bridge Xwayland 二进制路径的环境变量名（调试开关，覆盖默认值）。
const ENV_XWAYLAND_BIN: &str = "AUTOMATE_XWAYLAND_BIN";

/// 默认 bridge Xwayland 二进制名（走 PATH）。
const DEFAULT_XWAYLAND_BIN: &str = "Xwayland";

/// 软件渲染回退开关的环境变量名（=1 强制软件渲染）。
const ENV_X11_NO_GLAMOR: &str = "AUTOMATE_X11_NO_GLAMOR";

/// -displayfd 回写缓冲大小（轮询 read；内容 = display 号文本）。
const DISPLAYFD_BUF_SIZE: usize = 32;

/// 轮询间隔（displayfd 回写等待 / SIGTERM 退出等待共用）。
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// wait_x_server 的 connect 重试间隔（X server 启动需时间，轮询 connect 直到
/// 成功或超时；比通用 POLL_INTERVAL 慢——X server 启动较慢，无需高频轮询）。
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// X lock 文件路径模板（/tmp/.X<N>-lock；{} 为 display 号）。
const X_LOCK_FILE_PATTERN: &str = "/tmp/.X{}-lock";

/// SIGTERM 后等待子进程优雅退出的时长（超时 SIGKILL 兜底）。
const TERM_GRACE_TIMEOUT: Duration = Duration::from_secs(2);

// ------------------------------------------------------------------
// X 协议「WM 替身」（见 DESIGN.md 3.5 / 8.4；rootless 模式的窗口管理）
// ------------------------------------------------------------------
//
// Xwayland rootless 模式要求 WM 支持（-rootless 的 "requires wm support"）：
// 1. redirectDraw 管理：X server 创建窗口时 redirectDraw 默认 RedirectDrawNone
//    （dix/window.c），Xwayland rootless 要求 toplevel 窗口 redirectDraw ==
//    RedirectDrawManual 才创建 Wayland surface（xwayland-window.c
//    ensure_surface_for_window）。KWin XWayland 由 KWin 调用
//    XCompositeRedirectWindow 设置；bridge 无 WM，故本线程承担「WM 替身」
//    职责：监听 CreateNotify -> XCompositeRedirectWindow（赶在窗口 map 前），
//    不拦截 SubstructureRedirect（不影响 Xwayland rootless 的窗口管理流程）。
// 2. 焦点管理：Xwayland rootless 无 WM 时 X server 焦点默认（GetInputFocus =
//    PointerRoot/None，实测 = 0x1），X11 app 收不到键盘事件。本线程监听
//    MapNotify -> XSetInputFocus(window, RevertToParent)，窗口销毁时 X server
//    自动 revert 焦点。
//
// 竞态限制（实测结论）：X client 连续 burst（CreateWindow+MapWindow 无间隔）
// 时，本线程的 redirect 可能晚于 map（X server 单线程按入队顺序处理请求）；
// 此时 Xwayland 补创建 toplevel surface 但渲染/pointer 链路可能不完整。
// X client 在 CreateWindow 与 MapWindow 之间有间隔（属性设置/计算等）时正常。
//
// X 协议常量（X11 core，值取自 X11/X.h / X11/Xproto.h 权威定义）：
const X_BYTE_ORDER_LITTLE: u8 = b'l'; // 0x6c，LSB first
const X_PROTOCOL_MAJOR: u16 = 11;
const X_PROTOCOL_MINOR: u16 = 0;
const X_CHANGE_WINDOW_ATTRIBUTES: u8 = 2; // X_ChangeWindowAttributes
const X_SET_INPUT_FOCUS: u8 = 42; // X_SetInputFocus
const CW_EVENT_MASK: u32 = 1 << 11; // CWEventMask（X.h）
const SUBSTRUCTURE_NOTIFY_MASK: u32 = 1 << 19; // SubstructureNotifyMask（X.h）
const MAP_NOTIFY: u8 = 19; // MapNotify 事件（X.h）
const CREATE_NOTIFY: u8 = 16; // CreateNotify 事件（X.h）
const REVERT_TO_PARENT: u32 = 2; // RevertToParent（X.h）
const CURRENT_TIME: u32 = 0; // CurrentTime（X.h）

// Composite 扩展（redirectDraw 管理，rootless 模式的「WM 替身」核心）。
//
// Xwayland rootless 要求 X11 toplevel 窗口 redirectDraw == RedirectDrawManual
// 才创建 Wayland surface（xwayland-window.c ensure_surface_for_window）；
// X server 创建窗口时 redirectDraw 默认 RedirectDrawNone（dix/window.c），
// 需要 WM/compositor 调用 XCompositeRedirectWindow 设置为 Manual（KWin
// XWayland 由 KWin 做；bridge 无 WM，故本线程承担这个「WM 替身」职责）。
// 不设置 redirectDrawManual 时 X11 窗口不映射到 KWin 桌面（无 toplevel
// surface）、pointer 注入不通（enter 事件落到非 toplevel surface）。
const X_QUERY_EXTENSION: u8 = 98; // X_QueryExtension（Xproto.h）
const COMPOSITE_REQ_REDIRECT_WINDOW: u8 = 1; // X_CompositeRedirectWindow（compositeproto.h）
const COMPOSITE_REQ_REDIRECT_SUBWINDOWS: u8 = 2; // X_CompositeRedirectSubwindows
const COMPOSITE_REDIRECT_MANUAL: u8 = 1; // CompositeRedirectManual（composite.h）

// 放置 WM client 用（rootful 模式的客户窗口放置，见 spawn_placement_wm 注释）。
//
// rootful Xwayland 自身创建 root window 的全屏 Wayland surface（合成/redirect
// 由 Xwayland 自己做），但**客户窗口的放置/最大化/移动仍需要 WM client**：
// 无 WM 时 X11 客户窗口（PvZ/glxgears/xmessage）停在默认几何（root 左上角 +
// 应用请求尺寸），bridge root 其余黑（主人反馈 PvZ 只显示左上角一块的根因）。
// 放置 WM 只做 MapRequest -> XConfigureWindow(0,0,W,H) 放置，**不做**
// Composite redirect / XSetInputFocus（agent-10 实测坏请求干扰 X server 致黑屏，
// 见 spawn 注释）。
const X_QUERY_TREE: u8 = 15; // X_QueryTree（Xproto.h）
const X_CONFIGURE_WINDOW: u8 = 12; // X_ConfigureWindow（Xproto.h）
const X_MAP_WINDOW: u8 = 8; // X_MapWindow（Xproto.h）
const SUBSTRUCTURE_REDIRECT_MASK: u32 = 1 << 20; // SubstructureRedirectMask（X.h）
const MAP_REQUEST_EVENT: u8 = 20; // MapRequest 事件 type（X.h）
// ConfigureWindow 的 value mask 位（X.h：CWX/CWY/CWWidth/CWHeight）。
const CW_X: u16 = 1 << 0;
const CW_Y: u16 = 1 << 1;
const CW_WIDTH: u16 = 1 << 2;
const CW_HEIGHT: u16 = 1 << 3;

/// 焦点管理线程等待 X server socket 可连接的超时（Xwayland 启动后 socket
/// 才可用；displayfd 回写 ≠ X server 完全就绪，轮询 connect 兜底）。
const FOCUS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 焦点管理线程 read 超时（轮询 stop 标志用，避免 read 阻塞无法退出）。
const FOCUS_READ_TIMEOUT: Duration = Duration::from_millis(200);

/// WM 替身线程名（调试/排查用）。
const WM_THREAD_NAME: &str = "automate-x11-wm";

/// X 事件读取缓冲大小（事件头 ≥12 bytes 才有效）。
const X_EVENT_BUF_SIZE: usize = 32;

/// X_QueryExtension 响应读取缓冲大小（固定 32 bytes GenericReply 头）。
const RESPONSE_BUF_SIZE: usize = 32;

/// x_query_screen_info 读取 Setup 响应的超时。
const SCREEN_INFO_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// 放置 WM 的客户窗口坐标（root 左上角 0,0；XConfigureWindow 的 x/y 参数）。
const WINDOW_PLACE_X: i32 = 0;
const WINDOW_PLACE_Y: i32 = 0;

/// 独立 Xwayland 进程管理（无认证 + socket 路径管理 + kill，DESIGN.md 3.5）。
pub struct X11Bridge {
    /// bridge Xwayland 子进程（kill 后置 None，幂等）。
    child: Option<Child>,
    /// -displayfd 回写的 display 号（N；display() = ":N"）。
    display_number: u32,
    /// bridge X server 监听的 socket 实体路径（socket_dir/X<N>，0700）。
    socket_path: PathBuf,
    /// symlink 路径（/tmp/.X11-unix/X<N> -> socket_path）。
    symlink_path: PathBuf,
    /// lock 文件路径（/tmp/.X<N>-lock，我们创建占位防冲突，kill 时清理）。
    lock_path: PathBuf,
    /// 放置 WM client 线程 stop 标志（kill 时置 true，线程 read 超时轮询后退出）。
    focus_stop: Option<Arc<AtomicBool>>,
    /// 放置 WM client 线程句柄（kill 时 join）。
    focus_thread: Option<JoinHandle<()>>,
    /// 放置 WM client 就绪标志（connect + 握手 + 接管 + 初始扫描完成后置 true）。
    /// detect 的 X11 路基线采集前等待此标志，确保 WM 自身的 X 连接落入
    /// 基线（不被误判为 X11 客户端连接，见 detect.rs observe_transport）。
    wm_ready: Arc<AtomicBool>,
}

impl X11Bridge {
    /// 起一个独立 Xwayland（DESIGN.md 3.5 + 8.8 方案 B：fakehome socket + symlink）。
    ///
    /// - WAYLAND_DISPLAY=<proxy socket 名>（bridge 自身是 proxy seat 客户端）
    /// - 无 -auth（无认证，DESIGN.md 8.3）
    /// - -rootless + -listenfd（socket 实体由我们 bind，Xwayland 在此 fd 上 accept）
    /// - -displayfd 回写 display 号
    /// - -terminate 10（见下方注释：真实语义是 server reset 延迟退出；Xwayland
    ///   上游 Wayland 连接断开自退是其内置行为，kill proxy seat 即触发）
    /// - socket 实体放 socket_dir（0700），symlink /tmp/.X11-unix/X<N> 指向它
    /// - 失败路径全部清理（socket 实体 / pipe / lock），幂等不残留
    ///
    /// `geom` = Xwayland screen 尺寸（物理分辨率，`-geometry` 参数）；`dpi` =
    /// 本机 DPI（`-dpi` 参数）。两者由调用方探测 upstream 输出后传入（见
    /// probe.rs 根因注释：rootful Xwayland 的 screen 尺寸是 fixed output，
    /// 不受 wl_output 事件影响，缺省 640x480 会让 X11 应用分辨率过低）。
    pub fn spawn(
        proxy: &ProxySeat,
        socket_dir: &Path,
        geom: (u32, u32),
        dpi: u32,
    ) -> Result<X11Bridge> {
        // 1. socket_dir：0700 归 neutron（DESIGN.md 8.8）。
        std::fs::create_dir_all(socket_dir).map_err(|e| {
            ProxyError::X11Bridge(format!(
                "could not create socket dir {}: {e}",
                socket_dir.display()
            ))
        })?;
        std::fs::set_permissions(socket_dir, std::fs::Permissions::from_mode(SOCKET_DIR_MODE))
            .map_err(|e| {
                ProxyError::X11Bridge(format!(
                    "could not restrict socket dir {}: {e}",
                    socket_dir.display()
                ))
            })?;

        // 2. 探测空闲 display 号（Xwayland -displayfd 自动分配可能撞号，
        //    实测不传 :N 时回写 0 会撞 KWin XWayland，故显式探测 + 显式指定）。
        let display_number = find_free_display_number()?;

        // 3. bind socket 实体（Xwayland -listenfd 用；X 客户端经 symlink 连接）。
        let socket_path = socket_dir.join(format!("X{display_number}"));
        let _ = std::fs::remove_file(&socket_path); // 幂等：残留文件清理。
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).map_err(|e| {
            ProxyError::X11Bridge(format!(
                "could not bind X socket {}: {e}",
                socket_path.display()
            ))
        })?;
        // socket 权限 0700（DESIGN.md 8.8）。
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(SOCKET_DIR_MODE))
            .map_err(|e| {
                let _ = std::fs::remove_file(&socket_path);
                ProxyError::X11Bridge(format!(
                    "could not restrict X socket permissions: {e}"
                ))
            })?;

        // 4. displayfd pipe：Xwayland 把 display 号写入 w，我们从 r 读。
        let mut fds: [RawFd; 2] = [0; 2];
        // SAFETY: fds 是合法两元素数组，libc::pipe 写回读/写端 fd。
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            let _ = std::fs::remove_file(&socket_path);
            return Err(ProxyError::X11Bridge(format!(
                "displayfd pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: pipe fd 所有权转移给 OwnedFd（drop 时自动 close）。
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // 5. spawn Xwayland。
        //    XDG_RUNTIME_DIR = proxy socket 的父目录：libwayland 解析
        //    WAYLAND_DISPLAY（非绝对路径）时拼 XDG_RUNTIME_DIR/<name>。
        let socket_path_tmp = proxy.socket_path();
        let runtime_dir = socket_path_tmp.parent().ok_or_else(|| {
            ProxyError::X11Bridge("proxy socket path has no parent dir".into())
        })?;
        let mut cmd = Command::new(
            // 调试开关：AUTOMATE_XWAYLAND_BIN 覆盖 bridge Xwayland 二进制路径
            // （默认 "Xwayland" 走 PATH；调试期可指向带符号编译版，gdb 分析用）。
            std::env::var(ENV_XWAYLAND_BIN).unwrap_or_else(|_| DEFAULT_XWAYLAND_BIN.to_string()),
        );
        // rootful 模式（主人裁定，见 DESIGN.md 3.5 / 8.8）：不带 -rootless，Xwayland
        // 自身创建 root window 的全屏 Wayland surface（xdg_toplevel），X 窗口在 root
        // window 内由 X server 合成渲染——不需要外部 WM 做 Composite redirect
        // （rootless 模式 ensure_surface_for_window 要求 redirectDraw==Manual 才建
        // per-window surface，而 Xwayland 拒绝普通客户端做 redirect（BadAccess），
        // rootless 缺 WM 时窗口永远不显示，详见 DESIGN.md 远期目标节）。
        //
        // -fullscreen（2026-12-10 根因修复加回，见 probe.rs / spawn_placement_wm）：
        // rootful Xwayland 的 root window surface 尺寸 = -geometry（物理分辨率，
        // 如 2560x1600），但 KWin 的逻辑屏幕是缩放后的逻辑分辨率（125% 缩放下
        // 2048x1280）。不带 -fullscreen 时 surface 逻辑尺寸 = buffer 尺寸
        // （2560x1600）> 屏幕逻辑（2048x1280）：surface 超出屏幕被裁（X server
        // 右下区域看不到）、KWin 当普通窗口放（任务栏盖住底部）。带 -fullscreen
        // 后 Xwayland 请求 KWin 全屏：surface 全屏（盖住任务栏）+ buffer 1:1 映射
        // 屏幕物理尺寸（X server 的 2560x1600 内容完整显示）。实测（主人确认）：
        // -geometry 物理 + -dpi + -fullscreen 三者组合下 glxgears 填满屏幕、
        // 任务栏被盖住、X server 屏幕尺寸保持物理分辨率。
        //
        // 分辨率/DPI（2026-12-10 根因修复，见 probe.rs）：rootful Xwayland 的
        // screen 尺寸由 -geometry 决定（fixed output，Xwayland 源码
        // xwl_screen_init_randr_fixed；缺省 640x480，且 apply_output_change 在
        // fixed output 下不会用 wl_output/zxdg_output 事件更新 screen 尺寸）。
        // 不用 -fullscreen：fullscreen 只是设标志，Xwayland 用 viewport 把
        // 640x480 的 root window surface 缩放到 output 逻辑尺寸显示，X server
        // 报告的 screen 尺寸仍是 640x480 → X11 应用（wine/PvZ）看到 640x480
        // 屏幕分辨率过低，且 viewport 缩放会让画面模糊。改用 -geometry 直接设
        // 物理分辨率 + -dpi 设本机 DPI（96 * 缩放比例，如 125% → 120），X11
        // 应用即可正确看到屏幕尺寸并自行应用 DPI。
        cmd.arg("-geometry")
            .arg(format!("{}x{}", geom.0, geom.1))
            .arg("-dpi")
            .arg(dpi.to_string())
            .arg("-listenfd")
            .arg(listener.as_fd().as_raw_fd().to_string())
            .arg("-displayfd")
            .arg(write_fd.as_fd().as_raw_fd().to_string())
            .arg(format!(":{display_number}"))
            .arg("-terminate")
            .arg(super::consts::XWAYLAND_TERMINATE_GRACE_SECS);
        cmd.env("WAYLAND_DISPLAY", proxy.socket_name());
        cmd.env("XDG_RUNTIME_DIR", runtime_dir);
        // Xwayland 渲染模式（Phase 7 后续根因排查后更新）：
        //
        // 历史 workaround：dmabuf allow 后 bridge Xwayland 走 glamor（GPU）渲染
        // 时 X11 路键盘注入断，曾强制 XWAYLAND_NO_GLAMOR=1 软件渲染恢复注入。
        //
        // 根因已定位（详见收尾报告）：Xwayland rootless 模式下 X server 键盘焦点
        // 默认 PointerRoot，键盘事件分发给「指针 sprite 所在窗口」。glamor 渲染
        // 模式下 Xwayland 启动时序导致指针 sprite 停在 root window（RandR
        // layoutChanged 在 root window 创建前被 RRTellChanged 跳过，无人处理），
        // X11 注入的按键事件分发到 root 而非 X 客户端窗口（注入断）；软件渲染
        // 模式下启动时序不同（root 先创建），指针 warp 链路正常，故注入恢复。
        //
        // 修复：proxy 注入键盘前先发 pointer enter（input.rs 的 InjectStep::Key），
        // 触发 Xwayland pointer_handle_enter -> SetCursorPosition 更新 sprite 到
        // 目标窗口，键盘事件即可分发到 X 客户端。glamor 渲染 + 注入验证通过
        // （x11_glamor_debug / x11_bridge_smoke），故默认走 glamor（GPU 渲染，
        // 性能恢复）。
        //
        // 回退开关：AUTOMATE_X11_NO_GLAMOR=1 时强制软件渲染（保留原行为，供
        // 排查/回退用；默认不设 = glamor 渲染）。
        if std::env::var(ENV_X11_NO_GLAMOR).ok().as_deref() == Some("1") {
            cmd.env("XWAYLAND_NO_GLAMOR", "1");
        }
        // -fullscreen（无条件，见上方注释）：rootful surface 全屏化（盖住任务栏 +
        // buffer 1:1 映射屏幕物理）。7435784 曾去掉 -fullscreen（当时 -geometry
        // 640x480 + -fullscreen 的 viewport 缩放问题），现 -geometry 物理分辨率
        // 下 -fullscreen 是正确组合（2026-12-10 实验 E 验证）。
        cmd.arg("-fullscreen");
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());
        // fd 继承：Rust 1.102 无稳定 pass_fds，手动清/恢复 CLOEXEC——spawn 前
        // 清除 FD_CLOEXEC（fork+exec 时继承给子进程），spawn 后恢复（防止本
        // 进程内其他 fork 的子进程意外继承）。
        let inherit_fds = [
            listener.as_fd().as_raw_fd(),
            write_fd.as_fd().as_raw_fd(),
        ];
        for fd in inherit_fds {
            // SAFETY: fd 是本函数创建的合法 fd，fcntl 只清/设 FD_CLOEXEC 位。
            unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        }
        let mut child = cmd.spawn().map_err(|e| {
            for fd in inherit_fds {
                // SAFETY: 同上，spawn 失败也要恢复 CLOEXEC。
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            let _ = std::fs::remove_file(&socket_path);
            ProxyError::X11Bridge(format!("could not spawn Xwayland: {e}"))
        })?;
        for fd in inherit_fds {
            // SAFETY: 同上，spawn 成功后恢复 CLOEXEC。
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }

        // 6. 等 -displayfd 回写（轮询 + 子进程退出检测）。
        // SAFETY: 读端 fd 合法，fcntl 只设 O_NONBLOCK 位。
        let flags = unsafe { libc::fcntl(read_fd.as_fd().as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(read_fd.as_fd().as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
        let mut display: Option<u32> = None;
        let deadline = Instant::now() + SPAWN_TIMEOUT;
        while Instant::now() < deadline {
            let mut buf = [0u8; DISPLAYFD_BUF_SIZE];
            // SAFETY: buf 合法，read 写入 buf；O_NONBLOCK 下未就绪返回 EAGAIN。
            let n = unsafe { libc::read(read_fd.as_fd().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let text = String::from_utf8_lossy(&buf[..n as usize]);
                display = text.trim().parse::<u32>().ok();
                break;
            } else if n == 0 {
                // EOF：Xwayland 关闭了写端且没回写。
                break;
            }
            // n < 0：EAGAIN（未就绪）继续等；其他错误也继续（轮询兜底）。
            if let Ok(Some(status)) = child.try_wait() {
                let _ = std::fs::remove_file(&socket_path);
                return Err(ProxyError::X11Bridge(format!(
                    "Xwayland exited before writing displayfd (status {status})"
                )));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        let Some(display) = display else {
            let _ = std::fs::remove_file(&socket_path);
            let _ = child.kill();
            let _ = child.wait();
            return Err(ProxyError::X11Bridge(
                "Xwayland did not write the display number within the timeout".into(),
            ));
        };

        // 7. 回写号校验：Xwayland 换号了（理论不发生，显式指定 :N 时回写 = N）。
        //    换号则 rename socket 实体 + lock/symlink 用回写号，保证一致。
        let socket_path = if display == display_number {
            socket_path
        } else {
            let new_path = socket_dir.join(format!("X{display}"));
            if new_path.exists() {
                let _ = std::fs::remove_file(&socket_path);
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProxyError::X11Bridge(format!(
                    "Xwayland allocated display {display} but {} already exists",
                    new_path.display()
                )));
            }
            if std::fs::rename(&socket_path, &new_path).is_err() {
                let _ = std::fs::remove_file(&socket_path);
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProxyError::X11Bridge(format!(
                    "could not rename X socket to {} after displayfd reported {display}",
                    new_path.display()
                )));
            }
            new_path
        };

        // 8. lock 文件（/tmp/.X<N>-lock，写 pid 占位；Xwayland 自己创建与否
        //    取决于版本，实测 rootless -listenfd 模式不创建，我们创建防冲突）。
        //    注意：必须在 Xwayland 启动成功后创建——启动前创建会被 Xwayland
        //    的 lock 冲突检查拒绝。
        let lock_path = x_lock_path(display);
        let _ = std::fs::write(&lock_path, format!("{}", child.id()));

        // 9. symlink（/tmp/.X11-unix/X<N> -> socket 实体）。
        let symlink_path = Path::new(X11_UNIX_DIR).join(format!("X{display}"));
        let _ = std::fs::remove_file(&symlink_path); // 幂等：残留 symlink 清理。
        std::os::unix::fs::symlink(&socket_path, &symlink_path).map_err(|e| {
            let _ = std::fs::remove_file(&lock_path);
            let _ = std::fs::remove_file(&socket_path);
            let _ = child.kill();
            let _ = child.wait();
            ProxyError::X11Bridge(format!(
                "could not create symlink {}: {e}",
                symlink_path.display()
            ))
        })?;

        // 10. 启动「放置 WM client」线程（rootful 模式的客户窗口放置）：
        //     Xwayland rootful 自身做合成/redirect（不需要 WM 做 redirectDraw
        //     管理），但客户窗口的放置/最大化/移动仍需要 WM client——无 WM 时
        //     X11 客户窗口（PvZ/glxgears/xmessage）停在默认几何（root 左上角 +
        //     应用请求尺寸），bridge root 其余黑（主人反馈 PvZ 只显示左上角一块
        //     的根因，2026-12-10 实验确认：glxgears 800x600 停 0,0，root 2560x1600）。
        //     放置 WM 只做 MapRequest -> XConfigureWindow(0,0,W,H) 放置，**不做**
        //     Composite redirect / XSetInputFocus（agent-10 实测坏请求干扰 X server
        //     致黑屏；rootful 下 Xwayland 自身做 redirect/焦点管理）。
        //     wm_ready 初始 false：放置 WM 线程 connect + 握手 + 接管 + 初始扫描
        //     完成后置 true，detect 基线采集前等待（确保 WM 自身 X 连接落入基线）。
        let wm_ready = Arc::new(AtomicBool::new(false));
        let (wm_stop, wm_thread) = spawn_placement_wm(socket_path.clone(), geom, wm_ready.clone());

        Ok(Self {
            child: Some(child),
            display_number: display,
            socket_path,
            symlink_path,
            lock_path,
            focus_stop: Some(wm_stop),
            focus_thread: Some(wm_thread),
            wm_ready,
        })
    }

    /// display 号（-displayfd 回写的 N）。
    pub fn display_number(&self) -> u32 {
        self.display_number
    }

    /// display 字符串（":N"；应用 env DISPLAY=:N）。
    pub fn display(&self) -> String {
        format!(":{}", self.display_number)
    }

    /// bridge X server 监听的 socket 实体路径（socket_dir/X<N>）。
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// bridge Xwayland 进程 pid（detect.rs 观测 /proc/<pid>/fd 用，
    /// DESIGN.md 3.9 X11 路；进程已退出返回 0）。
    pub fn pid(&self) -> u32 {
        self.child.as_ref().map(|c| c.id()).unwrap_or(0)
    }

    /// WM 替身是否就绪（connect + 握手 + 监听 + 初始 redirect 完成）。
    /// detect 的 X11 路基线采集前等待此标志（见 detect.rs）。
    pub fn wm_ready(&self) -> bool {
        self.wm_ready.load(Ordering::Acquire)
    }

    /// kill bridge 进程 + 清 socket/lock 文件（DESIGN.md 3.5，Wayland 场景
    /// 清理用）。幂等：重复调用不 panic、不残留。
    pub fn kill(&mut self) {
        // 0. 先停焦点管理线程（stop 置 true + join；线程 read 超时轮询后退出，
        //    避免 kill 后线程还连着已关闭的 X server）。
        if let Some(stop) = self.focus_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(handle) = self.focus_thread.take() {
            let _ = handle.join();
        }
        // 1. 进程：SIGTERM 优雅退出（Xwayland 会清理 Wayland 连接），
        //    等最多 2s，仍存活则 SIGKILL 兜底，最后 wait 回收防 zombie。
        if let Some(mut child) = self.child.take() {
            // SAFETY: child.id() 是本 bridge 启动的进程 pid，SIGTERM 合法。
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + TERM_GRACE_TIMEOUT;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => std::thread::sleep(POLL_INTERVAL),
                    Err(_) => break,
                }
            }
            let _ = child.kill(); // SIGKILL 兜底（已退出则无害）。
            let _ = child.wait(); // 回收（防 zombie）。
        }
        // 2. symlink（/tmp/.X11-unix/X<N>）。
        let _ = std::fs::remove_file(&self.symlink_path);
        // 3. socket 实体（socket_dir/X<N>）。
        let _ = std::fs::remove_file(&self.socket_path);
        // 4. lock（/tmp/.X<N>-lock）。
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// X lock 文件路径（/tmp/.X<N>-lock）。`format!` 首参须为字面量（const 模板
/// 不能直接作格式串），故经 replace 展开 X_LOCK_FILE_PATTERN 的 `{}` 占位。
fn x_lock_path(display: u32) -> PathBuf {
    PathBuf::from(X_LOCK_FILE_PATTERN.replace("{}", &display.to_string()))
}

/// 探测空闲 display 号：扫 /tmp/.X11-unix/X<N>（socket 实体）与 /tmp/.X<N>-lock
/// （lock 文件），两者都不存在才算空闲。0/1 通常被 KWin XWayland 占用。
fn find_free_display_number() -> Result<u32> {
    for n in 2..=MAX_DISPLAY {
        let socket = Path::new(X11_UNIX_DIR).join(format!("X{n}"));
        let lock = x_lock_path(n);
        if !socket.exists() && !lock.exists() {
            return Ok(n);
        }
    }
    Err(ProxyError::X11Bridge(format!(
        "no free display number in [2, {MAX_DISPLAY}]"
    )))
}

// ------------------------------------------------------------------
// 焦点管理线程实现（X 协议客户端，见模块头注释）
// ------------------------------------------------------------------

/// spawn「WM 替身」线程（redirectDraw 管理 + 焦点管理）：返回 (stop 标志, 线程句柄)。
///
/// 线程逻辑：轮询 connect X server socket（Xwayland 启动后 socket 才可用）→
/// ConnectAttachment 握手 + 解析 setup 响应拿 root window → X_QueryExtension
/// ("Composite") → 初始 RedirectSubwindows → 监听 root 的 SubstructureNotify：
/// CreateNotify -> RedirectWindow、MapNotify -> XSetInputFocus。stop 置 true
/// 后线程退出。
#[allow(dead_code)] // rootful 模式不调用；rootless 远期目标参考（DESIGN.md 8.8）
fn spawn_focus_manager(
    socket_path: PathBuf,
    wm_ready: Arc<AtomicBool>,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let wm_ready_clone = wm_ready.clone();
    let handle = std::thread::Builder::new()
        .name(WM_THREAD_NAME.into())
        .spawn(move || focus_manager_loop(&socket_path, stop_clone, wm_ready_clone))
        .expect("could not start the x11 wm替身 thread");
    (stop, handle)
}

/// 焦点 + redirectDraw 管理主循环（线程内，「WM 替身」）。任何一步失败都静默
/// 退出（best-effort：失败时 X11 app 键盘注入退化为「需外部焦点设置」、窗口
/// 不映射到 KWin 桌面，bridge 本身不受影响）。
///
/// 职责（rootless 模式的 WM 替身，见常量区注释）：
/// 1. ConnectAttachment 握手 + 解析 root window；
/// 2. X_QueryExtension("Composite") 拿扩展 major opcode；
/// 3. 对 root 递归 RedirectSubwindows（处理已存在窗口）；
/// 4. 监听 root 的 SubstructureNotify：
///    - CreateNotify（新窗口）-> RedirectWindow（赶在 map 前设置 redirectDrawManual，
///      Xwayland rootless 据此创建 toplevel surface）；
///    - MapNotify -> XSetInputFocus（无 WM 时 X server 焦点默认 PointerRoot/None，
///      X11 app 收不到键盘事件）。
#[allow(dead_code)] // rootful 模式不调用；rootless 远期目标参考（DESIGN.md 8.8）
fn focus_manager_loop(
    socket_path: &Path,
    stop: Arc<AtomicBool>,
    wm_ready: Arc<AtomicBool>,
) {
    // 1. 等 X server socket 可连接。
    let mut stream = match wait_x_server(socket_path, &stop) {
        Some(s) => s,
        None => return,
    };
    // 2. ConnectAttachment 握手 + 解析 setup 响应拿 root window id。
    let root = match x_handshake(&mut stream) {
        Some(r) => r,
        None => return,
    };
    // 3. X_QueryExtension("Composite") 拿扩展 major opcode（不存在则跳过
    //    redirectDraw 管理，只保留焦点管理）。
    let composite_opcode = x_query_extension(&mut stream, "Composite");
    // 4. 监听 root 的 SubstructureNotify（X_ChangeWindowAttributes + CWEventMask）。
    if x_change_window_attributes(&mut stream, root, SUBSTRUCTURE_NOTIFY_MASK).is_err() {
        return;
    }
    // 5. 初始 redirect：对 root 递归 RedirectSubwindows（处理本线程启动前
    //    已存在的窗口；bridge 场景 X server 刚启动通常无窗口，此步为兜底）。
    if let Some(opcode) = composite_opcode {
        let _ = x_composite_redirect(
            &mut stream,
            opcode,
            COMPOSITE_REQ_REDIRECT_SUBWINDOWS,
            root,
        );
    }
    // 5.5 WM 替身就绪：connect + 握手 + 监听 + 初始 redirect 完成，WM 替身自身
    //     的 X 连接已建立（bridge 侧 server accept inode 已存在）。detect 的
    //     X11 路基线采集前等待此标志，确保该连接落入基线不被误判。
    wm_ready.store(true, Ordering::Release);
    // 6. 事件循环：CreateNotify -> redirect；MapNotify -> XSetInputFocus。
    let mut buf = [0u8; X_EVENT_BUF_SIZE];
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(n) if n >= 12 => {
                // 事件格式：type(1) + detail(1) + sequence(2) + event(4) + window(4) + ...
                let event_type = buf[0];
                let window = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                if super::proxy_debug_enabled() {
                    if event_type == 0 && n >= 12 {
                        // X 错误响应（xError）：type(0) + errorCode(1) + sequence(2)
                        // + resourceID(4) + minorCode(CARD16) + majorCode(CARD8) + pad。
                        let error_code = buf[1];
                        let resource_id =
                            u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                        let minor_code = u16::from_le_bytes([buf[8], buf[9]]);
                        let major_code = buf[10];
                        eprintln!(
                            "automate proxy: [wm] X error: code={error_code} resource_id={resource_id} \
                             minor_code={minor_code} major_code={major_code}"
                        );
                    } else {
                        eprintln!("automate proxy: [wm] event type={event_type} window={window}");
                    }
                }
                if event_type == CREATE_NOTIFY {
                    // 新窗口创建（root 的直接子窗口）：立即 redirect，赶在
                    // X client 的 MapWindow 之前设置 redirectDrawManual，使
                    // Xwayland 在窗口 realize 时创建 toplevel surface。
                    // 竞态说明：X client 连续 burst（CreateWindow+MapWindow 无
                    // 间隔）时本线程的 redirect 可能晚于 map（X server 单线程
                    // 按入队顺序处理请求），此时 Xwayland 会补创建 surface 但
                    // 渲染/pointer 链路可能不完整（实测结论，见 Phase 4 报告）。
                    if window != 0 {
                        if let Some(opcode) = composite_opcode {
                            let _ = x_composite_redirect(
                                &mut stream,
                                opcode,
                                COMPOSITE_REQ_REDIRECT_WINDOW,
                                window,
                            );
                        }
                    }
                } else if event_type == MAP_NOTIFY {
                    // 窗口 map：把键盘焦点给它（无 WM 时 X server 焦点默认
                    // PointerRoot/None，X11 app 收不到键盘事件）。
                    if window != 0 {
                        let _ = x_set_input_focus(&mut stream, window);
                    }
                }
                // 其他事件（DestroyNotify/UnmapNotify/错误响应等）忽略：
                // XSetInputFocus 用 RevertToParent，窗口销毁时 X server 自动
                // revert 焦点，无需额外处理。
            }
            Ok(_) => {} // 短读（< 12 bytes），忽略等下一轮。
            Err(e) => {
                // read 超时（WouldBlock）：回到循环顶检查 stop；
                // 连接关闭/错误：X server 退出或 stop 后 shutdown，退出。
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    break;
                }
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// 轮询 connect X server socket（Xwayland 启动后 socket 才可用）。
/// 超时 / stop 置位 / 连接失败重试耗尽 -> None。
fn wait_x_server(socket_path: &Path, stop: &AtomicBool) -> Option<UnixStream> {
    let deadline = Instant::now() + FOCUS_CONNECT_TIMEOUT;
    while Instant::now() < deadline {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        match UnixStream::connect(socket_path) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(FOCUS_READ_TIMEOUT));
                return Some(stream);
            }
            Err(_) => std::thread::sleep(CONNECT_RETRY_INTERVAL),
        }
    }
    None
}

/// X 协议握手：ConnectAttachment 请求（12 bytes）+ 读 setup 响应，返回
/// ConnectionInfo 字节流（xConnSetupPrefix.length * 4）。失败返回 None。
fn x_connect_setup(stream: &mut UnixStream) -> Option<Vec<u8>> {
    // ConnectAttachment 请求（xConnClientPrefix，12 bytes，little-endian）：
    // byteOrder(1) + pad(1) + majorVersion(u16) + minorVersion(u16)
    // + nbytesAuthProto(u16) + nbytesAuthString(u16) + pad2(u16)。
    // 无 auth（DESIGN.md 8.3：bridge 无认证）。
    let req: [u8; 12] = [
        X_BYTE_ORDER_LITTLE,
        0, // pad
        (X_PROTOCOL_MAJOR & 0xff) as u8,
        (X_PROTOCOL_MAJOR >> 8) as u8,
        (X_PROTOCOL_MINOR & 0xff) as u8,
        (X_PROTOCOL_MINOR >> 8) as u8,
        0,
        0, // nbytesAuthProto = 0
        0,
        0, // nbytesAuthString = 0
        0,
        0, // pad2
    ];
    stream.write_all(&req).ok()?;
    stream.flush().ok()?;

    // 读 setup 响应：xConnSetupPrefix（8 bytes）+ ConnectionInfo（length*4 bytes）。
    let mut prefix = [0u8; 8];
    read_exact(stream, &mut prefix).ok()?;
    if prefix[0] != 1 {
        return None; // success != 1：握手失败（auth/协议版本等）。
    }
    let length = u16::from_le_bytes([prefix[6], prefix[7]]) as usize; // 1/4 单位
    let mut info = vec![0u8; length * 4];
    read_exact(stream, &mut info).ok()?;
    Some(info)
}

/// X 协议握手：ConnectAttachment + 读 setup + 解析 root window id。
fn x_handshake(stream: &mut UnixStream) -> Option<u32> {
    let info = x_connect_setup(stream)?;
    parse_setup_root(&info)
}

/// X 屏幕信息（Setup 响应 roots[0]）：像素尺寸 + 毫米尺寸。
///
/// DPI = pixWidth * 25.4 / mmWidth（X11 惯例：mm 是屏幕物理尺寸，毫米）。
/// bridge `-geometry`/`-dpi` 参数生效验证用（见 x11_bridge_smoke）。
#[derive(Debug, Clone, Copy)]
pub struct XScreenInfo {
    /// root window 宽（像素）。
    pub pix_width: u16,
    /// root window 高（像素）。
    pub pix_height: u16,
    /// 屏幕物理宽（毫米）。
    pub mm_width: u16,
    /// 屏幕物理高（毫米）。
    pub mm_height: u16,
}

/// 连 X socket 握手 + 解析 Setup 的 root 屏幕信息（尺寸/DPI 验证用）。
///
/// xWindowRoot 布局（X11/Xproto.h）：windowId@0 / defaultColormap@4 /
/// whitePixel@8 / blackPixel@12 / currentInputMask@16 / pixWidth@20 /
/// pixHeight@22 / mmWidth@24 / mmHeight@26（roots 区起点 = parse_setup_root
/// 的 roots_offset）。
pub fn x_query_screen_info(socket_path: &Path) -> Option<XScreenInfo> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    let _ = stream.set_read_timeout(Some(SCREEN_INFO_READ_TIMEOUT));
    let info = x_connect_setup(&mut stream)?;
    if info.len() < 32 {
        return None;
    }
    let nbytes_vendor = u16::from_le_bytes([info[16], info[17]]) as usize;
    let num_formats = info[21] as usize;
    let vendor_pad = (nbytes_vendor + 3) & !3;
    let roots_offset = 32 + vendor_pad + num_formats * 8;
    // roots[0] 的 pixWidth@20 / pixHeight@22 / mmWidth@24 / mmHeight@26。
    if info.len() < roots_offset + 28 {
        return None;
    }
    Some(XScreenInfo {
        pix_width: u16::from_le_bytes([info[roots_offset + 20], info[roots_offset + 21]]),
        pix_height: u16::from_le_bytes([info[roots_offset + 22], info[roots_offset + 23]]),
        mm_width: u16::from_le_bytes([info[roots_offset + 24], info[roots_offset + 25]]),
        mm_height: u16::from_le_bytes([info[roots_offset + 26], info[roots_offset + 27]]),
    })
}

/// 解析 ConnectionInfo（xConnSetup + vendor + formats + roots）拿 root window id。
///
/// 布局（X11/Xproto.h 权威定义）：
/// - xConnSetup（32 bytes）：nbytesVendor @16、numRoots @20、numFormats @21
/// - vendor 字符串（nbytesVendor bytes，pad 到 4 的倍数）
/// - pixmap formats（numFormats * 8 bytes）
/// - roots（numRoots * xWindowRoot）：xWindowRoot.windowId @0 = root window id
fn parse_setup_root(info: &[u8]) -> Option<u32> {
    if info.len() < 32 {
        return None;
    }
    let nbytes_vendor = u16::from_le_bytes([info[16], info[17]]) as usize;
    let num_formats = info[21] as usize;
    let vendor_pad = (nbytes_vendor + 3) & !3;
    let roots_offset = 32 + vendor_pad + num_formats * 8;
    if info.len() < roots_offset + 4 {
        return None;
    }
    // xWindowRoot.windowId（offset 0，little-endian u32）。
    Some(u32::from_le_bytes([
        info[roots_offset],
        info[roots_offset + 1],
        info[roots_offset + 2],
        info[roots_offset + 3],
    ]))
}

/// X_ChangeWindowAttributes（opcode 2）：给窗口设置事件掩码（等价 Xlib 的
/// XSelectInput——Xlib 内部就是发 ChangeWindowAttributes + CWEventMask）。
///
/// 请求：opcode(1) + unused(1) + length(2) + window(4) + valueMask(4) + eventMask(4)
fn x_change_window_attributes(
    stream: &mut UnixStream,
    window: u32,
    event_mask: u32,
) -> std::io::Result<()> {
    let mut req = Vec::with_capacity(16);
    req.push(X_CHANGE_WINDOW_ATTRIBUTES);
    req.push(0); // unused
    // X 协议 length = 请求总长 / 4（含开头 4 bytes 的 opcode+unused+length，
    // 与 Xlib _XGetRequest 的 length = len/4 一致；X server 按 length*4 读
    // 请求边界，填错会读错位导致后续请求解析错乱 BadLength）。
    req.extend_from_slice(&4u16.to_le_bytes()); // length = 16/4 = 4
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&CW_EVENT_MASK.to_le_bytes());
    req.extend_from_slice(&event_mask.to_le_bytes());
    stream.write_all(&req)?;
    stream.flush()
}

/// X_SetInputFocus（opcode 42）：把键盘焦点设到 window（RevertToParent）。
///
/// 请求：opcode(1) + unused(1) + length(2) + focus(4) + revertTo(4) + time(4)
fn x_set_input_focus(stream: &mut UnixStream, window: u32) -> std::io::Result<()> {
    let mut req = Vec::with_capacity(16);
    req.push(X_SET_INPUT_FOCUS);
    req.push(0); // unused
    req.extend_from_slice(&4u16.to_le_bytes()); // length = 16/4 = 4
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&REVERT_TO_PARENT.to_le_bytes());
    req.extend_from_slice(&CURRENT_TIME.to_le_bytes());
    stream.write_all(&req)?;
    stream.flush()
}

/// X_QueryExtension（opcode 98）：查询扩展是否存在 + major opcode。
///
/// 请求：opcode(1) + pad(1) + length(2) + nbytes(2) + pad(2) + name[nbytes, pad4]
/// 响应（32 bytes）：type(1)=1 + ... + present(@8) + major_opcode(@9) + ...
/// 扩展不存在 / present=0 / 读失败 -> None。
fn x_query_extension(stream: &mut UnixStream, name: &str) -> Option<u8> {
    let name_bytes = name.as_bytes();
    let name_pad = (name_bytes.len() + 3) & !3; // name pad 到 4 的倍数
    // X 协议 length = 请求总长 / 4（含开头 4 bytes）：(8 + name_pad) / 4。
    let length = ((8 + name_pad) / 4) as u16;
    let mut req = Vec::with_capacity(8 + name_pad);
    req.push(X_QUERY_EXTENSION);
    req.push(0); // pad
    req.extend_from_slice(&length.to_le_bytes());
    req.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    req.push(0); // pad1
    req.push(0); // pad2
    req.extend_from_slice(name_bytes);
    req.resize(8 + name_pad, 0); // name 后的 pad
    stream.write_all(&req).ok()?;
    stream.flush().ok()?;

    let mut resp = [0u8; RESPONSE_BUF_SIZE];
    read_exact(stream, &mut resp).ok()?;
    if resp[0] != 1 {
        return None; // type != X_Reply（错误响应等）。
    }
    if resp[8] == 0 {
        return None; // present = 0：扩展不存在。
    }
    Some(resp[9]) // major_opcode。
}

/// Composite 扩展请求：X_CompositeRedirectWindow（1）/ X_CompositeRedirectSubwindows（2）。
///
/// 设置目标窗口（或递归子窗口）的 redirectDraw 为 RedirectDrawManual，使
/// Xwayland rootless 在窗口 realize 时创建 toplevel surface。
///
/// 请求：opcode(1) + compositeReqType(1) + length(2) + window(4) + update(1) + pad(3)
fn x_composite_redirect(
    stream: &mut UnixStream,
    major_opcode: u8,
    composite_req: u8,
    window: u32,
) -> std::io::Result<()> {
    let mut req = Vec::with_capacity(12);
    req.push(major_opcode); // 扩展 major opcode
    req.push(composite_req); // 扩展内请求序号
    req.extend_from_slice(&3u16.to_le_bytes()); // length = 12/4 = 3
    req.extend_from_slice(&window.to_le_bytes());
    req.push(COMPOSITE_REDIRECT_MANUAL); // update = Manual
    req.push(0); // pad1
    req.extend_from_slice(&0u16.to_le_bytes()); // pad2
    stream.write_all(&req)?;
    stream.flush()
}

/// 读满 n 字节（循环 read；read 超时返回 Err，由调用方处理）。
fn read_exact(stream: &mut UnixStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ------------------------------------------------------------------
// 放置 WM client 实现（rootful 模式的客户窗口放置，见 spawn 第 10 步）
// ------------------------------------------------------------------

/// spawn「放置 WM client」线程：返回 (stop 标志, 线程句柄)。
///
/// 线程逻辑：轮询 connect X server socket -> ConnectAttachment 握手 + 解析
/// root window -> ChangeWindowAttributes(root, SubstructureRedirect |
/// SubstructureNotify) 接管 MapRequest -> wm_ready 置 true -> 初始扫描
/// （QueryTree 已存在窗口 -> ConfigureWindow 全屏放置）-> 事件循环
/// （MapRequest -> ConfigureWindow 全屏放置）。
fn spawn_placement_wm(
    socket_path: PathBuf,
    geom: (u32, u32),
    wm_ready: Arc<AtomicBool>,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let wm_ready_clone = wm_ready.clone();
    let handle = std::thread::Builder::new()
        .name(WM_THREAD_NAME.into())
        .spawn(move || placement_wm_loop(&socket_path, geom, stop_clone, wm_ready_clone))
        .expect("could not start the x11 placement wm thread");
    (stop, handle)
}

/// 放置 WM 主循环（线程内）。任何一步失败都静默退出（best-effort：失败时
/// X11 客户窗口退化为默认放置（root 左上角 + 应用请求尺寸），bridge 本身
/// 不受影响）。
///
/// 职责（rootful 模式的客户窗口放置）：
/// 1. ConnectAttachment 握手 + 解析 root window；
/// 2. ChangeWindowAttributes(root, CWEventMask, SubstructureRedirect |
///    SubstructureNotify) 接管 MapRequest（X 协议无独立 SelectInput opcode，
///    Xlib 的 XSelectInput 内部即 ChangeWindowAttributes + CWEventMask）；
/// 3. 初始扫描：QueryTree(root) 已存在窗口 -> ConfigureWindow 全屏放置；
/// 4. 事件循环：MapRequest -> ConfigureWindow(0,0,W,H) 全屏放置。
///
/// MapRequest 处理必须「configure + XMapWindow」两步：X 协议规则——Substructure-
/// Redirect 被 WM 接管后，客户 app 的 XMapWindow 不再直接映射窗口，而是发
/// MapRequest 给 WM，**WM 必须自己调 XMapWindow 真正映射**；只 configure 不 map
/// 时窗口停在 IsUnmapped（map_state=0），画面全黑（2026-12-10 实测：repro_fixed
/// glxgears map_state=0 黑屏，加 XMapWindow 后恢复）。
///
/// **不做** Composite redirect / XSetInputFocus：rootful 下 Xwayland 自身做
/// 合成/redirect/焦点管理，agent-10 实测 WM 替身的 redirect/focus 坏请求
/// （XCompositeRedirectWindow BadAccess / XSetInputFocus BadLength）干扰 X
/// server 请求处理致画面全黑（见 spawn 注释）。
fn placement_wm_loop(
    socket_path: &Path,
    geom: (u32, u32),
    stop: Arc<AtomicBool>,
    wm_ready: Arc<AtomicBool>,
) {
    // 1. 等 X server socket 可连接。
    let mut stream = match wait_x_server(socket_path, &stop) {
        Some(s) => s,
        None => return,
    };
    // 2. ConnectAttachment 握手 + 解析 root window id。
    let root = match x_handshake(&mut stream) {
        Some(r) => r,
        None => return,
    };
    // 3. 接管 SubstructureRedirect（MapRequest 来源）+ SubstructureNotify。
    if x_change_window_attributes(
        &mut stream,
        root,
        SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
    )
    .is_err()
    {
        return;
    }
    // 4. WM 就绪：WM 自身的 X 连接已建立（detect 基线采集前等待此标志，
    //    确保该连接落入基线不被误判为 X11 客户端连接）。
    wm_ready.store(true, Ordering::Release);
    // 5. 初始扫描：QueryTree(root) 拿已存在窗口 -> ConfigureWindow 全屏放置
    //    （bridge 场景 X server 刚启动通常无窗口；WM 线程启动前客户 app 已
    //    map 时兜底处理）。
    if let Some(children) = x_query_tree(&mut stream, root) {
        for win in children {
            let _ = x_configure_window(
                &mut stream,
                win,
                WINDOW_PLACE_X,
                WINDOW_PLACE_Y,
                geom.0,
                geom.1,
            );
        }
    }
    // 6. 事件循环：MapRequest -> ConfigureWindow 全屏放置。其他事件忽略
    //    （MapNotify/ConfigureNotify/UnmapNotify 等放置 WM 不需要处理）。
    let mut buf = [0u8; X_EVENT_BUF_SIZE];
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(n) if n >= 12 => {
                // X 事件格式：type(1) + detail(1) + sequence(2) + ... +
                // window(4)@8——MapRequest/MapNotify 的「被 map 窗口」在
                // offset 8（2026-12-10 实验确认，与 rootless 时代
                // focus_manager_loop 处理 MapNotify 的 offset 一致）。
                let event_type = buf[0];
                let window = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                if event_type == MAP_REQUEST_EVENT && window != 0 {
                    let _ = x_configure_window(
                        &mut stream,
                        window,
                        WINDOW_PLACE_X,
                        WINDOW_PLACE_Y,
                        geom.0,
                        geom.1,
                    );
                    // configure 后必须 XMapWindow 真正映射窗口（有 WM 接管时
                    // XMapWindow 只发 MapRequest，WM 不 map 则窗口停 IsUnmapped
                    // 黑屏，见函数头注释）。
                    let _ = x_map_window(&mut stream, window);
                }
            }
            Ok(_) => {} // 短读（< 12 bytes），忽略等下一轮。
            Err(e) => {
                // read 超时（WouldBlock）：回到循环顶检查 stop；
                // 连接关闭/错误：X server 退出或 stop 后 shutdown，退出。
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    break;
                }
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// 读 X reply：8 bytes 通用头（type/pad/sequence/length CARD32）+ 内容。
///
/// X 协议 reply 格式（X11/Xproto.h xGenericReply）：length = 「超出 32 bytes
/// GenericReply 的 4-byte 数量」-> reply 总长 = 32 + length*4；reply-specific
/// 数据从 offset 8 开始（变长数据如 QueryTree 的 children[] 从 offset 32）。
fn read_x_reply(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut head = [0u8; 8];
    read_exact(stream, &mut head).ok()?;
    let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    let total = 32 + length * 4;
    let mut body = vec![0u8; total.saturating_sub(8)];
    read_exact(stream, &mut body).ok()?;
    let mut reply = head.to_vec();
    reply.extend_from_slice(&body);
    Some(reply)
}

/// X_QueryTree（opcode 15）：查询 window 的直接子窗口列表。
///
/// 请求：opcode(1) + unused(1) + length=2(2) + window(4) = 8 bytes。
/// 响应：32 bytes 头（type=1 + pad + sequence + length CARD32 + root@8 +
/// parent@12 + nChildren CARD16@16 + pad）+ children[n]（每个 4 bytes，
/// 从 offset 32 开始）。
fn x_query_tree(stream: &mut UnixStream, window: u32) -> Option<Vec<u32>> {
    let mut req = Vec::with_capacity(8);
    req.push(X_QUERY_TREE);
    req.push(0); // unused
    req.extend_from_slice(&2u16.to_le_bytes()); // length = 8/4 = 2
    req.extend_from_slice(&window.to_le_bytes());
    stream.write_all(&req).ok()?;
    stream.flush().ok()?;
    let reply = read_x_reply(stream)?;
    if reply[0] != 1 {
        return None; // 错误响应等。
    }
    let n_children = u16::from_le_bytes([reply[16], reply[17]]) as usize;
    let mut children = Vec::with_capacity(n_children);
    for i in 0..n_children {
        let off = 32 + 4 * i;
        if reply.len() < off + 4 {
            break;
        }
        children.push(u32::from_le_bytes([
            reply[off],
            reply[off + 1],
            reply[off + 2],
            reply[off + 3],
        ]));
    }
    Some(children)
}

/// X_ConfigureWindow（opcode 12）：配置窗口几何（放置 WM 的核心请求）。
///
/// Xlib 权威格式（libX11 ConfWind.c XMoveResizeWindow）：固定头 12 bytes
/// （opcode + unused + length=7 + window + mask CARD16 + pad2）+ 值字段
/// **CARD32**（x/y/width/height 各 4 bytes——Xlib 用
/// GetReqExtra(ConfigureWindow, 16, req) 追加 4 个 CARD32，不是 Xproto.h
/// 结构体暗示的 CARD16）= 28 bytes。mask = CWX|CWY|CWWidth|CWHeight
/// （只配几何，不动 border/sibling/stack——stack_mode=Above 需要有效
/// sibling，sibling=None 会 BadWindow，2026-12-10 实验确认）。
fn x_configure_window(
    stream: &mut UnixStream,
    window: u32,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> std::io::Result<()> {
    let mut req = Vec::with_capacity(28);
    req.push(X_CONFIGURE_WINDOW);
    req.push(0); // unused
    req.extend_from_slice(&7u16.to_le_bytes()); // length = 28/4 = 7
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&((CW_X | CW_Y | CW_WIDTH | CW_HEIGHT) as u16).to_le_bytes());
    req.extend_from_slice(&0u16.to_le_bytes()); // pad2
    req.extend_from_slice(&x.to_le_bytes()); // CARD32
    req.extend_from_slice(&y.to_le_bytes());
    req.extend_from_slice(&w.to_le_bytes());
    req.extend_from_slice(&h.to_le_bytes());
    stream.write_all(&req)?;
    stream.flush()
}

/// X_MapWindow（opcode 8）：真正映射窗口（WM 处理 MapRequest 的第二步）。
///
/// 请求：opcode(1) + unused(1) + length=2(2) + window(4) = 8 bytes（无响应）。
/// SubstructureRedirect 被 WM 接管后，客户 app 的 XMapWindow 只发 MapRequest；
/// WM configure 几何后必须 XMapWindow 窗口才真正映射（IsViewable），否则黑屏。
fn x_map_window(stream: &mut UnixStream, window: u32) -> std::io::Result<()> {
    let mut req = Vec::with_capacity(8);
    req.push(X_MAP_WINDOW);
    req.push(0); // unused
    req.extend_from_slice(&2u16.to_le_bytes()); // length = 8/4 = 2
    req.extend_from_slice(&window.to_le_bytes());
    stream.write_all(&req)?;
    stream.flush()
}

impl Drop for X11Bridge {
    fn drop(&mut self) {
        // 防御性清理：调用方漏 kill 时（如 Option<X11Bridge> 被 drop）不残留
        // 进程 / symlink / socket / lock。kill 幂等，重复调用安全。
        self.kill();
    }
}
