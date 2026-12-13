//! 座位焦点类型：统一 wayland surface 与 xwayland X11 窗口两种输入目标。
//!
//! 背景：automate 的 SeatHandler 原本 KeyboardFocus/PointerFocus = WlSurface，
//! 只覆盖 wayland 客户端（linux bevy client 等）。wine/proton 客户端的窗口是
//! xwayland 的 X11 窗口（X11Surface），没有 WlSurface——control plane 的注入
//! （click/key）经 inject_target 找不到目标，pointer/keyboard 事件被 smithay
//! 丢弃，windows bevy client 收不到输入。
//!
//! smithay 的 xwm 已为 X11Surface 实现 KeyboardTarget/PointerTarget（内部转发
//! 到关联 wl_surface + X11 set_input_focus），这里用 enum 把两类目标统一成
//! SeatHandler 的焦点类型，注入路径即可同时路由 wayland surface 与 X11 窗口。

use smithay::{
    backend::input::KeyState,
    input::{
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
        },
        Seat,
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Serial},
    xwayland::X11Surface,
};
use std::borrow::Cow;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::wayland::seat::WaylandFocus;

/// 座位焦点目标：wayland surface 或 xwayland X11 窗口。
#[derive(Clone, Debug, PartialEq)]
pub enum AutomateFocus {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl IsAlive for AutomateFocus {
    fn alive(&self) -> bool {
        match self {
            AutomateFocus::Wayland(s) => s.alive(),
            AutomateFocus::X11(s) => s.alive(),
        }
    }
}

/// seat 的 data device / dnd 集成要求焦点类型实现 WaylandFocus。X11 窗口
/// 没有 wayland 对象：wl_surface() 返回 None（same_client_as 默认 false）。
impl WaylandFocus for AutomateFocus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            AutomateFocus::Wayland(s) => Some(Cow::Borrowed(s)),
            AutomateFocus::X11(_) => None,
        }
    }
}

impl KeyboardTarget<super::AutomateState> for AutomateFocus {
    fn enter(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            AutomateFocus::Wayland(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            AutomateFocus::X11(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, serial: Serial) {
        match self {
            AutomateFocus::Wayland(s) => KeyboardTarget::leave(s, seat, data, serial),
            AutomateFocus::X11(s) => KeyboardTarget::leave(s, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            AutomateFocus::Wayland(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            AutomateFocus::X11(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            AutomateFocus::Wayland(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            AutomateFocus::X11(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
        }
    }
}

impl PointerTarget<super::AutomateState> for AutomateFocus {
    fn enter(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, event: &MotionEvent) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::enter(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::enter(s, seat, data, event),
        }
    }

    fn motion(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, event: &MotionEvent) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::motion(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::motion(s, seat, data, event),
        }
    }

    fn relative_motion(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &RelativeMotionEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::relative_motion(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::relative_motion(s, seat, data, event),
        }
    }

    fn button(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, event: &ButtonEvent) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::button(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::button(s, seat, data, event),
        }
    }

    fn axis(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, frame: AxisFrame) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::axis(s, seat, data, frame),
            AutomateFocus::X11(s) => PointerTarget::axis(s, seat, data, frame),
        }
    }

    fn frame(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::frame(s, seat, data),
            AutomateFocus::X11(s) => PointerTarget::frame(s, seat, data),
        }
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GestureSwipeBeginEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_swipe_begin(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_swipe_begin(s, seat, data, event),
        }
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GestureSwipeUpdateEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_swipe_update(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_swipe_update(s, seat, data, event),
        }
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GestureSwipeEndEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_swipe_end(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_swipe_end(s, seat, data, event),
        }
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GesturePinchBeginEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_pinch_begin(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_pinch_begin(s, seat, data, event),
        }
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GesturePinchUpdateEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_pinch_update(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_pinch_update(s, seat, data, event),
        }
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GesturePinchEndEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_pinch_end(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_pinch_end(s, seat, data, event),
        }
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GestureHoldBeginEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_hold_begin(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_hold_begin(s, seat, data, event),
        }
    }

    fn gesture_hold_end(
        &self,
        seat: &Seat<super::AutomateState>,
        data: &mut super::AutomateState,
        event: &GestureHoldEndEvent,
    ) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::gesture_hold_end(s, seat, data, event),
            AutomateFocus::X11(s) => PointerTarget::gesture_hold_end(s, seat, data, event),
        }
    }

    fn leave(&self, seat: &Seat<super::AutomateState>, data: &mut super::AutomateState, serial: Serial, time: u32) {
        match self {
            AutomateFocus::Wayland(s) => PointerTarget::leave(s, seat, data, serial, time),
            AutomateFocus::X11(s) => PointerTarget::leave(s, seat, data, serial, time),
        }
    }
}
