// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! seat.rs —— 集成层编排（见 DESIGN.md 3.6 / 7.1）。
//!
//! AutomateSeat 是 proxy 架构的「seat」：把 proxy（ProxySeat 私有 Wayland socket）、
//! bridge（独立 Xwayland，双路全开）、launcher（bwrap 沙箱 spawn）、detect（transport
//! 动态观测）、recording（结构化录制 tap）集成成一条 launch 编排链。
//!
//! launch 六步（DESIGN.md 7.1 时序）：
//!   1. detect 前置：无（双路全开不需要预先判 transport）；
//!   2. env 注入 A 类（gaming 默认，默认注入）——委托 launcher::spawn_target；
//!   3. env 注入 B 类（WAYLAND_DISPLAY + DISPLAY + HOME 强制路由）——同上；
//!   4. launcher::spawn_target（bwrap）→ 返回 bwrap 主进程 pid（B1）；
//!   5. detect::observe_transport（独立线程 + 延迟再确认）+ cleanup_unused_route；
//!   6. 绑定 AppConn → ControlledApp。
//!
//! 与 DESIGN.md 3.6 的实现权衡（见 Phase 5 报告）：
//! - `bridge` 用 `Mutex<Option<X11Bridge>>`（§3.6 字面是 `Option<X11Bridge>`）：
//!   cleanup_unused_route 要可变访问 bridge（Wayland 路 kill），`launch(&self)` 需要
//!   内部可变性。
//! - `ControlledApp.conn` 用 `Arc<AppConn>`（§3.6 字面是 `AppConn`）：ProxySeat 持有
//!   AppConn 所有权（内部 `Vec<Arc<AppConn>>`），ControlledApp 持共享句柄（线程安全）。
//! - `ControlledApp` 不持有 `Child`：spawn_target 只返回 pid（§3.12 签名），Child 由
//!   launcher 退出回收线程持有（wait + kill(-pgid)）；`stop()` 用 kill(-bwrap_pid)
//!   进程组信号实现「kill 应用进程树」。
//! - `ControlledApp` 用 `Arc` 内部共享 + `Clone`：seat.apps 与 launch 返回值共享同一
//!   inner，stop 幂等。

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use calloop::LoopSignal;
use tracing::{info, warn};

use crate::{
    detect::{self, ObservedTransport},
    launcher,
    proxy::{
        AppConn, AppId, CapturedFrame, KeyCombo, ModMask, ProxyError, ProxySeat, Result,
        SeatConfig as ProxySeatConfig, TapSink, TappedEvent, Transport, focus::FocusRecorder,
        probe_upstream_output,
    },
    recording::{Recorder, RecCommand},
};
#[cfg(feature = "x11")]
use crate::proxy::X11Bridge;

/// 指针按钮码（Linux input 事件码，如 BTN_LEFT = 0x110）。
/// DESIGN.md 3.6 的 `PointerButton` 用 u32 input 码实现（proxy 注入 API 同款）。
pub type PointerButton = u32;

// ------------------------------------------------------------------
// 常量（magic numbers 提取，值与原实现一致）
// ------------------------------------------------------------------

/// press/release 事件间隔：避免 app 把两次事件当同一次抖动合并。
const PRESS_RELEASE_GAP: Duration = Duration::from_millis(10);

/// bridge Xwayland 连入 proxy seat 的等待超时（wait_for_bridge_conn 轮询上限）。
#[cfg(feature = "x11")]
const BRIDGE_CONN_TIMEOUT: Duration = Duration::from_secs(3);

/// Xwayland 缺省几何 + DPI（探测失败 fallback；rootful Xwayland 的 screen 缺省
/// 640x480/96，与 Xwayland 缺省一致，行为不回退）。见 AutomateSeat::new 的 probe_info 分支。
#[cfg(feature = "x11")]
const XWAYLAND_DEFAULT_GEOM: (u32, u32) = (640, 480);

#[cfg(feature = "x11")]
const XWAYLAND_DEFAULT_DPI: u32 = 96;

/// 分辨率自动连接规则的延迟比较间隔（on_new_connection 后 spawn 延迟线程的
/// 等待时长；与 detect::DEFAULT_RECHECK_DELAY 语义不同，勿混用）。
const AUTO_RULE_COMPARE_DELAY: Duration = Duration::from_secs(5);

/// 观测/轮询间隔（wait_for_bridge_conn、wayland-only 观察的轮询间隔）。
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// launch 期间 B 类路由 env：DOTNET_ROOT（EnvRestoreGuard 成对 save/restore）。
const ENV_DOTNET_ROOT: &str = "DOTNET_ROOT";

// ------------------------------------------------------------------
// 配置与指令类型（DESIGN.md 3.6）
// ------------------------------------------------------------------

/// seat 启动配置（集成层）：扩展 proxy seat 配置 + launcher/bridge/观测所需。
pub struct SeatConfig {
    /// proxy seat 配置（socket 名/目录/upstream/接口策略；缺省动态获取）。
    pub proxy: ProxySeatConfig,
    /// 主循环信号：launcher 子进程退出回收后停主循环（DESIGN.md 7.1）。
    pub loop_signal: LoopSignal,
    /// X11 bridge socket 目录（缺省 consts::X11_SOCKET_DIR，DESIGN.md 8.8 方案 B）。
    pub bridge_socket_dir: Option<PathBuf>,
    /// transport 观测的延迟再确认间隔（缺省 detect::DEFAULT_RECHECK_DELAY = 5s）。
    pub recheck_delay: Option<Duration>,
}

/// launch 指令：目标程序 + 参数（DESIGN.md 3.6）。
pub struct LaunchCmd {
    /// 目标程序（绝对路径或 PATH 可解析名）。
    pub program: OsString,
    /// 目标程序参数（不含 program 本身）。
    pub args: Vec<OsString>,
}

/// launch 选项（DESIGN.md 3.6）。无 transport 字段——双路全开不需预先指定。
pub struct LaunchOpts {
    /// --record：launch 即开始录制（等价 rec arm：Recorder 进 Arming 态，
    /// 第一个真实 Button/Key 才开始记录）。save 路径即此 path。
    pub record_path: Option<PathBuf>,
}

// ------------------------------------------------------------------
// ControlledApp：已启动应用的受控句柄（DESIGN.md 3.6）
// ------------------------------------------------------------------

/// ControlledApp 的共享内部状态（Arc 共享：seat.apps 与 launch 返回值同一份）。
struct AppInner {
    /// proxy 连接句柄（注入/capture/tap/闸门；ProxySeat 持有所有权，这里持共享句柄）。
    /// Mutex：分辨率自动连接规则（on_new_connection 延迟 5 秒比较）与
    /// capture_select 手工选定都要替换绑定（更新到分辨率最大的连接）。
    conn: Mutex<Arc<AppConn>>,
    /// proxy seat 句柄（Clone 浅拷贝，Inner 全 Arc 共享）：capture_10/
    /// capture_all 遍历连接 + 分辨率自动规则读连接用。
    proxy: ProxySeat,
    /// 分辨率自动连接规则失效标志（主人裁定 2026-12-12）：capture_select
    /// 手工选定 / 注入成功（连接活着 = 绑定有效）后置 true，自动规则跳过。
    auto_rule_disabled: AtomicBool,
    /// bwrap 主进程 pid（detect 进程树穿透根 + stop 时 kill(-pid) 进程组）。
    bwrap_pid: u32,
    /// 观测后的实际 transport（launch 第⑤步观测确定）。
    transport: Transport,
    /// 录制器（launch 时 record_path 存在则建好并 attach；控制平面 rec 指令操作它）。
    recorder: Mutex<Option<Arc<Mutex<Recorder>>>>,
    /// 录制落盘路径（rec stop 无参时的默认 save 路径）。
    record_path: Mutex<Option<PathBuf>>,
    /// tap 是否已 attach（防 rec arm 重复 attach 导致 tap 回调重复记录）。
    tap_attached: AtomicBool,
}

impl AppInner {
    /// 当前绑定的连接句柄（锁内 clone；注入/ capture / 分辨率比较用）。
    fn conn(&self) -> Arc<AppConn> {
        self.conn.lock().unwrap().clone()
    }

    /// 替换绑定连接（分辨率自动规则 / capture_select 手工选定用）。
    fn set_conn(&self, conn: Arc<AppConn>) {
        *self.conn.lock().unwrap() = conn;
    }
}

/// 已启动应用的受控句柄（seat.launch 返回；DESIGN.md 3.6 接口签名）。
///
/// Arc 内部共享 + Clone：seat.apps 与调用方持有同一份 inner，方法经 inner 转调
/// AppConn 注入 API / capture / tap / 闸门。
#[derive(Clone)]
pub struct ControlledApp {
    inner: Arc<AppInner>,
}

impl ControlledApp {
    /// 注入一次点击（surface-local 坐标，DESIGN.md 6；button 为 input 码）。
    ///
    /// 注入成功（连接活着 = 绑定有效）后置 auto_rule_disabled（分辨率自动
    /// 连接规则失效，主人裁定 2026-12-12）。
    pub fn click(&self, x: f64, y: f64, button: PointerButton, count: u32) -> Result<()> {
        let conn = self.inner.conn();
        let r = conn.inject_click(x, y, button, count);
        if r.is_ok() {
            self.mark_binding_confirmed();
        }
        r
    }

    /// 按下组合键（press + release 完整动作）。
    ///
    /// combo 语法："a" / "ctrl+shift+a"（修饰键 shift/ctrl/alt/super，"+" 分割）。
    /// keycode -> KeyCombo 的映射由 proxy 内部负责（keysym 名 -> evdev 权威表）。
    pub fn press_key(&self, combo: &str) -> Result<()> {
        let kc = parse_key_combo(combo);
        let conn = self.inner.conn();
        conn.inject_key(&kc, true)?;
        // press/release 之间留一点间隔，避免 app 把两次事件当同一次抖动合并。
        std::thread::sleep(PRESS_RELEASE_GAP);
        let r = conn.inject_key(&kc, false);
        if r.is_ok() {
            self.mark_binding_confirmed();
        }
        r
    }

    /// 注入文本（逐字符合成按键）。注入成功后置 auto_rule_disabled。
    pub fn type_text(&self, text: &str) -> Result<()> {
        let r = self.inner.conn().inject_text(text);
        if r.is_ok() {
            self.mark_binding_confirmed();
        }
        r
    }

    /// 注入滚动（离散格数，正 = 右/下）。注入成功后置 auto_rule_disabled。
    pub fn scroll(&self, dx: i32, dy: i32) -> Result<()> {
        let r = self.inner.conn().inject_scroll(dx, dy);
        if r.is_ok() {
            self.mark_binding_confirmed();
        }
        r
    }

    /// 抓当前帧（RGB，surface-local 尺寸；GPU/dmabuf 应用返回 Err(NoShmFrame)）。
    ///
    /// capture 成功（连接活着 = 绑定有效）后置 auto_rule_disabled。
    pub fn capture(&self) -> Result<CapturedFrame> {
        let r = self.inner.conn().capture_frame();
        if r.is_ok() {
            self.mark_binding_confirmed();
        }
        r
    }

    /// 录制：把 record::Recorder 接到 conn 的 tap（app 收到真实输入前回调）。
    ///
    /// 用「共享 Recorder」adapter（锁外部 Arc<Mutex<Recorder>> 转调 on_tap）：控制
    /// 平面 rec 指令需操作同一 Recorder（apply Arm/Stop + save），故不能像
    /// recording::TapRecorder 那样 own Recorder（见 Phase 5 报告权衡）。
    /// 重复调用幂等（tap_attached 标志防重复 attach 导致重复记录）。
    pub fn attach_recorder(&self, rec: Arc<Mutex<Recorder>>) {
        if self.inner.tap_attached.swap(true, Ordering::SeqCst) {
            warn!("attach_recorder: tap already attached, ignore duplicate");
            return;
        }
        self.inner.conn().set_tap(Box::new(SharedRecorderTap { rec }));
        info!(
            "recorder attached to app tap (app_id={})",
            self.inner.conn().app_id()
        );
    }

    /// 输入闸门（回放过滤人工操作）：转发 conn.set_input_gate。
    /// open=true（默认）正常转发真实输入；false 只放行 inject_* 注入事件。
    pub fn set_input_gate(&self, open: bool) {
        self.inner.conn().set_input_gate(open);
    }

    /// 观测后的实际 transport。
    pub fn transport(&self) -> Transport {
        self.inner.transport
    }

    /// 应用真身 pid（SO_PEERCRED，非 bwrap pid）。
    pub fn pid(&self) -> u32 {
        self.inner.conn().pid()
    }

    /// bwrap 主进程 pid（detect 进程树穿透根）。
    pub fn bwrap_pid(&self) -> u32 {
        self.inner.bwrap_pid
    }

    /// proxy 连接 id。
    pub fn app_id(&self) -> AppId {
        self.inner.conn().app_id()
    }

    /// 连接句柄（control 注入后端用：Injection 映射到 conn.inject_*）。
    /// 返回 clone 的 Arc<AppConn>（绑定可被自动规则/ capture_select 替换，
    /// 这里取的是**调用时刻**的绑定）。
    pub fn conn(&self) -> Arc<AppConn> {
        self.inner.conn()
    }

    /// proxy seat 句柄（capture_10/capture_all 遍历连接 + screen_size 用）。
    pub fn proxy(&self) -> &ProxySeat {
        &self.inner.proxy
    }

    /// 手工选定绑定连接（capture_select 命令）：替换当前绑定。
    ///
    /// 注意：tap/recorder 保持在旧连接上（自动规则/手工选定只替换 conn；
    /// 录制 tap 迁移属于边缘场景，见报告遗留问题）。
    pub fn set_conn(&self, conn: Arc<AppConn>) {
        *self.inner.conn.lock().unwrap() = conn;
    }

    /// 分辨率自动连接规则失效（capture_select 手工选定 / 注入成功）。
    pub fn disable_auto_rule(&self) {
        self.inner.auto_rule_disabled.store(true, Ordering::SeqCst);
    }

    /// 分辨率自动连接规则是否已失效（查询；debug/测试用）。
    pub fn auto_rule_disabled(&self) -> bool {
        self.inner.auto_rule_disabled.load(Ordering::SeqCst)
    }

    /// 注入/capture 成功后置失效标志（绑定已确认，自动规则不再跑）。
    /// pub：control 层 apply_injection（注入消费线程）成功后也要置位。
    pub fn mark_binding_confirmed(&self) {
        self.inner.auto_rule_disabled.store(true, Ordering::SeqCst);
    }

    /// 录制器（launch 时 record_path 存在则已建好；控制平面 rec 指令操作它）。
    pub fn recorder(&self) -> Option<Arc<Mutex<Recorder>>> {
        self.inner.recorder.lock().unwrap().clone()
    }

    /// 录制落盘路径（rec stop 无参时的默认 save 路径）。
    pub fn record_path(&self) -> Option<PathBuf> {
        self.inner.record_path.lock().unwrap().clone()
    }

    /// 停止应用：kill 应用进程树（bwrap 独立进程组，kill(-bwrap_pid) 整组
    /// SIGKILL）+ 关闭 tap。幂等（launcher 退出回收线程也会 kill，重复 ESRCH 忽略）。
    pub fn stop(&mut self) {
        unsafe {
            libc::kill(-(self.inner.bwrap_pid as libc::pid_t), libc::SIGKILL);
        }
        info!("app stopped: bwrap_pid={} (process group killed)", self.inner.bwrap_pid);
    }
}

/// 共享 Recorder 的 TapSink adapter：锁外部 Arc<Mutex<Recorder>> 转调 on_tap。
///
/// 与 recording::TapRecorder 同思路（Mutex + on_tap 转调），区别是 Recorder 由控制
/// 平面共享持有（rec 指令 apply Arm/Stop + save），而非 own 进 adapter。
struct SharedRecorderTap {
    rec: Arc<Mutex<Recorder>>,
}

impl TapSink for SharedRecorderTap {
    fn on_input(&self, ev: &TappedEvent) {
        // lock 不会失败：on_input 不重入、无 panic 路径（毒锁不可能出现）。
        // proxy::TappedEvent -> rec_core::TappedEvent 转换后喂 Recorder。
        let rec_ev = crate::recording::tap_to_rec(ev);
        self.rec.lock().unwrap().on_tap(&rec_ev);
    }

    /// 去重标识（主人 BUG 1 修复 2026-12-21）：固定 key，[AppConn::set_tap]
    /// 用同 key 替换旧实例——即使 attach 路径意外多次调用（launch --record +
    /// rec arm / 短连接重连 / set_conn 后重新 attach），taps 里也只有一个
    /// recorder sink，杜绝「同一事件喂 Recorder 两次 -> press/release 重复
    /// 记录、第二次 delta=0」（主人录制文件实测模式）。
    fn tap_key(&self) -> &'static str {
        "recorder"
    }
}

/// 解析组合键字符串（"ctrl+shift+a" -> KeyCombo）。
///
/// 修饰键名（shift/ctrl/control/alt/option/super/cmd/meta）-> ModMask 位；其余段
/// 作为 key（keysym 名/字符）。proxy 内部负责 keysym -> evdev keycode 权威映射。
fn parse_key_combo(s: &str) -> KeyCombo {
    let mut mods = ModMask::EMPTY;
    let mut key = String::new();
    for part in s.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        match p.to_ascii_lowercase().as_str() {
            "shift" => mods = mods.with(ModMask::SHIFT),
            "ctrl" | "control" => mods = mods.with(ModMask::CTRL),
            "alt" | "option" => mods = mods.with(ModMask::ALT),
            "super" | "cmd" | "meta" => mods = mods.with(ModMask::SUPER),
            _ => key = p.to_string(),
        }
    }
    KeyCombo { modifiers: mods, key }
}

// ------------------------------------------------------------------
// AutomateSeat：proxy seat + bridge + apps 编排（DESIGN.md 3.6）
// ------------------------------------------------------------------

/// 自动化 seat：proxy（私有 Wayland socket）+ bridge（独立 Xwayland）双路全开，
/// launch 编排目标应用进沙箱并绑定 ControlledApp。
pub struct AutomateSeat {
    proxy: ProxySeat,
    /// X11 bridge（双路全开启动即建；bridge spawn 失败降级仅 Wayland 路 = None）。
    /// Mutex：cleanup_unused_route / shutdown 要可变访问（launch(&self) 内部可变性）。
    /// x11 feature 关时字段保留（类型 Option<()>，访问处 cfg gate 跳过）保持
    /// 结构体布局稳定（wayland-only）。
    #[cfg(feature = "x11")]
    bridge: Mutex<Option<X11Bridge>>,
    #[cfg(not(feature = "x11"))]
    #[allow(dead_code)] // wayland-only 时为保持结构体布局保留，不读
    bridge: Mutex<Option<()>>,
    /// 已启动应用（app_id -> ControlledApp；shutdown 时逐个 stop 清理）。
    apps: Mutex<HashMap<AppId, ControlledApp>>,
    /// 分辨率自动连接规则的绑定目标（launch 时更新为最新 AppInner；
    /// on_new_connection 延迟线程经它比较/替换绑定，见 auto_rule_compare）。
    /// Arc 共享：new 里注册回调时 clone 给延迟线程，launch 时更新。
    bound: Arc<Mutex<Option<Arc<AppInner>>>>,
    /// 主循环信号（透传给 launcher::spawn_target）。
    loop_signal: LoopSignal,
    /// transport 观测延迟再确认间隔（x11 feature 关时不读，保留字段保持布局）。
    #[allow(dead_code)]
    recheck_delay: Duration,
}

impl AutomateSeat {
    /// 建 proxy seat + bridge（双路全开，DESIGN.md 7.1）。
    ///
    /// bridge spawn 失败不报错：降级为「仅 Wayland 路」（X11 应用无法走，记日志
    /// 警告，DESIGN.md 5 错误处理约定）。
    pub fn new(cfg: SeatConfig) -> Result<AutomateSeat> {
        let proxy = ProxySeat::start(cfg.proxy)?;
        info!("proxy seat started: {} -> {}", proxy.socket_name(), proxy.socket_path().display());

        // 屏幕分辨率探测（pooling 压缩判断基准，capture_10/capture_all 用；
        // 主人裁定 2026-12-12）：连 upstream socket 收 wl_output.mode（probe.rs，
        // 物理分辨率）。x11 feature 下同时用于 bridge Xwayland -geometry/-dpi。
        // 探测失败：wayland-only 时 screen_size = None（capture 跳过 pooling
        // 判断直接保存原图）；x11 时 bridge fallback 640x480/96（行为不回退）。
        let probe_info = probe_upstream_output(&proxy.upstream_socket_path()).ok();
        if let Some(info) = &probe_info {
            info!(
                "upstream output probed: {}x{} @ {}dpi",
                info.phys_width, info.phys_height, info.dpi
            );
            proxy.set_screen_size(info.phys_width, info.phys_height);
        } else {
            warn!("upstream output probe failed: pooling 判断不可用（capture 直接保存原图）");
        }

        // bridge（双路全开：启动即建；方案 B socket 见 DESIGN.md 8.8）。
        #[cfg(feature = "x11")]
        let socket_dir = cfg
            .bridge_socket_dir
            .unwrap_or_else(|| PathBuf::from(crate::consts::x11::SOCKET_DIR));
        // bridge Xwayland 的 -geometry/-dpi 参数来源（2026-12-10 根因修复，见
        // probe.rs）：rootful Xwayland 的 screen 尺寸是 fixed output（缺省
        // 640x480，不受 wl_output 事件影响），X11 应用看到 640x480 屏幕分辨率
        // 过低。探测结果（上面统一探测）：物理分辨率（-geometry）+ 本机 DPI
        // （-dpi，96 * 缩放比例）。探测失败 fallback 640x480/96（与 Xwayland
        // 缺省一致，行为不回退）。
        #[cfg(feature = "x11")]
        let (geom, dpi) = match probe_info {
            Some(info) => ((info.phys_width, info.phys_height), info.dpi),
            None => (XWAYLAND_DEFAULT_GEOM, XWAYLAND_DEFAULT_DPI),
        };
        #[cfg(feature = "x11")]
        let bridge = match X11Bridge::spawn(&proxy, &socket_dir, geom, dpi) {
            Ok(b) => {
                info!("x11 bridge spawned: display={} pid={}", b.display(), b.pid());
                Some(b)
            }
            Err(e) => {
                warn!("x11 bridge spawn failed, degraded to wayland-only: {e}");
                None
            }
        };
        #[cfg(not(feature = "x11"))]
        let bridge: Option<()> = None;

        // 等 bridge Xwayland 连入 proxy seat（登记 AppConn）：让 launch 的「spawn 前
        // 快照」包含 bridge 连接，差分干净（不会把 bridge 连接误当目标应用的新增连接）。
        #[cfg(feature = "x11")]
        if let Some(b) = &bridge {
            wait_for_bridge_conn(&proxy, b.pid(), BRIDGE_CONN_TIMEOUT);
        }

        // 分辨率自动连接规则（主人裁定 2026-12-12，替代阶段 A 辅助工具黑名单）：
        // 注册 on_new_connection 回调——每开新 fd 启动延迟 5 秒的比较任务
        // （spawn 独立线程，不阻塞 listener 线程；不轮询，capture 兜底）。
        // 比较结果：新连接分辨率（area）大于当前绑定的连接 → 更新绑定到
        // 分辨率最大的连接（auto_rule_compare）。失效条件（auto_rule_disabled）：
        // capture_select 手工选定 / 注入成功后跳过。
        let bound: Arc<Mutex<Option<Arc<AppInner>>>> = Arc::new(Mutex::new(None));
        {
            let bound = bound.clone();
            // 回调 receiver 用外层 proxy（借用），闭包捕获独立 clone 的句柄
            // （move 进闭包，不与 receiver 冲突）。
            let proxy_for_cb = proxy.clone();
            proxy.on_new_connection(Box::new(move |_peer_pid, app_id| {
                // 回调在 listener 线程持 callbacks 锁调用（文档约定回调轻量，
                // 不能阻塞/调 seat 方法）：spawn 延迟线程处理，立即返回。
                let bound = bound.clone();
                let proxy = proxy_for_cb.clone();
                let spawned = std::thread::Builder::new()
                    .name(format!("automate-auto-rule-{app_id}"))
                    .spawn(move || {
                        std::thread::sleep(AUTO_RULE_COMPARE_DELAY);
                        auto_rule_compare(&bound, &proxy, app_id);
                    });
                // spawn 失败（资源耗尽等）忽略：自动规则失效，capture 命令兜底。
                if spawned.is_err() {
                    warn!("auto-rule: failed to spawn delayed comparison thread");
                }
            }));
        }

        Ok(AutomateSeat {
            proxy,
            bridge: Mutex::new(bridge),
            apps: Mutex::new(HashMap::new()),
            bound,
            loop_signal: cfg.loop_signal,
            recheck_delay: cfg.recheck_delay.unwrap_or(detect::DEFAULT_RECHECK_DELAY),
        })
    }

    /// launch 编排（DESIGN.md 7.1 六步时序，见模块头注释）。
    pub fn launch(&self, cmd: LaunchCmd, opts: LaunchOpts) -> Result<ControlledApp> {
        // B 类路由 env 保存/恢复 guard：env.rs route_display 用 set_var 覆盖 automate
        // 进程的 WAYLAND_DISPLAY/DISPLAY/HOME（让 bwrap 子进程继承 proxy/bridge 路由），
        // 但同时也污染了 automate 进程自己的 env。guard 在 launch 结束（任何 return
        // 路径，Drop）恢复原始值：子进程 spawn 时已继承污染值（路由正确），恢复
        // automate 进程 env 不影响它们，但让 automate env 不被永久污染（多 seat /
        // 后续 ProxySeat::start 读 env 解析 upstream 安全，见 EnvRestoreGuard 注释）。
        let _env_guard = EnvRestoreGuard::save();

        // ① detect 前置：无（双路全开不需预先判 transport）。

        // ②③④ env 注入（A 类 + B 类）+ bwrap spawn：env 委托 env.rs（在
        // launcher::spawn_target 内部调 inject_gaming_defaults + route_display），
        // 返回 bwrap 主进程 pid（B1，独立线程 observe 的进程树穿透根）。
        let mut args: Vec<OsString> = Vec::with_capacity(1 + cmd.args.len());
        args.push(cmd.program.clone());
        args.extend(cmd.args.iter().cloned());

        // xdisplay：bridge 在则用其 display 号；bridge 缺失（降级）传 0
        // （DISPLAY=:0 直连真实 X，X11 路失效，符合 DESIGN.md 5 降级语义）。
        #[cfg(feature = "x11")]
        let xdisplay = self
            .bridge
            .lock()
            .unwrap()
            .as_ref()
            .map(|b| b.display_number())
            .unwrap_or(0);
        #[cfg(not(feature = "x11"))]
        let xdisplay = 0;
        let bwrap_pid = launcher::spawn_target(
            &args,
            self.loop_signal.clone(),
            self.proxy.socket_name(),
            xdisplay,
        )
        .map_err(|e| ProxyError::Other(format!("spawn_target failed: {e}")))?;
        info!("launch: {:?} via bwrap, pid={bwrap_pid}", args);

        // spawn 前快照（bridge Xwayland 连接已登记，new 时等待过）。
        let before: HashSet<AppId> = self.proxy.connected_apps().into_iter().collect();

        // ⑤ detect::observe_transport（独立线程，不卡 launch 调用线程）+ 延迟再确认。
        let observed = self.observe_transport_threaded(bwrap_pid);
        info!("launch: transport observed = {observed:?}");

        // ⑤ cleanup_unused_route（不对称清理：Wayland kill bridge / X11 保留 /
        // Both+Unknown 保留双路）。
        #[cfg(feature = "x11")]
        detect::cleanup_unused_route(observed, &mut self.bridge.lock().unwrap());

        // ⑥ 绑定 AppConn → ControlledApp。
        let after: Vec<AppId> = self
            .proxy
            .connected_apps()
            .into_iter()
            .filter(|id| !before.contains(id))
            .collect();
        let conn = self.bind_app_conn(observed, &after, bwrap_pid)?;

        let transport = match observed {
            ObservedTransport::X11 => Transport::Xwayland,
            // Wayland / Both（直连优先）/ Unknown（保守按直连）：NativeWayland。
            _ => Transport::NativeWayland,
        };

        // 录制：record_path 存在 → 建 Recorder + apply(Arm) + attach tap
        // （等价 rec arm：Arming 态，第一个真实 Button/Key 才开始记录）。
        let recorder = if let Some(path) = &opts.record_path {
            let rec = Arc::new(Mutex::new(Recorder::new()));
            rec.lock().unwrap().apply(RecCommand::Arm);
            // attach：经 ControlledApp 的 tap_attached 幂等逻辑（这里直接 set_tap，
            // 因为 ControlledApp 还没建；tap_attached 标志在建 AppInner 时置 true）。
            conn.set_tap(Box::new(SharedRecorderTap { rec: rec.clone() }));
            info!("launch: recording armed -> {} (equivalent to `rec arm`)", path.display());
            Some(rec)
        } else {
            None
        };

        let inner = Arc::new(AppInner {
            conn: Mutex::new(conn.clone()),
            proxy: self.proxy.clone(),
            auto_rule_disabled: AtomicBool::new(false),
            bwrap_pid,
            transport,
            recorder: Mutex::new(recorder.clone()),
            record_path: Mutex::new(opts.record_path.clone()),
            tap_attached: AtomicBool::new(recorder.is_some()),
        });
        let app = ControlledApp { inner: inner.clone() };
        // 分辨率自动连接规则目标更新（launch 即绑定初始连接；on_new_connection
        // 延迟线程 5 秒后比较分辨率，大于则替换绑定，见 auto_rule_compare）。
        *self.bound.lock().unwrap() = Some(inner);

        let app_id = app.app_id();
        self.apps.lock().unwrap().insert(app_id, app.clone());
        info!(
            "launch: app bound app_id={app_id} pid={} transport={transport:?} bwrap_pid={bwrap_pid}",
            app.pid()
        );
        Ok(app)
    }

    /// ⑤ observe_transport（独立线程跑，launch join 等结果；DESIGN.md 7.1 [独立线程]）。
    ///
    /// bridge 缺失（降级仅 Wayland 路）时跳过观测（observe_transport 需要 &X11Bridge），
    /// 返回 Unknown（绑定阶段保守处理）。
    fn observe_transport_threaded(&self, bwrap_pid: u32) -> ObservedTransport {
        #[cfg(feature = "x11")]
        {
            let guard = self.bridge.lock().unwrap();
            match &*guard {
                Some(bridge) => {
                    let proxy = &self.proxy;
                    let delay = self.recheck_delay;
                    // scoped thread：借用 self.proxy / bridge（guard 解引用）的引用，
                    // launch 期间 self 活着，引用安全；join 等观测完成（transport 确定）。
                    std::thread::scope(|s| {
                        let h = s.spawn(move || {
                            detect::observe_transport(bwrap_pid, proxy, bridge, delay)
                        });
                        h.join().unwrap_or(ObservedTransport::Unknown)
                    })
                }
                None => {
                    warn!("observe_transport: bridge absent, skip (wayland-only degraded)");
                    ObservedTransport::Unknown
                }
            }
        }
        #[cfg(not(feature = "x11"))]
        {
            // wayland-only：无 X11 路，transport 必然是 Wayland（目标应用直连
            // proxy seat）。但**不能立即返回**——spawn_target 后应用还没连上，
            // 立即返回会让 launch 的 after 快照为空，bind_app_conn 拿不到直连
            // → ConnectionClosed → launch 失败（实测 es2gears wayland-only 起不来）。
            // 轮询等待 connected_apps 出现新连接（相对调用时快照）即 Wayland 命中；
            // 超时（detect::OBSERVE_TIMEOUT，对齐 x11 路）仍无命中返回 Unknown。
            let _ = bwrap_pid;
            let baseline: std::collections::HashSet<_> =
                self.proxy.connected_apps().into_iter().collect();
            // wayland-only线需要等待至连接建立，起见不需要处理超时问题
            // 如果必须处理wayland+x11的情形，需要询问用户如何实现
            // let deadline = std::time::Instant::now() + detect::OBSERVE_TIMEOUT;
            // while std::time::Instant::now() < deadline {
            loop {
                let has_new = self
                    .proxy
                    .connected_apps()
                    .into_iter()
                    .any(|id| !baseline.contains(&id));
                if has_new {
                    info!("observe_transport: wayland-only, new connection observed");
                    return ObservedTransport::Wayland;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            // warn!(
            //     "observe_transport: wayland-only, no new connection within {:?} timeout",
            //     detect::OBSERVE_TIMEOUT
            // );
            // ObservedTransport::Unknown
        }
    }

    /// ⑥ 绑定 AppConn（DESIGN.md 7.1 第⑥步）。
    ///
    /// 决策（双路全开只启动目标 app，bridge 连接在 spawn 前快照里）：
    /// - 有新增直连（after 非空）：Wayland 路（或 Unknown 但有连接），初始绑定
    ///   after.first()（阶段 A 的辅助工具黑名单已被主人否决——zenity 等辅助
    ///   工具无法穷举；改用分辨率自动连接规则：on_new_connection 延迟 5 秒
    ///   比较分辨率，大于当前绑定则更新绑定到分辨率最大的连接，见
    ///   auto_rule_compare）；
    /// - X11 路 / Unknown 且无新增直连：应用连 bridge 不连 proxy，绑 bridge 的
    ///   AppConn（peer_pid = Xwayland pid，X11 注入经 Xwayland 转发，见 x11_bridge_smoke）；
    /// - Wayland 路但无新增直连：异常（应用没连入），报 ConnectionClosed。
    fn bind_app_conn(
        &self,
        _observed: ObservedTransport,
        after: &[AppId],
        _bwrap_pid: u32,
    ) -> Result<Arc<AppConn>> {
        // 新增直连优先（Wayland 路应用直连 proxy seat）：初始绑定 after.first()。
        // xdg_app_id 记录保留作元信息（conn.rs record_xdg_app_id），不再用于
        // 黑名单识别（主人否决：辅助工具难以穷举，改用分辨率规则）。
        if let Some(&id) = after.first() {
            if let Some(conn) = self.proxy.app(id) {
                info!(
                    "bind: initial connection app_id={id} (xdg_app_id={:?}, pid={}, fd={})",
                    conn.xdg_app_id(),
                    conn.pid(),
                    conn.app_fd()
                );
                return Ok(conn);
            }
        }
        // X11 路（或 Unknown 保守）：绑 bridge 的 AppConn。x11 feature 关时跳过
        // （wayland-only 无 X11 路，Unknown 无新增直连直接 ConnectionClosed）。
        // 注：参数名 _observed（非 x11 下未使用），x11 分支引用时沿用该名字。
        #[cfg(feature = "x11")]
        if matches!(_observed, ObservedTransport::X11 | ObservedTransport::Unknown) {
            let bridge_pid = self.bridge.lock().unwrap().as_ref().map(|b| b.pid());
            if let Some(bpid) = bridge_pid {
                for id in self.proxy.connected_apps() {
                    if let Some(conn) = self.proxy.app(id) {
                        if conn.pid() == bpid {
                            info!("bind: X11 route, using bridge AppConn (pid={bpid})");
                            return Ok(conn);
                        }
                    }
                }
            }
        }
        Err(ProxyError::ConnectionClosed)
    }

    /// 关闭 seat：stop 所有应用（kill 进程树）+ kill bridge + proxy.shutdown。幂等。
    pub fn shutdown(&self) {
        info!("seat shutdown begin");
        // stop 所有应用（kill 进程树；调用方持有的 ControlledApp 共享 inner，重复
        // stop 幂等——kill 已死进程组 ESRCH 忽略）。
        {
            let mut apps = self.apps.lock().unwrap();
            for (_, app) in apps.iter_mut() {
                app.stop();
            }
        }
        // kill bridge（如果还在；X11Bridge Drop 幂等，kill 后残留文件清理）。
        #[cfg(feature = "x11")]
        if let Some(mut b) = self.bridge.lock().unwrap().take() {
            b.kill();
        }
        self.proxy.shutdown();
        info!("seat shutdown done");
    }

    /// proxy seat 句柄（集成层扩展访问：connected_apps/app 等）。
    pub fn proxy(&self) -> &ProxySeat {
        &self.proxy
    }

    /// 聚焦 rec 命令钩子接线（阶段 4：多 app 支持）。
    ///
    /// 转发 [ProxySeat::set_focus_recorder]：保存 + 接线所有已登记连接
    /// （launch 的 app）+ 后续新连接自动接线（listener accept 创建 AppConn
    /// 后，见 proxy/mod.rs listener_loop）——目标程序自建连接不经 launch 也
    /// 覆盖。main.rs 在 spawn_batch_worker 后调用：worker.focus_recorder()
    /// 共享同一 [FocusRecorder] 实例（多 app 共用一个 rec 命令通道），回放
    /// 期间保持所有 app 的窗口聚焦（阶段 3 语义，见 control/batch.rs ④.5）。
    pub fn set_focus_recorder(&self, recorder: Arc<dyn FocusRecorder>) {
        self.proxy.set_focus_recorder(recorder);
    }
}

/// 分辨率自动连接规则（主人裁定 2026-12-12，替代阶段 A 辅助工具黑名单）：
/// 新连接延迟 5 秒后比较分辨率，大于当前绑定的连接则更新绑定。
///
/// 规则（不轮询，capture 兜底）：
/// 1. 失效检查：auto_rule_disabled（capture_select 手工选定 / 注入成功）→ 跳过；
/// 2. 绑定未建立（还没 launch / 已清理）→ 跳过；
/// 3. 新连接无分辨率（未渲染 / 已死 / 句柄没了）→ 跳过（等 capture 兜底）；
/// 4. 新连接 area > 当前绑定连接 area → 更新绑定（AppInner::set_conn）。
///
/// 更新绑定后：tap/recorder 保持在旧连接上（录制 tap 迁移属边缘场景，见
/// 报告遗留问题）；seat.apps 的 key（旧 app_id）不变（shutdown stop 与 key
/// 无关）。多 app 场景（多次 launch）：bound 只保存最新 launch 的 AppInner，
/// 自动规则只影响最新应用（旧应用连接不参与比较）。
fn auto_rule_compare(bound: &Mutex<Option<Arc<AppInner>>>, proxy: &ProxySeat, new_id: AppId) {
    // 绑定未建立（还没 launch / 已清理）：跳过。
    let Some(inner) = bound.lock().unwrap().clone() else {
        return;
    };
    // 失效标志：手工选定 / 注入成功后自动规则不再跑。
    if inner.auto_rule_disabled.load(Ordering::SeqCst) {
        return;
    }
    // 新连接：句柄 + 分辨率（未渲染 / 已死 / 句柄没了 = None，跳过等 capture 兜底）。
    let Some(new_conn) = proxy.app(new_id) else {
        return;
    };
    let Some(new_res) = new_conn.resolution() else {
        return;
    };
    // 当前绑定连接 + 分辨率（None = 未渲染/已死，视为 0）。
    let cur_conn = inner.conn();
    let cur_res = cur_conn.resolution();
    if should_rebind(new_conn.resolution(), cur_res) {
        info!(
            "auto-rule: rebinding to larger connection app_id={new_id} \
             ({}x{} > {:?}, new pid={} fd={})",
            new_res.0,
            new_res.1,
            cur_res,
            new_conn.pid(),
            new_conn.app_fd()
        );
        inner.set_conn(new_conn);
    }
}

/// 分辨率自动规则的比较决策（纯逻辑，供单元测试）：新连接分辨率（area）
/// 大于当前绑定连接 → true（更新绑定）。
///
/// - 相等：不更新（防抖，保持当前绑定）；
/// - None（未渲染/已死/句柄没了）视为 area 0：新连接有分辨率、当前无
///   → 更新（从 0 升级）；当前有分辨率、新连接无 → 不更新；
/// - area 用 i64 计算（u32 大尺寸乘积不溢出）。
fn should_rebind(new_res: Option<(u32, u32)>, cur_res: Option<(u32, u32)>) -> bool {
    let area = |res: Option<(u32, u32)>| {
        res.map(|(w, h)| i64::from(w) * i64::from(h))
            .unwrap_or(0)
    };
    area(new_res) > area(cur_res)
}

/// 等 bridge Xwayland 连入 proxy seat（登记 AppConn，peer_pid = Xwayland pid）。
///
/// X11Bridge::spawn 返回时 Xwayland 可能刚启动还没连入 proxy socket（异步）；等它
/// 登记后再让 launch 做「spawn 前快照」，避免 bridge 连接混进目标应用的新增连接差分。
#[cfg(feature = "x11")]
fn wait_for_bridge_conn(proxy: &ProxySeat, bridge_pid: u32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        for id in proxy.connected_apps() {
            if let Some(conn) = proxy.app(id) {
                if conn.pid() == bridge_pid {
                    info!("bridge Xwayland connected to proxy seat (pid={bridge_pid})");
                    return;
                }
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    warn!("bridge Xwayland did not connect to proxy seat within {timeout:?}");
}

// ------------------------------------------------------------------
// launch 期间 B 类路由 env 的保存/恢复（DESIGN.md 3.8 权衡）
// ------------------------------------------------------------------

/// launch 期间 B 类路由 env 的保存/恢复 guard。
///
/// 问题：env.rs route_display 用 `set_var` 覆盖 automate 进程的 WAYLAND_DISPLAY /
/// DISPLAY / HOME（B 类强制路由，让 bwrap 子进程继承 proxy/bridge 路由）。但
/// `set_var` 改的是 automate **进程自己**的 env：launch 后 WAYLAND_DISPLAY 变成
/// proxy socket 名（seat shutdown 后该 socket 文件被删），后续 `ProxySeat::start`
/// （缺省读 env 解析 upstream 真实 KWin socket）会拿到失效路径而失败——多 seat
/// 场景（seat_smoke 阶段 2）或任何 launch 后再读WAYLAND_DISPLAY 的代码都中招。
///
/// 解法：launch 开始保存原始值，launch 结束（任何 return 路径，`Drop`）恢复。
/// 子进程在 spawn_target 时已继承污染值（WAYLAND_DISPLAY=proxy socket，路由正确），
/// 恢复 automate 进程 env 不影响已 spawn 的子进程；但让 automate 进程 env 不被
/// 永久污染（main.rs 单 launch 后 write_port_files 读到的也是真实 upstream）。
///
/// 权衡：restore 用 `set_var`/`remove_var`（与 env.rs 同款单线程假设；launch 编排
/// 低频，proxy listener/转发线程在跑时竞争窗口小）。A 类 gaming env（inject_gaming_
/// defaults 的 env_if_unset）污染面大且对 automate 进程无实质影响（automate 非 GPU
/// 应用），不在恢复范围。
struct EnvRestoreGuard {
    wayland: Option<String>,
    display: Option<String>,
    home: Option<String>,
    dotnet: Option<String>,
}

impl EnvRestoreGuard {
    /// 保存当前 B 类路由 env 原始值（launch 开始时调）。
    fn save() -> Self {
        Self {
            wayland: std::env::var("WAYLAND_DISPLAY").ok(),
            display: std::env::var("DISPLAY").ok(),
            home: std::env::var("HOME").ok(),
            dotnet: std::env::var(ENV_DOTNET_ROOT).ok(),
        }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        restore_var("WAYLAND_DISPLAY", self.wayland.take());
        restore_var("DISPLAY", self.display.take());
        restore_var("HOME", self.home.take());
        restore_var(ENV_DOTNET_ROOT, self.dotnet.take());
    }
}

/// 恢复单个 env 变量：有原始值则 set_var 恢复，无则 remove_var（原始未设）。
///
/// Safety: 与 env.rs set_var 同款的单线程假设权衡（见 EnvRestoreGuard 注释）。
fn restore_var(key: &str, saved: Option<String>) {
    unsafe {
        match saved {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

// ------------------------------------------------------------------
// 分辨率自动连接规则（替代阶段 A 辅助工具黑名单，主人裁定 2026-12-12）
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 分辨率自动规则比较（should_rebind 纯逻辑）：新连接 area > 当前绑定
    /// → true；相等 / 新连接无分辨率 / 当前无分辨率时按 area 0 语义判断。
    #[test]
    fn should_rebind_compares_resolution_area() {
        // 新 > 当前：更新绑定。
        assert!(should_rebind(Some((3840, 2160)), Some((1920, 1080))));
        // 相等：不更新（防抖，保持当前绑定）。
        assert!(!should_rebind(Some((1920, 1080)), Some((1920, 1080))));
        // 新 < 当前：不更新。
        assert!(!should_rebind(Some((800, 600)), Some((1920, 1080))));
        // 新无分辨率（未渲染/已死）：不更新（等 capture 兜底）。
        assert!(!should_rebind(None, Some((1920, 1080))));
        // 当前无分辨率（未渲染/已死）+ 新有：更新（从 0 升级）。
        assert!(should_rebind(Some((800, 600)), None));
        // 都无：不更新。
        assert!(!should_rebind(None, None));
        // i64 计算不溢出（u32 大尺寸乘积）。
        assert!(should_rebind(Some((65535, 65535)), Some((65534, 65534))));
        assert!(!should_rebind(Some((1, 1)), Some((65535, 65535))));
    }
}
