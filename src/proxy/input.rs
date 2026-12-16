// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! input.rs —— 注入合成（见 DESIGN.md 3.2 / 7.3）。
//!
//! 合成 `wl_pointer` / `wl_keyboard` / `zwp_text_input_v3` 事件并直发
//! proxied app 自己的输入对象。事件走 app 的连接（不经过 KWin 焦点路由），
//! 所以即使主人在别的窗口干活，agent 也能在 app 里点击/打字。
//!
//! 机制参考 agent-seat-linux 的 seat/input.rs，自研实现；键码映射用内置
//! evdev 最小表 + text-input-v3 协议（任意 Unicode）双路径。
//!
//! 非阻塞时序调度（DESIGN.md 4）：注入动作展开成带时间戳的步骤序列
//! （`InjectStep`），转发线程每轮 poll 后执行到期步骤；hold 等待由时间戳
//! 控制而非 sleep，转发线程在 hold 期间继续处理 frame callback / app 请求。
//!
//! 坐标语义：surface-local（DESIGN.md 6）。
//!
//! 自写实现（主人裁定 2026-12-11）：事件经自写 wire 层编码（wire.rs 的
//! Message/Argument）直发 app socket（conn.rs 的 write_app），不再依赖
//! wayland-backend / smallvec。

use std::rc::Rc;
use std::time::{Duration, Instant};

use super::bookkeeping::Action;
use super::conn::Conn;
use super::types::{KeyCombo, ModMask};
use super::wire::{Argument, Message};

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
const KBD_MODIFIERS: u16 = 4;

// zwp_text_input_v3 事件 opcode。
const TI_COMMIT_STRING: u16 = 3;
const TI_DONE: u16 = 5;

// Linux input-event 按钮码（Phase 3+ 集成层暴露；当前 crate 内未引用）。
#[allow(dead_code)]
pub const BTN_LEFT: u32 = 0x110;
#[allow(dead_code)]
pub const BTN_RIGHT: u32 = 0x111;
#[allow(dead_code)]
pub const BTN_MIDDLE: u32 = 0x112;

// Linux input-event 键码（input-event-codes.h 权威值）。
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTALT: u32 = 100;

// wl_keyboard 键状态。
const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

// 注入时序常量（agent-seat 同款手感）。
const CLICK_HOLD_MS: u64 = 45;
const CLICK_GAP_MS: u64 = 30;
const TEXT_KEY_GAP_MS: u64 = 20;
const TEXT_CHAR_GAP_MS: u64 = 25;

// 滚动步长（wl_pointer axis 单位：一格 = 10.0）。
const SCROLL_AXIS_STEP: f64 = 10.0;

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

/// 发送单个事件给 app（自写 wire 层，经 conn.write_app 直发 app socket）。
///
/// 注入的事件参数全是 Uint/Fixed/Object/Array/Str（无 fd），无 SCM_RIGHTS。
fn send(conn: &mut Conn, sender: u32, opcode: u16, args: Vec<Argument>) -> Result<(), String> {
    let msg = Message::new(sender, opcode, args);
    let result = conn.write_app(&msg, &[]);
    if super::proxy_debug_enabled() {
        match &result {
            Ok(()) => eprintln!("automate proxy: [send] opcode={opcode} ok"),
            Err(e) => eprintln!("automate proxy: [send] opcode={opcode} FAIL: {e}"),
        }
    }
    result.map_err(|error| format!("could not deliver input event opcode {opcode}: {error}"))
}

fn next_serial(conn: &mut Conn) -> u32 {
    let s = conn.next_serial;
    conn.next_serial = conn.next_serial.wrapping_add(1);
    s
}

/// unfocus 时释放 Alt 修饰键（主人裁定 2026-12-15）：wine 侧 Alt 键 stuck
/// 是 wine 内部状态（alt+tab 切窗口等场景下 Alt 的 release 事件丢失，wine
/// 认为 Alt 一直按下，导致后续注入的按键被当成 Alt 组合键 WM_SYSCHAR，
/// 游戏不响应）。unfocus 被过滤（不转发给 app）时，发送 Alt 左/右的
/// release 事件给 app，清除 wine 侧的 stuck 状态。
///
/// **不发送 Tab release**（主人裁定 2026-12-15）：alt+tab 切窗口时 KWin 的
/// 窗口切换器拦截 Tab 的 key 事件（只发 AltLeft press，不发 Tab press），
/// app 侧 Tab 没有 press；若发送 Tab release 会造成 app 按键状态不平衡
/// （bevy client 实测：Tab 0 press + N release）。只 release Alt 左右即可。
///
/// keycode（linux input event / input-event-codes.h）：
/// - KEY_LEFTALT = 56
/// - KEY_RIGHTALT = 100
///
/// 只在 app 已创建 wl_keyboard 时发送（keyboard_obj 存在）；无 keyboard 时
/// 静默跳过（best-effort，不阻断 unfocus 过滤流程）。
///
/// **注入目标用 last_keyboard_object**（主人裁定 2026-12-15）：代理转发键盘
/// 事件时记录的最近活动键盘 object，而不是固定的 keyboard_obj——解决多 app
/// 连接（zenity + 游戏）场景下 keyboard_obj 绑错（绑到 zenity 的 wl_keyboard
/// 而非游戏的）导致 release 到达不了游戏的问题。last_keyboard_object 不存在
/// 时回退 keyboard_obj，都没有则日志报错（best-effort，不阻断 unfocus 过滤）。
pub(crate) fn release_unfocus_modifiers(conn: &mut Conn) {
    // 优先用 last_keyboard_object（最近活动的键盘 object），回退 keyboard_obj。
    let target = match conn.last_keyboard_object.or(conn.keyboard_obj) {
        Some(obj) => obj,
        None => {
            // 最近活动键盘 object 不存在，日志报错（主人裁定 2026-12-15）。
            eprintln!(
                "automate proxy: [unfocus-release] last_keyboard_object=None keyboard_obj=None, \
                 no active keyboard object to release Alt to (skip)"
            );
            return;
        }
    };
    // Alt 左（56）/ Alt 右（100）的 release 事件（KEY_RELEASED=0）。
    // 不含 Tab：KWin 窗口切换器拦截 Tab key 事件，app 侧 Tab 无 press，
    // 发 Tab release 会造成按键状态不平衡（主人裁定 2026-12-15）。
    for keycode in [KEY_LEFTALT, KEY_RIGHTALT] {
        let mut args = Vec::new();
        args.push(Argument::Uint(next_serial(conn)));
        args.push(Argument::Uint(now_ms()));
        args.push(Argument::Uint(keycode));
        args.push(Argument::Uint(KEY_RELEASED));
        if let Err(e) = send(conn, target, KBD_KEY, args) {
            if super::proxy_debug_enabled() {
                eprintln!("automate proxy: [unfocus-release] keycode={keycode} target={target} failed: {e}");
            }
        } else if super::proxy_debug_enabled() {
            eprintln!("automate proxy: [unfocus-release] keycode={keycode} target={target} released");
        }
    }
}

/// 选注入目标 surface：键盘聚焦的 surface 优先，否则最近 commit 最多的。
fn target_surface(conn: &Conn) -> Option<u32> {
    if let Some(s) = conn.focus.focused_surface {
        return Some(s);
    }
    conn.surfaces
        .iter()
        .max_by_key(|(_, st)| st.commit_count)
        .map(|(id, _)| *id)
}

/// 确保注入指针聚焦在 surface 上（发 leave/enter + frame）。
fn ensure_pointer_focus(conn: &mut Conn, surface: u32, x: f64, y: f64) -> Result<(), String> {
    let pointer = conn
        .pointer_obj
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    if conn.focus.pointer_focus == Some(surface) {
        return Ok(());
    }
    // 离开上一个 surface（如果有）。
    if let Some(prev) = conn.focus.pointer_focus {
        let serial = next_serial(conn);
        let mut args = Vec::new();
        args.push(Argument::Uint(serial));
        args.push(Argument::Object(prev));
        send(conn, pointer, PTR_LEAVE, args)?;
        send(conn, pointer, PTR_FRAME, Vec::new())?;
    }
    // 进入新 surface，坐标 (x, y)。
    let serial = next_serial(conn);
    let mut args = Vec::new();
    args.push(Argument::Uint(serial));
    args.push(Argument::Object(surface));
    args.push(Argument::Fixed(to_fixed(x)));
    args.push(Argument::Fixed(to_fixed(y)));
    send(conn, pointer, PTR_ENTER, args)?;
    send(conn, pointer, PTR_FRAME, Vec::new())?;
    conn.focus.pointer_focus = Some(surface);
    Ok(())
}

/// 确保合成键盘事件路由到最近点击的 surface（而非在多个 surface 间猜）。
fn ensure_keyboard_focus(conn: &mut Conn, surface: u32) -> Result<(), String> {
    let keyboard = conn
        .keyboard_obj
        .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
    if conn.focus.keyboard_focus == Some(surface) {
        return Ok(());
    }
    if let Some(previous) = conn.focus.keyboard_focus {
        let mut leave = Vec::new();
        leave.push(Argument::Uint(next_serial(conn)));
        leave.push(Argument::Object(previous));
        send(conn, keyboard, KBD_LEAVE, leave)?;
    }
    let mut enter = Vec::new();
    enter.push(Argument::Uint(next_serial(conn)));
    enter.push(Argument::Object(surface));
    // wl_keyboard.enter(serial, surface, keys)：keys 数组为空。
    enter.push(Argument::Array(Rc::from(Vec::<u8>::new())));
    send(conn, keyboard, KBD_ENTER, enter)?;
    conn.focus.keyboard_focus = Some(surface);
    Ok(())
}

/// 合成失活（leave）：从聚焦 surface 发 pointer.leave + keyboard.leave + frame，
/// 清 focus 跟踪（rec 架构重构阶段 3 聚焦控制：主动失活窗口）。
///
/// 只发「当前实际聚焦」的 leave（pointer_focus/keyboard_focus == surface 才发）：
/// 失活一个未聚焦的 surface 没有 leave 可发（app 视角本来就没聚焦），直接清
/// 综合聚焦状态即可（无事件、无副作用）。
fn ensure_unfocus(conn: &mut Conn, surface: u32) -> Result<(), String> {
    let pointer = conn
        .pointer_obj
        .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
    let keyboard = conn
        .keyboard_obj
        .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
    if conn.focus.pointer_focus == Some(surface) {
        let mut leave = Vec::new();
        leave.push(Argument::Uint(next_serial(conn)));
        leave.push(Argument::Object(surface));
        send(conn, pointer, PTR_LEAVE, leave)?;
    }
    if conn.focus.keyboard_focus == Some(surface) {
        let mut leave = Vec::new();
        leave.push(Argument::Uint(next_serial(conn)));
        leave.push(Argument::Object(surface));
        send(conn, keyboard, KBD_LEAVE, leave)?;
    }
    send(conn, pointer, PTR_FRAME, Vec::new())?;
    conn.focus.clear_surface(surface);
    Ok(())
}

/// 聚焦动作目标解析（纯逻辑，供单元测试）：显式 surface 优先；缺省时
/// focused=true 用当前最佳 surface（target_surface 语义），focused=false 用
/// 当前聚焦 surface（focused_surface，无聚焦回退最佳 surface）。
fn focus_action_target(conn: &Conn, surface: Option<u32>, focused: bool) -> Option<u32> {
    match surface {
        Some(s) => Some(s),
        None => {
            if focused {
                target_surface(conn)
            } else {
                conn.focus.focused_surface.or_else(|| target_surface(conn))
            }
        }
    }
}

// ------------------------------------------------------------------
// 键码映射（内置 evdev 最小表；不依赖 xkbcommon）
// ------------------------------------------------------------------

/// 键名/字符 -> evdev keycode（Linux input-event-codes.h 权威值）。
///
/// 注意：字母 keycode **不连续**（QWERTY 三行分布），不能用 `30+(ch-'a')`
/// 线性算（那会让 b 算成 31=KEY_S、z 算成 55=KEY_KPASTERISK，录 z 回放打 *）。
/// 权威值来源：input-event-codes.h / agent-2 recording.rs 的 KEYCODE_TO_KEY 表。
pub fn keycode_for_key(name: &str) -> Option<u32> {
    let name = name.trim();
    // 单字符：字母/数字/常用符号。
    if name.len() == 1 {
        let ch = name.chars().next().unwrap();
        let code = match ch {
            // 字母：evdev 权威 keycode（三行分布，不连续）。
            'a' => 30,
            's' => 31,
            'd' => 32,
            'f' => 33,
            'g' => 34,
            'h' => 35,
            'j' => 36,
            'k' => 37,
            'l' => 38,
            'q' => 16,
            'w' => 17,
            'e' => 18,
            'r' => 19,
            't' => 20,
            'y' => 21,
            'u' => 22,
            'i' => 23,
            'o' => 24,
            'p' => 25,
            'z' => 44,
            'x' => 45,
            'c' => 46,
            'v' => 47,
            'b' => 48,
            'n' => 49,
            'm' => 50,
            // 数字：KEY_1..KEY_9 = 2..10，KEY_0 = 11（'0' 不在连续段，特判）。
            '1'..='9' => 1 + (ch as u32 - '0' as u32),
            '0' => 11,
            // 符号（已核对 input-event-codes.h）。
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
        // 修饰键（主人裁定 2026-12-15：Alt stuck 排查需要直接发送 Alt 键）。
        "alt" | "alt_l" | "alt_left" => Some(KEY_LEFTALT), // KEY_LEFTALT
        "alt_r" | "alt_right" => Some(KEY_RIGHTALT),       // KEY_RIGHTALT
        "altgr" | "alt_gr" => Some(KEY_RIGHTALT),          // KEY_RIGHTALT（ISO 布局；108 是 KEY_DOWN，此前误写）
        "shift" | "shift_l" | "shift_left" => Some(super::consts::KEY_LEFTSHIFT),  // KEY_LEFTSHIFT
        "shift_r" | "shift_right" => Some(54),            // KEY_RIGHTSHIFT
        "ctrl" | "ctrl_l" | "ctrl_left" => Some(super::consts::KEY_LEFTCTRL),     // KEY_LEFTCTRL
        "ctrl_r" | "ctrl_right" => Some(97),              // KEY_RIGHTCTRL
        "super" | "meta" | "super_l" | "super_left" => Some(super::consts::KEY_LEFTMETA),  // KEY_LEFTMETA
        "super_r" | "meta_r" | "super_right" | "meta_right" => Some(126), // KEY_RIGHTMETA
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

/// 修饰键位 -> evdev keycode。
fn modifier_bit_keycode(bit: ModMask) -> Option<u32> {
    if bit == ModMask::SHIFT {
        Some(super::consts::KEY_LEFTSHIFT)
    } else if bit == ModMask::CTRL {
        Some(super::consts::KEY_LEFTCTRL)
    } else if bit == ModMask::ALT {
        Some(KEY_LEFTALT)
    } else if bit == ModMask::SUPER {
        Some(super::consts::KEY_LEFTMETA)
    } else {
        None
    }
}

// ------------------------------------------------------------------
// 注入时序步骤（非阻塞调度）
// ------------------------------------------------------------------

/// 注入时序步骤：转发线程按时间戳调度发出，hold 等待不阻塞转发。
#[derive(Debug, PartialEq)]
pub(crate) enum InjectStep {
    /// 确保指针聚焦到目标 surface（enter/leave + frame），并记录焦点。
    PointerFocus { x: f64, y: f64 },
    /// 指针移动 + frame。
    Motion { x: f64, y: f64 },
    /// 按钮按下/抬起 + frame。
    Button { btn: u32, pressed: bool },
    /// 单独 frame 事件。
    Frame,
    /// 按键（evdev keycode）。
    Key { keycode: u32, pressed: bool },
    /// wl_keyboard.modifiers 事件（mods_depressed 更新 + 发送）。
    Modifiers { mods_depressed: u32 },
    /// 滚动（离散格数）。
    Scroll { dx: i32, dy: i32 },
    /// zwp_text_input_v3 commit_string（任意 Unicode 文本）。
    CommitString { text: String },
    /// zwp_text_input_v3 done（结束一次文本提交）。
    Done,
}

/// 入队一个带时间戳的步骤。
fn push_step(conn: &mut Conn, when: Instant, step: InjectStep) {
    conn.pending_steps.push_back((when, step));
}

/// 转发线程 drain：执行所有到期步骤（`when <= now`），未到期留到下一轮。
///
/// poll 循环本身是事件驱动（200ms 超时），hold 期间转发线程继续处理
/// frame callback / app 请求，不被 sleep 卡住（DESIGN.md 4）。
pub(crate) fn drain_steps(conn: &mut Conn, now: Instant) {
    while let Some((when, _)) = conn.pending_steps.front() {
        if *when > now {
            break;
        }
        let (_, step) = conn.pending_steps.pop_front().expect("front checked");
        if let Err(e) = execute_step(conn, step) {
            eprintln!("automate proxy: inject step failed: {e}");
        }
    }
}

/// 执行单个注入步骤（无 sleep；失败返回 Err，由 drain_steps 打印警告）。
fn execute_step(conn: &mut Conn, step: InjectStep) -> Result<(), String> {
    match step {
        InjectStep::PointerFocus { x, y } => {
            let surface = target_surface(conn);
            match surface {
                Some(surface) => {
                    ensure_pointer_focus(conn, surface, x, y)?;
                    // 真实 compositor 会把后续按键路由到被点击的 surface；
                    // 同步私 seat 的焦点。
                    conn.focus.focused_surface = Some(surface);
                    Ok(())
                }
                None => Err("the app has no surface to inject into".to_string()),
            }
        }
        InjectStep::Motion { x, y } => {
            // 鼠标注入目标：优先 last_pointer_object（最近活动的鼠标 object），
            // 回退 pointer_obj（主人裁定 2026-12-15）。
            let pointer = conn
                .last_pointer_object
                .or(conn.pointer_obj)
                .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
            let mut motion = Vec::new();
            motion.push(Argument::Uint(now_ms()));
            motion.push(Argument::Fixed(to_fixed(x)));
            motion.push(Argument::Fixed(to_fixed(y)));
            send(conn, pointer, PTR_MOTION, motion)?;
            send(conn, pointer, PTR_FRAME, Vec::new())
        }
        InjectStep::Button { btn, pressed } => {
            // 鼠标注入目标：优先 last_pointer_object，回退 pointer_obj。
            let pointer = conn
                .last_pointer_object
                .or(conn.pointer_obj)
                .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
            let mut ev = Vec::new();
            ev.push(Argument::Uint(next_serial(conn)));
            ev.push(Argument::Uint(now_ms()));
            ev.push(Argument::Uint(btn));
            ev.push(Argument::Uint(if pressed { KEY_PRESSED } else { KEY_RELEASED }));
            send(conn, pointer, PTR_BUTTON, ev)?;
            send(conn, pointer, PTR_FRAME, Vec::new())
        }
        InjectStep::Frame => {
            // 鼠标注入目标：优先 last_pointer_object，回退 pointer_obj。
            let pointer = conn
                .last_pointer_object
                .or(conn.pointer_obj)
                .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
            send(conn, pointer, PTR_FRAME, Vec::new())
        }
        InjectStep::Key { keycode, pressed } => {
            if super::proxy_debug_enabled() {
                let details: Vec<String> = conn
                    .surfaces
                    .iter()
                    .map(|(id, st)| {
                        let attached = match &st.attached {
                            Some(super::bookkeeping::AttachedFrame::Shm(_)) => "shm",
                            Some(super::bookkeeping::AttachedFrame::Dmabuf(_)) => "dmabuf",
                            None => "none",
                        };
                        format!("{}(commits={},attached={})", id, st.commit_count, attached)
                    })
                    .collect();
                eprintln!(
                    "automate proxy: [inject] Key keycode={keycode} pressed={pressed} \
                     focused_surface={:?} keyboard_focus={:?} keyboard_obj={:?} \
                     surfaces=[{}]",
                    conn.focus.focused_surface,
                    conn.focus.keyboard_focus,
                    conn.keyboard_obj,
                    details.join(", ")
                );
            }
            let surface = target_surface(conn)
                .ok_or_else(|| "the app has no surface to receive keyboard input".to_string())?;
            // X11 路（bridge Xwayland）键盘分发修复（Phase 7 后续根因排查）：
            // Xwayland rootless 模式下 X server 键盘焦点默认 PointerRoot，键盘
            // 事件分发给「指针 sprite 所在窗口」（sprite 更新依赖指针 enter/
            // motion 链路）。glamor 渲染模式下 Xwayland 启动时序导致指针 sprite
            // 停在 root window（RandR layoutChanged 在 root window 创建前被
            // RRTellChanged 跳过，无人处理，详见根因分析报告），X11 注入的按键
            // 事件因此分发到 root 而非 X 客户端窗口（注入断）。注入键盘前先
            // 确保指针 enter 目标 surface：Xwayland pointer_handle_enter 会
            // SetCursorPosition + 更新 sprite 到该窗口，使后续键盘事件分发到
            // X 客户端窗口。best-effort：app 无 wl_pointer 时跳过（纯键盘 app
            // 仍可注入，不阻断键盘事件发送）。
            if let Err(e) = ensure_pointer_focus(conn, surface, 0.0, 0.0) {
                if super::proxy_debug_enabled() {
                    eprintln!("automate proxy: [inject] pointer focus skipped: {e}");
                }
            }
            ensure_keyboard_focus(conn, surface)?;
            // 键盘注入目标：优先 last_keyboard_object（最近活动的键盘 object），
            // 回退 keyboard_obj（主人裁定 2026-12-15）。
            let keyboard = conn
                .last_keyboard_object
                .or(conn.keyboard_obj)
                .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
            let mut args = Vec::new();
            args.push(Argument::Uint(next_serial(conn)));
            args.push(Argument::Uint(now_ms()));
            args.push(Argument::Uint(keycode));
            args.push(Argument::Uint(if pressed { KEY_PRESSED } else { KEY_RELEASED }));
            send(conn, keyboard, KBD_KEY, args)
        }
        InjectStep::Modifiers { mods_depressed } => {
            // 键盘注入目标：优先 last_keyboard_object，回退 keyboard_obj。
            let keyboard = conn
                .last_keyboard_object
                .or(conn.keyboard_obj)
                .ok_or_else(|| "the app has not created a wl_keyboard yet".to_string())?;
            conn.mods_depressed = mods_depressed;
            let mut args = Vec::new();
            args.push(Argument::Uint(next_serial(conn)));
            args.push(Argument::Uint(mods_depressed)); // mods_depressed
            args.push(Argument::Uint(0)); // mods_latched
            args.push(Argument::Uint(0)); // mods_locked
            args.push(Argument::Uint(0)); // group
            send(conn, keyboard, KBD_MODIFIERS, args)
        }
        InjectStep::Scroll { dx, dy } => {
            let surface = target_surface(conn)
                .ok_or_else(|| "the app has no surface to scroll in yet".to_string())?;
            let pointer = conn
                .pointer_obj
                .ok_or_else(|| "the app has not created a wl_pointer yet".to_string())?;
            ensure_pointer_focus(conn, surface, 0.0, 0.0)?;
            let t = now_ms();
            let mut out = Ok(());
            if dy != 0 {
                // axis 值：一格 = 10.0（wl_pointer axis 单位）。
                let mut axis = Vec::new();
                axis.push(Argument::Uint(t));
                axis.push(Argument::Uint(0)); // 0 = vertical
                axis.push(Argument::Fixed(to_fixed(f64::from(dy) * SCROLL_AXIS_STEP)));
                out = send(conn, pointer, PTR_AXIS, axis);
                let mut disc = Vec::new();
                disc.push(Argument::Uint(0)); // vertical
                disc.push(Argument::Int(dy));
                out = out.and_then(|_| send(conn, pointer, PTR_AXIS_DISCRETE, disc));
            }
            if dx != 0 {
                let mut axis = Vec::new();
                axis.push(Argument::Uint(t));
                axis.push(Argument::Uint(1)); // 1 = horizontal
                axis.push(Argument::Fixed(to_fixed(f64::from(dx) * SCROLL_AXIS_STEP)));
                out = out.and_then(|_| send(conn, pointer, PTR_AXIS, axis));
                let mut disc = Vec::new();
                disc.push(Argument::Uint(1)); // horizontal
                disc.push(Argument::Int(dx));
                out = out.and_then(|_| send(conn, pointer, PTR_AXIS_DISCRETE, disc));
            }
            out.and_then(|_| send(conn, pointer, PTR_FRAME, Vec::new()))
        }
        InjectStep::CommitString { text } => {
            let text_input = conn
                .text_input_obj
                .ok_or_else(|| "the app has no text-input object".to_string())?;
            let committed = std::ffi::CString::new(text)
                .map_err(|_| "text input cannot contain a NUL character".to_string())?;
            let mut args = Vec::new();
            args.push(Argument::Str(Some(committed)));
            send(conn, text_input, TI_COMMIT_STRING, args)
        }
        InjectStep::Done => {
            let text_input = conn
                .text_input_obj
                .ok_or_else(|| "the app has no text-input object".to_string())?;
            let serial = conn.text_input_commit_serial;
            let mut args = Vec::new();
            args.push(Argument::Uint(serial));
            send(conn, text_input, TI_DONE, args)
        }
    }
}

// ------------------------------------------------------------------
// 动作展开：Action -> 带时间戳的步骤序列
// ------------------------------------------------------------------

/// 转发线程 drain 注入动作：展开成步骤序列入时序队列（不直接发事件）。
///
/// 错误不 panic：展开失败（键名无法解析等）打印警告，由调用方决定是否重试。
pub(crate) fn execute_action(conn: &mut Conn, action: Action) {
    let now = Instant::now();
    let result = match action {
        Action::Motion { x, y } => {
            push_step(conn, now, InjectStep::PointerFocus { x, y });
            push_step(conn, now, InjectStep::Motion { x, y });
            push_step(conn, now, InjectStep::Frame);
            Ok(())
        }
        Action::Button { x, y, btn, pressed } => {
            push_step(conn, now, InjectStep::PointerFocus { x, y });
            push_step(conn, now, InjectStep::Button { btn, pressed });
            Ok(())
        }
        Action::Click { x, y, btn, count } => {
            // 序列：enter/motion/frame -> [press/frame -> hold -> release/frame -> gap] x count
            push_step(conn, now, InjectStep::PointerFocus { x, y });
            push_step(conn, now, InjectStep::Motion { x, y });
            push_step(conn, now, InjectStep::Frame);
            let mut t = now;
            for _ in 0..count.max(1) {
                push_step(conn, t, InjectStep::Button { btn, pressed: true });
                push_step(conn, t, InjectStep::Frame);
                t += Duration::from_millis(CLICK_HOLD_MS); // hold
                push_step(conn, t, InjectStep::Button { btn, pressed: false });
                push_step(conn, t, InjectStep::Frame);
                t += Duration::from_millis(CLICK_GAP_MS); // 间隔
            }
            Ok(())
        }
        Action::Key { combo, pressed } => {
            // 调试日志（主人 2026-12-15 键盘注入 bug 定位）：Action::Key 被调用 +
            // expand_key_combo 的结果（mods_depressed 当前状态）。
            if super::proxy_debug_enabled() {
                eprintln!(
                    "automate proxy: [action-key] key={:?} pressed={pressed} mods_depressed=0x{:x}",
                    combo.key, conn.mods_depressed
                );
            }
            let r = expand_key_combo(conn, &combo, pressed, now);
            if super::proxy_debug_enabled() {
                match &r {
                    Ok(_) => eprintln!("automate proxy: [action-key] expand ok"),
                    Err(e) => eprintln!("automate proxy: [action-key] expand FAILED: {e}"),
                }
            }
            r
        }
        Action::Text(text) => expand_text(conn, &text, now),
        Action::Scroll { dx, dy } => {
            push_step(conn, now, InjectStep::PointerFocus { x: 0.0, y: 0.0 });
            push_step(conn, now, InjectStep::Scroll { dx, dy });
            Ok(())
        }
        // 聚焦控制（rec 架构重构阶段 3）：合成 enter/leave 修改窗口聚焦状态。
        // 直接执行（无 hold 时序步骤）：聚焦控制要即时生效（回放恢复聚焦等
        // 场景对延迟敏感），enqueue 唤醒后同轮 drain 即执行。
        // 注意：execute_action 返回 ()（错误只打印警告），分支内不能用 `?`
        // ——错误经 match 臂值返回，由外层统一打印。
        Action::Focus { surface, focused } => match focus_action_target(conn, surface, focused) {
            None => Err("the app has no surface to focus".to_string()),
            Some(target) => {
                let result = if focused {
                    // 聚焦：合成 pointer+keyboard enter（指针坐标 0,0，聚焦
                    // 命令不关心指针位置）。
                    ensure_pointer_focus(conn, target, 0.0, 0.0)
                        .and_then(|_| ensure_keyboard_focus(conn, target))
                } else {
                    // 失活：合成 pointer+keyboard leave（仅当前实际聚焦的）。
                    ensure_unfocus(conn, target)
                };
                match result {
                    Ok(()) => {
                        if focused {
                            // 综合聚焦状态更新（同 InjectStep::PointerFocus 语义）。
                            conn.focus.focused_surface = Some(target);
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
        },
    };
    if let Err(e) = result {
        eprintln!("automate proxy: inject action failed: {e}");
    }
}

/// 组合键步骤序列（纯逻辑，供单元测试）：按下/抬起修饰键（含 modifiers 事件）
/// + 主键。返回 (相对 now 的毫秒偏移, 步骤) 序列。
///
/// `mods0` 是调用时的 conn.mods_depressed 历史值：modifiers 步骤携带的
/// mods_depressed 从它累计（press 置位 / release 清位），execute_step 执行时
/// 写回 conn，保证跨组合键的修饰状态连续。
///
/// 按下序列：每个修饰位（SHIFT/CTRL/ALT/SUPER 序）key(pressed) + modifiers -> 主键。
/// 抬起序列：主键(released) -> 每个修饰位逆序 key(released) + modifiers。
fn combo_steps(combo: &KeyCombo, pressed: bool, mods0: u32) -> Result<Vec<(u64, InjectStep)>, String> {
    let main_keycode = keycode_for_key(&combo.key)
        .ok_or_else(|| format!("unknown key '{}'", combo.key))?;
    let bits = [ModMask::SHIFT, ModMask::CTRL, ModMask::ALT, ModMask::SUPER];
    let mut out: Vec<(u64, InjectStep)> = Vec::new();
    let mut mods = mods0;
    if pressed {
        for bit in bits {
            if combo.modifiers.contains(bit) {
                let keycode = modifier_bit_keycode(bit)
                    .ok_or_else(|| format!("unknown modifier bit {bit:?}"))?;
                out.push((0, InjectStep::Key { keycode, pressed: true }));
                mods |= bit.bits();
                out.push((0, InjectStep::Modifiers { mods_depressed: mods }));
            }
        }
        out.push((0, InjectStep::Key { keycode: main_keycode, pressed: true }));
    } else {
        out.push((0, InjectStep::Key { keycode: main_keycode, pressed: false }));
        for bit in bits.iter().rev() {
            if combo.modifiers.contains(*bit) {
                let keycode = modifier_bit_keycode(*bit)
                    .ok_or_else(|| format!("unknown modifier bit {bit:?}"))?;
                out.push((0, InjectStep::Key { keycode, pressed: false }));
                mods &= !bit.bits();
                out.push((0, InjectStep::Modifiers { mods_depressed: mods }));
            }
        }
    }
    Ok(out)
}

/// 展开组合键：combo_steps 的步骤入时序队列。
fn expand_key_combo(conn: &mut Conn, combo: &KeyCombo, pressed: bool, now: Instant) -> Result<(), String> {
    let steps = combo_steps(combo, pressed, conn.mods_depressed)?;
    for (offset_ms, step) in steps {
        push_step(conn, now + Duration::from_millis(offset_ms), step);
    }
    Ok(())
}

/// 文本键表步骤序列（纯逻辑，供单元测试）：evdev 键表逐字符 press/release。
/// 特殊键（enter/tab/backspace/escape）走专用 keycode；表外字符报错。
fn text_key_steps(text: &str) -> Result<Vec<(u64, InjectStep)>, String> {
    let mut out: Vec<(u64, InjectStep)> = Vec::new();
    let mut t = 0u64;
    for ch in text.chars() {
        let keycode = match ch {
            '\n' => 28,     // enter
            '\t' => 15,     // tab
            '\u{08}' => 14, // backspace
            '\u{1b}' => 1,  // escape
            _ => {
                let name = ch.to_string();
                keycode_for_key(&name).ok_or_else(|| {
                    format!("character '{ch}' has no keycode in the built-in evdev table")
                })?
            }
        };
        out.push((t, InjectStep::Key { keycode, pressed: true }));
        t += TEXT_KEY_GAP_MS;
        out.push((t, InjectStep::Key { keycode, pressed: false }));
        t += TEXT_CHAR_GAP_MS;
    }
    Ok(out)
}

/// 展开文本注入：
/// - app 的 text-input 已 enable（zwp_text_input_v3 状态机）-> commit_string + done
///   （任意 Unicode，layout 无关，compositor 标准路径）；
/// - 否则 -> evdev 键表逐字符 press/release（ASCII + 常用符号 + 功能键；
///   表外字符报错，Phase 4 用 keymap 解析补全）。
fn expand_text(conn: &mut Conn, text: &str, now: Instant) -> Result<(), String> {
    if conn.text_input_enabled {
        if conn.text_input_obj.is_some() {
            push_step(conn, now, InjectStep::CommitString { text: text.to_string() });
            push_step(conn, now, InjectStep::Done);
            return Ok(());
        }
        // text-input 对象已销毁但状态残留：回退 evdev 路径。
    }

    let steps = text_key_steps(text)?;
    for (offset_ms, step) in steps {
        push_step(conn, now + Duration::from_millis(offset_ms), step);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_press_sequence() {
        // ctrl+shift+a：按下序列 = shift key -> modifiers(1) -> ctrl key -> modifiers(3) -> a key
        let combo = KeyCombo {
            modifiers: ModMask::CTRL.with(ModMask::SHIFT),
            key: "a".to_string(),
        };
        let steps = combo_steps(&combo, true, 0).unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0], (0, InjectStep::Key { keycode: 42, pressed: true })); // shift
        assert_eq!(steps[1], (0, InjectStep::Modifiers { mods_depressed: 1 }));
        assert_eq!(steps[2], (0, InjectStep::Key { keycode: 29, pressed: true })); // ctrl
        assert_eq!(steps[3], (0, InjectStep::Modifiers { mods_depressed: 3 }));
        assert_eq!(steps[4], (0, InjectStep::Key { keycode: 30, pressed: true })); // a
    }

    #[test]
    fn combo_release_sequence() {
        // 抬起序列逆序：a key -> ctrl key -> modifiers(1) -> shift key -> modifiers(0)
        let combo = KeyCombo {
            modifiers: ModMask::CTRL.with(ModMask::SHIFT),
            key: "a".to_string(),
        };
        let steps = combo_steps(&combo, false, 3).unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0], (0, InjectStep::Key { keycode: 30, pressed: false })); // a
        assert_eq!(steps[1], (0, InjectStep::Key { keycode: 29, pressed: false })); // ctrl
        assert_eq!(steps[2], (0, InjectStep::Modifiers { mods_depressed: 1 })); // 3 & !CTRL = 1
        assert_eq!(steps[3], (0, InjectStep::Key { keycode: 42, pressed: false })); // shift
        assert_eq!(steps[4], (0, InjectStep::Modifiers { mods_depressed: 0 })); // 1 & !SHIFT = 0
    }

    #[test]
    fn text_key_steps_sequence() {
        // "ab"：a(30) press@0 -> a release@20 -> b(48) press@45 -> b release@65
        // 注意 b=48（KEY_B，Z 行），不是线性算的 31（KEY_S）。
        let steps = text_key_steps("ab").unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0], (0, InjectStep::Key { keycode: 30, pressed: true }));
        assert_eq!(steps[1], (20, InjectStep::Key { keycode: 30, pressed: false }));
        assert_eq!(steps[2], (45, InjectStep::Key { keycode: 48, pressed: true }));
        assert_eq!(steps[3], (65, InjectStep::Key { keycode: 48, pressed: false }));
    }

    /// 非连续字母映射回归测试（Phase 2 遗留 bug：线性算 30+(ch-'a') 会让
    /// b/z/x/c/v/b/n/m 等算错，如 z->55=KPASTERISK）。权威值见
    /// input-event-codes.h / agent-2 recording.rs 的 KEYCODE_TO_KEY 表。
    #[test]
    fn letter_keycodes_are_authoritative() {
        // Q 行（16-25）
        assert_eq!(keycode_for_key("q"), Some(16));
        assert_eq!(keycode_for_key("w"), Some(17));
        assert_eq!(keycode_for_key("e"), Some(18));
        assert_eq!(keycode_for_key("r"), Some(19));
        assert_eq!(keycode_for_key("t"), Some(20));
        assert_eq!(keycode_for_key("y"), Some(21));
        assert_eq!(keycode_for_key("u"), Some(22));
        assert_eq!(keycode_for_key("i"), Some(23));
        assert_eq!(keycode_for_key("o"), Some(24));
        assert_eq!(keycode_for_key("p"), Some(25));
        // A 行（30-38）
        assert_eq!(keycode_for_key("a"), Some(30));
        assert_eq!(keycode_for_key("s"), Some(31));
        assert_eq!(keycode_for_key("d"), Some(32));
        assert_eq!(keycode_for_key("f"), Some(33));
        assert_eq!(keycode_for_key("g"), Some(34));
        assert_eq!(keycode_for_key("h"), Some(35));
        assert_eq!(keycode_for_key("j"), Some(36));
        assert_eq!(keycode_for_key("k"), Some(37));
        assert_eq!(keycode_for_key("l"), Some(38));
        // Z 行（44-50）—— 线性算会错的字母重点核对
        assert_eq!(keycode_for_key("z"), Some(44));
        assert_eq!(keycode_for_key("x"), Some(45));
        assert_eq!(keycode_for_key("c"), Some(46));
        assert_eq!(keycode_for_key("v"), Some(47));
        assert_eq!(keycode_for_key("b"), Some(48));
        assert_eq!(keycode_for_key("n"), Some(49));
        assert_eq!(keycode_for_key("m"), Some(50));
        // 数字（连续 2-11）
        assert_eq!(keycode_for_key("1"), Some(2));
        assert_eq!(keycode_for_key("0"), Some(11));
    }

    #[test]
    fn text_special_keys() {
        // "\n\t"：enter(28) + tab(15)
        let steps = text_key_steps("\n\t").unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0], (0, InjectStep::Key { keycode: 28, pressed: true }));
        assert_eq!(steps[1], (20, InjectStep::Key { keycode: 28, pressed: false }));
        assert_eq!(steps[2], (45, InjectStep::Key { keycode: 15, pressed: true }));
        assert_eq!(steps[3], (65, InjectStep::Key { keycode: 15, pressed: false }));
    }

    #[test]
    fn unknown_key_errors() {
        // 表外字符（emoji）报错，不 panic。
        let combo = KeyCombo {
            modifiers: ModMask::EMPTY,
            key: "\u{1f4a1}".to_string(),
        };
        assert!(combo_steps(&combo, true, 0).is_err());
        assert!(text_key_steps("\u{1f4a1}").is_err());
    }

    #[test]
    fn click_sequence_timing() {
        // Click 展开时序验证（execute_action 的 Click 分支逻辑）：
        // enter/motion/frame @0 -> press@0/frame -> hold 45ms -> release@45/frame -> gap 30ms
        // 这里只验证 combo_steps/text_key_steps 的时序常量一致性。
        assert_eq!(CLICK_HOLD_MS, 45);
        assert_eq!(CLICK_GAP_MS, 30);
        assert_eq!(TEXT_KEY_GAP_MS, 20);
        assert_eq!(TEXT_CHAR_GAP_MS, 25);
    }

    // ------------------------------------------------------------------
    // 聚焦控制（rec 架构重构阶段 3）
    // ------------------------------------------------------------------

    /// 聚焦动作目标解析（focus_action_target 纯逻辑）：显式 surface 优先；
    /// 缺省聚焦用 target_surface（commit_count 最多），失活用当前聚焦 surface
    /// （回退 target_surface）。
    #[test]
    fn focus_action_target_resolution() {
        use super::super::conn::test_conn;
        let mut conn = test_conn();
        // 聚焦状态：100 提交多（最佳 surface），当前聚焦 100。
        conn.surfaces.entry(100).or_default().commit_count = 5;
        conn.surfaces.entry(200).or_default().commit_count = 1;
        conn.focus.focused_surface = Some(100);
        conn.focus.pointer_focus = Some(100);

        // 显式 surface 优先（聚焦/失活都用它）。
        assert_eq!(focus_action_target(&conn, Some(200), true), Some(200));
        assert_eq!(focus_action_target(&conn, Some(200), false), Some(200));
        // 缺省 + focused=true：target_surface（commit_count 最多 = 100）。
        assert_eq!(focus_action_target(&conn, None, true), Some(100));
        // 缺省 + focused=false：当前聚焦 surface（100）。
        assert_eq!(focus_action_target(&conn, None, false), Some(100));
        // 无聚焦 + focused=false：回退 target_surface（100）。
        conn.focus.focused_surface = None;
        conn.focus.pointer_focus = None;
        assert_eq!(focus_action_target(&conn, None, false), Some(100));
        // 无任何 surface：None。
        let empty = test_conn();
        assert_eq!(focus_action_target(&empty, None, true), None);
        assert_eq!(focus_action_target(&empty, None, false), None);
    }

    /// 聚焦动作防御路径：app 未 bind 输入对象时 execute_action 报错不 panic
    /// （假 fd 场景 send 失败，只打印警告；focus 状态不受影响）。
    #[test]
    fn focus_action_without_objects_errors_not_panic() {
        use super::super::conn::test_conn;
        let mut conn = test_conn();
        // 无 pointer/keyboard 对象 + 无 surface：报错路径。
        super::execute_action(&mut conn, Action::Focus { surface: None, focused: true });
        assert_eq!(conn.focus.focused_surface, None);
        // 有 surface 但无对象：target 解析成功但 ensure_* 报「未创建 wl_pointer」。
        conn.surfaces.entry(100).or_default().commit_count = 1;
        super::execute_action(&mut conn, Action::Focus { surface: None, focused: true });
        assert_eq!(conn.focus.focused_surface, None);
    }
}
