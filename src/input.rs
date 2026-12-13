//! 输入路由（人类源）：winit 嵌套窗口收到的键鼠事件 → smithay seat → 焦点表面。
//! 模式来自 smithay smallvil v0.7.0 的 input.rs。
//!
//! M3 会在这里加「源标签」：录制只记录走这个入口（人类源）的事件，
//! 自动化注入源（控制平面）不打录制标记。

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        KeyboardKeyEvent, KeyState, PointerAxisEvent, PointerButtonEvent,
    },
    input::{
        keyboard::FilterResult,
        pointer::{
            AxisFrame, ButtonEvent, Focus, GrabStartData as PointerGrabStartData, MotionEvent,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::SERIAL_COUNTER,
};

use crate::{
    grabs::{MoveSurfaceGrab, ResizeEdge, ResizeSurfaceGrab},
    AutomateState,
};

impl AutomateState {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => {
                let serial = SERIAL_COUNTER.next_serial();
                let time = Event::time_msec(&event);

                // Alt（KEY_LEFTALT=56 / KEY_RIGHTALT=102）状态跟踪：
                // Alt+拖拽 = 移动/缩放指针下的窗口（见 PointerButton 分支）。
                // 域转换：key_code() 是 xkbcommon xkb keycode（smithay winit 后端
                // 由 winit 的 evdev key + 8 构造，见 smithay backend/winit/input.rs）；
                // automate 内部（Alt 检测 / 录制 / 注入）统一用 evdev 码，注入时
                // control::apply_injections 再 +8 转回 xkb keycode。
                let code = u32::from(event.key_code()) - 8;
                match code {
                    56 | 102 => {
                        self.alt = matches!(event.state(), KeyState::Pressed);
                    }
                    _ => {}
                }
                // M3 录制 tap 点：人手按键入录制文件。
                self.recorder
                    .lock()
                    .unwrap()
                    .tap_key(code, matches!(event.state(), KeyState::Pressed));

                self.seat.get_keyboard().unwrap().input::<(), _>(
                    self,
                    event.key_code(),
                    event.state(),
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
            InputEvent::PointerMotion { .. } => {}
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let t0 = std::time::Instant::now();
                let output = self.space.outputs().next().unwrap();

                let output_geo = self.space.output_geometry(output).unwrap();

                let pos = event.position_transformed(output_geo.size) + output_geo.loc.to_f64();

                // M2：真实指针移动也更新位置跟踪（控制平面 loc 指令/默认坐标用）。
                *self.loc_tracker.lock().unwrap() = (pos.x, pos.y);

                let serial = SERIAL_COUNTER.next_serial();

                let pointer = self.seat.get_pointer().unwrap();

                // 焦点目标含 xwayland X11 窗口（wine/proton 客户端），见 src/focus.rs。
                let under = self.focus_under(pos);

                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pos,
                        serial,
                        time: event.time_msec(),
                    },
                );
                pointer.frame(self);
                // M3 录制 tap 点：人手指针移动入录制文件。
                self.recorder.lock().unwrap().tap_motion(pos.x, pos.y);
                // 输入诊断：motion 事件间隔统计（查鼠标硬件/驱动）+ 单事件处理
                // 耗时（查我们这层消费）；每 100 事件打一次统计。
                let cost_us = t0.elapsed().as_micros();
                self.input_cost_sum_us += cost_us;
                self.input_cost_n += 1;
                if let Some(last) = self.motion_last {
                    let dt_us = t0.duration_since(last).as_micros();
                    self.motion_sum_us += dt_us;
                    self.motion_min_us = self.motion_min_us.min(dt_us as u32);
                    self.motion_max_us = self.motion_max_us.max(dt_us as u32);
                }
                self.motion_last = Some(t0);
                self.motion_count += 1;
                if self.motion_count % 100 == 0 {
                    tracing::debug!(
                        "[fix-input] motion interval avg={:.0}us min={}us max={}us | input cost avg={:.0}us (n={})",
                        self.motion_sum_us as f64 / 100.0,
                        self.motion_min_us,
                        self.motion_max_us,
                        self.input_cost_sum_us as f64 / self.input_cost_n.max(1) as f64,
                        self.motion_count
                    );
                    self.motion_sum_us = 0;
                    self.motion_min_us = u32::MAX;
                    self.motion_max_us = 0;
                    self.input_cost_sum_us = 0;
                    self.input_cost_n = 0;
                }
            }
            InputEvent::PointerButton { event, .. } => {
                let pointer = self.seat.get_pointer().unwrap();
                let keyboard = self.seat.get_keyboard().unwrap();

                let serial = SERIAL_COUNTER.next_serial();

                let button = event.button_code();

                let button_state = event.state();

                // 按下且无 grab：raise 到顶层 + 键盘焦点跟随点击（click-to-focus）。
                if ButtonState::Pressed == button_state && !pointer.is_grabbed() {
                    if let Some((window, _loc)) = self
                        .space
                        .element_under(pointer.current_location())
                        .map(|(w, l)| (w.clone(), l))
                    {
                        self.space.raise_element(&window, true);
                        // 焦点目标：X11 窗口（wine/proton）用 X11Surface，wayland
                        // 窗口用 toplevel 的 wl_surface（见 src/focus.rs）。
                        let focus = if let Some(xs) = window.x11_surface() {
                            Some(crate::focus::AutomateFocus::X11(xs.clone()))
                        } else {
                            window
                                .toplevel()
                                .map(|t| crate::focus::AutomateFocus::Wayland(t.wl_surface().clone()))
                        };
                        keyboard.set_focus(self, focus, serial);
                        self.space.elements().for_each(|window| {
                            if let Some(t) = window.toplevel() {
                                t.send_pending_configure();
                            }
                        });
                    } else {
                        self.space.elements().for_each(|window| {
                            window.set_activated(false);
                            if let Some(t) = window.toplevel() {
                                t.send_pending_configure();
                            }
                        });
                        keyboard.set_focus(self, Option::<crate::focus::AutomateFocus>::None, serial);
                    }
                };

                // 普通按下：对指针下的窗口启动移动/缩放 grab（主人决策：普通拖拽
                // = 移动内层，拖拽不透传给客户端；点击不受影响：grab 的 button
                // 实现会转发按钮事件给客户端）。Wayland 客户端不能请求移动 KWin
                // 窗口，桌面级移动靠 KWin 自己的 grab（边框开启时标题栏拖拽）。
                if ButtonState::Pressed == button_state && !pointer.is_grabbed() {
                    if let Some((window, _loc)) = self
                        .space
                        .element_under(pointer.current_location())
                        .map(|(w, l)| (w.clone(), l))
                        // X11 窗口没有 xdg toplevel：grab（移动/缩放）暂不支持。
                        .filter(|(w, _)| w.toplevel().is_some())
                    {
                        if let Some(geo) = self.space.element_geometry(&window) {
                            const EDGE_T: f64 = 10.0;
                            let p = pointer.current_location();
                            let mut edges = ResizeEdge::empty();
                            if p.x < geo.loc.x as f64 + EDGE_T {
                                edges |= ResizeEdge::LEFT;
                            }
                            if p.x > (geo.loc.x + geo.size.w) as f64 - EDGE_T {
                                edges |= ResizeEdge::RIGHT;
                            }
                            if p.y < geo.loc.y as f64 + EDGE_T {
                                edges |= ResizeEdge::TOP;
                            }
                            if p.y > (geo.loc.y + geo.size.h) as f64 - EDGE_T {
                                edges |= ResizeEdge::BOTTOM;
                            }
                            let start_data = PointerGrabStartData {
                                focus: None,
                                button,
                                location: p,
                            };
                            eprintln!("[dbg] alt-grab start: edges={edges:?} window geo={geo:?}");
                            if edges.is_empty() {
                                let grab = MoveSurfaceGrab {
                                    start_data,
                                    window: window.clone(),
                                    initial_window_location: self
                                        .space
                                        .element_location(&window)
                                        .unwrap(),
                                };
                                pointer.set_grab(self, grab, serial, Focus::Clear);
                            } else {
                                let grab =
                                    ResizeSurfaceGrab::start(start_data, window.clone(), edges, geo);
                                pointer.set_grab(self, grab, serial, Focus::Clear);
                            }
                        }
                    }
                }

                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: button_state,
                        serial,
                        time: event.time_msec(),
                    },
                );
                pointer.frame(self);
                // M3 录制 tap 点：人手按钮入录制文件。
                self.recorder
                    .lock()
                    .unwrap()
                    .tap_button(button, matches!(button_state, ButtonState::Pressed));
            }
            InputEvent::PointerAxis { event, .. } => {
                let source = event.source();

                let horizontal_amount = event
                    .amount(Axis::Horizontal)
                    .unwrap_or_else(|| event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.);
                let vertical_amount = event
                    .amount(Axis::Vertical)
                    .unwrap_or_else(|| event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.);
                let horizontal_amount_discrete = event.amount_v120(Axis::Horizontal);
                let vertical_amount_discrete = event.amount_v120(Axis::Vertical);

                let mut frame = AxisFrame::new(event.time_msec()).source(source);
                if horizontal_amount != 0.0 {
                    frame = frame.value(Axis::Horizontal, horizontal_amount);
                    if let Some(discrete) = horizontal_amount_discrete {
                        frame = frame.v120(Axis::Horizontal, discrete as i32);
                    }
                }
                if vertical_amount != 0.0 {
                    frame = frame.value(Axis::Vertical, vertical_amount);
                    if let Some(discrete) = vertical_amount_discrete {
                        frame = frame.v120(Axis::Vertical, discrete as i32);
                    }
                }

                if source == AxisSource::Finger {
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                }

                let pointer = self.seat.get_pointer().unwrap();
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            _ => {}
        }
    }
}
