//! 各协议 handler 实现与 delegate 宏挂载。
//!
//! - mod.rs：seat / selection(data device) / output
//! - compositor.rs：wl_compositor commit 处理 + wl_shm
//! - dmabuf.rs：zwp_linux_dmabuf 导入（硬件加速客户端，游戏必需）
//! - xdg_shell.rs：xdg-shell toplevel/popup 状态机

mod compositor;
mod dmabuf;
mod xdg_shell;

use crate::AutomateState;

use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::{delegate_data_device, delegate_output, delegate_presentation, delegate_seat};

//
// Wl Seat
//

impl SeatHandler for AutomateState {
    // 焦点目标统一 wayland surface 与 xwayland X11 窗口（wine/proton 客户端
    // 的窗口是 X11 窗口，没有 WlSurface；见 src/focus.rs）。
    type KeyboardFocus = crate::focus::AutomateFocus;
    type PointerFocus = crate::focus::AutomateFocus;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<AutomateState> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: smithay::input::pointer::CursorImageStatus) {
        // M0：不管理光标图案（嵌套窗口的光标由 KWin/winit 侧决定）。M1 再补。
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&crate::focus::AutomateFocus>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|f| match f {
            crate::focus::AutomateFocus::Wayland(s) => dh.get_client(s.id()).ok(),
            // X11 窗口没有 wayland client：data device focus 不设。
            crate::focus::AutomateFocus::X11(_) => None,
        });
        set_data_device_focus(dh, seat, client);
    }
}

delegate_seat!(AutomateState);

//
// wp_presentation（帧呈现时间反馈）：wgpu/vulkan wayland surface 靠它枚举
// present mode + 拿帧时间戳。dispatch 委托给 smithay 的 PresentationState /
// PresentationFeedbackState（feedback 的收集在渲染循环 render_frame 里做）。
//
delegate_presentation!(AutomateState);

//
// Wl Data Device（剪贴板/拖放；XWayland 桥接也依赖它）
//

impl SelectionHandler for AutomateState {
    type SelectionUserData = ();
}

impl DataDeviceHandler for AutomateState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for AutomateState {}
impl ServerDndGrabHandler for AutomateState {}

delegate_data_device!(AutomateState);

//
// Wl Output & Xdg Output
//

impl OutputHandler for AutomateState {}
delegate_output!(AutomateState);
