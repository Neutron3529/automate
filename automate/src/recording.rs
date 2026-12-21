// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! recording.rs —— 结构化录制/回放薄层（re-export rec_core + proxy 适配）。
//!
//! 录制/回放/编辑逻辑已抽到独立 crate [`rec_core`]（crates/rec-core，主人裁定：
//! 录制/回放功能独立成 crate 方便其他程序复用，见 DESIGN.md 3.10）。本文件保留：
//! - re-export rec_core 全部类型/函数（宿主引用路径 `crate::recording::*` 不变）；
//! - proxy <-> rec_core 类型转换（[`tap_to_rec`] / [`rec_to_proxy_combo`] /
//!   [`proxy_to_rec_combo`]）；
//! - [`TapRecorder`]：proxy::TapSink 适配器（own Recorder 场景；seat.rs 的
//!   SharedRecorderTap 是共享场景，同思路）；
//! - `AppConn` 的 [`ReplayTarget`] 实现（rec_core 类型 -> proxy 注入 API）。
//!
//! 设计要点（主人裁定汇总，见 DESIGN.md 8.6 / rec-core 文档）：
//! - JSON 格式（version=1），不兼容旧 M/B-K 格式（根本没正式录过）；
//! - arm/mark/stop 起终点：Arming 态纯 Motion 不记录（忽略开头移动鼠标），
//!   第一个 Button/Key 才转 Recording 并开始记录；
//! - loop / scale_gap / motion interp 三种编辑指令（回放时展开）；
//! - 回放前置 set_input_gate(false) 过滤人工操作（真人同时动鼠标不干扰应用），
//!   回放毕恢复 true；
//! - 坐标语义（DESIGN.md 6）：全程 surface-local——录制 tap 坐标与回放注入坐标
//!   同坐标系，round-trip 一致（录什么坐标就回放什么坐标）。

use std::sync::Mutex;

use crate::proxy::{AppConn, KeyCombo, ModMask, TapSink, TappedEvent};

// re-export：宿主引用路径 `crate::recording::*` / `automate::recording::*` 不变。
pub use rec_core::{
    edit, keycode,
    parse_batch_plan,
    parse_recording,
    record::{save_recording, RecCommand, Recorder, RecState},
    replay::{expand, replay, PlannedEvent, ReplayError, ReplayTarget},
    types::{KeyCombo as RecKeyCombo, ModMask as RecModMask, RecordEvent, Recording, TappedEvent as RecTappedEvent, RECORDING_VERSION},
    // 批量指令（rec 架构重构阶段 2：rec-gui -> automate 回放协议，见 rec_core::batch）。
    batch::{BatchPlan, BatchPlanError, LoopCount},
    keycode_to_key,
    set_delta_ms, set_interp, merge_clicks, set_loop_count, set_pacing, set_scale_gap, shift_ts, trim, trim_motion_to_interp, validate,
    event_summary, delete_event, insert_event, move_event,
};

// ------------------------------------------------------------------
// proxy <-> rec_core 类型转换
// ------------------------------------------------------------------

/// proxy::TappedEvent -> rec_core::TappedEvent（tap 回调喂 Recorder 用）。
pub fn tap_to_rec(ev: &TappedEvent) -> RecTappedEvent {
    match ev {
        TappedEvent::Motion { x, y } => RecTappedEvent::Motion { x: *x, y: *y },
        TappedEvent::Button { btn, pressed } => RecTappedEvent::Button { btn: *btn, pressed: *pressed },
        TappedEvent::Key { keycode, pressed } => RecTappedEvent::Key { keycode: *keycode, pressed: *pressed },
    }
}

/// rec_core::KeyCombo -> proxy::KeyCombo（回放注入方向；位定义一致，按位转）。
pub fn rec_to_proxy_combo(c: &RecKeyCombo) -> KeyCombo {
    KeyCombo {
        modifiers: rec_mods(c.modifiers),
        key: c.key.clone(),
    }
}

/// proxy::KeyCombo -> rec_core::KeyCombo（录制方向；位定义一致，按位转）。
pub fn proxy_to_rec_combo(c: &KeyCombo) -> RecKeyCombo {
    RecKeyCombo {
        modifiers: proxy_mods(c.modifiers),
        key: c.key.clone(),
    }
}

/// proxy::ModMask -> rec_core::ModMask（按位重建）。
fn proxy_mods(m: ModMask) -> RecModMask {
    let mut r = RecModMask::EMPTY;
    if m.contains(ModMask::SHIFT) {
        r = r.with(RecModMask::SHIFT);
    }
    if m.contains(ModMask::CTRL) {
        r = r.with(RecModMask::CTRL);
    }
    if m.contains(ModMask::ALT) {
        r = r.with(RecModMask::ALT);
    }
    if m.contains(ModMask::SUPER) {
        r = r.with(RecModMask::SUPER);
    }
    r
}

/// rec_core::ModMask -> proxy::ModMask（按位重建）。
fn rec_mods(m: RecModMask) -> ModMask {
    let mut p = ModMask::EMPTY;
    if m.contains(RecModMask::SHIFT) {
        p = p.with(ModMask::SHIFT);
    }
    if m.contains(RecModMask::CTRL) {
        p = p.with(ModMask::CTRL);
    }
    if m.contains(RecModMask::ALT) {
        p = p.with(ModMask::ALT);
    }
    if m.contains(RecModMask::SUPER) {
        p = p.with(ModMask::SUPER);
    }
    p
}

// ------------------------------------------------------------------
// TapRecorder：proxy::TapSink 适配器（own Recorder 场景）
// ------------------------------------------------------------------

/// Recorder 的 TapSink 适配器（接到 AppConn::set_tap）。
///
/// Recorder::on_tap 需要 &mut self（状态机），而 TapSink::on_input 是 &self，
/// 用 Mutex 包一层：转发线程回调时 lock 后转调（proxy::TappedEvent 先转
/// rec_core::TappedEvent 再喂）。Recorder 字段全 Send，TapRecorder 满足
/// set_tap 的 `Box<dyn TapSink + Send>` 要求。
///
/// 注：seat.rs 的 SharedRecorderTap 是同思路的「共享 Recorder」adapter
/// （Recorder 由控制平面持有，rec 指令 apply Arm/Stop + save 操作同一实例）。
pub struct TapRecorder {
    inner: Mutex<Recorder>,
}

impl TapRecorder {
    /// 用现有 Recorder 构造适配器。
    pub fn new(recorder: Recorder) -> Self {
        Self {
            inner: Mutex::new(recorder),
        }
    }

    /// 借出内部 Recorder（查询 events/state；on_input 回调期间可能短暂竞争）。
    pub fn recorder(&self) -> std::sync::MutexGuard<'_, Recorder> {
        self.inner.lock().unwrap()
    }
}

impl TapSink for TapRecorder {
    fn on_input(&self, ev: &TappedEvent) {
        // lock 不会失败：on_input 不重入、无 panic 路径（毒锁不可能出现）。
        let rec_ev = tap_to_rec(ev);
        self.inner.lock().unwrap().on_tap(&rec_ev);
    }
}

// ------------------------------------------------------------------
// AppConn 的 ReplayTarget 实现
// ------------------------------------------------------------------

/// AppConn 的 ReplayTarget 实现（rec_core::ReplayTarget trait；rec_core 类型
/// -> proxy 注入 API：inject_key 参数 rec_core::KeyCombo 转 proxy::KeyCombo）。
impl ReplayTarget for AppConn {
    fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError> {
        // inherent AppConn::inject_motion 优先于 trait 同名方法（方法解析规则）。
        self.inject_motion(x, y).map_err(inject_err)
    }

    fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError> {
        self.inject_button(x, y, btn, pressed).map_err(inject_err)
    }

    fn inject_key(&self, combo: &RecKeyCombo, pressed: bool) -> Result<(), ReplayError> {
        let proxy_combo = rec_to_proxy_combo(combo);
        self.inject_key(&proxy_combo, pressed).map_err(inject_err)
    }

    fn inject_text(&self, text: &str) -> Result<(), ReplayError> {
        self.inject_text(text).map_err(inject_err)
    }

    fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ReplayError> {
        self.inject_scroll(dx, dy).map_err(inject_err)
    }

    fn set_input_gate(&self, open: bool) {
        self.set_input_gate(open);
    }
}

fn inject_err(e: crate::proxy::ProxyError) -> ReplayError {
    ReplayError::Inject(e.to_string())
}
