//! bevy-input-client
//!
//! 一个标准的 Wayland 图形程序：用 Bevy 渲染窗口，并把鼠标/键盘输入事件
//! 以单行文本形式持续记录到 stdout，方便后续分析。
//!
//! 事件行格式（timestamp 为程序启动后的毫秒数）：
//!   [12345] MOTION x=123.0 y=456.0
//!   [12345] BUTTON button=272 name=Left state=pressed
//!   [12345] SCROLL delta=(0.0, 1.0) unit=line
//!   [12345] KEY key=42 key_name=Digit4 state=pressed
//!   [12345] FOCUSED
//!   [12345] RESIZED w=800 h=600

use std::sync::LazyLock;
use std::time::Instant;

use bevy::prelude::*;

mod keycode;

use bevy::camera::ClearColor;
use bevy::color::Color;
use bevy::ecs::message::MessageReader;
use bevy::input::keyboard::KeyboardInput;
use bevy::input::mouse::{MouseButton, MouseButtonInput, MouseScrollUnit, MouseWheel};
use bevy::input::ButtonState;
use bevy::window::{CursorMoved, Window, WindowFocused, WindowPlugin, WindowResized};

/// 程序启动时刻，用于计算事件时间戳（启动后毫秒数）。
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn ts_ms() -> u128 {
    START.elapsed().as_millis()
}

/// 输出一行事件日志到 stdout（立即 flush，便于管道/文件分析）。
fn log_event(line: String) {
    println!("[{}] {}", ts_ms(), line);
}

/// 把 Bevy/winit 的鼠标按钮映射为 Linux evdev 按钮号（wayland 下的 BTN_* 值）。
/// 例如 Left=0x110(272)、Right=0x111(273)、Middle=0x112(274)。
fn button_code(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 0x110,    // 272 BTN_LEFT
        MouseButton::Right => 0x111,   // 273 BTN_RIGHT
        MouseButton::Middle => 0x112,  // 274 BTN_MIDDLE
        MouseButton::Back => 0x113,    // 275 BTN_SIDE
        MouseButton::Forward => 0x114, // 276 BTN_EXTRA
        MouseButton::Other(n) => n,
    }
}

fn button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "Left",
        MouseButton::Right => "Right",
        MouseButton::Middle => "Middle",
        MouseButton::Back => "Back",
        MouseButton::Forward => "Forward",
        MouseButton::Other(_) => "Other",
    }
}

fn state_str(state: ButtonState) -> &'static str {
    match state {
        ButtonState::Pressed => "pressed",
        ButtonState::Released => "released",
    }
}

/// 鼠标移动：`MOTION x=... y=...`
fn log_cursor_motion(mut reader: MessageReader<CursorMoved>) {
    for ev in reader.read() {
        log_event(format!(
            "MOTION x={:.1} y={:.1}",
            ev.position.x, ev.position.y
        ));
    }
}

/// 鼠标点击：`BUTTON button=<evdev 号> name=<按钮名> state=<pressed|released>`
fn log_mouse_button(mut reader: MessageReader<MouseButtonInput>) {
    for ev in reader.read() {
        log_event(format!(
            "BUTTON button={} name={} state={}",
            button_code(ev.button),
            button_name(ev.button),
            state_str(ev.state)
        ));
    }
}

/// 鼠标滚轮：`SCROLL delta=(x, y) unit=<line|pixel>`
fn log_mouse_wheel(mut reader: MessageReader<MouseWheel>) {
    for ev in reader.read() {
        let unit = match ev.unit {
            MouseScrollUnit::Line => "line",
            MouseScrollUnit::Pixel => "pixel",
        };
        log_event(format!(
            "SCROLL delta=({:.1}, {:.1}) unit={}",
            ev.x, ev.y, unit
        ));
    }
}

/// 键盘按下/释放：`KEY key=<keycode 数值> key_name=<名字> state=<pressed|released>`
///
/// KeyCode 是 `#[repr(u32)]` 枚举，判别值即 bevy/winit 的 keycode 数值；
/// 因含 fieldful 变体无法直接 `as u32`，用 `keycode::key_code_value` 映射。
fn log_keyboard(mut reader: MessageReader<KeyboardInput>) {
    for ev in reader.read() {
        let code = keycode::key_code_value(ev.key_code);
        log_event(format!(
            "KEY key={} key_name={:?} state={}",
            code,
            ev.key_code,
            state_str(ev.state)
        ));
    }
}

/// 窗口聚焦/失焦：`FOCUSED` / `UNFOCUSED`
fn log_window_focus(mut reader: MessageReader<WindowFocused>) {
    for ev in reader.read() {
        if ev.focused {
            log_event("FOCUSED".to_string());
        } else {
            log_event("UNFOCUSED".to_string());
        }
    }
}

/// 窗口尺寸变化：`RESIZED w=... h=...`
fn log_window_resized(mut reader: MessageReader<WindowResized>) {
    for ev in reader.read() {
        log_event(format!(
            "RESIZED w={} h={}",
            ev.width as u32, ev.height as u32
        ));
    }
}

fn main() {
    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "bevy-input-client".to_string(),
                ..default()
            }),
            ..default()
        }))
        // 给窗口一个背景色，便于确认渲染管线正常工作。
        .insert_resource(ClearColor(Color::srgb(0.07, 0.08, 0.14)))
        .add_systems(
            Update,
            (
                log_cursor_motion,
                log_mouse_button,
                log_mouse_wheel,
                log_keyboard,
                log_window_focus,
                log_window_resized,
            ),
        )
        .run();
}
