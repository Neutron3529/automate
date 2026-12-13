//! xdg-shell 状态机：toplevel 映射进 Space、popup 追踪与无约束定位、初始 configure 时序。
//! 模式来自 smithay smallvil v0.7.0；move/resize 交互请求 M0 先忽略（游戏极少用，M1 补 grab）。

use smithay::{
    delegate_xdg_shell,
    wayland::seat::WaylandFocus,
    desktop::{find_popup_root_surface, get_popup_toplevel_coords, PopupKind, PopupManager, Space, Window},
    input::{
        pointer::{Focus, GrabStartData as PointerGrabStartData},
        Seat,
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            protocol::{wl_output::WlOutput, wl_seat, wl_surface::WlSurface},
            Resource,
        },
    },
    utils::{Rectangle, Serial, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
        },
    },
};

use crate::{
    grabs::{MoveSurfaceGrab, ResizeSurfaceGrab},
    AutomateState,
};
use tracing::info;

impl XdgShellHandler for AutomateState {
    // 窗口状态请求响应（主人假设：游戏请求 fullscreen 而 server 不响应会卡死）：
    // 协议要求无论是否满足请求都必须回 configure；这里置状态 + 回 configure，
    // 嵌套桌面模式下 fullscreen/maximized 的几何语义 = 客户端自行渲染 buffer。
    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        info!("[dbg] xdg fullscreen request");
        let view = self
            .output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|m| m.size)
            .unwrap_or(Size::from((2048, 1280)));
        let scale = self.display_scale.max(1.0);
        let size = Size::from((
            (view.w as f64 / scale) as i32,
            (view.h as f64 / scale) as i32,
        ));
        info!("[fix3] xdg fullscreen configure view={size:?}");
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some(size);
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        info!("[dbg] xdg unfullscreen request");
        if surface
            .current_state()
            .states
            .contains(xdg_toplevel::State::Fullscreen)
        {
            surface.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Fullscreen);
                state.size = None;
                state.fullscreen_output.take();
            });
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        info!("[dbg] xdg maximize request");
        let view = self
            .output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|m| m.size)
            .unwrap_or(Size::from((2048, 1280)));
        let scale = self.display_scale.max(1.0);
        let size = Size::from((
            (view.w as f64 / scale) as i32,
            (view.h as f64 / scale) as i32,
        ));
        info!("[fix3] xdg maximize configure view={size:?}");
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Maximized);
            state.size = Some(size);
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        info!("[dbg] xdg unmaximize request");
        if surface
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized)
        {
            surface.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Maximized);
                state.size = None;
            });
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // 日志：排查嵌套窗口内容来源（PvZ 灰屏悬案：+0.58s 的 toplevel 是谁）。
        let surface_id = surface.wl_surface().id();
        let (app_id, title) = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|d| {
                    let g = d.lock().unwrap();
                    (g.app_id.clone(), g.title.clone())
                })
                .unwrap_or((None, None))
        });
        let window = Window::new_wayland_window(surface);
        // 新窗口叠在最上层，放在原点；多窗口时用户/自动化可再调整。
        self.space.map_element(window, (0, 0), false);
        info!(
            "new toplevel mapped: {surface_id:?} app_id={app_id:?} title={title:?}"
        );
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| {
            let geometry = positioner.get_geometry();
            state.geometry = geometry;
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let seat = Seat::from_resource(&seat).unwrap();
        let wl_surface = surface.wl_surface();

        if let Some(start_data) = check_grab(&seat, wl_surface, serial) {
            let pointer = seat.get_pointer().unwrap();

            let window = self
                .space
                .elements()
                .find(|w| w.toplevel().unwrap().wl_surface() == wl_surface)
                .unwrap()
                .clone();
            let initial_window_location = self.space.element_location(&window).unwrap();

            let grab = MoveSurfaceGrab {
                start_data,
                window,
                initial_window_location,
            };

            pointer.set_grab(self, grab, serial, Focus::Clear);
        }
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let seat = Seat::from_resource(&seat).unwrap();
        let wl_surface = surface.wl_surface();

        if let Some(start_data) = check_grab(&seat, wl_surface, serial) {
            let pointer = seat.get_pointer().unwrap();

            let window = self
                .space
                .elements()
                .find(|w| w.toplevel().unwrap().wl_surface() == wl_surface)
                .unwrap()
                .clone();
            let initial_window_location = self.space.element_location(&window).unwrap();
            let initial_window_size = window.geometry().size;

            surface.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Resizing);
            });

            surface.send_pending_configure();

            let grab = ResizeSurfaceGrab::start(
                start_data,
                window,
                edges.into(),
                Rectangle::new(initial_window_location, initial_window_size),
            );

            pointer.set_grab(self, grab, serial, Focus::Clear);
        }
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        // TODO(M1): popup grab——菜单展开期间指针事件应锁定在 popup 上。
    }
}

// Xdg Shell
delegate_xdg_shell!(AutomateState);

/// 校验指针在 `surface` 上有一次点击 grab（xdg move/resize 请求的授权检查）。
fn check_grab(
    seat: &Seat<AutomateState>,
    surface: &WlSurface,
    serial: Serial,
) -> Option<PointerGrabStartData<AutomateState>> {
    let pointer = seat.get_pointer()?;

    // 检查该表面是否持有点击 grab。
    if !pointer.has_grab(serial) {
        return None;
    }

    let start_data = pointer.grab_start_data()?;

    let (focus, _) = start_data.focus.as_ref()?;
    // grab 焦点不在该表面就忽略请求。
    if !focus.same_client_as(&surface.id()) {
        return None;
    }

    Some(start_data)
}

/// 在 `WlSurface::commit` 时调用：处理 toplevel 初始 configure 与 popup 提交时序。
pub fn handle_commit(popups: &mut PopupManager, space: &Space<Window>, surface: &WlSurface) {
    // toplevel commit。X11 窗口 toplevel() 是 None、也没有 xdg 数据：跳过。
    if let Some(window) = space
        .elements()
        .find(|w| w.toplevel().map(|t| t.wl_surface() == surface).unwrap_or(false))
        .cloned()
    {
        let has_xdg = with_states(surface, |states| {
            states.data_map.get::<XdgToplevelSurfaceData>().is_some()
        });
        if !has_xdg {
            return;
        }
        let initial_configure_sent = with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });

        if !initial_configure_sent {
            window.toplevel().unwrap().send_configure();
        }
    }

    // popup commit。
    popups.commit(surface);
    if let Some(popup) = popups.find_popup(surface) {
        match popup {
            PopupKind::Xdg(ref xdg) => {
                if !xdg.is_initial_configure_sent() {
                    // 初始 configure 永远允许，不应失败。
                    xdg.send_configure().expect("initial configure failed");
                }
            }
            PopupKind::InputMethod(ref _input_method) => {}
        }
    }
}

impl AutomateState {
    /// popup 定位约束：把 popup 限制在父 toplevel 所在 output 可视范围内。
    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self
            .space
            .elements()
            .find(|w| w.toplevel().unwrap().wl_surface() == &root)
        else {
            return;
        };

        let output = self.space.outputs().next().unwrap();
        let output_geo = self.space.output_geometry(output).unwrap();
        let window_geo = self.space.element_geometry(window).unwrap();

        // positioner 的目标几何要相对父表面计算。
        let mut target = output_geo;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geo.loc;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }
}
