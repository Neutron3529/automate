// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 录制格式类型（serde JSON，见 DESIGN.md 3.10）。
//!
//! 从 automate/src/recording.rs 抽出成独立 crate（主人裁定：录制/回放功能独立成
//! crate 方便其他程序复用）。本模块**不依赖 proxy / automate 内部类型**：自带
//! ModMask/KeyCombo/TappedEvent 简化版，宿主程序（automate 等）负责把自己的
//! 输入类型转换过来。
//!
//! JSON 格式与旧 recording.rs 完全兼容（KeyCombo modifiers 仍为 "ctrl+shift"
//! 字符串、RecordEvent 默认 serde tag、Recording 默认 serde）。

use serde::{Deserialize, Serialize};

/// 当前录制格式版本（Recording.version）。
///
/// 版本历史：
/// - v1：初版结构化格式（ts_ms 绝对时间）；后改 delta_ms 增量语义（仍 v1）。
/// - v2（主人 BUG 报告 2026-12-21）：① Button 事件带点击坐标 `pos`（回放先
///   motion 到坐标再注入 button）；② Loop 标记拆成 `LoopStart { count }` +
///   `LoopEnd` 配对（渲染层级 + 选区首尾包裹）。v1 文件不再支持（回放/加载
///   报 Version 错误，需重新录制）。
pub const RECORDING_VERSION: u32 = 2;

/// 默认回放速度倍率（录制端固定 1.0 = 原速；编辑/图形界面可改）。
pub(crate) const DEFAULT_PACING: f32 = 1.0;

/// Click 指令的 press 延迟上限（ms；主人按钮修复需求 2026-12-21：写入 consts）。
///
/// Click 回放语义：click 开始时刻先发 motion，经过 `min(此值, duration_ms/3)`
/// 后发 press，duration_ms 结束时发 release——10ms 与 duration 的 1/3 取较小，
/// 短按不会让 press 拖到 release 之后。
pub const CLICK_PRESS_DELAY_MS: u64 = 10;

// ------------------------------------------------------------------
// 修饰键 / 组合键（自含实现，不依赖外部 bitflags；与 proxy/types.rs 位定义一致）
// ------------------------------------------------------------------

/// 修饰键数量（SHIFT/CTRL/ALT/SUPER 共 4 个位；mods_str 容量预留）。
const MOD_COUNT: usize = 4;

/// 修饰键位掩码（供 KeyCombo 使用）。
///
/// 位定义：SHIFT=bit0、CTRL=bit1、ALT=bit2、SUPER=bit3。
/// 自含实现（不依赖 bitflags crate），保持复用边界干净。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModMask(u32);

impl ModMask {
    pub const SHIFT: ModMask = ModMask(1 << 0);
    pub const CTRL: ModMask = ModMask(1 << 1);
    pub const ALT: ModMask = ModMask(1 << 2);
    pub const SUPER: ModMask = ModMask(1 << 3);

    /// 空掩码。
    pub const EMPTY: ModMask = ModMask(0);

    /// 原始位。
    pub fn bits(self) -> u32 {
        self.0
    }

    /// 是否包含某修饰位。
    pub fn contains(self, other: ModMask) -> bool {
        self.0 & other.0 == other.0
    }

    /// 加入某修饰位（链式）。
    pub fn with(self, other: ModMask) -> ModMask {
        ModMask(self.0 | other.0)
    }
}

/// 键组合（如 ctrl+shift+a）。宿主程序负责 keysym → keycode 映射。
///
/// `key` 为 keysym 名（如 "a"、"enter"、"f1"）或单个字符；`modifiers` 为修饰位掩码。
/// JSON 编码：`{"modifiers":"ctrl+shift","key":"a"}`（与旧 recording.rs 兼容）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyCombo {
    /// 修饰位掩码（JSON 序列化为 "ctrl+shift" 字符串，见 mods_serde）。
    #[serde(with = "mods_serde")]
    pub modifiers: ModMask,
    /// keysym 名/字符。
    pub key: String,
}

/// ModMask 的 JSON 编解码：序列化为 "ctrl+shift" 字符串（与旧 key_combo_serde 等价）。
mod mods_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::ModMask;

    pub fn serialize<S: Serializer>(m: &ModMask, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&mods_to_str(*m))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ModMask, D::Error> {
        let s = String::deserialize(d)?;
        Ok(str_to_mods(&s))
    }

    /// ModMask -> "ctrl+shift" 形式（顺序：shift/ctrl/alt/super）。
    fn mods_to_str(m: ModMask) -> String {
        let mut parts: Vec<&'static str> = Vec::with_capacity(super::MOD_COUNT);
        if m.contains(ModMask::SHIFT) {
            parts.push("shift");
        }
        if m.contains(ModMask::CTRL) {
            parts.push("ctrl");
        }
        if m.contains(ModMask::ALT) {
            parts.push("alt");
        }
        if m.contains(ModMask::SUPER) {
            parts.push("super");
        }
        parts.join("+")
    }

    /// "ctrl+shift" 形式 -> ModMask（未知位忽略）。
    fn str_to_mods(s: &str) -> ModMask {
        let mut m = ModMask::EMPTY;
        for part in s.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "shift" => m = m.with(ModMask::SHIFT),
                "ctrl" | "control" => m = m.with(ModMask::CTRL),
                "alt" | "option" => m = m.with(ModMask::ALT),
                "super" | "cmd" | "command" | "meta" => m = m.with(ModMask::SUPER),
                _ => {}
            }
        }
        m
    }
}

// ------------------------------------------------------------------
// 输入事件（宿主 tap 回调输入，简化版）
// ------------------------------------------------------------------

/// tap 捕获到的输入事件（宿主程序把自己的输入类型转换过来后喂 Recorder）。
///
/// 坐标语义（DESIGN.md 6）：surface-local（录什么坐标回放什么坐标）。
#[derive(Debug, Clone)]
pub enum TappedEvent {
    /// 指针移动（surface-local 坐标）。
    Motion { x: f64, y: f64 },
    /// 按钮按下/抬起。
    Button { btn: u32, pressed: bool },
    /// 按键按下/抬起（evdev keycode）。
    Key { keycode: u32, pressed: bool },
}

// ------------------------------------------------------------------
// 录制事件 / 录制结构（serde JSON，见 DESIGN.md 3.10）
// ------------------------------------------------------------------

/// 结构化录制（JSON/serde 序列化，取代旧 M/B/K 平铺行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    /// 格式版本（当前 1）。
    pub version: u32,
    /// 事件流（时间序）。
    pub events: Vec<RecordEvent>,
    /// 全局间隔倍率（1.0 = 原速；>1 放慢，<1 加速）。
    pub pacing: f32,
}

/// 录制事件（见 DESIGN.md 3.10）。
///
/// 时间字段语义（主人需求 2026-12-21 ①）：`delta_ms` = 本事件与上一个事件之间
/// 的时间增量（第一个事件 = 与录制起点的间隔）；对持续事件（sleep /
/// InterpMotion 等）该字段即事件持续时间。
///
/// `interp` 只在 Motion 上出现：回放时在此事件与「下一个 Motion 事件」之间做
/// 平滑插值（主人裁定②）。Loop/ScaleGap 是编辑指令标记，回放展开时消费掉。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecordEvent {
    /// 鼠标移动（surface-local 坐标）。
    Motion { x: f64, y: f64, delta_ms: u64, interp: bool },
    /// 按钮按下/抬起（btn 为 Linux input 码，如 BTN_LEFT）。
    ///
    /// `pos` = 点击发生时的鼠标位置（surface-local；主人 BUG 2 需求：录制端
    /// 记录，回放时先 motion 到该坐标再注入 button，保证点击落在正确位置）。
    /// serde default：缺省 None（兼容手写/旧工具的无坐标 Button），回放退回
    /// 「最近 Motion 事件」维护的光标坐标（旧行为）。
    Button { btn: u32, pressed: bool, delta_ms: u64, #[serde(default, skip_serializing_if = "Option::is_none")] pos: Option<[f64; 2]> },
    /// 点击指令（按钮修复，主人 2026-12-21：press/release 配对去重后合并成
    /// 单个 click，替代录制的重复 press×2 + release×2）。
    ///
    /// 回放语义（[`crate::replay::expand`] 展开）：click 开始时刻先发
    /// motion(x,y)，经过 min(CLICK_PRESS_DELAY_MS, duration_ms/3) 后发
    /// press，duration_ms 结束时发 release。
    ///
    /// 字段来源（[`crate::edit::merge_clicks`] 合并）：btn/坐标取原 press
    /// 事件；duration_ms = 原 release 事件的 delta_ms（按压持续时间）；
    /// delta_ms = 原 press 事件的 delta_ms（与上一事件的时间间隔）。
    Click {
        btn: u32,
        x: f64,
        y: f64,
        /// press 到 release 的持续时间。
        duration_ms: u64,
        /// 与上一事件的时间增量。
        delta_ms: u64,
    },
    /// 按键（KeyCombo：modifiers + keysym 名/字符；宿主内部 keysym -> keycode）。
    Key {
        combo: KeyCombo,
        pressed: bool,
        delta_ms: u64,
    },
    /// 循环段开始标记（与 [`RecordEvent::LoopEnd`] 配对；主人 BUG 4 需求）：
    /// [LoopStart 之后, LoopEnd 之前) 的事件段重复 count 次（原段本身算 1 次）。
    /// 渲染时 LoopStart..LoopEnd 之间的事件显示层级（缩进/高亮）；GUI「包裹
    /// 选区为循环」默认在选区第一条之前插 LoopStart、最后一条之后插 LoopEnd。
    /// 展开语义：原段算 1 次，重复段首事件 delta 置 0 紧接上一段（时间单调）。
    LoopStart { count: usize },
    /// 循环段结束标记（与 [`RecordEvent::LoopStart`] 配对；回放展开消费，
    /// 不进输出）。未配对的标记 validate 报错；回放防御性忽略（事件原样保留）。
    LoopEnd,
    /// 间隔调整标记：把后续事件间隔乘以 factor（主人裁定②「减少点击间隔」）。
    ScaleGap { factor: f32 },
    /// 起终点标记（RecCommand::MarkStart/MarkEnd 插入；回放忽略，编辑/裁剪用）。
    Mark { start: bool, delta_ms: u64 },
    /// 插值运动指令（主人需求 2026-12-21 ③：裁剪功能把两个点击事件之间的
    /// motion 事件合并成此指令）。起点 (x0,y0) → 终点 (x1,y1)，在
    /// duration_ms 内做线性插值发出 motion 事件（automate 回放时根据起点终点
    /// 与持续时间计算鼠标当前位置）；duration_ms 即该指令的持续时间
    /// （需求 ①：持续事件的时间字段 = 持续时间）。
    InterpMotion {
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        duration_ms: u64,
    },
}

impl RecordEvent {
    /// 事件时间增量（LoopStart/LoopEnd/ScaleGap 无 delta，返回 0）。
    pub fn delta_ms(&self) -> u64 {
        match self {
            RecordEvent::Motion { delta_ms, .. }
            | RecordEvent::Button { delta_ms, .. }
            | RecordEvent::Key { delta_ms, .. }
            | RecordEvent::Mark { delta_ms, .. }
            | RecordEvent::Click { delta_ms, .. } => *delta_ms,
            // InterpMotion 的时间属性 = 持续时间（占据 duration_ms 时间）。
            RecordEvent::InterpMotion { duration_ms, .. } => *duration_ms,
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. } => 0,
        }
    }

    /// 是否带时间增量（LoopStart/LoopEnd/ScaleGap 标记无 delta）。
    pub fn has_delta(&self) -> bool {
        !matches!(
            self,
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. }
        )
    }
}
