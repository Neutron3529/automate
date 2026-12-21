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

/// 设置 LoopStart 循环次数（非 LoopStart 事件返回 false；count=0 时建议直接删除事件）。
pub fn set_loop_count(rec: &mut Recording, idx: usize, count: usize) -> bool {
    match rec.events.get_mut(idx) {
        Some(RecordEvent::LoopStart { count: c }) => {
            *c = count;
            true
        }
        _ => false,
    }
}

/// 设置事件的时间增量 delta_ms（主人 BUG 3：delta 时间直接编辑/批量编辑的
/// 单条原语；GUI 批量 = 选区逐条调本函数）。
///
/// 可编辑：Motion / Button / Key / Mark 的 delta_ms；InterpMotion 的
/// duration_ms（它的时间属性 = 持续时间，delta_ms() 同值）。
/// LoopStart / LoopEnd / ScaleGap 标记无时间增量，返回 false。
pub fn set_delta_ms(rec: &mut Recording, idx: usize, delta_ms: u64) -> bool {
    match rec.events.get_mut(idx) {
        Some(RecordEvent::Motion { delta_ms: d, .. })
        | Some(RecordEvent::Button { delta_ms: d, .. })
        | Some(RecordEvent::Key { delta_ms: d, .. })
        | Some(RecordEvent::Mark { delta_ms: d, .. }) => {
            *d = delta_ms;
            true
        }
        Some(RecordEvent::InterpMotion { duration_ms: d, .. }) => {
            *d = delta_ms;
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
            | RecordEvent::Mark { delta_ms: d, .. }
            | RecordEvent::Click { delta_ms: d, .. } => {
                *d = if delta_ms >= 0 {
                    d.saturating_add(delta_ms as u64)
                } else {
                    d.saturating_sub(delta_ms.unsigned_abs())
                };
                break; // 只平移第一个带 delta 事件（整段平移）。
            }
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. } => continue,
            // InterpMotion 的 duration_ms 是插值持续时间（不是时间轴增量），
            // 平移时间轴时保持不变。
            RecordEvent::InterpMotion { .. } => continue,
        }
    }
}

// ------------------------------------------------------------------ 裁剪（合并 motion → interp）

/// 裁剪：把生效区域内相邻两个点击事件之间的 motion 事件合并成一个
/// InterpMotion 指令（主人需求 2026-12-21 ③）。
///
/// 生效区域：`range = Some((a, b))` 为选区索引闭区间（批量选取产生）；
/// `None` = 全部代码。
///
/// `keep_edge_motion` 开关（需求 3.3）：
/// - true：选区首事件为 Motion 时以它为起点（其坐标作为第一个 interp 的
///   起点，需求 3.3.1）、尾事件为 Motion 时以它为终点；首尾之外的 motion
///   全部合并进对应 interp。
/// - false：删除选区内第一个点击事件之前、最后一个点击事件之后的 motion
///   事件（需求 3.3.2），起点/终点取点击事件发生时的鼠标位置（需求 3.4）。
///
/// 点击事件 = Button press / Key press（按下）。其「发生时的鼠标位置」取它
/// 之前最近的 Motion 事件坐标（录制器在 Button 前补 Motion；Key 前可能没有
/// ——没有坐标的锚点跳过）。选区内可能有多对相邻点击事件，逐对合并
/// （需求 3.4 批量修改兼容）；每对之间的 motion 合并且不含其他点击事件
/// （需求 3.2）。
///
/// interp 的 duration_ms = 段内被删 motion 的时间跨度（delta 累加）：回放时
/// 从上一事件时刻起按 duration 插值，点击事件时刻保持不变。
///
/// 返回 Ok(裁剪描述)；Err(无法裁剪的原因，如点击事件不足两个)。
pub fn trim_motion_to_interp(
    rec: &mut Recording,
    range: Option<(usize, usize)>,
    keep_edge_motion: bool,
) -> Result<String, String> {
    let n = rec.events.len();
    if n == 0 {
        return Err("录制为空，无法裁剪".into());
    }
    let (a, b) = range.unwrap_or((0, n - 1));
    if a > b || b >= n {
        return Err(format!("选区范围非法: [{a}, {b}]（共 {n} 事件）"));
    }
    // 1. 收集有效锚点（点击事件且能定位鼠标位置）。
    let mut anchors: Vec<usize> = Vec::new();
    for i in a..=b {
        let is_click = matches!(
            rec.events[i],
            RecordEvent::Button { pressed: true, .. } | RecordEvent::Key { pressed: true, .. }
        );
        if !is_click || mouse_pos_at(&rec.events, i).is_none() {
            continue;
        }
        anchors.push(i);
    }
    if anchors.len() < 2 {
        return Err(format!(
            "生效区域内点击事件（含鼠标位置）不足两个（找到 {} 个），无法裁剪",
            anchors.len()
        ));
    }
    // 2. 逐段构建新事件流（锚点保留，motion 合并，非 motion 事件原位保留）。
    let mut out: Vec<RecordEvent> = Vec::with_capacity(n);
    let mut interp_count = 0usize;
    // 段外前缀。
    out.extend_from_slice(&rec.events[..a]);
    // 首段 [a, first]：first 为第一个锚点。
    let first = anchors[0];
    if keep_edge_motion && matches!(rec.events[a], RecordEvent::Motion { .. }) && a < first {
        // 需求 3.3.1：首事件为 motion → 以它为起点（直接取其坐标）。
        let (sx, sy) = match &rec.events[a] {
            RecordEvent::Motion { x, y, .. } => (*x, *y),
            _ => unreachable!(),
        };
        let (ex, ey) = mouse_pos_at(&rec.events, first).unwrap();
        let dur = sum_delta(&rec.events, a, first - 1);
        out.push(RecordEvent::InterpMotion { x0: sx, y0: sy, x1: ex, y1: ey, duration_ms: dur });
        interp_count += 1;
        // 首段内非 motion 事件保留（interp 之后、first 之前）。
        for i in a + 1..first {
            if !matches!(rec.events[i], RecordEvent::Motion { .. }) {
                out.push(rec.events[i].clone());
            }
        }
    } else {
        // 需求 3.3.2 / 首事件非 motion：首段 motion 删除，非 motion 保留。
        for i in a..first {
            if !matches!(rec.events[i], RecordEvent::Motion { .. }) {
                out.push(rec.events[i].clone());
            }
        }
    }
    // first 锚点保留。
    out.push(rec.events[first].clone());
    // 中间段 [anchors[k-1], anchors[k]]：相邻锚点对逐对合并。
    for k in 1..anchors.len() {
        let (lo, hi) = (anchors[k - 1], anchors[k]);
        // (lo, hi) 内非 motion 事件保留（原顺序）。
        for i in lo + 1..hi {
            if !matches!(rec.events[i], RecordEvent::Motion { .. }) {
                out.push(rec.events[i].clone());
            }
        }
        // 有 motion 才生成 interp（无 motion 不合并）。
        let has_motion = (lo + 1..hi).any(|i| matches!(rec.events[i], RecordEvent::Motion { .. }));
        if has_motion {
            let (sx, sy) = mouse_pos_at(&rec.events, lo).unwrap();
            let (ex, ey) = mouse_pos_at(&rec.events, hi).unwrap();
            let dur = sum_delta(&rec.events, lo + 1, hi - 1);
            out.push(RecordEvent::InterpMotion { x0: sx, y0: sy, x1: ex, y1: ey, duration_ms: dur });
            interp_count += 1;
        }
        // hi 锚点保留。
        out.push(rec.events[hi].clone());
    }
    // 尾段 [last, b]：last 为最后一个锚点。
    let last = *anchors.last().unwrap();
    if keep_edge_motion && matches!(rec.events[b], RecordEvent::Motion { .. }) && last < b {
        // 需求 3.3.1：尾事件为 motion → 以它为终点（直接取其坐标）。
        let (sx, sy) = mouse_pos_at(&rec.events, last).unwrap();
        let (ex, ey) = match &rec.events[b] {
            RecordEvent::Motion { x, y, .. } => (*x, *y),
            _ => unreachable!(),
        };
        let dur = sum_delta(&rec.events, last + 1, b);
        // 尾段内非 motion 事件保留（interp 之前）。
        for i in last + 1..b {
            if !matches!(rec.events[i], RecordEvent::Motion { .. }) {
                out.push(rec.events[i].clone());
            }
        }
        out.push(RecordEvent::InterpMotion { x0: sx, y0: sy, x1: ex, y1: ey, duration_ms: dur });
        interp_count += 1;
        // b 为 motion：被 interp 顶替，不保留。
    } else {
        // 需求 3.3.2 / 尾事件非 motion：尾段 motion 删除，非 motion 保留。
        for i in last + 1..=b {
            if !matches!(rec.events[i], RecordEvent::Motion { .. }) {
                out.push(rec.events[i].clone());
            }
        }
    }
    // 段外后缀。
    out.extend_from_slice(&rec.events[b + 1..]);
    rec.events = out;
    Ok(format!(
        "裁剪完成：motion 合并 → {} 个 interp（生效区域 [{a}, {b}]）",
        interp_count
    ))
}

// ------------------------------------------------------------------ 点击合并（按钮修复）

/// 点击合并（按钮修复，主人 2026-12-21）：把连续的 Button press/release
/// 事件配对去重合并成 Click 指令。
///
/// 背景：录制的输入源对一次点击可能发多次 button 事件（press×2 + release×2，
/// 重复条 delta≈0，主人录制文件实测；根因在输入本身，非录制链路缺陷）；
/// 本函数把重复的 press/release 去重，并把配对好的 press/release 合并成
/// 单个 Click 指令（回放语义见 [`crate::types::RecordEvent::Click`]）。
///
/// 规则：
/// 1. 生效区域 range = Some((a, b)) 选区闭区间；None = 全部。
/// 2. 扫描生效区域，把「连续 Button 事件」（中间无其他类型事件）分成点击组；
///    press/release 之间有 Motion 的（drag）被 Motion 打断、天然不在同组，
///    不合并（drag 处理见近期 TODO）。
/// 3. 组内去重：连续相同 (btn, pressed) 的事件只保留第一个（press×2 →
///    press、release×2 → release）。
/// 4. 去重后按顺序配对：第 k 个 press 配第 k 个 release，每对合并成一个
///    Click——btn/坐标取 press（主人裁定：press/release 坐标不一致时以
///    press 为准；press 无 pos 时回溯最近 Motion），duration_ms = release
///    的 delta_ms（按压持续时间），delta_ms = press 的 delta_ms（与上一事件
///    间隔）。落单（奇数个）的 press/release 保留原样不合并。
///
/// 返回 Ok(合并描述) / Err(无法合并的原因)。
pub fn merge_clicks(rec: &mut Recording, range: Option<(usize, usize)>) -> Result<String, String> {
    let n = rec.events.len();
    if n == 0 {
        return Err("录制为空，无法合并点击".into());
    }
    let (a, b) = range.unwrap_or((0, n - 1));
    if a > b || b >= n {
        return Err(format!("选区范围非法: [{a}, {b}]（共 {n} 事件）"));
    }
    let mut out: Vec<RecordEvent> = Vec::with_capacity(n);
    // 段外前缀。
    out.extend_from_slice(&rec.events[..a]);
    let mut i = a;
    let mut deduped = 0usize;
    let mut merged = 0usize;
    while i <= b {
        if !matches!(rec.events[i], RecordEvent::Button { .. }) {
            out.push(rec.events[i].clone());
            i += 1;
            continue;
        }
        // 收集连续 Button 事件组 [i, j)（中间无其他类型事件）。
        let mut j = i;
        while j <= b && matches!(rec.events[j], RecordEvent::Button { .. }) {
            j += 1;
        }
        // 组内去重：连续相同 (btn, pressed) 只保留第一个。
        let mut dedup: Vec<(usize, RecordEvent)> = Vec::new();
        let mut last_key: Option<(u32, bool)> = None;
        for (k, ev) in rec.events[i..j].iter().enumerate() {
            let (btn, pressed) = match ev {
                RecordEvent::Button { btn, pressed, .. } => (*btn, *pressed),
                _ => unreachable!(),
            };
            if last_key == Some((btn, pressed)) {
                deduped += 1;
                continue;
            }
            last_key = Some((btn, pressed));
            dedup.push((i + k, ev.clone()));
        }
        // 配对 press+release -> Click（第 k 个 press 配第 k 个 release）。
        let mut k = 0;
        while k < dedup.len() {
            let press_is_press = matches!(dedup[k].1, RecordEvent::Button { pressed: true, .. });
            let next_is_release = k + 1 < dedup.len()
                && matches!(dedup[k + 1].1, RecordEvent::Button { pressed: false, .. });
            if press_is_press && next_is_release {
                let (press_idx, press_ev) = &dedup[k];
                let release_delta = match &dedup[k + 1].1 {
                    RecordEvent::Button { delta_ms, .. } => *delta_ms,
                    _ => unreachable!(),
                };
                // 坐标以 press 为准（主人裁定：press/release 不一致时取 press；
                // press 无 pos 时 mouse_pos_at 回溯最近 Motion）。
                let (btn, press_delta, x, y) = match press_ev {
                    RecordEvent::Button { btn, delta_ms, .. } => {
                        let (x, y) = mouse_pos_at(&rec.events, *press_idx).unwrap_or((0.0, 0.0));
                        (*btn, *delta_ms, x, y)
                    }
                    _ => unreachable!(),
                };
                out.push(RecordEvent::Click {
                    btn,
                    x,
                    y,
                    duration_ms: release_delta,
                    delta_ms: press_delta,
                });
                merged += 1;
                k += 2;
                continue;
            }
            // 落单（后面没有配对的 release）：保留原样。
            out.push(dedup[k].1.clone());
            k += 1;
        }
        i = j;
    }
    // 段外后缀。
    out.extend_from_slice(&rec.events[b + 1..]);
    rec.events = out;
    Ok(format!("点击合并完成：去重 {deduped} 个重复事件、配对合并 {merged} 个 Click"))
}

/// 事件 k 发生时的鼠标位置：Button 自带 pos（v2，主人 BUG 2）优先取自身坐标；
/// 其余（Key press 等无坐标字段）取事件 k 之前（不含 k）最近的 Motion 坐标。
fn mouse_pos_at(events: &[RecordEvent], k: usize) -> Option<(f64, f64)> {
    if let RecordEvent::Button { pos: Some([x, y]), .. } = &events[k] {
        return Some((*x, *y));
    }
    events[..k]
        .iter()
        .rev()
        .find_map(|e| match e {
            RecordEvent::Motion { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
}

/// 事件 delta 之和（闭区间 [from, to]；from > to 返回 0；无 delta 事件计 0）。
fn sum_delta(events: &[RecordEvent], from: usize, to: usize) -> u64 {
    if from > to {
        return 0;
    }
    events[from..=to].iter().map(|e| e.delta_ms()).sum()
}

/// 结构校验（GUI 保存前调用）：
/// - 版本合法（== RECORDING_VERSION）
/// - pacing >= 0
/// - LoopStart/LoopEnd/ScaleGap 标记位置合理（非首事件）
/// - LoopStart/LoopEnd 配对（主人 BUG 4：顺序扫描深度计数，LoopEnd 无配对
///   LoopStart / 结尾有未闭合 LoopStart 报错）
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
        && matches!(
            first,
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. }
        )
    {
        errs.push("first event is a marker (LoopStart/LoopEnd/ScaleGap) with no preceding segment".into());
    }
    // LoopStart/LoopEnd 配对检查（深度计数）。
    let mut depth = 0i32;
    for (i, ev) in rec.events.iter().enumerate() {
        match ev {
            RecordEvent::LoopStart { .. } => depth += 1,
            RecordEvent::LoopEnd => {
                depth -= 1;
                if depth < 0 {
                    errs.push(format!("event {i}: LoopEnd without matching LoopStart"));
                    depth = 0;
                }
            }
            _ => {}
        }
    }
    if depth > 0 {
        errs.push(format!("{depth} LoopStart without matching LoopEnd"));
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
        RecordEvent::Button { btn, pressed, delta_ms, pos } => format!(
            "Button btn={btn} {} Δ{delta_ms}ms{}",
            if *pressed { "press" } else { "release" },
            match pos {
                Some([x, y]) => format!(" @({x:.1},{y:.1})"),
                None => String::new(),
            }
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
        RecordEvent::Click { btn, x, y, duration_ms, delta_ms } => format!(
            "Click btn={btn} @({x:.1},{y:.1}) dur{duration_ms}ms Δ{delta_ms}ms"
        ),
        RecordEvent::LoopStart { count } => format!("Loop 开始 x{count}"),
        RecordEvent::LoopEnd => "Loop 结束".to_string(),
        RecordEvent::ScaleGap { factor } => format!("ScaleGap x{factor}"),
            RecordEvent::Mark { start, delta_ms } => format!(
                "Mark {} Δ{delta_ms}ms",
                if *start { "start" } else { "end" }
            ),
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => format!(
                "InterpMotion ({x0:.1},{y0:.1}) -> ({x1:.1},{y1:.1}) {duration_ms}ms"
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

// ------------------------------------------------------------------ 测试（裁剪算法）

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RECORDING_VERSION, TappedEvent};

    /// 构造测试录制：motion 事件（带坐标 + delta）。
    fn motion(x: f64, y: f64, d: u64) -> RecordEvent {
        RecordEvent::Motion { x, y, delta_ms: d, interp: false }
    }
    fn button(d: u64) -> RecordEvent {
        RecordEvent::Button { btn: 0x110, pressed: true, delta_ms: d, pos: None }
    }
    /// 带坐标的 Button press（v2 pos；裁剪锚点优先用自身坐标）。
    fn button_at(d: u64, x: f64, y: f64) -> RecordEvent {
        RecordEvent::Button { btn: 0x110, pressed: true, delta_ms: d, pos: Some([x, y]) }
    }
    /// Button release（pressed=false；按钮修复合并用）。
    fn release(d: u64) -> RecordEvent {
        RecordEvent::Button { btn: 0x110, pressed: false, delta_ms: d, pos: None }
    }
    fn rec(events: Vec<RecordEvent>) -> Recording {
        Recording { version: RECORDING_VERSION, events, pacing: 1.0 }
    }

    /// 基本裁剪：首事件 motion 作起点 + 中间 motion 合并成 interp。
    ///
    /// 事件流：M(10,20) M(15,25) Bp M(30,40) Bp M(50,60) Bp
    /// keep_edge_motion=true → 首段 interp(10,20→15,25,10) + 两段中间 interp。
    #[test]
    fn trim_basic_keep_edge_motion() {
        let mut r = rec(vec![
            motion(10.0, 20.0, 0),
            motion(15.0, 25.0, 5),
            button(5),
            motion(30.0, 40.0, 5),
            button(5),
            motion(50.0, 60.0, 5),
            button(5),
        ]);
        let msg = trim_motion_to_interp(&mut r, None, true).unwrap();
        assert!(msg.contains("3 个 interp"), "{msg}");
        // 锚点 [2, 4, 6]；首段 + 两个中间段 = 3 个 interp。
        assert_eq!(r.events.len(), 6);
        match &r.events[0] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (10.0, 20.0), "首段起点 = 首事件坐标");
                assert_eq!((*x1, *y1), (15.0, 25.0), "首段终点 = 第一个点击鼠标位置");
                assert_eq!(*duration_ms, 5, "首段 duration = delta 0+5");
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
        // events[1] = Button press（锚点保留）。
        assert!(matches!(r.events[1], RecordEvent::Button { pressed: true, .. }));
        // 中间段 interp：起点 (15,25) → 终点 (30,40)，dur=5。
        match &r.events[2] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (15.0, 25.0));
                assert_eq!((*x1, *y1), (30.0, 40.0));
                assert_eq!(*duration_ms, 5);
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
        // 第二个中间段 interp：起点 (30,40) → 终点 (50,60)，dur=5。
        match &r.events[4] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (30.0, 40.0));
                assert_eq!((*x1, *y1), (50.0, 60.0));
                assert_eq!(*duration_ms, 5);
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
    }

    /// keep_edge_motion=false：删除首/尾点击事件之前的 motion，无首段 interp。
    #[test]
    fn trim_drop_edge_motion() {
        let mut r = rec(vec![
            motion(10.0, 20.0, 0),
            motion(15.0, 25.0, 5),
            button(5),
            motion(30.0, 40.0, 5),
            button(5),
        ]);
        trim_motion_to_interp(&mut r, None, false).unwrap();
        // 首段 motion（0,1）删除；中间段 (2,4) 合并成 interp；锚点 [2, 4]。
        assert_eq!(r.events.len(), 3);
        assert!(matches!(r.events[0], RecordEvent::Button { pressed: true, .. }));
        match &r.events[1] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (15.0, 25.0), "起点 = 第一个点击鼠标位置");
                assert_eq!((*x1, *y1), (30.0, 40.0), "终点 = 第二个点击鼠标位置");
                assert_eq!(*duration_ms, 5);
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
        assert!(matches!(r.events[2], RecordEvent::Button { pressed: true, .. }));
    }

    /// 选区限制：range=Some((1,4)) 只处理选区内事件，选区外 motion 保留。
    #[test]
    fn trim_respects_range() {
        let mut r = rec(vec![
            motion(10.0, 20.0, 0),
            button(5),
            motion(30.0, 40.0, 5),
            motion(50.0, 60.0, 5),
            button(5),
            motion(70.0, 80.0, 5),
        ]);
        trim_motion_to_interp(&mut r, Some((1, 4)), true).unwrap();
        // 选区 [1,4]：锚点 [1, 4]；中间段 (1,4) 合并；选区外 events[0]、events[5] 保留。
        assert_eq!(r.events.len(), 5);
        assert!(matches!(r.events[0], RecordEvent::Motion { .. }), "选区前 motion 保留");
        assert!(matches!(r.events[4], RecordEvent::Motion { .. }), "选区后 motion 保留");
        match &r.events[2] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (10.0, 20.0));
                assert_eq!((*x1, *y1), (50.0, 60.0));
                assert_eq!(*duration_ms, 10);
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
    }

    /// 点击事件不足两个 → Err。
    #[test]
    fn trim_requires_two_anchors() {
        let mut r = rec(vec![motion(10.0, 20.0, 0), motion(30.0, 40.0, 5)]);
        assert!(trim_motion_to_interp(&mut r, None, true).is_err());
    }

    /// 锚点无鼠标位置（Key press 前无 Motion）→ 跳过该锚点。
    #[test]
    fn trim_skips_anchor_without_motion() {
        let mut r = rec(vec![
            RecordEvent::Key {
                combo: crate::types::KeyCombo {
                    modifiers: crate::types::ModMask::EMPTY,
                    key: "a".into(),
                },
                pressed: true,
                delta_ms: 0,
            },
            motion(10.0, 20.0, 5),
            button(5),
        ]);
        // Key press 前无 Motion → 不是有效锚点；只剩 1 个锚点 → Err。
        assert!(trim_motion_to_interp(&mut r, None, true).is_err());
    }

    /// 尾事件 motion 作终点（keep_edge_motion=true）：最后一个点击之后的 motion
    /// 合并成尾段 interp，终点 = 尾事件坐标。
    #[test]
    fn trim_tail_edge_motion() {
        let mut r = rec(vec![
            motion(10.0, 20.0, 0),
            motion(15.0, 25.0, 5),
            button(5),
            motion(30.0, 40.0, 5),
            button(5),
            motion(50.0, 60.0, 5),
        ]);
        trim_motion_to_interp(&mut r, None, true).unwrap();
        // 锚点 [2, 4]；尾段 [4, 5]：events[5] 是 motion → 尾段 interp。
        assert_eq!(r.events.len(), 5);
        match &r.events[4] {
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                assert_eq!((*x0, *y0), (30.0, 40.0), "尾段起点 = 最后点击鼠标位置");
                assert_eq!((*x1, *y1), (50.0, 60.0), "尾段终点 = 尾事件坐标");
                assert_eq!(*duration_ms, 5);
            }
            e => panic!("expected InterpMotion, got {e:?}"),
        }
    }

    /// 空录制 → Err。
    #[test]
    fn trim_empty_recording() {
        let mut r = rec(vec![]);
        assert!(trim_motion_to_interp(&mut r, None, true).is_err());
    }

    /// 裁剪后事件流校验通过（validate 空错误）。
    #[test]
    fn trim_result_validates() {
        let mut r = rec(vec![
            motion(10.0, 20.0, 0),
            motion(15.0, 25.0, 5),
            button(5),
            motion(30.0, 40.0, 5),
            button(5),
        ]);
        trim_motion_to_interp(&mut r, None, true).unwrap();
        assert!(validate(&r).is_empty(), "validate: {:?}", validate(&r));
    }

    /// InterpMotion 的 delta_ms() = duration_ms（时间属性）。
    #[test]
    fn interp_motion_delta_is_duration() {
        let ev = RecordEvent::InterpMotion {
            x0: 0.0, y0: 0.0, x1: 1.0, y1: 1.0, duration_ms: 42,
        };
        assert_eq!(ev.delta_ms(), 42);
        assert!(ev.has_delta());
    }

    /// TappedEvent 转换不受 InterpMotion 影响（回归：类型完整性）。
    #[test]
    fn tapped_event_unaffected() {
        let _ = TappedEvent::Motion { x: 0.0, y: 0.0 };
    }

    // ------------------------------------------------------------------ 按钮修复（merge_clicks）

    /// 基本合并：[press(Δ0,pos=(10,20)), release(Δ100)] -> 1 个 Click
    /// （坐标以 press 为准、duration=release 的 delta、delta=press 的 delta）。
    #[test]
    fn merge_clicks_basic() {
        let mut r = rec(vec![button_at(0, 10.0, 20.0), release(100)]);
        let msg = merge_clicks(&mut r, None).unwrap();
        assert!(msg.contains("1 个 Click"), "{msg}");
        assert_eq!(r.events.len(), 1);
        match &r.events[0] {
            RecordEvent::Click { btn, x, y, duration_ms, delta_ms } => {
                assert_eq!(*btn, 0x110);
                assert_eq!((*x, *y), (10.0, 20.0), "坐标以 press 为准");
                assert_eq!(*duration_ms, 100);
                assert_eq!(*delta_ms, 0);
            }
            e => panic!("expected Click, got {e:?}"),
        }
    }

    /// 重复去重合并：[press×2, release×2]（主人录制的重复模式）-> 去重 2 个
    /// + 合并 1 个 Click（duration 取去重后 release 的 delta=106）。
    #[test]
    fn merge_clicks_dedup() {
        let mut r = rec(vec![
            button_at(0, 10.0, 20.0),
            button_at(0, 10.0, 20.0), // 重复 press
            release(106),
            release(0), // 重复 release
        ]);
        let msg = merge_clicks(&mut r, None).unwrap();
        assert!(msg.contains("去重 2 个"), "{msg}");
        assert!(msg.contains("1 个 Click"), "{msg}");
        assert_eq!(r.events.len(), 1);
        match &r.events[0] {
            RecordEvent::Click { duration_ms, delta_ms, .. } => {
                assert_eq!(*duration_ms, 106);
                assert_eq!(*delta_ms, 0);
            }
            e => panic!("expected Click, got {e:?}"),
        }
    }

    /// drag 不合并：press/release 之间有 motion -> 被 motion 打断不在同组，
    /// 原样保留（drag 处理见近期 TODO）。
    #[test]
    fn merge_clicks_drag_not_merged() {
        let mut r = rec(vec![button_at(0, 10.0, 20.0), motion(15.0, 25.0, 5), release(100)]);
        let msg = merge_clicks(&mut r, None).unwrap();
        assert!(msg.contains("0 个 Click"), "{msg}");
        assert_eq!(r.events.len(), 3, "drag 不合并，原样保留");
    }

    /// 双击：[press, release, press, release]（无重复）-> 2 个 Click。
    #[test]
    fn merge_clicks_double_click() {
        let mut r = rec(vec![button_at(0, 10.0, 20.0), release(50), button_at(30, 10.0, 20.0), release(60)]);
        let msg = merge_clicks(&mut r, None).unwrap();
        assert!(msg.contains("2 个 Click"), "{msg}");
        assert_eq!(r.events.len(), 2);
        assert!(matches!(r.events[0], RecordEvent::Click { .. }));
        assert!(matches!(r.events[1], RecordEvent::Click { .. }));
    }

    /// 落单：[press, release, press] -> 第 1 对合并 Click，最后 press 落单保留。
    #[test]
    fn merge_clicks_unpaired_press_kept() {
        let mut r = rec(vec![button_at(0, 10.0, 20.0), release(50), button_at(30, 10.0, 20.0)]);
        merge_clicks(&mut r, None).unwrap();
        assert_eq!(r.events.len(), 2);
        assert!(matches!(r.events[0], RecordEvent::Click { .. }));
        assert!(matches!(r.events[1], RecordEvent::Button { pressed: true, .. }));
    }

    /// 坐标以 press 为准（主人裁定）：press 与 release 坐标不一致时取 press。
    #[test]
    fn merge_clicks_press_pos_wins() {
        let mut r = rec(vec![
            button_at(0, 10.0, 20.0),
            RecordEvent::Button { btn: 0x110, pressed: false, delta_ms: 100, pos: Some([99.0, 99.0]) },
        ]);
        merge_clicks(&mut r, None).unwrap();
        match &r.events[0] {
            RecordEvent::Click { x, y, .. } => assert_eq!((*x, *y), (10.0, 20.0), "坐标以 press 为准"),
            e => panic!("expected Click, got {e:?}"),
        }
    }

    /// 选区限制：range 外的事件不处理；选区内 release+press（顺序非 press 在前）
    /// 不配对，原样保留。
    #[test]
    fn merge_clicks_respects_range() {
        let mut r = rec(vec![button_at(0, 10.0, 20.0), release(50), button_at(30, 10.0, 20.0)]);
        merge_clicks(&mut r, Some((1, 2))).unwrap();
        assert_eq!(r.events.len(), 3, "选区内 release+press 不配对");
    }
}
