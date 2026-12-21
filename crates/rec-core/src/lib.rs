// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! rec-core —— 结构化录制/回放/编辑库（无 proxy / automate 依赖，可独立复用）。
//!
//! 主人裁定（2026-12-11）：录制/回放相关功能独立成 crate 方便其他程序复用；
//! 图形界面（rec-gui）依赖本 crate 做编辑逻辑，automate 依赖本 crate 做录制/回放。
//!
//! 内容（从 automate/src/recording.rs 抽出）：
//! - [`types`]：Recording / RecordEvent / KeyCombo / ModMask / TappedEvent（serde JSON）
//! - [`record`]：Recorder 状态机（Idle/Arming/Recording 起终点语义）+ save_recording
//! - [`replay`]：parse_recording / replay / expand（循环展开/ScaleGap/interp/pacing/输入闸门）
//! - [`batch`]：BatchPlan 批量指令（rec-gui -> automate 回放协议，loop/events/pacing）
//! - [`edit`]：事件增删改 / 裁剪 / pacing / 校验（GUI 编辑逻辑）
//! - [`keycode`]：evdev keycode <-> keysym 名映射
//! - [`mouse_shm`]：鼠标坐标共享内存协议（布局 + seqlock 读写，automate
//!   写端 / rec-gui 读端跨进程共享坐标用，主人裁定 2026-12-21）
//!
//! 宿主适配：把自身输入类型（如 proxy::TappedEvent）转换成本 crate 的
//! [`TappedEvent`] 喂 [`Recorder::on_tap`]；实现 [`ReplayTarget`] 接管注入。

pub mod edit;
pub mod keycode;
pub mod mouse_shm;
pub mod record;
pub mod replay;
pub mod batch;
pub mod types;

pub use edit::{
    delete_event, event_summary, insert_event, merge_clicks, move_event, set_delta_ms, set_interp,
    set_loop_count, set_pacing, set_scale_gap, shift_ts, trim, trim_motion_to_interp, validate,
};
pub use batch::{parse_batch_plan, BatchPlan, BatchPlanError, LoopCount};
pub use keycode::{keycode_to_key, modifier_bit, KEYCODE_TO_KEY};
pub use record::{save_recording, RecCommand, Recorder, RecState};
pub use replay::{expand, parse_recording, replay, PlannedEvent, ReplayError, ReplayTarget};
pub use types::{KeyCombo, ModMask, RecordEvent, Recording, TappedEvent, RECORDING_VERSION};
