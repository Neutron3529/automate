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
    },
    recording::{Recorder, RecCommand},
};
#[cfg(feature = "x11")]
use crate::proxy::{probe_upstream_output, X11Bridge};

/// 指针按钮码（Linux input 事件码，如 BTN_LEFT = 0x110）。
/// DESIGN.md 3.6 的 `PointerButton` 用 u32 input 码实现（proxy 注入 API 同款）。
pub type PointerButton = u32;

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
    conn: Arc<AppConn>,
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
    pub fn click(&self, x: f64, y: f64, button: PointerButton, count: u32) -> Result<()> {
        self.inner.conn.inject_click(x, y, button, count)
    }

    /// 按下组合键（press + release 完整动作）。
    ///
    /// combo 语法："a" / "ctrl+shift+a"（修饰键 shift/ctrl/alt/super，"+" 分割）。
    /// keycode -> KeyCombo 的映射由 proxy 内部负责（keysym 名 -> evdev 权威表）。
    pub fn press_key(&self, combo: &str) -> Result<()> {
        let kc = parse_key_combo(combo);
        self.inner.conn.inject_key(&kc, true)?;
        // press/release 之间留一点间隔，避免 app 把两次事件当同一次抖动合并。
        std::thread::sleep(Duration::from_millis(10));
        self.inner.conn.inject_key(&kc, false)
    }

    /// 注入文本（逐字符合成按键）。
    pub fn type_text(&self, text: &str) -> Result<()> {
        self.inner.conn.inject_text(text)
    }

    /// 注入滚动（离散格数，正 = 右/下）。
    pub fn scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.inner.conn.inject_scroll(dx, dy)
    }

    /// 抓当前帧（RGB，surface-local 尺寸；GPU/dmabuf 应用返回 Err(NoShmFrame)）。
    pub fn capture(&self) -> Result<CapturedFrame> {
        self.inner.conn.capture_frame()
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
        self.inner
            .conn
            .set_tap(Box::new(SharedRecorderTap { rec }));
        info!("recorder attached to app tap (app_id={})", self.inner.conn.app_id());
    }

    /// 输入闸门（回放过滤人工操作）：转发 conn.set_input_gate。
    /// open=true（默认）正常转发真实输入；false 只放行 inject_* 注入事件。
    pub fn set_input_gate(&self, open: bool) {
        self.inner.conn.set_input_gate(open);
    }

    /// 观测后的实际 transport。
    pub fn transport(&self) -> Transport {
        self.inner.transport
    }

    /// 应用真身 pid（SO_PEERCRED，非 bwrap pid）。
    pub fn pid(&self) -> u32 {
        self.inner.conn.pid()
    }

    /// bwrap 主进程 pid（detect 进程树穿透根）。
    pub fn bwrap_pid(&self) -> u32 {
        self.inner.bwrap_pid
    }

    /// proxy 连接 id。
    pub fn app_id(&self) -> AppId {
        self.inner.conn.app_id()
    }

    /// 连接句柄（control 注入后端用：Injection 映射到 conn.inject_*）。
    pub fn conn(&self) -> &Arc<AppConn> {
        &self.inner.conn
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
// 阶段 A：bind_app_conn 按 app_id 识别主游戏连接（辅助工具黑名单）
// ------------------------------------------------------------------

/// 辅助工具 app_id 黑名单（阶段 A：bind_app_conn 按 app_id 识别主游戏连接）。
///
/// wine/Proton 启动目标游戏会建立多条 wayland 连接（实测 PvZ：ProtonFixes 修复
/// 工具先建立、短生命周期初始化后关闭；wine server；游戏主连接后建立、长生命
/// 周期）。bind_app_conn 若绑到短生命周期的辅助连接，capture/inject 会因
/// conn.dead=true 报 connection closed。这里匹配 xdg_toplevel.set_app_id 旁路
/// 记录的 app_id 字符串（见 proxy/conn.rs 的 record_xdg_app_id），命中即视为
/// 辅助工具（bind_app_conn 的 select_primary_app 跳过它）。
///
/// 匹配策略：**精确小写匹配**（保守，防误伤主游戏连接——主 app_id 含辅助词
/// 如 "SteamPunk" 不等于 "steam"；新增辅助工具时追加条目即可）。
const AUXILIARY_APP_IDS: &[&str] = &[
    "protonfixes",
    "proton",
    "wine",
    "steam",
    "steamwebhelper",
    "gameoverlayrenderer",
    "gamescope",
    "pressure-vessel",
    "xwayland",
    "xvfb",
];

/// app_id 是否辅助工具（黑名单命中；大小写不敏感精确匹配）。
fn is_auxiliary_app_id(app_id: &str) -> bool {
    let lower = app_id.to_lowercase();
    AUXILIARY_APP_IDS.contains(&lower.as_str())
}

/// 从新增连接（after）里选出主游戏连接（阶段 A：bind_app_conn 决策①）。
///
/// 选择逻辑：
/// 1. 优先选 app_id **非空且不在辅助工具黑名单**的连接（主游戏连接）；
/// 2. 全是辅助连接（主游戏连接还没建立）或 app_id 全空/未记录：返回 None，
///    由调用方降级（保持现有 after.first() 行为 + warn 日志，见 bind_app_conn）。
///
/// `app_id_of`：AppId → xdg_toplevel app_id 字符串（None = 未记录）。抽成纯函数
/// 便于单元测试（bind_app_conn 经 self.proxy.app 闭包接入真实连接）。
fn select_primary_app(
    after: &[AppId],
    app_id_of: impl Fn(AppId) -> Option<String>,
) -> Option<AppId> {
    for &id in after {
        if let Some(aid) = app_id_of(id) {
            if !aid.is_empty() && !is_auxiliary_app_id(&aid) {
                return Some(id);
            }
        }
    }
    None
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

        // bridge（双路全开：启动即建；方案 B socket 见 DESIGN.md 8.8）。
        #[cfg(feature = "x11")]
        let socket_dir = cfg
            .bridge_socket_dir
            .unwrap_or_else(|| PathBuf::from(crate::consts::X11_SOCKET_DIR));
        // bridge Xwayland 的 -geometry/-dpi 参数来源（2026-12-10 根因修复，见
        // probe.rs）：rootful Xwayland 的 screen 尺寸是 fixed output（缺省
        // 640x480，不受 wl_output 事件影响），X11 应用看到 640x480 屏幕分辨率
        // 过低。启动前探测 upstream compositor 输出：物理分辨率（-geometry）+
        // 本机 DPI（-dpi，96 * 缩放比例）。探测失败 fallback 640x480/96（与
        // Xwayland 缺省一致，行为不回退）。
        #[cfg(feature = "x11")]
        let upstream_socket = proxy.upstream_socket_path();
        #[cfg(feature = "x11")]
        let (geom, dpi) = match probe_upstream_output(&upstream_socket) {
            Ok(info) => {
                info!("bridge geometry/dpi probed: {}x{} @ {}dpi", info.phys_width, info.phys_height, info.dpi);
                ((info.phys_width, info.phys_height), info.dpi)
            }
            Err(e) => {
                warn!("upstream output probe failed, fallback 640x480 @ 96dpi: {e}");
                ((640, 480), 96)
            }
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
            wait_for_bridge_conn(&proxy, b.pid(), Duration::from_secs(3));
        }

        Ok(AutomateSeat {
            proxy,
            bridge: Mutex::new(bridge),
            apps: Mutex::new(HashMap::new()),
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

        let app = ControlledApp {
            inner: Arc::new(AppInner {
                conn: conn.clone(),
                bwrap_pid,
                transport,
                recorder: Mutex::new(recorder.clone()),
                record_path: Mutex::new(opts.record_path.clone()),
                tap_attached: AtomicBool::new(recorder.is_some()),
            }),
        };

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
            // 超时（10s，对齐 x11 路的 OBSERVE_TIMEOUT）仍无命中返回 Unknown。
            let _ = bwrap_pid;
            let baseline: std::collections::HashSet<_> =
                self.proxy.connected_apps().into_iter().collect();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let has_new = self
                    .proxy
                    .connected_apps()
                    .into_iter()
                    .any(|id| !baseline.contains(&id));
                if has_new {
                    info!("observe_transport: wayland-only, new connection observed");
                    return ObservedTransport::Wayland;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            warn!("observe_transport: wayland-only, no new connection within 10s timeout");
            ObservedTransport::Unknown
        }
    }

    /// ⑥ 绑定 AppConn（DESIGN.md 7.1 第⑥步）。
    ///
    /// 决策（双路全开只启动目标 app，bridge 连接在 spawn 前快照里）：
    /// - 有新增直连（after 非空）：Wayland 路（或 Unknown 但有连接），先按
    ///   xdg_toplevel app_id 识别主游戏连接（阶段 A），识别不出降级绑 after.first()；
    /// - X11 路 / Unknown 且无新增直连：应用连 bridge 不连 proxy，绑 bridge 的
    ///   AppConn（peer_pid = Xwayland pid，X11 注入经 Xwayland 转发，见 x11_bridge_smoke）；
    /// - Wayland 路但无新增直连：异常（应用没连入），报 ConnectionClosed。
    fn bind_app_conn(
        &self,
        _observed: ObservedTransport,
        after: &[AppId],
        _bwrap_pid: u32,
    ) -> Result<Arc<AppConn>> {
        // 新增直连优先（Wayland 路应用直连 proxy seat）。
        if !after.is_empty() {
            // ① 主游戏连接识别（阶段 A）：wine/Proton 启动目标游戏会建立多条
            //    wayland 连接（实测 PvZ：ProtonFixes 修复工具先建立、短生命周期
            //    初始化后关闭；wine server；游戏主连接后建立、长生命周期）。
            //    after.first() 可能绑到短生命周期的辅助连接（转发线程已死 →
            //    capture/inject 报 connection closed）。按 xdg_toplevel
            //    set_app_id 旁路记录的 app_id 排除辅助工具，绑主游戏连接。
            if let Some(id) = select_primary_app(after, |id| {
                self.proxy.app(id).and_then(|c| c.xdg_app_id())
            }) {
                if let Some(conn) = self.proxy.app(id) {
                    info!(
                        "bind: primary game connection by app_id={:?} (app_id={id})",
                        conn.xdg_app_id()
                    );
                    return Ok(conn);
                }
            }
            // ② 降级保护：无法识别（全是辅助/空/未记录 app_id，主游戏连接
            //    可能还没建立或没设 app_id）→ 保持现有 after.first() 行为 +
            //    warn 日志，不破坏现有功能（实测主游戏连接可能不设 app_id）。
            if let Some(&id) = after.first() {
                if let Some(conn) = self.proxy.app(id) {
                    warn!(
                        "bind: primary game connection not identified by app_id \
                         (all auxiliary/empty/absent), falling back to first new \
                         connection (app_id={id}, xdg_app_id={:?})",
                        conn.xdg_app_id()
                    );
                    return Ok(conn);
                }
            }
        }
        // X11 路（或 Unknown 保守）：绑 bridge 的 AppConn。x11 feature 关时跳过
        // （wayland-only 无 X11 路，Unknown 无新增直连直接 ConnectionClosed）。
        #[cfg(feature = "x11")]
        if matches!(observed, ObservedTransport::X11 | ObservedTransport::Unknown) {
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
        std::thread::sleep(Duration::from_millis(50));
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
            dotnet: std::env::var("DOTNET_ROOT").ok(),
        }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        restore_var("WAYLAND_DISPLAY", self.wayland.take());
        restore_var("DISPLAY", self.display.take());
        restore_var("HOME", self.home.take());
        restore_var("DOTNET_ROOT", self.dotnet.take());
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
// 阶段 A：bind_app_conn 按 app_id 识别主游戏连接（辅助工具黑名单）
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 辅助工具黑名单匹配：已知辅助工具名命中；主游戏名不命中；大小写不敏感；
    /// 含辅助词但不精确等于的主游戏名不误伤（精确小写匹配策略）。
    #[test]
    fn is_auxiliary_app_id_matches_blacklist() {
        // 已知辅助工具名命中（大小写不敏感）。
        assert!(is_auxiliary_app_id("ProtonFixes"));
        assert!(is_auxiliary_app_id("protonfixes"));
        assert!(is_auxiliary_app_id("wine"));
        assert!(is_auxiliary_app_id("Wine"));
        assert!(is_auxiliary_app_id("Steam"));
        assert!(is_auxiliary_app_id("GAMEOVERLAYRENDERER"));
        assert!(is_auxiliary_app_id("gamescope"));
        // 主游戏 app_id 不命中。
        assert!(!is_auxiliary_app_id("PlantsVsZombies"));
        assert!(!is_auxiliary_app_id("PlantsVsZombies.exe"));
        // 含辅助词但不精确等于：不误伤（精确匹配策略）。
        assert!(!is_auxiliary_app_id("SteamPunk"));
        assert!(!is_auxiliary_app_id("wine-app"));
        assert!(!is_auxiliary_app_id("proton-runner"));
    }

    /// select_primary_app（阶段 A）：辅助连接在前、主游戏连接在后 → 选主游戏。
    /// 模拟 PvZ 实测场景：ProtonFixes（先建立，短生命周期）+ wine server +
    /// PvZ 主连接（后建立，长生命周期）——旧实现 after.first() 会绑 ProtonFixes。
    #[test]
    fn select_primary_app_skips_auxiliary_connections() {
        let after = vec![10u64, 20, 30];
        let map: HashMap<AppId, String> = [
            (10, "ProtonFixes".to_string()),
            (20, "wine".to_string()),
            (30, "PlantsVsZombies".to_string()),
        ]
        .into_iter()
        .collect();
        let app_id_of = |id: AppId| map.get(&id).cloned();
        assert_eq!(select_primary_app(&after, app_id_of), Some(30));
    }

    /// 全是辅助连接（主游戏连接还没建立）→ None（bind_app_conn 降级绑
    /// after.first() + warn）。
    #[test]
    fn select_primary_app_all_auxiliary_returns_none() {
        let after = vec![10u64, 20];
        let map: HashMap<AppId, String> = [
            (10, "ProtonFixes".to_string()),
            (20, "wine".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(select_primary_app(&after, |id| map.get(&id).cloned()), None);
    }

    /// 主游戏连接未设 app_id（None）→ None（bind_app_conn 降级，防误绑短生命
    /// 周期辅助连接）；空字符串同样视为未识别。
    #[test]
    fn select_primary_app_unidentified_returns_none() {
        let after = vec![10u64, 20];
        // 全未记录（wine 主连接可能不设 app_id）。
        assert_eq!(select_primary_app(&after, |_| None), None);
        // 全空字符串：无信息量，视为未识别。
        let map: HashMap<AppId, String> =
            [(10, String::new()), (20, String::new())].into_iter().collect();
        assert_eq!(select_primary_app(&after, |id| map.get(&id).cloned()), None);
    }

    /// 空 after（无新增连接）→ None（bind_app_conn 走 X11 路 / ConnectionClosed）。
    #[test]
    fn select_primary_app_empty_after_returns_none() {
        assert_eq!(select_primary_app(&[], |_| Some("game".to_string())), None);
    }
}
