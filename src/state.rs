//! 全局 compositor 状态：smithay 各协议状态机 + 表面树 + seat + winit 后端。
//!
//! 结构参考 smithay v0.7.0 的 smallvil / anvil 示例，按 automate 的需要组合：
//! - 核心协议状态（compositor/xdg/shm/output/selection/seat/dmabuf）在 `new` 里创建；
//! - winit 后端与 output/dmabuf global 在 `winit::init_winit` 里补齐（需要 renderer）。

use std::{
    ffi::OsString,
    sync::{Arc, Mutex},
    time::Instant,
};

use smithay::{
    backend::{
        renderer::{damage::OutputDamageTracker, gles::GlesRenderer},
        winit::WinitGraphicsBackend,
    },
    desktop::{PopupManager, Space, Window, WindowSurfaceType},
    input::{Seat, SeatState},
    output::Output,
    reexports::{
        calloop::{
            generic::Generic, EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
        },
        wayland_server::{
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
            Display, DisplayHandle,
        },
    },
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        dmabuf::DmabufState,
        output::OutputManagerState,
        presentation::PresentationState,
        selection::data_device::DataDeviceState,
        shell::xdg::XdgShellState,
        shm::ShmState,
        socket::ListeningSocketSource,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{xwm::{Reorder, XwmId}, X11Surface, X11Wm, XwmHandler, XWayland, XWaylandEvent},
};

use crate::CalloopData;
use crate::focus::AutomateFocus;
use tracing::info;
use smithay::delegate_xwayland_shell;

/// wp_presentation 的 presentation clock：POSIX clockid_t 值，CLOCK_MONOTONIC=1
/// （presentation-time.xml 约定 client 用 clock_gettime() 接受的 id）。
pub const PRESENTATION_CLK_ID: u32 = libc::CLOCK_MONOTONIC as u32;

pub struct AutomateState {
    pub start_time: Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_signal: LoopSignal,
    /// 嵌套窗口是否已创建（首个 toplevel commit 后才创建，尺寸贴合内容）。
    pub winit_initialized: bool,
    /// 桌面 DPI scale factor（探针窗口读得）：逻辑尺寸请求 = 物理尺寸 / scale。
    pub display_scale: f64,
    /// KWin 的原始 WAYLAND_DISPLAY：winit 建窗时必须用它（不能指向我们自己的
    /// socket，否则 winit 会连到本 compositor 上死锁）。
    pub kwin_wayland_display: Option<OsString>,
    /// M2 控制平面：注入队列（控制线程 push，主线程 drain）。
    pub inj_queue: Arc<crate::control::device::InjectionQueue>,
    /// 当前指针位置（真实移动与注入共用；控制线程读它做 click 默认坐标）。
    pub loc_tracker: Arc<Mutex<(f64, f64)>>,
    /// 人工操作录制器（M3）：input.rs 的 tap 点与控制平面 rec 指令共用。
    pub recorder: Arc<Mutex<crate::record::Recorder>>,
    /// calloop 句柄（anvil 同款存字段）：'static 句柄才能被 insert_source 的
    /// 'static 回调捕获。
    pub handle: LoopHandle<'static, AutomateState>,
    /// M4 XWayland：xwayland-shell 协议状态 + X11 WM + 桌面编号。
    pub xwayland_shell_state: XWaylandShellState,
    pub xwm: Option<X11Wm>,
    pub xwayland_display: Option<u32>,
    /// X11 窗口全屏态轮询记录：ws_id -> (上次是否全屏, 进入全屏前的几何)。
    pub x11_fs_prev: std::collections::HashMap<u32, (bool, Option<Rectangle<i32, Logical>>)>,
    /// xwayland Ready 之前攒的目标命令（DISPLAY 编号要 Ready 后才定）。
    pub fs_poll_tick: u32,
    pub render_tick: u64,
    pub redraw_events: u64,
    /// 输入诊断统计（motion 间隔/处理耗时）。
    pub motion_count: u64,
    pub motion_last: Option<std::time::Instant>,
    pub motion_sum_us: u128,
    pub motion_min_us: u32,
    pub motion_max_us: u32,
    pub input_cost_sum_us: u128,
    pub input_cost_n: u32,
    /// dirty-flag 渲染节流：commit 置位；render_frame 非 dirty 直接返回。
    pub dirty: bool,
    pub commit_redraws: u64,
    pub pending_target: Option<Vec<std::ffi::OsString>>,
    pub child_pid: Option<u32>,

    /// 表面树：toplevel 的位置/堆叠/焦点都在这里管理。
    pub space: Space<Window>,
    pub popups: PopupManager,

    // smithay 协议状态
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<AutomateState>,
    pub data_device_state: DataDeviceState,
    pub dmabuf_state: DmabufState,
    /// wp_presentation 协议状态：向 client 广告 presentation global（wgpu/vulkan
    /// wayland surface 靠它枚举 present mode，缺了 bevy 会 present mode panic）。
    pub presentation_state: PresentationState,

    pub seat: Seat<AutomateState>,

    /// Alt 键当前是否按下（Alt+拖拽 = 移动/缩放窗口）。
    pub alt: bool,
    /// 上一次请求的嵌套窗口尺寸（动态贴合内容用，去重）。
    pub requested_window_size: Option<Size<i32, Logical>>,

    /// 待处理截图请求（path + 回复 channel）：render_frame 渲染后 readback + 写 PNG。
    pub pending_screenshots: Vec<(std::path::PathBuf, std::sync::mpsc::Sender<String>)>,

    // winit 后端（init_winit 之后才可用；M0 用 Option 表达初始化顺序）
    pub backend: Option<WinitGraphicsBackend<GlesRenderer>>,
    pub damage_tracker: Option<OutputDamageTracker>,
    pub output: Option<Output>,
    /// winit 事件循环（init_winit 后接管）：Timer 主动 pump 驱动，见 winit.rs。
    pub winit_event_loop: Option<smithay::backend::winit::WinitEventLoop>,
}

impl AutomateState {
    /// unfocus（alt+tab 切出等）时重置修饰键状态。
    ///
    /// 切出嵌套窗口时 Alt 的释放事件发给新焦点窗口（KWin 桌面），smithay
    /// seat 收不到 → pressed_keys/mods_state stuck 在 Alt 按下 → 后续注入
    /// 按键的 wl_keyboard.key 事件 mods_depressed 全带 Alt（Mod1Mask）→
    /// wine 当成 Alt 组合键（WM_SYSCHAR 而非 WM_CHAR）→ 游戏不响应。
    /// 窗口失去焦点时清掉 stuck 的修饰键状态（PvZ 键盘排查的治本方案）。
    pub fn reset_modifiers_on_unfocus(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // 确保转发目标：set_focus 到主窗口（X11 非 junk 窗口）。xwayland/wine
        // 侧自己跟踪 X11 修饰键状态（stuck 的 Alt Pressed 已到达它们那边），
        // 清除跟踪需要 Alt 的 KeyRelease 事件经 wl_keyboard.key 转发到
        // xwayland 的关联 surface——keyboard 无 focus 时 input_forward 不转发，
        // 所以这里先确保 focus 落在主窗口上。
        let target = self
            .space
            .elements()
            .filter_map(|w| w.x11_surface())
            .find(|xs| {
                let title = xs.title();
                let geo = xs.geometry();
                !title.is_empty()
                    && !title.contains("fake window")
                    && !title.contains("wgpu")
                    && geo.size.w >= 200
                    && geo.size.h >= 150
            })
            .cloned();
        if let Some(xs) = target {
            keyboard.set_focus(
                self,
                Some(crate::focus::AutomateFocus::X11(xs.clone())),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
        }
        let before_mods = keyboard.modifier_state();
        tracing::debug!(
            "[unfocus] before: mods_depressed={:#x} mods_latched={:#x} pressed_keys={}",
            before_mods.serialized.depressed,
            before_mods.serialized.latched,
            keyboard.pressed_keys().len()
        );
        // 修饰键 evdev keycode：LEFTALT/RIGHTALT/LEFTCTRL/RIGHTCTRL/
        // LEFTSHIFT/RIGHTSHIFT/LEFTMETA/RIGHTMETA。smithay 的 Keycode 是
        // xkb 域 = evdev+8（见 control/mod.rs 的 apply_injections 域转换）。
        const MODIFIERS_EVDEV: [u32; 8] = [56, 102, 29, 97, 42, 54, 125, 126];
        for evdev in MODIFIERS_EVDEV {
            // 用 input（Forward）而不是 input_intercept：Released 事件要转发给
            // focused client（xwayland 的关联 surface）——xwayland/wine 侧自己
            // 跟踪 X11 修饰键状态（stuck 的 Alt 按下已在它们那边记录），只有
            // 收到 Alt 的 KeyRelease 才会清除跟踪状态；intercept 不转发会导致
            // smithay 侧清干净了、wine 侧 state 仍带 Alt（Mod1Mask）。
            keyboard.input::<(), _>(
                self,
                smithay::backend::input::Keycode::new(evdev + 8),
                smithay::backend::input::KeyState::Released,
                smithay::utils::SERIAL_COUNTER.next_serial(),
                0,
                |_, _, _| smithay::input::keyboard::FilterResult::Forward,
            );
        }
        // 兜底：清掉 xkb state 的 latched/locked/layout 残留，mods_state 归零。
        keyboard.set_modifier_state(smithay::input::keyboard::ModifiersState::default());
        let after_mods = keyboard.modifier_state();
        tracing::debug!(
            "[unfocus] after: mods_depressed={:#x} mods_latched={:#x} pressed_keys={}",
            after_mods.serialized.depressed,
            after_mods.serialized.latched,
            keyboard.pressed_keys().len()
        );
    }

    pub fn new(event_loop: &mut EventLoop<'static, CalloopData>, display: Display<AutomateState>) -> Self {
        let start_time = Instant::now();

        let dh = display.handle();
        let xwl_shell_state = smithay::wayland::xwayland_shell::XWaylandShellState::new::<AutomateState>(&dh);

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        // shm 格式先留空，init_winit 里用 renderer 支持列表刷新。
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let dmabuf_state = DmabufState::new();
        let popups = PopupManager::default();
        // wp_presentation global：bevy/wgpu 等 client 绑定后枚举 present mode
        // （vulkan wayland surface 的 FIFO 支持依赖它）。clk_id = CLOCK_MONOTONIC。
        let presentation_state = PresentationState::new::<Self>(&dh, PRESENTATION_CLK_ID);

        // seat = 键鼠（+触摸）设备组；自动化与人工输入都从这对句柄进路由。
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "automate");
        // 默认 keymap（XKB_DEFAULT_* 或内建 us），M1 再做可配置 keymap。
        seat.add_keyboard(Default::default(), 200, 25).unwrap();
        seat.add_pointer();

        let space = Space::default();

        let socket_name = Self::init_wayland_listener(display, event_loop);

        let loop_signal = event_loop.get_signal();

        // 子进程（目标图形程序）连到这个 socket。bwrap launcher（M2）会在沙箱内继承它。
        // 必须在 spawn 子进程之前设置；嵌套窗口本身延迟到首个 toplevel 再建。
        // 注意：先保存 KWin 的原始值，winit 建窗时要临时换回去（见 winit.rs）。
        // Safety: 单线程初始化阶段，无并发读取环境。
        let kwin_wayland_display = std::env::var_os("WAYLAND_DISPLAY");
        unsafe { std::env::set_var("WAYLAND_DISPLAY", &socket_name) };

        Self {
            start_time,
            socket_name,
            handle: event_loop.handle(),
            display_handle: dh,
            xwayland_shell_state: xwl_shell_state,
            xwm: None,
            xwayland_display: None,
            fs_poll_tick: 0,
            render_tick: 0,
            redraw_events: 0,
            motion_count: 0,
            motion_last: None,
            motion_sum_us: 0,
            motion_min_us: u32::MAX,
            motion_max_us: 0,
            input_cost_sum_us: 0,
            input_cost_n: 0,
            dirty: true,
            commit_redraws: 0,
            pending_target: None,
            child_pid: None,
            x11_fs_prev: std::collections::HashMap::new(),
            loop_signal,
            winit_initialized: false,
            display_scale: 1.0,
            kwin_wayland_display,
            inj_queue: Arc::new(crate::control::device::InjectionQueue::new()),
            loc_tracker: Arc::new(Mutex::new((0.0, 0.0))),
            recorder: Arc::new(Mutex::new(crate::record::Recorder::default())),
            space,
            popups,
            compositor_state,
            xdg_shell_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            dmabuf_state,
            presentation_state,
            seat,
            alt: false,
            requested_window_size: None,
            pending_screenshots: Vec::new(),
            backend: None,
            damage_tracker: None,
            output: None,
            winit_event_loop: None,
        }
    }

    /// 创建 wayland 监听 socket（自动选未占用的 wayland-N 名字）并把它接进 calloop。
    /// 子进程（目标图形程序）通过 WAYLAND_DISPLAY 环境变量连到这里。
    fn init_wayland_listener(
        display: Display<AutomateState>,
        event_loop: &mut EventLoop<CalloopData>,
    ) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().unwrap();
        let socket_name = listening_socket.socket_name().to_os_string();

        let loop_handle = event_loop.handle();

        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                    .unwrap();
            })
            .expect("Failed to init the wayland event source.");

        // display 本体也要挂进事件循环，wayland 客户端事件才会被处理。
        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Safety: display 不会被 drop。
                    unsafe {
                        display.get_mut().dispatch_clients(state).unwrap();
                    }
                    // 窗口未创建时 render_frame 不跑，flush 必须在这里兜底，
                    // 否则 registry/configure 等事件发不出去，客户端饿死。
                    let _ = state.display_handle.flush_clients();
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();

        socket_name
    }

    /// 指针位置 → (表面, 表面内坐标)。多窗口/子表面/popup 的正确路由靠它。
    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space.element_under(pos).and_then(|(window, location)| {
            window
                .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(s, p)| (s, (p + location).to_f64()))
        })
    }

    /// 指针位置 → (座位焦点目标, 目标内坐标)。与 surface_under 的区别：
    /// xwayland X11 窗口（wine/proton 客户端）没有 WlSurface，直接以
    /// X11Surface 作为焦点目标（smithay xwm 为它实现了 KeyboardTarget /
    /// PointerTarget，内部转发 X11 set_input_focus 与关联 wl_surface）。
    pub fn focus_under(&self, pos: Point<f64, Logical>) -> Option<(AutomateFocus, Point<f64, Logical>)> {
        self.space.element_under(pos).and_then(|(window, location)| {
            if let Some(xs) = window.x11_surface() {
                return Some((AutomateFocus::X11(xs.clone()), location.to_f64()));
            }
            window
                .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(s, p)| (AutomateFocus::Wayland(s), (p + location).to_f64()))
        })
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

impl AutomateState {
    /// M4 XWayland：启动 Xwayland server 并接入事件循环；Ready 之后拉起
    /// X11Wm（最小 X11 WM handler 见本文件下方的 XwmHandler impl）。
    pub fn start_xwayland(&mut self) -> std::io::Result<()> {
        use std::process::Stdio;

        let (xwayland, client) = XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            true,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        )?;
        let wm_handle = self.handle.clone();
        self.handle
            .insert_source(xwayland, move |event, _, data| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => {
                let wm = X11Wm::start_wm(wm_handle.clone(), x11_socket, client.clone())
                    .expect("failed to attach X11 window manager");
                tracing::info!("xwayland ready: DISPLAY=xwayland-{display_number}");
                data.xwm = Some(wm);
                data.xwayland_display = Some(display_number);
                // 路由修复：Ready 后才 spawn 目标，带上 DISPLAY=:N + 我们的
                // WAYLAND_DISPLAY，游戏才会嵌套进我们的 compositor。
                if let Some(args) = data.pending_target.take() {
                    match crate::launcher::spawn_target(
                        &args,
                        data.loop_signal.clone(),
                        &data.socket_name,
                        Some(display_number),
                    ) {
                        Ok(pid) => data.child_pid = Some(pid),
                        Err(e) => tracing::error!("pending spawn failed: {e}"),
                    }
                }
            }
            _ => {}
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(())
    }
}

delegate_xwayland_shell!(AutomateState);

impl XWaylandShellHandler for AutomateState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }
}

impl AutomateState {
    /// X11 全屏轮询响应（主人对照实锤：游戏要求全屏而最小 WM 不响应 → wine
    /// 回落窗口态 800x600）。XwmHandler 没有属性变更回调，用 200ms 定时器轮询
    /// is_fullscreen() 跳变：进全屏 = configure(整视野) + 映射到 (0,0)；退出 =
    /// 恢复进入前几何。
    pub fn check_x11_fullscreen(&mut self) {
        let Some(view) = self
            .output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|m| m.size)
        else {
            return;
        };
        let elems: Vec<_> = self.space.elements().cloned().collect();
        for elem in elems {
            let Some(window) = elem.x11_surface() else { continue };
            let fs = window.is_fullscreen();
            // 诊断：每 ~2s 打一次各映射 X11 窗口的全屏状态（查 wine 是否
            // 在 Xwayland 上设 _NET_WM_STATE_FULLSCREEN）。
            self.fs_poll_tick = self.fs_poll_tick.wrapping_add(1);
            if self.fs_poll_tick % 10 == 0 {
                tracing::debug!(
                    "[dbg] fs poll: {:?} fs={fs} mapped={} geo={:?} wl_surf={:?}",
                    window.title(),
                    window.is_mapped(),
                    window.geometry(),
                    window.wl_surface().is_some()
                );
            }
            let Some(ws_id) = window.wl_surface_id() else { continue };
            let entry = self.x11_fs_prev.entry(ws_id).or_insert((false, None));
            if fs && !entry.0 {
                // 进全屏：记住原几何，configure 整视野 + 映射 (0,0)。
                entry.1 = Some(window.geometry());
                entry.0 = true;
                // configure 要 Logical；mode size 是 Physical，按 DPI 换算。
                let scale = self.display_scale.max(1.0);
                let geo = Rectangle {
                    loc: Point::from((0, 0)),
                    size: Size::from((
                        (view.w as f64 / scale) as i32,
                        (view.h as f64 / scale) as i32,
                    )),
                };
                let _ = window.configure(Some(geo));
                let el = self
                    .space
                    .elements()
                    .find(|e| e.x11_surface().map(|w| w == window).unwrap_or(false))
                    .cloned();
                if let Some(el) = el {
                    self.space.map_element(el, Point::from((0, 0)), false);
                }
                info!("[dbg] x11 fullscreen enter: view={view:?}");
                if let Some(b) = self.backend.as_ref() {
                    b.window().request_redraw();
                }
            } else if !fs && entry.0 {
                // 退出全屏：恢复进入前几何。
                entry.0 = false;
                if let Some(prev) = entry.1.take() {
                    let _ = window.configure(Some(prev));
                    let el = self
                        .space
                        .elements()
                        .find(|e| e.x11_surface().map(|w| w == window).unwrap_or(false))
                        .cloned();
                    if let Some(el) = el {
                        self.space.map_element(el, prev.loc, false);
                    }
                }
                info!("[dbg] x11 fullscreen exit");
            }
        }
    }

    /// 可见性钳制：窗口位置保证至少 100px 留在视野内（wine  sometimes 把
    /// 窗口放到屏幕外/裁切位，主人就点不到退出键）。
    fn clamp_loc(&self, loc: Point<i32, Logical>, size: Size<i32, Logical>) -> Point<i32, Logical> {
        let view = self
            .output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|m| m.size)
            .unwrap_or(Size::from((2048, 1280)));
        let keep = 100;
        let min_x = -(size.w - keep);
        let min_y = -(size.h - keep);
        let max_x = (view.w - keep).max(min_x);
        let max_y = (view.h - keep).max(min_y);
        Point::from((
            loc.x.clamp(min_x, max_x),
            loc.y.clamp(min_y, max_y),
        ))
    }
}

/// 最小 X11 WM：map/unmap/configure 转成嵌套空间里的表面树操作；
/// 装饰/最大化/全屏等走 smithay xwm 默认实现（游戏窗口基本不碰这些）。
impl XwmHandler for AutomateState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().unwrap()
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        info!(
            "[dbg] xwm map_window_request: {:?} geo={:?}",
            window.title(),
            window.geometry()
        );
        window.set_mapped(true).unwrap();
        let xsurf = window;
        let window = Window::new_x11_window(xsurf.clone());
        let view = self
            .output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|m| m.size)
            .unwrap_or(Size::from((2048, 1280)));
        let scale = self.display_scale.max(1.0);
        let vw = (view.w as f64 / scale) as i32;
        let vh = (view.h as f64 / scale) as i32;
        let geo = xsurf.geometry();
        // 修复 2/3 执行日志：主游戏窗口（≥600x400，排除 wine 垃圾窗）=
        // 强制全屏化（configure 整视野 + (0,0)）；小窗居中映射，不跟鼠标。
        let title = xsurf.title();
        let junk = title.is_empty() || title.contains("fake window");
        if !junk && geo.size.w >= 200 && geo.size.h >= 150 {
            let geo_full = Rectangle {
                loc: Point::from((0, 0)),
                size: Size::from((vw, vh)),
            };
            let _ = xsurf.configure(Some(geo_full));
            info!(
                "[fix2/3] main window fullscreened: configure view={vw}x{vh} map (0,0)"
            );
            self.space.map_element(window.clone(), Point::from((0, 0)), true);
            return;
        }
        let loc = Point::from(((vw - geo.size.w).max(0) / 2, (vh - geo.size.h).max(0) / 2));
        info!("[fix2] junk/small window centered: {loc:?}");
        self.space.map_element(window.clone(), loc, true);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let location = window.geometry().loc;
        let window = Window::new_x11_window(window);
        self.space.map_element(window, location, true);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        info!("[dbg] xwm unmapped_window: {:?}", window.title());
        let maybe = self
            .space
            .elements()
            .find(|e| matches!(e.x11_surface(), Some(w) if w == &window))
            .cloned();
        if let Some(elem) = maybe {
            self.space.unmap_elem(&elem);
        }
        if !window.is_override_redirect() {
            window.set_mapped(false).unwrap();
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    // 客户端自请求的 resize/move：游戏窗口基本不发；先 no-op（尺寸走 configure_request）。
    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _edge: smithay::xwayland::xwm::ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        info!("[dbg] xwm configure_request: {:?} w={w:?} h={h:?}", window.title());
        // 垃圾窗口（wine 的 113x2/111x1 fake window / 空 title）：忽略请求
        // （应用它们会让表面/buffer 不一致 → 黑边/裁切，PvZ 显示异常）。
        let title = window.title();
        let junk = title.is_empty() || title.contains("fake window");
        if junk {
            return;
        }
        // 合法窗口（游戏/bevy 主窗口等）：授予尺寸/位置请求，更新 X11Surface
        // 几何。否则 map 时 smithay xwm 同步的几何停在客户端初始值（wine 的
        // 119x34），主窗口判断（≥200x150）/全屏化全部失效，窗口缩成垃圾小窗。
        let geo = window.geometry();
        let new_w = w.unwrap_or(geo.size.w as u32) as i32;
        let new_h = h.unwrap_or(geo.size.h as u32) as i32;
        let loc = Point::from((x.unwrap_or(geo.loc.x), y.unwrap_or(geo.loc.y)));
        let _ = window.configure(Some(Rectangle::from_loc_and_size(
            loc,
            Size::from((new_w, new_h)),
        )));
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let Some(elem) = self
            .space
            .elements()
            .find(|e| matches!(e.x11_surface(), Some(w) if w == &window))
            .cloned()
        else {
            return;
        };
        let loc = self.clamp_loc(geometry.loc, geometry.size);
        info!(
            "[dbg] xwm configure_notify geo={:?} -> loc={:?}",
            geometry, loc
        );
        self.space.map_element(elem, loc, false);
    }
}
