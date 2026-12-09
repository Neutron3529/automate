//! input.rs —— 注入合成（见 DESIGN.md 3.2 / 7.3）。
//!
//! 合成 `wl_pointer` / `wl_keyboard` 事件并直发 proxied app 自己的输入对象。
//! 事件走 app 的连接（不经过 KWin 焦点路由），所以即使主人在别的窗口干活，
//! agent 也能在 app 里点击/打字。
//!
//! 机制参考 agent-seat-linux 的 seat/input.rs，自研实现；键码映射用内置
//! evdev 最小表（不依赖 xkbcommon，保持复用边界干净）。
//!
//! 坐标语义：surface-local（DESIGN.md 6）。

use std::os::fd::RawFd;

use smallvec::SmallVec;
use wayland_backend::protocol::Argument;
use wayland_backend::server::ObjectId as SId;

use super::conn::Conn;
use super::types::KeyCombo;

// wl_pointer 事件 opcode。
const PTR_ENTER: u16 = 0;
const PTR_LEAVE: u16 = 1;
const PTR_MOTION: u16 = 2;
const PTR_BUTTON: u16 = 3;
const PTR_AXIS: u16 = 4;
const PTR_FRAME: u16 = 5;
const PTR_AXIS_DISCRETE: u16 = 8;

// wl_keyboard 事件 opcode。
const KBD_ENTER: u16 = 1;
const KBD_LEAVE: u16 = 2;
const KBD_KEY: u16 = 3;

// Linux input-event 按钮码（Phase 3+ 集成层暴露；当前 crate 内未引用）。
#[allow(dead_code)]
pub const BTN_LEFT: u32 = 0x110;
#[allow(dead_code)]
pub const BTN_RIGHT: u32 = 0x111;
#[allow(dead_code)]
pub const BTN_MIDDLE: u32 = 0x112;

// wl_keyboard 键状态。
const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

/// 逻辑坐标 -> wl 定点数（24.8）。
fn to_fixed(v: f64) -> i32 {
    (v * 256.0).round() as i32
}

fn now_ms() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u32)
        .unwrap_or(0)
}

/// 发送单个事件给 app。假定调用方已持 conn 锁。
///
/// 注意：`server_handle.send_event` 固定要求 `Argument<SId, RawFd>`；本文件
/// 注入的事件参数全是 Uint/Fixed/Object/Array（无 fd），所以用 RawFd 占位。
fn send(
    conn: &Conn,
    sender: &SId,
    opcode: u16,
    args: SmallVec<[Argument<SId, RawFd>; 4]>,
) -> Result<(), String> {
    let msg = wayland_backend::protocol::Message {
        sender_id: sender.clone(),
        opcode,
        args,
    };
    conn.server_handle
        .send_event(msg)
        .map_err(|error| format!("could not deliver input event opcode {opcode}: {error}"))
}

fn next_serial(conn: &mut Conn) -> u32 {
    let s = conn.next_serial;
    conn.next_serial = conn.next_serial.wrapping_add(1);
    s
}

/// 选注入目标 surface：键盘聚焦的 surface 优先，否则最近 commit 最多的。
fn target_surface(conn: &Conn) -> Option<SId> {
    if let Some(s) = conn.focused_surface.clone() {
        return Some(s);
    }
    conn.surfaces
        .iter()
        .max_by_key(|(_, st)| st.commit_count)
        .map(|(id, _)| id.clone())
}

/// 确保注入指针聚焦在 surface 上（发 leave/enter）。
fn ensure_pointer_focus(conn: &mut Conn, surface: &SId, x: f64, y: f64) -> Result<(), String> {
    let pointer = conn
        .pointer_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    if conn.pointer_focus.as_ref() == Some(surface) {
        return Ok(());
    }
    // 离开上一个 surface（如果有）。
    if let Some(prev) = conn.pointer_focus.clone() {
        let serial = next_serial(conn);
        let mut args = SmallVec::new();
        args.push(Argument::Uint(serial));
        args.push(Argument::Object(prev));
        send(conn, &pointer, PTR_LEAVE, args)?;
        send(conn, &pointer, PTR_FRAME, SmallVec::new())?;
    }
    // 进入新 surface，坐标 (x, y)。
    let serial = next_serial(conn);
    let mut args = SmallVec::new();
    args.push(Argument::Uint(serial));
    args.push(Argument::Object(surface.clone()));
    args.push(Argument::Fixed(to_fixed(x)));
    args.push(Argument::Fixed(to_fixed(y)));
    send(conn, &pointer, PTR_ENTER, args)?;
    send(conn, &pointer, PTR_FRAME, SmallVec::new())?;
    conn.pointer_focus = Some(surface.clone());
    Ok(())
}

/// 确保合成键盘事件路由到最近点击的 surface（而非在多个 surface 间猜）。
fn ensure_keyboard_focus(conn: &mut Conn, surface: &SId) -> Result<(), String> {
    let keyboard = conn
        .keyboard_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
    if conn.keyboard_focus.as_ref() == Some(surface) {
        return Ok(());
    }
    if let Some(previous) = conn.keyboard_focus.clone() {
        let mut leave = SmallVec::new();
        leave.push(Argument::Uint(next_serial(conn)));
        leave.push(Argument::Object(previous));
        send(conn, &keyboard, KBD_LEAVE, leave)?;
    }
    let mut enter = SmallVec::new();
    enter.push(Argument::Uint(next_serial(conn)));
    enter.push(Argument::Object(surface.clone()));
    enter.push(Argument::Array(Box::<Vec<u8>>::default()));
    send(conn, &keyboard, KBD_ENTER, enter)?;
    conn.keyboard_focus = Some(surface.clone());
    Ok(())
}

/// 在 surface-local (x, y) 点击。button 是 Linux input 码，count 是点击次数。
pub(crate) fn inject_click(
    conn: &mut Conn,
    x: f64,
    y: f64,
    button: u32,
    count: u32,
) -> Result<(), String> {
    let surface =
        target_surface(conn).ok_or_else(|| "the app has no surface to click in yet".to_string())?;
    let pointer = conn
        .pointer_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    if std::env::var("AUTOMATE_PROXY_DEBUG").is_ok() {
        eprintln!(
            "automate proxy: inject_click surface={surface:?} pointer={pointer:?} x={x} y={y}"
        );
    }

    ensure_pointer_focus(conn, &surface, x, y)?;
    // 真实 compositor 会把后续按键路由到被点击的 surface；同步私 seat 的焦点。
    conn.focused_surface = Some(surface.clone());

    // 先移动到点（防止焦点已在别处）。
    let mut motion = SmallVec::new();
    motion.push(Argument::Uint(now_ms()));
    motion.push(Argument::Fixed(to_fixed(x)));
    motion.push(Argument::Fixed(to_fixed(y)));
    send(conn, &pointer, PTR_MOTION, motion)?;
    send(conn, &pointer, PTR_FRAME, SmallVec::new())?;

    for _ in 0..count.max(1) {
        let serial = next_serial(conn);
        let t = now_ms();
        let mut press = SmallVec::new();
        press.push(Argument::Uint(serial));
        press.push(Argument::Uint(t));
        press.push(Argument::Uint(button));
        press.push(Argument::Uint(KEY_PRESSED));
        send(conn, &pointer, PTR_BUTTON, press)?;
        send(conn, &pointer, PTR_FRAME, SmallVec::new())?;

        // 短暂按住，让 toolkit 认成真实点击。
        std::thread::sleep(std::time::Duration::from_millis(45));

        let serial = next_serial(conn);
        let t = now_ms();
        let mut release = SmallVec::new();
        release.push(Argument::Uint(serial));
        release.push(Argument::Uint(t));
        release.push(Argument::Uint(button));
        release.push(Argument::Uint(KEY_RELEASED));
        send(conn, &pointer, PTR_BUTTON, release)?;
        send(conn, &pointer, PTR_FRAME, SmallVec::new())?;

        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    Ok(())
}

/// 注入指针移动（surface-local）。
pub(crate) fn inject_motion(conn: &mut Conn, x: f64, y: f64) -> Result<(), String> {
    let surface =
        target_surface(conn).ok_or_else(|| "the app has no surface to move in".to_string())?;
    let pointer = conn
        .pointer_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    ensure_pointer_focus(conn, &surface, x, y)?;
    let mut motion = SmallVec::new();
    motion.push(Argument::Uint(now_ms()));
    motion.push(Argument::Fixed(to_fixed(x)));
    motion.push(Argument::Fixed(to_fixed(y)));
    send(conn, &pointer, PTR_MOTION, motion)?;
    send(conn, &pointer, PTR_FRAME, SmallVec::new())?;
    Ok(())
}

/// 注入按钮按下/抬起（surface-local 坐标）。
pub(crate) fn inject_button(
    conn: &mut Conn,
    x: f64,
    y: f64,
    button: u32,
    pressed: bool,
) -> Result<(), String> {
    let surface =
        target_surface(conn).ok_or_else(|| "the app has no surface to click in yet".to_string())?;
    let pointer = conn
        .pointer_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    ensure_pointer_focus(conn, &surface, x, y)?;
    let mut ev = SmallVec::new();
    ev.push(Argument::Uint(next_serial(conn)));
    ev.push(Argument::Uint(now_ms()));
    ev.push(Argument::Uint(button));
    ev.push(Argument::Uint(if pressed { KEY_PRESSED } else { KEY_RELEASED }));
    send(conn, &pointer, PTR_BUTTON, ev)?;
    send(conn, &pointer, PTR_FRAME, SmallVec::new())?;
    Ok(())
}

/// 注入滚动（离散格数；正 = 右/下）。
pub(crate) fn inject_scroll(conn: &mut Conn, dx: i32, dy: i32) -> Result<(), String> {
    let surface =
        target_surface(conn).ok_or_else(|| "the app has no surface to scroll in yet".to_string())?;
    let pointer = conn
        .pointer_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    ensure_pointer_focus(conn, &surface, 0.0, 0.0)?;
    let t = now_ms();
    if dy != 0 {
        // axis 值：一格 = 10.0（wl_pointer axis 单位）。
        let mut axis = SmallVec::new();
        axis.push(Argument::Uint(t));
        axis.push(Argument::Uint(0)); // 0 = vertical
        axis.push(Argument::Fixed(to_fixed(f64::from(dy) * 10.0)));
        send(conn, &pointer, PTR_AXIS, axis)?;
        let mut disc = SmallVec::new();
        disc.push(Argument::Uint(0)); // vertical
        disc.push(Argument::Int(dy));
        send(conn, &pointer, PTR_AXIS_DISCRETE, disc)?;
    }
    if dx != 0 {
        let mut axis = SmallVec::new();
        axis.push(Argument::Uint(t));
        axis.push(Argument::Uint(1)); // 1 = horizontal
        axis.push(Argument::Fixed(to_fixed(f64::from(dx) * 10.0)));
        send(conn, &pointer, PTR_AXIS, axis)?;
        let mut disc = SmallVec::new();
        disc.push(Argument::Uint(1)); // horizontal
        disc.push(Argument::Int(dx));
        send(conn, &pointer, PTR_AXIS_DISCRETE, disc)?;
    }
    send(conn, &pointer, PTR_FRAME, SmallVec::new())?;
    Ok(())
}

// ------------------------------------------------------------------
// 键码映射（内置 evdev 最小表；不依赖 xkbcommon）
// ------------------------------------------------------------------

/// 键名/字符 -> evdev keycode（Linux input-event-codes.h）。
fn keycode_for_key(name: &str) -> Option<u32> {
    let name = name.trim();
    // 单字符：字母/数字/常用符号。
    if name.len() == 1 {
        let ch = name.chars().next().unwrap();
        let code = match ch {
            'a'..='z' => 30 + (ch as u32 - 'a' as u32), // a=30..z=50 区间
            '0'..='9' => 2 + (ch as u32 - '0' as u32),  // 1=2..0=11
            '-' => 12,
            '=' => 13,
            '[' => 26,
            ']' => 27,
            '\\' => 43,
            ';' => 39,
            '\'' => 40,
            '`' => 41,
            ',' => 51,
            '.' => 52,
            '/' => 53,
            ' ' => 57,
            _ => return None,
        };
        return Some(code);
    }
    // 特殊键名。
    match name.to_ascii_lowercase().as_str() {
        "escape" | "esc" => Some(1),
        "backspace" => Some(14),
        "tab" => Some(15),
        "enter" | "return" => Some(28),
        "space" => Some(57),
        "up" => Some(103),
        "down" => Some(108),
        "left" => Some(105),
        "right" => Some(106),
        "home" => Some(102),
        "end" => Some(107),
        "pageup" => Some(104),
        "pagedown" => Some(109),
        "insert" => Some(110),
        "delete" | "del" => Some(111),
        "f1" => Some(59),
        "f2" => Some(60),
        "f3" => Some(61),
        "f4" => Some(62),
        "f5" => Some(63),
        "f6" => Some(64),
        "f7" => Some(65),
        "f8" => Some(66),
        "f9" => Some(67),
        "f10" => Some(68),
        "f11" => Some(87),
        "f12" => Some(88),
        _ => None,
    }
}

/// 修饰键名 -> evdev keycode（Phase 3+ 组合键注入用；当前未引用）。
#[allow(dead_code)]
fn modifier_keycode(name: &str) -> Option<u32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "shift" => Some(42),
        "ctrl" | "control" => Some(29),
        "alt" | "option" => Some(56),
        "super" | "cmd" | "command" | "meta" => Some(125),
        _ => None,
    }
}

/// 按下/抬起单个按键（evdev keycode）。
fn send_key(conn: &mut Conn, keycode: u32, pressed: bool) -> Result<(), String> {
    let keyboard = conn
        .keyboard_obj
        .clone()
        .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
    let surface = target_surface(conn)
        .ok_or_else(|| "the app has no surface to receive keyboard input".to_string())?;
    ensure_keyboard_focus(conn, &surface)?;
    let mut args = SmallVec::new();
    args.push(Argument::Uint(next_serial(conn)));
    args.push(Argument::Uint(now_ms()));
    args.push(Argument::Uint(keycode));
    args.push(Argument::Uint(if pressed { KEY_PRESSED } else { KEY_RELEASED }));
    send(conn, &keyboard, KBD_KEY, args)
}

/// 按下/抬起 KeyCombo（修饰键事件由 Phase 3 的 wl_keyboard.modifiers 补全）。
pub(crate) fn inject_key(conn: &mut Conn, combo: &KeyCombo, pressed: bool) -> Result<(), String> {
    let keycode = keycode_for_key(&combo.key)
        .ok_or_else(|| format!("unknown key '{}'", combo.key))?;
    send_key(conn, keycode, pressed)
}

/// 注入文本：逐字符合成按键（特殊键走专用 keycode）。
pub(crate) fn inject_text(conn: &mut Conn, text: &str) -> Result<(), String> {
    for ch in text.chars() {
        let keycode = match ch {
            '\n' => 28,      // enter
            '\t' => 15,      // tab
            '\u{08}' => 14,  // backspace
            '\u{1b}' => 1,   // escape
            _ => {
                let name = ch.to_string();
                keycode_for_key(&name).ok_or_else(|| {
                    format!("character '{ch}' has no keycode in the built-in evdev table")
                })?
            }
        };
        send_key(conn, keycode, true)?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        send_key(conn, keycode, false)?;
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Ok(())
}

/// 转发线程 drain 注入动作（DESIGN.md 3.2 / 4）。
///
/// 错误不 panic：注入失败（app 未 bind 输入对象 / 连接断开）打印警告，
/// 由调用方（record / control 层）决定是否重试。
pub(crate) fn execute_action(conn: &mut Conn, action: super::conn::Action) {
    if std::env::var("AUTOMATE_PROXY_DEBUG").is_ok() {
        eprintln!("automate proxy: drain action: {action:?}");
        eprintln!(
            "automate proxy: state pointer={:?} keyboard={:?} surfaces={} focused={:?}",
            conn.pointer_obj,
            conn.keyboard_obj,
            conn.surfaces.len(),
            conn.focused_surface,
        );
    }
    let result = match action {
        super::conn::Action::Motion { x, y } => inject_motion(conn, x, y),
        super::conn::Action::Button { x, y, btn, pressed } => inject_button(conn, x, y, btn, pressed),
        super::conn::Action::Click { x, y, btn, count } => inject_click(conn, x, y, btn, count),
        super::conn::Action::Key { combo, pressed } => inject_key(conn, &combo, pressed),
        super::conn::Action::Text(text) => inject_text(conn, &text),
        super::conn::Action::Scroll { dx, dy } => inject_scroll(conn, dx, dy),
    };
    if let Err(e) = result {
        eprintln!("automate proxy: inject action failed: {e}");
    }
}