//! rec-core —— 结构化录制/回放/编辑库（无 proxy / automate 依赖，可独立复用）。
//!
//! 主人裁定（2026-12-11）：录制/回放相关功能独立成 crate 方便其他程序复用；
//! 图形界面（rec-gui）依赖本 crate 做编辑逻辑，automate 依赖本 crate 做录制/回放。
//!
//! 内容（从 automate/src/recording.rs 抽出）：
//! - [`types`]：Recording / RecordEvent / KeyCombo / ModMask / TappedEvent（serde JSON）
//! - [`record`]：Recorder 状态机（Idle/Arming/Recording 起终点语义）
//! - [`replay`]：parse_recording / replay（循环展开/ScaleGap/interp/pacing/输入闸门）
//! - [`edit`]：事件增删改 / 裁剪 / pacing / 校验（GUI 编辑逻辑）
//! - [`keycode`]：evdev keycode <-> keysym 名映射
//!
//! 宿主适配：把自身输入类型（如 proxy::TappedEvent）转换成本 crate 的
//! [`TappedEvent`] 喂 [`Recorder::on_tap`]；实现 [`ReplayTarget`] 接管注入。

pub mod edit;
pub mod keycode;
pub mod record;
pub mod replay;
pub mod types;

pub use edit::{
    delete_event, event_summary, insert_event, move_event, set_interp, set_loop_count,
    set_pacing, set_scale_gap, shift_ts, trim, validate,
};
pub use keycode::{keycode_to_key, modifier_bit, KEYCODE_TO_KEY};
pub use record::{RecCommand, Recorder, RecState};
pub use replay::{parse_recording, replay, ReplayError, ReplayTarget};
pub use types::{KeyCombo, ModMask, RecordEvent, Recording, TappedEvent, RECORDING_VERSION};