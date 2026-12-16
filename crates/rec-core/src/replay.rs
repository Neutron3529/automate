// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 回放（见 DESIGN.md 7.5）。
//!
//! 从 automate/src/recording.rs 抽出（循环展开/ScaleGap/interp/pacing/输入闸门
//! 语义不变；ReplayTarget 参数类型换成 rec_core 版）。

use std::path::Path;
use std::time::Duration;

use crate::types::{KeyCombo, RecordEvent, Recording, RECORDING_VERSION};

/// Motion 插值每步毫秒数（60fps 帧率）。
const INTERP_STEP_MS: f64 = 16.0;

/// 插值步数上限（clamp 上界）。
const MAX_INTERP_STEPS: usize = 64;

/// 回放错误类型。
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// 文件 IO 失败（读/写）。
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON 解析/序列化失败。
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// 录制版本不支持（当前只认 RECORDING_VERSION）。
    #[error("unsupported recording version {0}")]
    Version(u32),
    /// 录制内容非法（结构校验失败）。
    #[error("invalid recording: {0}")]
    Invalid(String),
    /// 注入目标报错（宿主注入失败等）。
    #[error("inject failed: {0}")]
    Inject(String),
}

/// 回放目标（抽象注入 + 输入闸门 API，便于单测不依赖真 proxy/宿主）。
///
/// automate 的 AppConn 已实现本 trait（见 automate/src/recording.rs）；
/// Mock 实现见 src/bin/record_smoke.rs。
pub trait ReplayTarget {
    /// 注入指针移动（surface-local 坐标）。
    fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError>;
    /// 注入按钮按下/抬起（btn 为 Linux input 码）。
    fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError>;
    /// 注入按键（KeyCombo；keysym -> keycode 由目标内部映射）。
    fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<(), ReplayError>;
    /// 注入文本（逐字符合成按键）。
    fn inject_text(&self, text: &str) -> Result<(), ReplayError>;
    /// 注入滚动（离散格数，正 = 右/下）。
    fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ReplayError>;
    /// 输入闸门（DESIGN.md 7.5）：false = 关闭真实输入转发（过滤人工操作）。
    fn set_input_gate(&self, open: bool);
}

/// 解析录制文件（JSON -> Recording；版本校验失败报 ReplayError::Version）。
pub fn parse_recording(path: &Path) -> Result<Recording, ReplayError> {
    let json = std::fs::read_to_string(path)?;
    let rec: Recording = serde_json::from_str(&json)?;
    if rec.version != RECORDING_VERSION {
        return Err(ReplayError::Version(rec.version));
    }
    Ok(rec)
}

/// 回放：解析 Recording → 循环展开 + ScaleGap 间隔调整 + Motion interp 插值 →
/// 按时间序（× pacing）逐事件注入。
///
/// 输入闸门（主人裁定③，DESIGN.md 7.5）：回放开始前置 `set_input_gate(false)`
/// 关闭真实输入转发（真人同时动鼠标不干扰应用）；回放毕恢复 `true`
/// （无论成败，恢复总是要做的）。
pub fn replay(rec: &Recording, target: &impl ReplayTarget) -> Result<(), ReplayError> {
    if rec.version != RECORDING_VERSION {
        return Err(ReplayError::Version(rec.version));
    }
    // 回放前置：过滤人工操作（关闭宿主真实输入转发）。
    target.set_input_gate(false);
    let plan = expand(&rec.events);
    let result = inject_plan(&plan, target, rec.pacing);
    // 恢复真实输入转发（无论回放成败）。
    target.set_input_gate(true);
    result
}

/// 回放计划事件（原始事件 + 调整后时间，单位 ms，相对第一个事件）。
///
/// pub 化（rec 架构重构阶段 2）：批量指令（batch::BatchPlan）的子线程回放复用
/// 本展开结果做按时间序调度（automate src/control/batch.rs 的 PlayScheduler）。
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedEvent {
    pub event: RecordEvent,
    pub t_ms: f64,
}

/// 回放展开：循环展开 → ScaleGap 间隔调整（时间递推）→ Motion interp 插值。
///
/// pacing 不在此处缩放（在注入时按事件间隔乘，见 inject_plan）。
///
/// pub 化（rec 架构重构阶段 2）：批量指令回放复用（一轮事件的展开计划）。
pub fn expand(events: &[RecordEvent]) -> Vec<PlannedEvent> {
    let flat = loop_expand(events);
    // ScaleGap 间隔调整 + 时间递推：第一个事件 t=0；后续事件
    // t = 上一事件 t + 原始间隔 × gap_scale（ScaleGap 更新 gap_scale，替换语义）。
    let mut out: Vec<PlannedEvent> = Vec::new();
    let mut gap_scale: f32 = 1.0;
    let mut acc: f64 = 0.0;
    let mut prev: Option<u64> = None;
    for ev in flat {
        match &ev {
            RecordEvent::ScaleGap { factor } => {
                gap_scale = factor.max(0.0);
            }
            RecordEvent::Loop { .. } => {} // 展开阶段已处理，防御性跳过
            _ => {
                let ts = ev.ts_ms();
                let t = match prev {
                    None => 0.0,
                    Some(p) => acc + (ts.saturating_sub(p) as f64) * gap_scale as f64,
                };
                out.push(PlannedEvent { event: ev, t_ms: t });
                acc = t;
                prev = Some(ts);
            }
        }
    }
    interp_expand(&out)
}

/// 循环展开：Loop{count} 把「此前到上一个 Loop」的段重复 count 次。
///
/// 展开语义：原段本身算 1 次，重复段 ts 加偏移（= 段内 ts 跨度）保证时间
/// 单调；空段或 count=0 的 Loop 直接丢弃。Loop/ScaleGap 标记不进输出。
fn loop_expand(events: &[RecordEvent]) -> Vec<RecordEvent> {
    let mut out: Vec<RecordEvent> = Vec::new();
    let mut seg_start = 0usize;
    for (i, ev) in events.iter().enumerate() {
        if let RecordEvent::Loop { count } = ev {
            let seg = &events[seg_start..i];
            seg_start = i + 1;
            if seg.is_empty() || *count == 0 {
                continue;
            }
            let offset = segment_ts_span(seg);
            for k in 0..*count {
                let off = offset.saturating_mul(k as u64);
                for e in seg {
                    out.push(shift_ts(e, off));
                }
            }
        }
    }
    // 最后一个 Loop 之后的剩余段。
    out.extend_from_slice(&events[seg_start..]);
    out
}

/// 段内 ts 跨度（最后一个带 ts 的事件 ts - 第一个）；无带 ts 事件返回 0。
fn segment_ts_span(seg: &[RecordEvent]) -> u64 {
    let first = seg.iter().find_map(|e| e.has_ts().then(|| e.ts_ms()));
    let last = seg.iter().rev().find_map(|e| e.has_ts().then(|| e.ts_ms()));
    match (first, last) {
        (Some(f), Some(l)) => l.saturating_sub(f),
        _ => 0,
    }
}

/// 复制事件并把 ts 加偏移（循环展开的重复段用；坐标/按钮/键内容不变）。
fn shift_ts(ev: &RecordEvent, off: u64) -> RecordEvent {
    match ev {
        RecordEvent::Motion { x, y, ts_ms, interp } => RecordEvent::Motion {
            x: *x,
            y: *y,
            ts_ms: ts_ms.saturating_add(off),
            interp: *interp,
        },
        RecordEvent::Button { btn, pressed, ts_ms } => RecordEvent::Button {
            btn: *btn,
            pressed: *pressed,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Key { combo, pressed, ts_ms } => RecordEvent::Key {
            combo: combo.clone(),
            pressed: *pressed,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Mark { start, ts_ms } => RecordEvent::Mark {
            start: *start,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => ev.clone(),
    }
}

/// Motion interp 插值：interp=true 的 Motion 与「下一个 Motion 事件」之间
/// 按时间细分多步（每 16ms 一步，clamp 1..=64），不只录端点。
///
/// 中间事件（Button/Key/Mark）不阻断插值——找的是下一个 Motion 事件。
fn interp_expand(out: &[PlannedEvent]) -> Vec<PlannedEvent> {
    let mut result: Vec<PlannedEvent> = Vec::with_capacity(out.len());
    for (i, p) in out.iter().enumerate() {
        result.push(PlannedEvent {
            event: p.event.clone(),
            t_ms: p.t_ms,
        });
        let RecordEvent::Motion { x, y, interp: true, .. } = &p.event else {
            continue;
        };
        let Some(next) = out[i + 1..]
            .iter()
            .find(|q| matches!(q.event, RecordEvent::Motion { .. }))
        else {
            continue;
        };
        let RecordEvent::Motion { x: nx, y: ny, .. } = &next.event else {
            unreachable!("上面已按 Motion 过滤");
        };
        let span = next.t_ms - p.t_ms;
        if span <= 0.0 {
            continue;
        }
        let steps = ((span / INTERP_STEP_MS).ceil() as usize).clamp(1, MAX_INTERP_STEPS);
        for k in 1..steps {
            let f = k as f64 / steps as f64;
            result.push(PlannedEvent {
                event: RecordEvent::Motion {
                    x: x + (nx - x) * f,
                    y: y + (ny - y) * f,
                    ts_ms: 0, // 插值点不保留原始 ts（回放用 t_ms）
                    interp: false,
                },
                t_ms: p.t_ms + span * f,
            });
        }
    }
    result
}

/// 逐事件注入（按时间序 × pacing 等待；Button 用光标坐标；Mark 不注入）。
fn inject_plan(
    plan: &[PlannedEvent],
    target: &impl ReplayTarget,
    pacing: f32,
) -> Result<(), ReplayError> {
    let pacing = pacing.max(0.0) as f64;
    // 回放光标：Button 无坐标字段，用最近 Motion 事件坐标（DESIGN.md 6）。
    let mut cursor: (f64, f64) = (0.0, 0.0);
    let mut last_t: Option<f64> = None;
    for p in plan {
        // 按时间序等待（× pacing；首事件不等待；pacing<=0 全速注入）。
        if let Some(prev) = last_t {
            let delta = ((p.t_ms - prev) * pacing).max(0.0);
            if delta > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(delta / 1000.0));
            }
        }
        last_t = Some(p.t_ms);
        match &p.event {
            RecordEvent::Motion { x, y, .. } => {
                cursor = (*x, *y);
                target.inject_motion(*x, *y)?;
            }
            RecordEvent::Button { btn, pressed, .. } => {
                target.inject_button(cursor.0, cursor.1, *btn, *pressed)?;
            }
            RecordEvent::Key { combo, pressed, .. } => {
                target.inject_key(combo, *pressed)?;
            }
            RecordEvent::Mark { .. } => {} // 标记不注入（编辑/裁剪用）
            RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => {} // 展开阶段已处理
        }
    }
    Ok(())
}
