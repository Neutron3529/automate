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
//!
//! v2 格式（主人 BUG 报告 2026-12-21）：① Button 带 pos 坐标——回放先 motion
//! 到 pos 再注入 button（inject_plan）；② Loop 拆成 LoopStart{count}..LoopEnd
//! 配对——loop_expand 按配对段展开（支持嵌套），未配对标记防御性忽略。

use std::path::Path;
use std::time::Duration;

use crate::types::{KeyCombo, RecordEvent, Recording, CLICK_PRESS_DELAY_MS, RECORDING_VERSION};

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
/// Mock 实现见 tools/record_smoke/。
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
    // t = 上一事件 t + delta_ms × gap_scale（ScaleGap 更新 gap_scale，替换语义）。
    let mut out: Vec<PlannedEvent> = Vec::new();
    let mut gap_scale: f32 = 1.0;
    let mut acc: f64 = 0.0;
    let mut first = true;
    for ev in flat {
        match &ev {
            RecordEvent::ScaleGap { factor } => {
                gap_scale = factor.max(0.0);
            }
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd => {} // 展开阶段已处理，防御性跳过
            // InterpMotion（裁剪指令）：从当前时刻 acc 起，在 duration_ms（×
            // gap_scale）内从起点线性插值到终点，按 16ms 步长发 motion 事件；
            // 起点 @ acc、终点 @ acc+dur，插值结束后 acc 推进 dur（下一事件基准）。
            RecordEvent::InterpMotion { x0, y0, x1, y1, duration_ms } => {
                let dur = *duration_ms as f64 * gap_scale as f64;
                let steps = ((dur / INTERP_STEP_MS).ceil() as usize).clamp(1, MAX_INTERP_STEPS);
                // 起点 motion @ acc。
                out.push(PlannedEvent {
                    event: RecordEvent::Motion { x: *x0, y: *y0, delta_ms: 0, interp: false },
                    t_ms: acc,
                });
                // 中间插值点（不含终点）。
                for k in 1..steps {
                    let f = k as f64 / steps as f64;
                    out.push(PlannedEvent {
                        event: RecordEvent::Motion {
                            x: x0 + (x1 - x0) * f,
                            y: y0 + (y1 - y0) * f,
                            delta_ms: 0,
                            interp: false,
                        },
                        t_ms: acc + dur * f,
                    });
                }
                // 终点 motion @ acc+dur。
                out.push(PlannedEvent {
                    event: RecordEvent::Motion { x: *x1, y: *y1, delta_ms: 0, interp: false },
                    t_ms: acc + dur,
                });
                acc += dur;
            }
            // Click（按钮修复，主人 2026-12-21）：click 开始时刻 t = acc +
            // delta（与上一事件间隔）；展开成 motion @ t -> press @ t +
            // min(CLICK_PRESS_DELAY_MS, dur/3) -> release @ t + dur；acc 推进
            // t + dur（click 占据 duration 时间，下一事件基准）。
            RecordEvent::Click { btn, x, y, duration_ms, delta_ms } => {
                let dur = *duration_ms as f64 * gap_scale as f64;
                let t = if first {
                    0.0
                } else {
                    acc + *delta_ms as f64 * gap_scale as f64
                };
                // press 延迟 = min(10ms, duration/3)（dur 已乘 gap_scale）。
                let press_gap = (CLICK_PRESS_DELAY_MS as f64).min(dur / 3.0);
                // press 之前先发 motion 到点击坐标。
                out.push(PlannedEvent {
                    event: RecordEvent::Motion { x: *x, y: *y, delta_ms: 0, interp: false },
                    t_ms: t,
                });
                // press @ t + press_gap。
                out.push(PlannedEvent {
                    event: RecordEvent::Button { btn: *btn, pressed: true, delta_ms: 0, pos: Some([*x, *y]) },
                    t_ms: t + press_gap,
                });
                // release @ t + dur。
                out.push(PlannedEvent {
                    event: RecordEvent::Button { btn: *btn, pressed: false, delta_ms: 0, pos: Some([*x, *y]) },
                    t_ms: t + dur,
                });
                first = false;
                acc = t + dur;
            }
            _ => {
                // delta 语义（主人需求 2026-12-21 ①）：delta_ms = 与上一事件的时间
                // 增量；第一个事件 t=0（其 delta ≈ 0，与录制起点间隔可忽略）。
                let t = if first {
                    0.0
                } else {
                    acc + ev.delta_ms() as f64 * gap_scale as f64
                };
                out.push(PlannedEvent { event: ev, t_ms: t });
                acc = t;
                first = false;
            }
        }
    }
    interp_expand(&out)
}

/// 循环展开：LoopStart{count}..LoopEnd 配对的段重复 count 次（主人 BUG 4，
/// v2 格式替代旧「Loop 标记在段尾」语义）。
///
/// 展开语义（时间处理与旧版一致）：原段本身算 1 次；重复段第一个事件 delta
/// 置 0（紧接上一段末尾，段间无间隔），段内其余事件 delta 不变（段内相对
/// 间隔保持）；段后事件 delta 不变（保持原间隔、时间单调）。空段或 count=0
/// 的循环直接丢弃（标记不进输出）。
///
/// 嵌套循环：内层先展开（内层重复结果作为外层段内容），外层段再整体重复。
/// 未配对标记（LoopStart 无 LoopEnd / LoopEnd 无 LoopStart）：标记忽略、
/// 事件原样保留不重复（validate 报错提示；回放防御性处理不 panic）。
fn loop_expand(events: &[RecordEvent]) -> Vec<RecordEvent> {
    expand_segment(events)
}

/// 递归展开一个事件段：遇到 LoopStart 找配对 LoopEnd（嵌套 depth 计数），
/// 段内容递归展开（内层先展开）后重复 count 次；未配对标记忽略（防御）。
fn expand_segment(events: &[RecordEvent]) -> Vec<RecordEvent> {
    let mut out: Vec<RecordEvent> = Vec::new();
    let mut i = 0usize;
    while i < events.len() {
        if let RecordEvent::LoopStart { count } = &events[i] {
            // 找配对的 LoopEnd（嵌套 depth 计数：内层 LoopStart 加深）。
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < events.len() {
                match &events[j] {
                    RecordEvent::LoopStart { .. } => depth += 1,
                    RecordEvent::LoopEnd => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let count = *count;
            if j < events.len() {
                // 配对找到：段 = events[i+1..j]（不含两个标记）。
                let seg = &events[i + 1..j];
                if !seg.is_empty() && count > 0 {
                    // 内层先展开（嵌套循环）。
                    let inner = expand_segment(seg);
                    // 重复 count 次（原段算 1 次；重复段首事件 delta 置 0）。
                    for k in 0..count {
                        for (m, e) in inner.iter().enumerate() {
                            if k == 0 || m > 0 {
                                out.push(e.clone());
                            } else {
                                out.push(zero_delta(e));
                            }
                        }
                    }
                }
                i = j + 1; // 跳过 LoopEnd。
            } else {
                // 未配对 LoopStart：标记忽略，剩余事件原样保留（防御）。
                out.extend_from_slice(&events[i + 1..]);
                break;
            }
        } else if matches!(events[i], RecordEvent::LoopEnd) {
            // 未配对 LoopEnd：忽略（防御）。
            i += 1;
        } else {
            out.push(events[i].clone());
            i += 1;
        }
    }
    out
}

/// 复制事件并把 delta 置 0（循环展开的重复段首事件用；坐标/按钮/键内容不变，
/// Button 的 pos 保留）。
fn zero_delta(ev: &RecordEvent) -> RecordEvent {
    match ev {
        RecordEvent::Motion { x, y, interp, .. } => RecordEvent::Motion {
            x: *x,
            y: *y,
            delta_ms: 0,
            interp: *interp,
        },
        RecordEvent::Button { btn, pressed, pos, .. } => RecordEvent::Button {
            btn: *btn,
            pressed: *pressed,
            delta_ms: 0,
            pos: *pos,
        },
        RecordEvent::Key { combo, pressed, .. } => RecordEvent::Key {
            combo: combo.clone(),
            pressed: *pressed,
            delta_ms: 0,
        },
        RecordEvent::Mark { start, .. } => RecordEvent::Mark {
            start: *start,
            delta_ms: 0,
        },
        // InterpMotion 的 duration_ms 是它自己的时间属性（插值持续时间），
        // 复制段时保持原值（不能置 0，否则插值瞬间完成）。
        RecordEvent::InterpMotion { .. } => ev.clone(),
        // Click 的 duration_ms 同理保留（置 0 会瞬间 release）；delta 置 0。
        RecordEvent::Click { btn, x, y, duration_ms, .. } => RecordEvent::Click {
            btn: *btn,
            x: *x,
            y: *y,
            duration_ms: *duration_ms,
            delta_ms: 0,
        },
        RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. } => ev.clone(),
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
                    delta_ms: 0, // 插值点不保留原始 delta（回放用 t_ms）
                    interp: false,
                },
                t_ms: p.t_ms + span * f,
            });
        }
    }
    result
}

/// 逐事件注入（按时间序 × pacing 等待；Button 带 pos 先 motion 再注入；Mark 不注入）。
fn inject_plan(
    plan: &[PlannedEvent],
    target: &impl ReplayTarget,
    pacing: f32,
) -> Result<(), ReplayError> {
    let pacing = pacing.max(0.0) as f64;
    // 回放光标：Button 带 pos 时先 motion 到 pos（主人 BUG 2）；pos=None
    // （旧格式/手写无坐标）用最近 Motion 事件坐标（旧行为，DESIGN.md 6）。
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
            RecordEvent::Button { btn, pressed, pos, .. } => {
                // 主人 BUG 2：先 motion 把鼠标调到点击位置（更新 cursor），
                // 再注入 button——保证回放点击落在录制时的位置。
                if let Some([x, y]) = pos {
                    cursor = (*x, *y);
                    target.inject_motion(*x, *y)?;
                }
                target.inject_button(cursor.0, cursor.1, *btn, *pressed)?;
            }
            RecordEvent::Key { combo, pressed, .. } => {
                target.inject_key(combo, *pressed)?;
            }
            RecordEvent::Mark { .. } => {} // 标记不注入（编辑/裁剪用）
            RecordEvent::LoopStart { .. } | RecordEvent::LoopEnd | RecordEvent::ScaleGap { .. } => {} // 展开阶段已处理
            RecordEvent::InterpMotion { .. } => {} // 展开阶段已消费（插值 motion 已展开）
            RecordEvent::Click { .. } => {} // 展开阶段已消费（展开成 motion + press + release）
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ 测试（InterpMotion 展开 + 循环展开）

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RECORDING_VERSION;

    /// InterpMotion 展开：duration=100ms → steps=ceil(100/16)=7，起点 + 6 中间点
    /// + 终点 = 8 个 motion 注入；坐标线性插值 0 → 100；时间 0 → 100。
    #[test]
    fn interp_motion_expands_to_motion_events() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 0.0, y: 0.0, delta_ms: 0, interp: false },
                RecordEvent::InterpMotion { x0: 0.0, y0: 0.0, x1: 100.0, y1: 0.0, duration_ms: 100 },
                RecordEvent::Motion { x: 100.0, y: 0.0, delta_ms: 50, interp: false },
            ],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        // 事件 0（t=0）+ InterpMotion 展开（8 个 motion，t=0..100）+ 事件 2（t=150）。
        assert_eq!(plan.len(), 1 + 8 + 1);
        // InterpMotion 展开的 motion：起点 (0,0) @ t=0，终点 (100,0) @ t=100。
        let interp_motions: Vec<&PlannedEvent> = plan[1..9]
            .iter()
            .filter(|p| matches!(p.event, RecordEvent::Motion { .. }))
            .collect();
        assert_eq!(interp_motions.len(), 8);
        assert_eq!(interp_motions.first().unwrap().t_ms, 0.0);
        assert_eq!(interp_motions.last().unwrap().t_ms, 100.0);
        // 坐标线性插值：首点 x=0，末点 x=100，中间点单调递增。
        let xs: Vec<f64> = interp_motions
            .iter()
            .map(|p| match &p.event {
                RecordEvent::Motion { x, .. } => *x,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(xs.first(), Some(&0.0));
        assert_eq!(xs.last(), Some(&100.0));
        for w in xs.windows(2) {
            assert!(w[0] < w[1], "插值 x 非单调: {xs:?}");
        }
        // 最后一个事件（普通 Motion）t = 100 + 50 = 150。
        assert_eq!(plan.last().unwrap().t_ms, 150.0);
    }

    /// ScaleGap 影响 InterpMotion 的 duration（间隔倍率作用于插值时间）。
    #[test]
    fn interp_motion_respects_gap_scale() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 0.0, y: 0.0, delta_ms: 0, interp: false },
                RecordEvent::ScaleGap { factor: 2.0 },
                RecordEvent::InterpMotion { x0: 0.0, y0: 0.0, x1: 10.0, y1: 0.0, duration_ms: 50 },
            ],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        // InterpMotion duration 50 × gap_scale 2.0 = 100ms → 终点 t = 0 + 100。
        let last = plan.last().unwrap();
        match &last.event {
            RecordEvent::Motion { x, .. } => assert_eq!(*x, 10.0),
            e => panic!("expected Motion, got {e:?}"),
        }
        assert_eq!(last.t_ms, 100.0);
    }

    /// 空 InterpMotion（duration=0）：steps clamp 1，起点 = 终点同一时刻。
    #[test]
    fn interp_motion_zero_duration() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 5.0, y: 5.0, delta_ms: 0, interp: false },
                RecordEvent::InterpMotion { x0: 0.0, y0: 0.0, x1: 10.0, y1: 0.0, duration_ms: 0 },
            ],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        // steps = ceil(0/16) = 0 → clamp 1 → 起点 1 点（无中间点、无终点？）。
        // 实现：起点 push + for k in 1..1 空 + 终点 push = 2 点（同一时刻 t=0）。
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[1].t_ms, 0.0);
        assert_eq!(plan[2].t_ms, 0.0);
    }

    /// 循环展开（v2 LoopStart/LoopEnd 配对，主人 BUG 4）：[M0, LoopStart(2),
    /// M1, M2, LoopEnd] -> 段 [M1, M2] 重复 2 次 = [M0, M1, M2, M1(Δ0), M2]；
    /// 重复段首事件（M1）delta 置 0 紧接上一段。
    #[test]
    fn loop_start_end_expands_segment() {
        let m = |x: f64, d: u64| RecordEvent::Motion { x, y: 0.0, delta_ms: d, interp: false };
        let events = vec![
            m(0.0, 0),
            RecordEvent::LoopStart { count: 2 },
            m(10.0, 100),
            m(20.0, 100),
            RecordEvent::LoopEnd,
        ];
        let plan = expand(&events);
        // count=2 = 段总共播 2 次（原段 1 次 + 重复 1 次）：段 [M1, M2] 2 事件
        // ×2 = 4 个 + 段外 M0 = 5 个（LoopStart/LoopEnd 不进输出）。
        assert_eq!(plan.len(), 5, "{:?}", plan.iter().map(|p| &p.event).collect::<Vec<_>>());
        // 时间：M0@0 / M1@100 / M2@200 / 重复段 M1(Δ0)@200（紧接）/ M2@300。
        let ts: Vec<f64> = plan.iter().map(|p| p.t_ms).collect();
        assert_eq!(ts, vec![0.0, 100.0, 200.0, 200.0, 300.0]);
    }

    /// 嵌套循环（内层先展开）：[LoopStart(2), M0, LoopStart(3), M1, LoopEnd,
    /// LoopEnd] -> 内层段 [M1] 重复 3 次，外层段 [M0, M1×3] 重复 2 次。
    #[test]
    fn nested_loop_expands_inner_first() {
        let m = |x: f64, d: u64| RecordEvent::Motion { x, y: 0.0, delta_ms: d, interp: false };
        let events = vec![
            RecordEvent::LoopStart { count: 2 },
            m(0.0, 0),
            RecordEvent::LoopStart { count: 3 },
            m(10.0, 100),
            RecordEvent::LoopEnd,
            RecordEvent::LoopEnd,
        ];
        let plan = expand(&events);
        // 内层：M1 ×3；外层：[M0, M1, M1, M1] ×2 = 8 个事件。
        assert_eq!(plan.len(), 8);
    }

    /// 未配对标记防御：LoopStart 无 LoopEnd -> 标记忽略、事件原样保留不重复；
    /// 孤立 LoopEnd -> 忽略。
    #[test]
    fn unmatched_loop_markers_defensive() {
        let m = |x: f64, d: u64| RecordEvent::Motion { x, y: 0.0, delta_ms: d, interp: false };
        // LoopStart 无 LoopEnd：事件原样保留（不重复）。
        let events = vec![m(0.0, 0), RecordEvent::LoopStart { count: 5 }, m(10.0, 100)];
        let plan = expand(&events);
        assert_eq!(plan.len(), 2, "未配对 LoopStart 不重复: {:?}", plan);
        // 孤立 LoopEnd：忽略。
        let events2 = vec![m(0.0, 0), RecordEvent::LoopEnd, m(10.0, 100)];
        let plan2 = expand(&events2);
        assert_eq!(plan2.len(), 2);
    }

    /// Button pos 回放（主人 BUG 2）：Button 带 pos 时回放先 inject_motion(pos)
    /// 再 inject_button；pos=None 退回光标坐标（旧行为）。
    #[test]
    fn button_pos_injects_motion_first() {
        use std::sync::{Arc, Mutex};
        // 轻量 mock：记录注入序列。
        struct Mock {
            log: Mutex<Vec<String>>,
        }
        impl ReplayTarget for Mock {
            fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError> {
                self.log.lock().unwrap().push(format!("motion {x},{y}"));
                Ok(())
            }
            fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError> {
                self.log.lock().unwrap().push(format!("button {x},{y} {btn} {pressed}"));
                Ok(())
            }
            fn inject_key(&self, _combo: &KeyCombo, _pressed: bool) -> Result<(), ReplayError> {
                Ok(())
            }
            fn inject_text(&self, _text: &str) -> Result<(), ReplayError> {
                Ok(())
            }
            fn inject_scroll(&self, _dx: i32, _dy: i32) -> Result<(), ReplayError> {
                Ok(())
            }
            fn set_input_gate(&self, _open: bool) {}
        }
        let mock = Mock { log: Mutex::new(Vec::new()) };
        // 注意：pacing=0 全速（测试不等待）。
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                // pos=None 的 Button（旧格式）：用光标 (0,0)。
                RecordEvent::Button { btn: 0x110, pressed: true, delta_ms: 0, pos: None },
                // pos=Some 的 Button：先 motion 到 (50,60) 再 button。
                RecordEvent::Button { btn: 0x110, pressed: false, delta_ms: 0, pos: Some([50.0, 60.0]) },
            ],
            pacing: 0.0,
        };
        replay(&rec, &mock).unwrap();
        let log = mock.log.lock().unwrap();
        assert_eq!(
            *log,
            vec![
                "button 0,0 272 true".to_string(),
                "motion 50,60".to_string(),
                "button 50,60 272 false".to_string(),
            ],
            "pos 有的先 motion 再 button；pos=None 用光标"
        );
    }

    /// Click 展开（按钮修复）：Click(duration=100, delta=50) -> motion @ t、
    /// press @ t + min(10, 100/3)=t+10、release @ t + 100；click 开始时刻
    /// t = 上一事件 acc + delta。
    #[test]
    fn click_expands_motion_press_release() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 0.0, y: 0.0, delta_ms: 0, interp: false },
                RecordEvent::Click { btn: 0x110, x: 50.0, y: 60.0, duration_ms: 100, delta_ms: 50 },
            ],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        // 普通 motion@0 + Click 展开 3 事件。
        assert_eq!(plan.len(), 4, "{:?}", plan);
        assert_eq!(plan[0].t_ms, 0.0);
        // click 开始 @ acc(0) + delta(50) = 50：motion(50,60)。
        assert_eq!(plan[1].t_ms, 50.0);
        assert!(matches!(plan[1].event, RecordEvent::Motion { x: 50.0, y: 60.0, .. }));
        // press @ 50 + min(10, 100/3=33.3) = 60。
        assert_eq!(plan[2].t_ms, 60.0);
        assert!(matches!(plan[2].event, RecordEvent::Button { pressed: true, .. }));
        // release @ 50 + 100 = 150。
        assert_eq!(plan[3].t_ms, 150.0);
        assert!(matches!(plan[3].event, RecordEvent::Button { pressed: false, .. }));
    }

    /// Click 短按：duration=15 -> press_gap = min(10, 15/3=5) = 5（短按不让
    /// press 拖到 release 之后）。
    #[test]
    fn click_short_press_gap() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![RecordEvent::Click { btn: 0x110, x: 0.0, y: 0.0, duration_ms: 15, delta_ms: 0 }],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        assert_eq!(plan.len(), 3);
        // 首个事件 t=0：motion@0、press@0+min(10,5)=5、release@0+15=15。
        assert_eq!(plan[1].t_ms, 5.0, "短按 press 延迟 = min(10, dur/3) = 5");
        assert_eq!(plan[2].t_ms, 15.0);
    }

    /// Click 后续事件的时间基准：click 占据 duration 时间，下一事件从
    /// click 开始 + duration 起算 delta。
    #[test]
    fn click_advances_acc_by_duration() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: vec![
                RecordEvent::Click { btn: 0x110, x: 0.0, y: 0.0, duration_ms: 100, delta_ms: 0 },
                RecordEvent::Motion { x: 10.0, y: 10.0, delta_ms: 200, interp: false },
            ],
            pacing: 1.0,
        };
        let plan = expand(&rec.events);
        // click：motion@0、press@10、release@100；acc 推进到 100。
        // 后续 motion @ 100 + 200 = 300。
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[3].t_ms, 300.0);
    }
}
