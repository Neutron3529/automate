// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 录制编辑（图形界面用，见 DESIGN.md 3.10 编辑指令）。
//!
//! 主人中期目标「编辑录制内容的图形界面」的编辑逻辑层：事件增删改 / 标记切换 /
//! 时间裁剪 / pacing 调整 / 结构校验。GUI（rec-gui）只调本模块，不碰 JSON。
//!
//! 约定：编辑直接作用于 `Recording` 的内存结构，保存时 GUI 调
//! `serde_json::to_string_pretty` 或 `Recorder::save`（本模块不强制落盘方式）。

use crate::types::{RecordEvent, Recording};

/// 删除事件（越界返回 false）。
pub fn delete_event(rec: &mut Recording, idx: usize) -> bool {
    if idx < rec.events.len() {
        rec.events.remove(idx);
        true
    } else {
        false
    }
}

/// 插入事件（idx = 插入位置；越界 clamp 到末尾）。
pub fn insert_event(rec: &mut Recording, idx: usize, ev: RecordEvent) {
    let idx = idx.min(rec.events.len());
    rec.events.insert(idx, ev);
}

/// 移动事件位置（from -> to；任一越界返回 false）。
pub fn move_event(rec: &mut Recording, from: usize, to: usize) -> bool {
    if from >= rec.events.len() || to > rec.events.len() {
        return false;
    }
    let ev = rec.events.remove(from);
    rec.events.insert(to, ev);
    true
}

/// 切换 Motion 插值标记（非 Motion 事件返回 false）。
pub fn set_interp(rec: &mut Recording, idx: usize, interp: bool) -> bool {
    match rec.events.get_mut(idx) {
        Some(RecordEvent::Motion { interp: i, .. }) => {
            *i = interp;
            true
        }
        _ => false,
    }
}

/// 设置 Loop 循环次数（非 Loop 事件返回 false；count=0 时建议直接删除事件）。
pub fn set_loop_count(rec: &mut Recording, idx: usize, count: usize) -> bool {
    match rec.events.get_mut(idx) {
        Some(RecordEvent::Loop { count: c }) => {
            *c = count;
            true
        }
        _ => false,
    }
}

/// 设置 ScaleGap 间隔倍率（非 ScaleGap 事件返回 false；factor 语义：后续间隔 × factor）。
pub fn set_scale_gap(rec: &mut Recording, idx: usize, factor: f32) -> bool {
    match rec.events.get_mut(idx) {
        Some(RecordEvent::ScaleGap { factor: f }) => {
            *f = factor;
            true
        }
        _ => false,
    }
}

/// 设置全局间隔倍率（1.0 = 原速；>1 放慢，<1 加速）。
pub fn set_pacing(rec: &mut Recording, pacing: f32) {
    rec.pacing = pacing;
}

/// 按时间范围裁剪：保留 [start_ms, end_ms] 内的带 delta 事件（绝对时间 =
/// 前缀累加 delta：第一个事件 = 0 起算）。Loop/ScaleGap 标记在范围内保留，
/// 范围外丢弃；无 delta 标记全保留（保守，与旧行为一致）。用于 Mark 起终点裁剪。
pub fn trim(rec: &mut Recording, start_ms: u64, end_ms: u64) {
    let mut abs = 0u64;
    let mut keep = Vec::with_capacity(rec.events.len());
    for ev in &rec.events {
        if !ev.has_delta() {
            // 无 delta 标记（Loop/ScaleGap）：保留在裁剪后的段里（GUI 编辑时
            // 自行处理）；保守起见全保留。
            keep.push(ev.clone());
            continue;
        }
        abs = abs.saturating_add(ev.delta_ms());
        if abs >= start_ms && abs <= end_ms {
            keep.push(ev.clone());
        }
    }
    rec.events = keep;
}

/// 平移整个录制时间轴：第一个带 delta 事件的 delta 加 delta_ms（负值提前、
/// 正值推后；饱和不溢出），其余事件 delta 不变——等价于旧「全部事件 ts 偏移」
/// 的整段平移语义（delta 格式下只需动第一个事件）。
pub fn shift_ts(rec: &mut Recording, delta_ms: i64) {
    for ev in &mut rec.events {
        match ev {
            RecordEvent::Motion { delta_ms: d, .. }
            | RecordEvent::Button { delta_ms: d, .. }
            | RecordEvent::Key { delta_ms: d, .. }
            | RecordEvent::Mark { delta_ms: d, .. } => {
                *d = if delta_ms >= 0 {
                    d.saturating_add(delta_ms as u64)
                } else {
                    d.saturating_sub(delta_ms.unsigned_abs())
                };
                break; // 只平移第一个带 delta 事件（整段平移）。
            }
            RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => continue,
        }
    }
}

/// 结构校验（GUI 保存前调用）：
/// - 版本合法（== RECORDING_VERSION）
/// - pacing >= 0
/// - Loop/ScaleGap 标记位置合理（非首事件）
///
/// 返回空 vec = 校验通过。（时间单调性检查已移除：delta 语义下 delta_ms 本身
/// 非负，累加时间天然单调，见 DESIGN.md 3.10 时间增量格式。）
pub fn validate(rec: &Recording) -> Vec<String> {
    let mut errs = Vec::new();
    if rec.version != crate::types::RECORDING_VERSION {
        errs.push(format!("unsupported version {}", rec.version));
    }
    if rec.pacing < 0.0 || rec.pacing.is_nan() {
        errs.push(format!("invalid pacing {}", rec.pacing));
    }
    if let Some(first) = rec.events.first()
        && matches!(first, RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. })
    {
        errs.push("first event is a marker (Loop/ScaleGap) with no preceding segment".into());
    }
    errs
}

/// 事件摘要（GUI 列表展示用）：类型 + 关键字段 + ts。
pub fn event_summary(ev: &RecordEvent) -> String {
    match ev {
        RecordEvent::Motion { x, y, delta_ms, interp } => format!(
            "Motion ({x:.1}, {y:.1}) Δ{delta_ms}ms{}",
            if *interp { " [interp]" } else { "" }
        ),
        RecordEvent::Button { btn, pressed, delta_ms } => format!(
            "Button btn={btn} {} Δ{delta_ms}ms",
            if *pressed { "press" } else { "release" }
        ),
        RecordEvent::Key { combo, pressed, delta_ms } => format!(
            "Key {} {} Δ{delta_ms}ms",
            if combo.modifiers.bits() == 0 {
                combo.key.clone()
            } else {
                format!("{}+{}", mods_str(combo), combo.key)
            },
            if *pressed { "press" } else { "release" }
        ),
        RecordEvent::Loop { count } => format!("Loop x{count}"),
        RecordEvent::ScaleGap { factor } => format!("ScaleGap x{factor}"),
        RecordEvent::Mark { start, delta_ms } => format!(
            "Mark {} Δ{delta_ms}ms",
            if *start { "start" } else { "end" }
        ),
    }
}

/// 修饰键字符串（如 "ctrl+shift"）。
fn mods_str(combo: &crate::types::KeyCombo) -> String {
    use crate::types::ModMask;
    let mut parts: Vec<&'static str> = Vec::with_capacity(4);
    if combo.modifiers.contains(ModMask::SHIFT) {
        parts.push("shift");
    }
    if combo.modifiers.contains(ModMask::CTRL) {
        parts.push("ctrl");
    }
    if combo.modifiers.contains(ModMask::ALT) {
        parts.push("alt");
    }
    if combo.modifiers.contains(ModMask::SUPER) {
        parts.push("super");
    }
    parts.join("+")
}
