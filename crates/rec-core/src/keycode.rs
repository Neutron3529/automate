// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! evdev keycode <-> keysym 名映射（录制端：tap 的 evdev keycode -> KeyCombo.key）。
//!
//! 权威值来源：input-event-codes.h（与 automate/src/proxy/input.rs 的
//! keycode_for_key 同思路；proxy 负责 keysym -> keycode 注入方向，本表负责
//! keycode -> keysym 录制方向）。

/// Linux input 按钮码（input-event-codes.h 权威值）：BTN_LEFT = 0x110
/// （录制/回放样本与 GUI 演示按钮用）。
pub const BTN_LEFT: u32 = 0x110;

/// 修饰键 keycode -> 修饰位（Linux evdev；左右同义）。
pub fn modifier_bit(keycode: u32) -> Option<crate::types::ModMask> {
    use crate::types::ModMask;
    match keycode {
        29 | 97 => Some(ModMask::CTRL),
        42 | 54 => Some(ModMask::SHIFT),
        56 | 100 => Some(ModMask::ALT),
        125 | 126 => Some(ModMask::SUPER),
        _ => None,
    }
}

/// keycode -> keysym 名/字符（内置 evdev 最小表，权威 keycode）。未收录的键
/// fallback "keycode:N"，回放时宿主会报 unknown key——录制不丢数据，回放明确报错。
///
/// 宿主（automate）注入方向复用 proxy::keycode_for_key（权威 evdev 表）；
/// 别用 30+(ch-'a') 线性算（Phase 3 修过的非连续字母 bug）。
pub fn keycode_to_key(keycode: u32) -> String {
    if let Some(&(_, name)) = KEYCODE_TO_KEY.iter().find(|&&(c, _)| c == keycode) {
        return name.to_string();
    }
    tracing::warn!("recording: unmapped evdev keycode {keycode}, fallback \"keycode:{keycode}\"");
    format!("keycode:{keycode}")
}

/// 常用 evdev keycode -> keysym 名（Linux input-event-codes.h 权威值；
/// 修饰键 29/42/54/56/97/100/125/126 在 modifier_bit 单独处理，不在此表）。
pub const KEYCODE_TO_KEY: &[(u32, &str)] = &[
    (1, "escape"),
    (2, "1"),
    (3, "2"),
    (4, "3"),
    (5, "4"),
    (6, "5"),
    (7, "6"),
    (8, "7"),
    (9, "8"),
    (10, "9"),
    (11, "0"),
    (12, "minus"),
    (13, "equal"),
    (14, "backspace"),
    (15, "tab"),
    (16, "q"),
    (17, "w"),
    (18, "e"),
    (19, "r"),
    (20, "t"),
    (21, "y"),
    (22, "u"),
    (23, "i"),
    (24, "o"),
    (25, "p"),
    (26, "bracketleft"),
    (27, "bracketright"),
    (28, "enter"),
    (30, "a"),
    (31, "s"),
    (32, "d"),
    (33, "f"),
    (34, "g"),
    (35, "h"),
    (36, "j"),
    (37, "k"),
    (38, "l"),
    (39, "semicolon"),
    (40, "apostrophe"),
    (41, "grave"),
    (43, "backslash"),
    (44, "z"),
    (45, "x"),
    (46, "c"),
    (47, "v"),
    (48, "b"),
    (49, "n"),
    (50, "m"),
    (51, "comma"),
    (52, "dot"),
    (53, "slash"),
    (57, "space"),
    (58, "capslock"),
    (59, "f1"),
    (60, "f2"),
    (61, "f3"),
    (62, "f4"),
    (63, "f5"),
    (64, "f6"),
    (65, "f7"),
    (66, "f8"),
    (67, "f9"),
    (68, "f10"),
    (69, "numlock"),
    (70, "scrolllock"),
    (71, "kp7"),
    (72, "kp8"),
    (73, "kp9"),
    (74, "kpminus"),
    (75, "kp4"),
    (76, "kp5"),
    (77, "kp6"),
    (78, "kpplus"),
    (79, "kp1"),
    (80, "kp2"),
    (81, "kp3"),
    (82, "kp0"),
    (83, "kpdot"),
    (87, "f11"),
    (88, "f12"),
    (99, "sysrq"),
    (102, "home"),
    (103, "up"),
    (104, "pageup"),
    (105, "left"),
    (106, "right"),
    (107, "end"),
    (108, "down"),
    (109, "pagedown"),
    (110, "insert"),
    (111, "delete"),
    (113, "mute"),
    (114, "volumedown"),
    (115, "volumeup"),
    (116, "power"),
    (119, "pause"),
    (127, "compose"),
    (142, "sleep"),
    (143, "wakeup"),
];
