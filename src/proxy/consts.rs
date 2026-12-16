// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! proxy 模块常量集中处（跟 mod.rs 旁边）。
//!
//! 复用边界：proxy 模块只依赖自写 wire 层 + interface 表 + libc/thiserror，不引用
//! automate 专属类型（含 src/consts.rs）。proxy 内部常量集中此处，供各子模块引用。

/// 版本协商上限（wl_output v4 起有 description；zxdg_output_manager_v1 v3 起有
/// description）。协议接口的最高可用版本，协商时不超过此上限（probe.rs 引用）。
pub(super) const WL_OUTPUT_MAX_VERSION: u32 = 4;
pub(super) const ZXDG_OUTPUT_MGR_MAX_VERSION: u32 = 3;

/// Xwayland -terminate 的 grace 秒数（server reset 后延迟退出，给客户端清理时间；
/// Xwayland 参数，字符串形式传给 .arg()）。x11 gated（x11_bridge.rs 引用）。
#[cfg(feature = "x11")]
pub(super) const XWAYLAND_TERMINATE_GRACE_SECS: &str = "10";

/// Linux input-event 修饰键键码（input-event-codes.h 权威值；modifier_bit_keycode
/// 与 keycode_for_key 表共享，消除双处维护。input.rs 引用）。
pub(super) const KEY_LEFTSHIFT: u32 = 42;
pub(super) const KEY_LEFTCTRL: u32 = 29;
pub(super) const KEY_LEFTMETA: u32 = 125;