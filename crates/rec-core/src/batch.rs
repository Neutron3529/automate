// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 批量指令（BatchPlan）：rec-gui -> automate 的批量回放协议（rec 架构重构阶段 2）。
//!
//! 背景（主人裁定的 rec 架构）：rec-gui 做复杂的 sleep/goto/循环展开逻辑，产出
//! **展开后的事件流**；automate 接收批量指令（本类型），负责 BatchPlan.loop 级的
//! 循环展开 + 按时间序调度（automate 侧指令处理子线程执行，见 automate
//! src/control/batch.rs）。
//!
//! JSON 格式（与 [`Recording`] 兼容：rec-gui 可直接发 Recording 的 JSON + loop 字段，
//! 经 [`BatchPlan::from_recording`] / [`BatchPlan::to_recording`] 互转）：
//!
//! ```json
//! {
//!   "version": 2,
//!   "loop": 3,
//!   "events": [ { "Motion": { "x": 1.0, "y": 2.0, "delta_ms": 0, "interp": false } }, ... ],
//!   "pacing": 1.0
//! }
//! ```
//!
//! - `version`：格式版本（当前与 [`RECORDING_VERSION`] 一致 = 1）。
//! - `loop`：循环次数，非负整数；**0 = 无限循环**。Rust 侧用
//!   `Option<NonZeroUsize>` 语义（[`LoopCount`]：None = 无限循环 / Some(n) = 循环 n 次）。
//! - `events`：[`RecordEvent`] 序列（delta_ms 相对时间；sleep/goto 已由 rec-gui 展开）。
//! - `pacing`：回放速度倍率（间隔倍率，与 Recording.pacing 同语义：1.0 = 原速，
//!   >1 放慢，<1 加速）；缺省 1.0。

use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize, de::Deserializer, ser::Serializer};

use crate::types::{RecordEvent, Recording, DEFAULT_PACING, RECORDING_VERSION};

// ------------------------------------------------------------------
// 循环次数（JSON u64，0 = 无限循环；Rust 侧 Option<NonZeroUsize>）
// ------------------------------------------------------------------

/// 循环次数（批量指令的 `loop` 字段）。
///
/// 表示（主人任务书：Option<NonZeroUsize> 语义，0 映射为无限循环）：
/// - JSON `"loop": 0` -> [`LoopCount::infinite`]（None，无限循环）；
/// - JSON `"loop": n`（n > 0）-> Some(n)，回放 n 次；
/// - 字段缺省 -> 回放 1 次（[`LoopCount::default`]，兼容直接发 Recording JSON）。
///
/// serde 编码为 u64（序列化：None -> 0 / Some(n) -> n；反序列化：0 -> None）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopCount(Option<NonZeroUsize>);

impl LoopCount {
    /// 无限循环（JSON "loop": 0）。
    pub fn infinite() -> Self {
        Self(None)
    }

    /// 循环 n 次（n = 0 时语义等同无限循环——NonZeroUsize 构造失败即 None）。
    pub fn times(n: usize) -> Self {
        Self(NonZeroUsize::new(n))
    }

    /// 是否无限循环。
    pub fn is_infinite(self) -> bool {
        self.0.is_none()
    }

    /// 循环次数（None = 无限循环）。
    pub fn get(self) -> Option<usize> {
        self.0.map(|n| n.get())
    }

    /// JSON 数字 -> LoopCount：0（或超出 usize 范围的值）= 无限循环，n > 0 = 循环 n 次。
    pub fn from_u64(n: u64) -> Self {
        match usize::try_from(n) {
            // 0 或 32 位平台溢出 -> 无限循环（防御：超大循环次数等同无限，stop 退出）。
            Ok(0) | Err(_) => Self::infinite(),
            Ok(k) => Self(NonZeroUsize::new(k)),
        }
    }
}

impl Serialize for LoopCount {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // None（无限循环）编码为 0；Some(n) 编码为 n。
        s.serialize_u64(self.get().map(|k| k as u64).unwrap_or(0))
    }
}

impl<'de> Deserialize<'de> for LoopCount {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from_u64(u64::deserialize(d)?))
    }
}

// ------------------------------------------------------------------
// 批量指令（BatchPlan）
// ------------------------------------------------------------------

/// 批量指令：版本 + 循环次数 + 事件流 + 回放速度倍率。
///
/// rec-gui 发送（单行紧凑 JSON），automate 指令处理子线程解析执行：
/// loop 级循环展开（子线程）+ 按时间序调度（delta_ms × pacing）+ 模拟命令注入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchPlan {
    /// 格式版本（当前与 [`RECORDING_VERSION`] 一致 = 1）。
    pub version: u32,
    /// 循环次数（JSON "loop"：0 = 无限循环；缺省 = 回放 1 次）。
    ///
    /// 字段名 `r#loop` 是 Rust 关键字转义，serde 序列化键名为 "loop"。
    #[serde(default)]
    pub r#loop: LoopCount,
    /// 事件流（时间序；delta_ms 相对时间，sleep/goto 已由 rec-gui 展开）。
    ///
    /// 复用 [`RecordEvent`]（Motion/Button/Key + delta_ms；Loop/ScaleGap/Mark 编辑标记
    /// 也兼容——子线程展开时经 [`crate::replay::expand`] 消费）。
    pub events: Vec<RecordEvent>,
    /// 回放速度倍率（间隔倍率，与 [`Recording`] 的 pacing 同语义：1.0 = 原速，
    /// >1 放慢，<1 加速，0 = 全速）；缺省 1.0。
    #[serde(default = "default_pacing")]
    pub pacing: f32,
}

fn default_pacing() -> f32 {
    DEFAULT_PACING
}

impl Default for LoopCount {
    /// 缺省循环次数：回放 1 次（兼容 rec-gui 直接发 Recording JSON 不带 loop 字段）。
    fn default() -> Self {
        Self::times(1)
    }
}

impl BatchPlan {
    /// 从 [`Recording`] + 循环次数构造（rec-gui 直接发 Recording 数据 + loop 的转换路径）。
    pub fn from_recording(rec: &Recording, r#loop: LoopCount) -> Self {
        Self {
            version: rec.version,
            r#loop,
            events: rec.events.clone(),
            pacing: rec.pacing,
        }
    }

    /// 转回 [`Recording`]（loop 信息丢弃——Recording 格式无 loop 字段；pacing/events 保留）。
    pub fn to_recording(&self) -> Recording {
        Recording {
            version: self.version,
            events: self.events.clone(),
            pacing: self.pacing,
        }
    }
}

/// 解析批量指令错误。
#[derive(Debug, thiserror::Error)]
pub enum BatchPlanError {
    /// JSON 解析失败（格式非法）。
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// 批量指令版本不支持（当前只认 [`RECORDING_VERSION`]）。
    #[error("unsupported batch plan version {0}")]
    Version(u32),
}

/// 解析批量指令 JSON（单行紧凑；版本校验失败报 [`BatchPlanError::Version`]）。
pub fn parse_batch_plan(json: &str) -> Result<BatchPlan, BatchPlanError> {
    let plan: BatchPlan = serde_json::from_str(json)?;
    if plan.version != RECORDING_VERSION {
        return Err(BatchPlanError::Version(plan.version));
    }
    Ok(plan)
}

// ------------------------------------------------------------------
// 单元测试（JSON 格式 + 解析 + 转换）
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KeyCombo, ModMask};
    use crate::keycode::BTN_LEFT;

    /// 最小事件样本（Motion + Button + Key，serde tag 默认形态；v2 Button 带 pos）。
    fn sample_events() -> Vec<RecordEvent> {
        vec![
            RecordEvent::Motion { x: 10.0, y: 20.0, delta_ms: 0, interp: false },
            RecordEvent::Button { btn: BTN_LEFT, pressed: true, delta_ms: 100, pos: Some([10.0, 20.0]) },
            RecordEvent::Key {
                combo: KeyCombo { modifiers: ModMask::CTRL, key: "a".to_string() },
                pressed: true,
                delta_ms: 200,
            },
        ]
    }

    /// 完整 JSON 解析：version/loop/events/pacing 全字段（v2）。
    #[test]
    fn parse_full_json() {
        let json = r#"{"version":2,"loop":3,"events":[{"Motion":{"x":10.0,"y":20.0,"delta_ms":0,"interp":false}}],"pacing":2.0}"#;
        let plan = parse_batch_plan(json).unwrap();
        assert_eq!(plan.version, 2);
        assert_eq!(plan.r#loop.get(), Some(3));
        assert!(!plan.r#loop.is_infinite());
        assert_eq!(plan.events.len(), 1);
        assert!((plan.pacing - 2.0).abs() < f32::EPSILON);
    }

    /// loop=0 -> 无限循环（None）；序列化回去也是 0。
    #[test]
    fn parse_loop_zero_is_infinite() {
        let json = r#"{"version":2,"loop":0,"events":[]}"#;
        let plan = parse_batch_plan(json).unwrap();
        assert!(plan.r#loop.is_infinite());
        assert_eq!(plan.r#loop.get(), None);
        // round-trip：序列化后 loop 字段仍为 0。
        let out = serde_json::to_string(&plan.r#loop).unwrap();
        assert_eq!(out, "0");
    }

    /// loop 缺省 -> 回放 1 次（兼容直接发 Recording JSON）；pacing 缺省 1.0。
    #[test]
    fn parse_defaults_loop_and_pacing() {
        let json = r#"{"version":2,"events":[{"Motion":{"x":1.0,"y":2.0,"delta_ms":5,"interp":false}}]}"#;
        let plan = parse_batch_plan(json).unwrap();
        assert_eq!(plan.r#loop.get(), Some(1));
        assert!((plan.pacing - 1.0).abs() < f32::EPSILON);
    }

    /// LoopCount serde round-trip：infinite <-> 0，times(n) <-> n。
    #[test]
    fn loop_count_serde_roundtrip() {
        assert_eq!(serde_json::to_string(&LoopCount::infinite()).unwrap(), "0");
        assert_eq!(serde_json::to_string(&LoopCount::times(5)).unwrap(), "5");
        assert!(LoopCount::from_u64(0).is_infinite());
        assert_eq!(LoopCount::from_u64(7).get(), Some(7));
        // times(0) 语义 = 无限循环（NonZeroUsize 构造失败）。
        assert!(LoopCount::times(0).is_infinite());
        let zero: LoopCount = serde_json::from_str("0").unwrap();
        assert!(zero.is_infinite());
        let forty_two: LoopCount = serde_json::from_str("42").unwrap();
        assert_eq!(forty_two.get(), Some(42));
    }

    /// 版本不匹配报错（Version 错误，不是 Json 错误；v2 当前，用 999 测不匹配）。
    #[test]
    fn parse_version_mismatch_errors() {
        let json = r#"{"version":999,"loop":1,"events":[]}"#;
        match parse_batch_plan(json) {
            Err(BatchPlanError::Version(999)) => {}
            other => panic!("expected Version(2), got {other:?}"),
        }
    }

    /// 非法 JSON 报错（Json 错误，不 panic）。
    #[test]
    fn parse_bad_json_errors() {
        assert!(parse_batch_plan("not json").is_err());
        // events 类型错误（delta_ms 是字符串）。
        assert!(parse_batch_plan(
            r#"{"version":2,"loop":1,"events":[{"Motion":{"x":1.0,"y":2.0,"delta_ms":"oops","interp":false}}]}"#
        )
        .is_err());
    }

    /// Recording <-> BatchPlan 互转（rec-gui 直接发 Recording 数据的兼容路径）。
    #[test]
    fn recording_roundtrip() {
        let rec = Recording {
            version: RECORDING_VERSION,
            events: sample_events(),
            pacing: 1.5,
        };
        let plan = BatchPlan::from_recording(&rec, LoopCount::times(2));
        assert_eq!(plan.version, RECORDING_VERSION);
        assert_eq!(plan.r#loop.get(), Some(2));
        assert_eq!(plan.events, rec.events);
        assert!((plan.pacing - 1.5).abs() < f32::EPSILON);
        // to_recording：events/pacing 保留，loop 丢弃。
        let back = plan.to_recording();
        assert_eq!(back.events, rec.events);
        assert!((back.pacing - 1.5).abs() < f32::EPSILON);
        assert_eq!(back.version, RECORDING_VERSION);
    }

    /// 完整 BatchPlan 的 JSON round-trip（序列化 -> 反序列化相等）。
    #[test]
    fn batch_plan_json_roundtrip() {
        let plan = BatchPlan {
            version: RECORDING_VERSION,
            r#loop: LoopCount::infinite(),
            events: sample_events(),
            pacing: 1.0,
        };
        let json = serde_json::to_string(&plan).unwrap();
        // 序列化键名是 "loop"（r#loop 转义还原）。
        assert!(json.contains(r#""loop":0"#), "json: {json}");
        let parsed = parse_batch_plan(&json).unwrap();
        assert_eq!(parsed, plan);
    }

    /// 编辑标记事件（LoopStart/LoopEnd/ScaleGap/Mark）也兼容解析（子线程 expand 消费）。
    #[test]
    fn parse_events_with_edit_markers() {
        let json = r#"{"version":2,"loop":1,"events":[
            {"Motion":{"x":1.0,"y":2.0,"delta_ms":0,"interp":false}},
            {"LoopStart":{"count":2}},
            "LoopEnd",
            {"ScaleGap":{"factor":0.5}},
            {"Mark":{"start":true,"delta_ms":0}}
        ]}"#;
        let plan = parse_batch_plan(json).unwrap();
        assert_eq!(plan.events.len(), 5);
        assert!(matches!(plan.events[1], RecordEvent::LoopStart { count: 2 }));
        assert!(matches!(plan.events[2], RecordEvent::LoopEnd));
        assert!(matches!(plan.events[3], RecordEvent::ScaleGap { .. }));
    }
}
