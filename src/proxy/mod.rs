// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! mod.rs —— ProxySeat：私有 Wayland socket 入口（见 DESIGN.md 3.1）。
//!
//! proxy 创建私有 Wayland socket（proxy seat），目标应用连入它；proxy 对应用
//! 扮演 compositor（自写实现 server 面），对真实 KWin 扮演客户端（自写实现
//! client 面）。每条 app 连接独立一个 `AppConn`（双 socket 转发器），
//! `on_new_connection` 回调暴露对端真实 pid（SO_PEERCRED）。
//!
//! 聚焦 rec 命令钩子（rec 架构重构阶段 4：多 app 接线）：[ProxySeat::set_focus_recorder]
//! 保存 + 接线所有连接（已登记连接遍历补接，listener 新建连接后自动接线，
//! 见 listener_loop）——多 app 场景（seat 多次 launch / 目标程序自建连接）
//! 全部覆盖，回放期间保持所有 app 的窗口聚焦（见 control/batch.rs ④.5）。
//!
//! 复用边界：本模块只依赖自写 wire 层 + interface 表（build.rs 从宿主机 xml
//! 生成）+ libc/thiserror（见 DESIGN.md 2），不引用 automate 专属类型。
//! wayland-client/backend/protocols 依赖已全部移除（主人裁定 2026-12-11）。

mod bookkeeping;
mod capture;
mod conn;
/// proxy 模块常量集中处（复用边界：不读 automate 的 consts.rs，见 consts.rs 模块头）。
mod consts;
/// 聚焦事件识别 + 状态跟踪 + 过滤/rec 命令钩子（rec 架构重构阶段 1/3，见
/// focus.rs 模块头注释）。pub(crate)：阶段 3 的 FocusCommand / FocusRecorder
/// 实现等被 control 模块（batch.rs / mod.rs）引用。
pub(crate) mod focus;
mod input;
mod interfaces;
mod interface;
mod object;
/// upstream 输出探测（bridge Xwayland -geometry/-dpi 参数来源，见 probe.rs）。
mod probe;
/// 公共类型模块（DESIGN.md 3.4）：公开供集成层（recording/seat/control 等）
/// 引用 KeyCombo/ModMask/TapSink/TappedEvent/ProxyError 等类型。
pub mod types;
mod wire;

/// x11 feature gate（主人指令 2026-12-11）：X11Bridge/relay 支持独立编译单元，
/// 关 feature 时不编译（wayland-only）。标注未完成，开发跟 rootless 一起。
#[cfg(feature = "x11")]
pub mod x11_bridge;

/// server 侧 id 的最小值（对齐 wl-proxy 0.1.5 object.rs 的 MIN_SERVER_ID）。
/// KWin（compositor）分配的 server 事件 new_id 全在 >= 此值的高位段，与 client
/// （app）自己分配的低位 id 空间天然分离（libwayland client id 从 1 递增分配低位）。
/// proxy 转发 KWin 事件的 new_id 时直接透传（不重新分配），app 后续引用此对象
/// 走恒等映射（link(id, id)）。之前用 alloc_server_id 替换 KWin 高位 id 会破坏
/// es2gears 的 id 语义 → EGLUT 失败（P0 根因修复，见 conn.rs forward_kwin_event）。
pub const MIN_SERVER_ID: u32 = 0xff00_0000;

/// seat socket 名称前缀（automate-seat-<pid>-<rand>，含 pid+随机后缀防冲突）。
const SOCKET_NAME_PREFIX: &str = "automate-seat-";
/// seat socket 文件权限（仅本用户可连）。
const SOCKET_MODE: u32 = 0o600;
/// app id 分配起点（0 隐含无效值语义，从 1 起递增）。
const INITIAL_APP_ID: u64 = 1;
/// accept 线程名。
const ACCEPT_THREAD_NAME: &str = "automate-seat-accept";
/// 非阻塞 accept WouldBlock 轮询间隔。
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// accept 出错退避时长。
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
/// proxy debug 开关 env 名（feature gate 隔离：release 不编译此常量与读取代码）。
#[cfg(feature = "debug")]
const PROXY_DEBUG_ENV: &str = "AUTOMATE_PROXY_DEBUG";

pub use conn::AppConn;
pub use input::keycode_for_key;
pub use interfaces::InterfacePolicy;
pub use probe::{probe_upstream_output, ProbeInfo};
pub use types::{
    AppId, CapturedFrame, KeyCombo, ModMask, ProxyError, Result, SurfaceId, TapSink,
    TappedEvent, Transport,
};
#[cfg(feature = "x11")]
pub use x11_bridge::{x_query_screen_info, X11Bridge, XScreenInfo};

use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// seat 启动配置（见 DESIGN.md 3.1）。所有路径/名称默认动态获取，调用方可覆盖。
pub struct SeatConfig {
    /// 私有 WAYLAND_DISPLAY 名（如 "automate-seat"）。缺省动态生成（含 pid/随机后缀避免冲突）。
    pub socket_name: Option<String>,
    /// socket 所在目录。缺省读 XDG_RUNTIME_DIR（未设置且此项为 None 时报错，
    /// 调用方需保证其一有值）。
    pub runtime_dir: Option<PathBuf>,
    /// 上游真实 KWin 的 WAYLAND_DISPLAY。缺省继承当前进程 env（wayland-1）。
    pub upstream_display: Option<String>,
    /// 接口 allow/deny 策略。缺省用 default_policy()（deny 特权 global，见 3.3）。
    pub interface_policy: InterfacePolicy,
}

/// listener 线程共享的内部状态（ProxySeat::spawn_accept_loop 构造）。
struct SeatHandle {
    #[allow(dead_code)]
    socket_name: String,
    upstream_socket: PathBuf,
    apps: Arc<Mutex<Vec<Arc<AppConn>>>>,
    callbacks: Arc<Mutex<Vec<Box<dyn Fn(u32, AppId) + Send + Sync>>>>,
    stopping: Arc<AtomicBool>,
    next_app_id: Arc<AtomicU64>,
    policy: InterfacePolicy,
    /// 聚焦 rec 命令钩子（阶段 4：新连接自动接线；Inner 共享 Arc clone）。
    focus_recorder: Arc<Mutex<Option<Arc<dyn focus::FocusRecorder>>>>,
}

impl Default for SeatConfig {
    fn default() -> Self {
        Self {
            socket_name: None,
            runtime_dir: None,
            upstream_display: None,
            interface_policy: InterfacePolicy::default_policy(),
        }
    }
}

/// 私有 Wayland 代理 seat（见 DESIGN.md 3.1）。
///
/// 内部 `Arc<Inner>`，线程安全：listener 线程 accept 每条新连接 → 建一个
/// `AppConn`（双 backend 转发器）→ 触发所有 `on_new_connection` 回调。
pub struct ProxySeat {
    inner: Arc<Inner>,
}

/// ProxySeat 的共享内部状态。
struct Inner {
    socket_name: String,
    socket_path: PathBuf,
    upstream_socket: PathBuf,
    /// 已连接的应用（per-app-connection 模型：每条连接一个 AppConn）。
    apps: Arc<Mutex<Vec<Arc<AppConn>>>>,
    /// 「新连接」回调（可多次注册；listener 线程持锁遍历调用，回调应轻量）。
    callbacks: Arc<Mutex<Vec<Box<dyn Fn(u32, AppId) + Send + Sync>>>>,
    /// shutdown 标志：listener 线程与转发线程都检查它。
    stopping: Arc<AtomicBool>,
    /// accept 线程句柄（shutdown 时 join）。
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    /// AppId 自增分配（Arc 共享给 listener 线程）。
    next_app_id: Arc<AtomicU64>,
    /// 接口策略（每条连接 setup 时注入）。
    policy: InterfacePolicy,
    /// 聚焦 rec 命令钩子（阶段 4：多 app 接线）。
    ///
    /// 保存 + 接线所有连接：[ProxySeat::set_focus_recorder] 接线已登记连接；
    /// listener 新建连接（AppConn 创建成功）后自动接线（见 listener_loop）。
    /// 多 app 场景（seat 多次 launch / 目标程序自建连接）全部覆盖。
    /// [focus::FocusRecorder] trait 在 proxy::focus（模块内类型），不破坏
    /// ProxySeat 复用边界（不引用 automate 专属类型）。
    focus_recorder: Arc<Mutex<Option<Arc<dyn focus::FocusRecorder>>>>,
    /// 屏幕物理分辨率（pooling 压缩判断用；seat.rs AutomateSeat::new 探测
    /// upstream wl_output.mode 后 [ProxySeat::set_screen_size] 写入）。
    /// None = 探测不可用（capture 命令跳过 pooling 判断直接保存原图）。
    screen_size: Mutex<Option<(u32, u32)>>,
}

impl Clone for ProxySeat {
    /// 浅拷贝（Inner 全 Arc 共享）：集成层（seat.rs 自动规则回调 /
    /// AppInner）需要跨线程持有 ProxySeat 句柄访问 connected_apps/app 等。
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl ProxySeat {
    /// 绑定私有 socket、启动 upstream 到真实 KWin 的连接、spawn listener 线程。
    pub fn start(cfg: SeatConfig) -> Result<ProxySeat> {
        // socket 所在目录：cfg.runtime_dir 优先，缺省读 XDG_RUNTIME_DIR。
        let runtime_dir = cfg.runtime_dir.clone().or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        let runtime_dir = runtime_dir.ok_or_else(|| {
            ProxyError::Socket("no runtime dir (XDG_RUNTIME_DIR unset; set SeatConfig.runtime_dir)".into())
        })?;

        // upstream（真实 KWin）socket：继承 WAYLAND_DISPLAY 或调用方覆盖。
        let upstream_display = cfg.upstream_display.clone().or_else(|| {
            std::env::var("WAYLAND_DISPLAY").ok().filter(|v| !v.is_empty())
        });
        let Some(upstream_display) = upstream_display else {
            return Err(ProxyError::Socket(
                "no upstream WAYLAND_DISPLAY (run inside a Wayland session or set it explicitly)"
                    .into(),
            ));
        };
        let upstream_socket = if upstream_display.starts_with('/') {
            PathBuf::from(&upstream_display)
        } else {
            runtime_dir.join(&upstream_display)
        };
        if !upstream_socket.exists() {
            return Err(ProxyError::Socket(format!(
                "upstream wayland socket does not exist: {}",
                upstream_socket.display()
            )));
        }

        // 私有 socket 名：动态生成（pid + 随机后缀，避免冲突）。
        let socket_name = cfg.socket_name.clone().unwrap_or_else(|| {
            let rand: u32 = {
                // 轻量随机：时间戳低位 + pid 异或（无需 uuid crate，够用）。
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u32)
                    .unwrap_or(0);
                nanos ^ (std::process::id() << 8)
            };
            format!("{SOCKET_NAME_PREFIX}{}-{:x}", std::process::id(), rand)
        });
        let socket_path = runtime_dir.join(&socket_name);
        let _ = std::fs::remove_file(&socket_path);

        // 绑定私有 socket（0600，仅本用户可连）。
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).map_err(|e| {
            ProxyError::Socket(format!("could not bind the seat socket: {e}"))
        })?;
        // SAFETY: set_permissions 只改本 socket 文件权限；失败则清理并报错。
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(SOCKET_MODE)).map_err(
            |e| {
                let _ = std::fs::remove_file(&socket_path);
                ProxyError::Socket(format!("could not restrict socket permissions: {e}"))
            },
        )?;
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(&socket_path);
            return Err(ProxyError::Socket(format!(
                "could not make seat socket nonblocking: {e}"
            )));
        }

        let seat = ProxySeat {
            inner: Arc::new(Inner {
                socket_name,
                socket_path,
                upstream_socket,
                apps: Arc::new(Mutex::new(Vec::new())),
                callbacks: Arc::new(Mutex::new(Vec::new())),
                stopping: Arc::new(AtomicBool::new(false)),
                accept_thread: Mutex::new(None),
                next_app_id: Arc::new(AtomicU64::new(INITIAL_APP_ID)),
                policy: cfg.interface_policy,
                focus_recorder: Arc::new(Mutex::new(None)),
                screen_size: Mutex::new(None),
            }),
        };
        seat.spawn_accept_loop(listener);
        Ok(seat)
    }

    /// 私有 socket 的 WAYLAND_DISPLAY 名（应用必须设这个值连入）。
    pub fn socket_name(&self) -> &str {
        &self.inner.socket_name
    }

    /// 私有 socket 的文件路径。
    pub fn socket_path(&self) -> PathBuf {
        self.inner.socket_path.clone()
    }

    /// upstream（真实 compositor）socket 的文件路径。
    ///
    /// bridge Xwayland `-geometry`/`-dpi` 探测用（seat.rs 起 bridge 前探测
    /// upstream 输出尺寸，见 probe.rs）。
    pub fn upstream_socket_path(&self) -> PathBuf {
        self.inner.upstream_socket.clone()
    }

    /// 设置屏幕物理分辨率（seat.rs AutomateSeat::new 探测 upstream
    /// wl_output.mode 后写入；pooling 压缩判断基准）。
    pub fn set_screen_size(&self, width: u32, height: u32) {
        *self.inner.screen_size.lock().unwrap() = Some((width, height));
    }

    /// 屏幕物理分辨率（None = 探测不可用，capture 命令跳过 pooling 判断
    /// 直接保存原图）。
    pub fn screen_size(&self) -> Option<(u32, u32)> {
        *self.inner.screen_size.lock().unwrap()
    }

    /// 当前已连接的应用列表（app 连入 proxy seat 后登记）。
    pub fn connected_apps(&self) -> Vec<AppId> {
        self.inner
            .apps
            .lock()
            .unwrap()
            .iter()
            .map(|app| app.app_id())
            .collect()
    }

    /// 按 AppId 取连接句柄（集成层 seat.rs / smoke 用；DESIGN.md 3.1 的
    /// connected_apps 只给 id，注入/ capture 需要句柄，故补此扩展方法）。
    pub fn app(&self, id: AppId) -> Option<Arc<AppConn>> {
        self.inner
            .apps
            .lock()
            .unwrap()
            .iter()
            .find(|app| app.app_id() == id)
            .cloned()
    }

    /// 注册「新连接」回调：应用（或 bridge）连入 proxy seat 时触发。
    ///
    /// 回调参数 = 对端真实 pid（SO_PEERCRED，见 DESIGN.md 7.2）+ 新建的 AppId。
    /// transport 动态观测（detect.rs）靠它拿对端真实 pid。可多次注册（内部 Vec）。
    pub fn on_new_connection(
        &self,
        cb: Box<dyn Fn(u32 /*peer_pid*/, AppId) + Send + Sync>,
    ) {
        self.inner.callbacks.lock().unwrap().push(cb);
    }

    /// 设聚焦 rec 命令钩子（阶段 4：多 app 接线；main.rs 接线
    /// [crate::control::batch::WorkerFocusRecorder] 用）。
    ///
    /// 保存 + 接线所有已登记连接；后续新连接（listener accept 创建 AppConn
    /// 后）自动接线（见 listener_loop）。多 app 场景（seat 多次 launch /
    /// 目标程序自建连接不经 launch）全部覆盖——多 app 共享同一
    /// [focus::FocusRecorder] 实例（一个 rec 命令通道），回放期间保持所有
    /// app 的窗口聚焦（阶段 3 语义，见 control/batch.rs ④.5）。
    ///
    /// 接线前已存在的连接由本方法遍历补接；接线后新连接由 listener_loop
    /// 自动接（先 push 进 apps 再读 recorder 接线；本方法先保存 recorder 再
    /// clone apps 遍历——两种时序都覆盖，无漏接竞态，见方法内注释）。
    pub fn set_focus_recorder(&self, recorder: Arc<dyn focus::FocusRecorder>) {
        // 先保存 recorder（保证 listener 新建连接读到的都是最新），再遍历补接
        // 已登记连接。顺序关键（消除漏接竞态）：listener 新建连接时先 push
        // 进 apps 再读 recorder 接线——若 push 发生在本次 clone apps 之后，
        // listener 读到的必是本次保存的 recorder（本次保存先于 clone 完成）；
        // 若 push 先于 clone，本次 clone 已含该连接由遍历补接。两种时序都覆盖。
        *self.inner.focus_recorder.lock().unwrap() = Some(recorder.clone());
        let apps = self.inner.apps.lock().unwrap().clone();
        for app in &apps {
            app.set_focus_recorder(recorder.clone());
        }
    }

    /// 关闭 seat：断开所有 app 连接、停 listener、清 socket 文件。幂等。
    pub fn shutdown(&self) {
        let dbg = proxy_debug_enabled();
        if dbg {
            eprintln!("automate seat: shutdown begin");
        }
        self.inner.stopping.store(true, Ordering::Release);
        // 先删 socket 文件（幂等：重复删 NotFound 忽略）。
        let _ = std::fs::remove_file(&self.inner.socket_path);

        // 唤醒并关闭当前所有代理连接（先于 join accept 线程，避免它在
        // in-flight accept 期间还持有连接）。
        self.close_active_connections();
        if dbg {
            eprintln!("automate seat: shutdown connections closed, joining accept");
        }
        if let Some(handle) = self.inner.accept_thread.lock().unwrap().take() {
            join_thread(handle, "accept");
        }
        // accept 线程已退出，不会再有新连接出现。
        self.close_active_connections();
        if dbg {
            eprintln!("automate seat: shutdown joining proxy threads");
        }
        let handles = std::mem::take(&mut *self.inner.apps.lock().unwrap());
        for app in &handles {
            app.join_thread();
        }
        self.inner.apps.lock().unwrap().clear();
        if dbg {
            eprintln!("automate seat: shutdown done");
        }
    }

    /// spawn listener 线程：accept 新连接 -> SO_PEERCRED -> upstream 连接 -> AppConn -> 回调。
    fn spawn_accept_loop(&self, listener: std::os::unix::net::UnixListener) {
        let seat = Arc::new(SeatHandle {
            socket_name: self.inner.socket_name.clone(),
            upstream_socket: self.inner.upstream_socket.clone(),
            apps: self.inner.apps.clone(),
            callbacks: self.inner.callbacks.clone(),
            stopping: self.inner.stopping.clone(),
            next_app_id: self.inner.next_app_id.clone(),
            policy: self.inner.policy.clone(),
            focus_recorder: self.inner.focus_recorder.clone(),
        });
        let seat_ref = seat.clone();
        let handle = std::thread::Builder::new()
            .name(ACCEPT_THREAD_NAME.into())
            .spawn(move || {
                listener_loop(&listener, &seat_ref);
            })
            .expect("could not start the seat accept loop");
        *self.inner.accept_thread.lock().unwrap() = Some(handle);
    }

    fn close_active_connections(&self) {
        let apps = self.inner.apps.lock().unwrap().clone();
        for app in apps {
            app.close();
        }
    }
}

impl Drop for ProxySeat {
    fn drop(&mut self) {
        // 只有最后一个共享句柄 drop 才执行 shutdown：Clone 是浅拷贝（Inner 全
        // Arc 共享），集成层（seat.rs AppInner.proxy / 分辨率自动规则延迟线程
        // / on_new_connection 回调捕获的 proxy_for_cb）会跨线程持有 clone。
        // 任意一个 clone 提前 drop（如延迟线程 sleep 5 秒比较完成后线程退出，
        // 其捕获的 ProxySeat clone 随线程结束 drop）都触发 shutdown 会误关
        // 所有连接（目标程序启动约 5 秒后断连退出的 bug 根因）。
        // Arc::strong_count == 1 时本实例是最后持有者，等价独占所有权语义，
        // 兜底 shutdown 保留；显式 shutdown() 幂等，重复调用无害。
        if Arc::strong_count(&self.inner) == 1 {
            self.shutdown();
        }
    }
}

/// accept 循环：非阻塞 accept + 轮询；每条连接建 AppConn 并触发回调。
fn listener_loop(listener: &std::os::unix::net::UnixListener, seat: &SeatHandle) {
    while !seat.stopping.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if proxy_debug_enabled() {
                    eprintln!("automate seat: accepted connection");
                }
                // SO_PEERCRED：对端真实 pid（与 bwrap spawn 链无关，DESIGN.md 7.2）。
                let peer_pid = match peer_pid(&stream) {
                    Ok(pid) => pid,
                    Err(e) => {
                        eprintln!("automate seat: rejected connection: {e}");
                        continue;
                    }
                };
                // 每条 app 连接独立连一条 upstream（真实 KWin）。
                let upstream =
                    match std::os::unix::net::UnixStream::connect(&seat.upstream_socket) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("automate seat: cannot reach compositor: {e}");
                            continue;
                        }
                    };
                let app_id = seat.next_app_id.fetch_add(1, Ordering::Relaxed);
                match AppConn::new(
                    stream,
                    upstream,
                    app_id,
                    peer_pid,
                    seat.policy.clone(),
                    seat.stopping.clone(),
                ) {
                    Ok(app) => {
                        if proxy_debug_enabled() {
                            eprintln!("automate seat: AppConn ready app_id={app_id}");
                        }
                        let app_arc = Arc::new(app);
                        seat.apps.lock().unwrap().push(app_arc.clone());
                        // 阶段 4：新连接自动接线聚焦 rec 命令钩子（多 app：
                        // 目标程序自建连接不经 seat.launch 也接线，回放期间
                        // 保持窗口聚焦；无 recorder 未接线则跳过——接线前已
                        // 存在的连接由 ProxySeat::set_focus_recorder 遍历补接）。
                        if let Some(r) = seat.focus_recorder.lock().unwrap().clone() {
                            app_arc.set_focus_recorder(r);
                        }
                        // 触发所有 on_new_connection 回调。回调应轻量（文档约定），
                        // 持锁遍历调用：回调里不应再调 seat 方法（会死锁）。
                        let callbacks = seat.callbacks.lock().unwrap();
                        for cb in callbacks.iter() {
                            cb(peer_pid, app_id);
                        }
                    }
                    Err(e) => {
                        eprintln!("automate seat: proxy setup failed: {e}");
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(e) => {
                eprintln!("automate seat: accept failed: {e}");
                std::thread::sleep(ACCEPT_ERROR_BACKOFF);
            }
        }
    }
}

/// 内核认证的对端 pid（getsockopt(SOL_SOCKET, SO_PEERCRED)）。
fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Result<u32> {
    // SAFETY: libc::ucred 是普通 C 输出结构，全零初始化在 getsockopt 覆写前合法。
    let mut ucred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: stream fd 存活，ucred 可写且大小正确，len 指向其初始化大小。
    let ret = unsafe {
        libc::getsockopt(
            stream.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut ucred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if ret != 0 {
        return Err(ProxyError::Socket(format!(
            "could not read SO_PEERCRED: {}",
            std::io::Error::last_os_error()
        )));
    }
    if len as usize != std::mem::size_of::<libc::ucred>() || ucred.pid <= 0 {
        return Err(ProxyError::Socket(
            "SO_PEERCRED returned invalid credentials".to_string(),
        ));
    }
    Ok(ucred.pid as u32)
}

fn join_thread(handle: JoinHandle<()>, kind: &str) {
    if handle.thread().id() == std::thread::current().id() {
        return;
    }
    if handle.join().is_err() {
        eprintln!("automate seat: {kind} thread panicked during shutdown");
    }
}

/// AUTOMATE_PROXY_DEBUG 读取（feature gate 隔离，见 DESIGN.md 8.9）：feature 开
/// （--features debug）时读 env；默认（release）恒 false，读取代码不编译进二进制。
/// proxy 内部 debug 日志统一入口——放 proxy 模块内自含，不破坏「proxy 提取公共
/// crate 无需改 proxy 内部代码」的复用边界（DESIGN.md 2），提取时随模块带走。
pub(crate) fn proxy_debug_enabled() -> bool {
    #[cfg(feature = "debug")]
    {
        std::env::var_os(PROXY_DEBUG_ENV).is_some()
    }
    #[cfg(not(feature = "debug"))]
    {
        false
    }
}
