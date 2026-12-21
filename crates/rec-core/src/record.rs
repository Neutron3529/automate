// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 录制控制（RecCommand / Recorder，见 DESIGN.md 3.10 起终点语义）。
//!
//! 从 automate/src/recording.rs 抽出（状态机逻辑不变，事件类型换成
//! rec_core::TappedEvent / RecordEvent）。

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::keycode::{keycode_to_key, modifier_bit};
use crate::types::{KeyCombo, ModMask, RecordEvent, Recording, DEFAULT_PACING, RECORDING_VERSION, TappedEvent};

/// 录制状态机（Idle / Arming / Recording）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RecState {
    /// 未开始录制（on_tap 忽略）。
    #[default]
    Idle,
    /// 待录：纯 Motion 不记录（忽略开头移动鼠标），第一个 Button/Key 才转 Recording。
    Arming,
    /// 录制中：每个 TappedEvent 写入事件流。
    Recording,
}

/// 录制控制指令（宿主控制平面 rec 指令映射；主人裁定①起终点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecCommand {
    /// 进入待录：从第一个真实动作（click/key）才开始记录，忽略开头纯 motion。
    Arm,
    /// 手动打起点标记（Recording 态在事件流插入标记点）。
    MarkStart,
    /// 手动打终点标记。
    MarkEnd,
    /// 结束录制（事件流保留，仍可 save/export_json）。
    Stop,
}

/// 结构化录制器：tap 回调驱动（宿主把自己的输入事件转换后喂 on_tap）。
///
/// 起终点语义（主人裁定①）：
/// - `apply(Arm)` 后进入 Arming 态：纯 Motion 不记录，直到第一个 Button/Key
///   才转 Recording 并开始记录（含触发它的那个动作）。
/// - `apply(MarkStart/MarkEnd)` 在 Recording 态插入标记点（回放忽略，编辑用）。
/// - `apply(Stop)` 结束录制；事件流保留，可 save/export_json。
///
/// 修饰键处理：ctrl/shift/alt/super 的按下/抬起事件不单独记录（它们是组合的
/// 一部分，单独记录回放会错乱），只用于把后续普通键记录成组合键 KeyCombo。
pub struct Recorder {
    state: RecState,
    events: Vec<RecordEvent>,
/// 录制起点（第一个记录事件时刻，绝对毫秒基准）。
    start: Option<Instant>,
    /// 上一个已记录事件的绝对毫秒（delta_ms 增量计算基准；初始 0 = 录制起点）。
    last_abs_ms: u64,
    /// 最近一次 Motion 坐标（Arming 态 Motion 不记录，但坐标仍跟踪；
    /// Button 记录 pos = 点击发生时的鼠标位置用，主人 BUG 2）。
    last_motion: (f64, f64),
    /// 当前按下的修饰键（组合键 KeyCombo 用）。
    mods: Vec<ModMask>,
}

impl Recorder {
    /// 新建（Idle 态）。
    pub fn new() -> Self {
        Self {
            state: RecState::Idle,
            events: Vec::new(),
            start: None,
            last_abs_ms: 0,
            last_motion: (0.0, 0.0),
            mods: Vec::new(),
        }
    }

    /// 当前状态（查询用）。
    pub fn state(&self) -> RecState {
        self.state
    }

    /// 当前事件流（查询用）。
    pub fn events(&self) -> &[RecordEvent] {
        &self.events
    }

    /// 当前事件流可变引用（编辑用：GUI 直接改 events 后 save）。
    pub fn events_mut(&mut self) -> &mut Vec<RecordEvent> {
        &mut self.events
    }

    /// 当前 pacing（查询用；录制端固定 1.0，编辑后可改）。
    pub fn pacing(&self) -> f32 {
        DEFAULT_PACING
    }

    /// tap 回调（宿主把自己的输入事件转换后转调）：
    /// 按 state 决定是否记录 + 起终点过滤。
    pub fn on_tap(&mut self, ev: &TappedEvent) {
        match self.state {
            RecState::Idle => {}
            RecState::Arming => match ev {
                TappedEvent::Motion { x, y } => {
                    // 纯 Motion 不记录（忽略开头移动鼠标），但坐标仍跟踪
                    // （Button 回放光标基准兜底）。
                    self.last_motion = (*x, *y);
                }
                TappedEvent::Button { .. } => {
                    self.start_recording();
                    self.record(ev);
                }
                TappedEvent::Key { keycode, pressed } => {
                    if modifier_bit(*keycode).is_some() {
                        // 修饰键按下是组合的一部分：转 Recording 态但不记录。
                        self.start_recording();
                        self.apply_modifier(*keycode, *pressed);
                    } else {
                        self.start_recording();
                        self.record(ev);
                    }
                }
            },
            RecState::Recording => match ev {
                // 修饰键按下/抬起是组合键的一部分：不单独记录，只维护 mods
                // 集合（与 Arming 态一致）。修复：之前 Recording 态直接 record，
                // 修饰键泄漏成 "keycode:56" 之类的 Key 事件（主人录制文件实测）。
                TappedEvent::Key { keycode, pressed } if modifier_bit(*keycode).is_some() => {
                    self.apply_modifier(*keycode, *pressed);
                }
                _ => self.record(ev),
            },
        }
    }

    /// 应用控制指令（见 RecCommand）。
    pub fn apply(&mut self, cmd: RecCommand) {
        match cmd {
            RecCommand::Arm => {
                // 仅 Idle 态可 Arm（非 Idle 忽略：需重录先 stop 再 arm）。
                if self.state == RecState::Idle {
                    self.state = RecState::Arming;
                    self.events.clear();
                    self.start = None;
                    self.last_abs_ms = 0;
                    self.last_motion = (0.0, 0.0);
                    self.mods.clear();
                }
            }
            RecCommand::MarkStart | RecCommand::MarkEnd => {
                if self.state == RecState::Recording {
                    let delta = self.take_delta();
                    self.events.push(RecordEvent::Mark {
                        start: matches!(cmd, RecCommand::MarkStart),
                        delta_ms: delta,
                    });
                }
                // 非 Recording 态忽略。
            }
            RecCommand::Stop => {
                // 结束录制；事件流保留（stop 后仍可 save/export_json）。
                self.state = RecState::Idle;
            }
        }
    }

    /// 落盘 JSON（serde 序列化 Recording；文件写失败透传 io::Error）。
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        save_recording(path, &self.events)
    }

    /// 结构化导出（留接口供图形界面）。
    pub fn export_json(&self) -> String {
        serde_json::to_string_pretty(&self.recording_view())
            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }

    /// 紧凑单行导出（控制平面 rec export 用：TCP 协议每行一条响应，单行友好）。
    pub fn export_json_compact(&self) -> String {
        serde_json::to_string(&self.recording_view())
            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }

    /// Arming 态第一个动作到达：转 Recording 态 + 记录起点（绝对毫秒基准）。
    fn start_recording(&mut self) {
        if self.state != RecState::Recording {
            self.state = RecState::Recording;
            self.start = Some(Instant::now());
        }
    }

    /// Recording 态记录一个 TappedEvent（起终点过滤已在外层完成）。
    fn record(&mut self, ev: &TappedEvent) {
        match ev {
            TappedEvent::Motion { x, y } => {
                self.last_motion = (*x, *y);
                let delta = self.take_delta();
                self.events.push(RecordEvent::Motion {
                    x: *x,
                    y: *y,
                    delta_ms: delta,
                    interp: false,
                });
            }
            TappedEvent::Button { btn, pressed } => {
                // 主人 BUG 2（2026-12-21）：Button 自带点击坐标 pos（= 点击
                // 发生时的鼠标位置 last_motion），回放时先 motion 到 pos 再
                // 注入 button——不再需要「Button 前补 Motion 作光标基准」的
                // 旧机制（v2 格式 Button.pos；回放见 replay::inject_plan）。
                let delta = self.take_delta();
                self.events.push(RecordEvent::Button {
                    btn: *btn,
                    pressed: *pressed,
                    delta_ms: delta,
                    pos: Some([self.last_motion.0, self.last_motion.1]),
                });
            }
            TappedEvent::Key { keycode, pressed } => {
                // 普通键（非修饰键）：记成组合键（modifiers = 当前按下的修饰键）。
                let combo = KeyCombo {
                    modifiers: self.combo_mods(),
                    key: keycode_to_key(*keycode),
                };
                let delta = self.take_delta();
                self.events.push(RecordEvent::Key {
                    combo,
                    pressed: *pressed,
                    delta_ms: delta,
                });
            }
        }
    }

    /// 修饰键按下/抬起：维护当前按下的修饰键集合（不产生事件）。
    fn apply_modifier(&mut self, keycode: u32, pressed: bool) {
        let Some(bit) = modifier_bit(keycode) else {
            return;
        };
        if pressed {
            if !self.mods.contains(&bit) {
                self.mods.push(bit);
            }
        } else {
            self.mods.retain(|m| *m != bit);
        }
    }

    /// 当前修饰键集合 -> ModMask（从 EMPTY 逐位 with 构造）。
    fn combo_mods(&self) -> ModMask {
        let mut m = ModMask::EMPTY;
        for &b in &self.mods {
            m = m.with(b);
        }
        m
    }

    /// 相对录制起点的毫秒（未开始时为 0）。
    fn now_ms(&self) -> u64 {
        self.start
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0)
    }

    /// 取当前绝对毫秒并更新增量基准：返回本事件与上一个事件的 delta_ms。
    ///
    /// 时间语义（主人需求 2026-12-21 ①）：record 不再记录绝对事件时间，而是
    /// 记录本事件与上一个事件之间的时间增量；第一个事件 = 与录制起点的间隔
    /// （≈0）。持续事件（sleep/InterpMotion）的增量即持续时间。
    fn take_delta(&mut self) -> u64 {
        let now = self.now_ms();
        let delta = now.saturating_sub(self.last_abs_ms);
        self.last_abs_ms = now;
        delta
    }

    /// 组装待序列化的 Recording（pacing 录制端固定 1.0，编辑/图形界面日后改）。
    fn recording_view(&self) -> Recording {
        Recording {
            version: RECORDING_VERSION,
            events: self.events.clone(),
            pacing: DEFAULT_PACING,
        }
    }
}

impl Default for Recorder {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------------------------ 测试（录制状态机 + BUG 1/2 相关）

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ModMask, TappedEvent};

    /// v2 基本流程：Arm -> Motion（Arming 不记录）-> Button press/release ->
    /// 事件流 = [Button press(pos), Button release(pos)]（Button 自带坐标，
    /// 不再补 Motion；主人 BUG 2）。
    #[test]
    fn record_button_with_pos() {
        let mut rec = Recorder::new();
        rec.apply(RecCommand::Arm);
        rec.on_tap(&TappedEvent::Motion { x: 100.0, y: 200.0 }); // Arming：不记录，坐标跟踪
        rec.on_tap(&TappedEvent::Button { btn: 0x110, pressed: true });
        rec.on_tap(&TappedEvent::Button { btn: 0x110, pressed: false });
        let evs = rec.events();
        assert_eq!(evs.len(), 2, "v2：press/release 各一条，无补 Motion");
        match &evs[0] {
            RecordEvent::Button { btn, pressed, pos, .. } => {
                assert_eq!(*btn, 0x110);
                assert!(*pressed);
                assert_eq!(pos.as_deref(), Some(&[100.0, 200.0][..]), "pos = 点击时鼠标位置");
            }
            e => panic!("expected Button, got {e:?}"),
        }
        match &evs[1] {
            RecordEvent::Button { pressed, pos, .. } => {
                assert!(!*pressed);
                assert_eq!(pos.as_deref(), Some(&[100.0, 200.0][..]));
            }
            e => panic!("expected Button, got {e:?}"),
        }
    }

    /// BUG 1 机制验证（主人 2026-12-21 报告：press/release 重复记录两次，
    /// 第二次 delta=0）：正常路径（每个 TappedEvent 喂一次）press/release 各
    /// 一条；同一事件喂两次（模拟 tap 累积 / 输入重复）-> 事件流重复，模式
    /// 与主人录制文件吻合（press×2 + release×2，重复条 delta≈0）。
    #[test]
    fn double_feed_duplicates() {
        // 正常路径：喂一次，press + release 各一条。
        let mut rec1 = Recorder::new();
        rec1.apply(RecCommand::Arm);
        rec1.on_tap(&TappedEvent::Motion { x: 10.0, y: 20.0 });
        rec1.on_tap(&TappedEvent::Button { btn: 0x110, pressed: true });
        rec1.on_tap(&TappedEvent::Button { btn: 0x110, pressed: false });
        assert_eq!(rec1.events().len(), 2, "正常路径无重复");

        // 重复路径：同一事件喂两次（tap 累积模拟）。
        let mut rec2 = Recorder::new();
        rec2.apply(RecCommand::Arm);
        rec2.on_tap(&TappedEvent::Motion { x: 10.0, y: 20.0 });
        let press = TappedEvent::Button { btn: 0x110, pressed: true };
        rec2.on_tap(&press);
        rec2.on_tap(&press); // 第二次喂同一事件（tap 累积效果）
        let release = TappedEvent::Button { btn: 0x110, pressed: false };
        rec2.on_tap(&release);
        rec2.on_tap(&release);
        let evs = rec2.events();
        assert_eq!(evs.len(), 4, "重复喂入 -> press×2 + release×2");
        let presses = evs
            .iter()
            .filter(|e| matches!(e, RecordEvent::Button { pressed: true, .. }))
            .count();
        let releases = evs
            .iter()
            .filter(|e| matches!(e, RecordEvent::Button { pressed: false, .. }))
            .count();
        assert_eq!(presses, 2);
        assert_eq!(releases, 2);
    }

    /// Recording 态修饰键过滤（修复 keycode:56 泄漏）：Alt press/release
    /// 不记录（只维护 mods），后续普通键记录成组合键（mods=ALT）。
    #[test]
    fn recording_state_filters_modifiers() {
        let mut rec = Recorder::new();
        rec.apply(RecCommand::Arm);
        // 第一个普通键转 Recording。
        rec.on_tap(&TappedEvent::Key { keycode: 30, pressed: true }); // 'a'
        // Recording 态按 Alt（keycode 56）：不记录，维护 mods。
        rec.on_tap(&TappedEvent::Key { keycode: 56, pressed: true });
        // Alt+a 组合：记录成 combo（mods=ALT）。
        rec.on_tap(&TappedEvent::Key { keycode: 30, pressed: true });
        rec.on_tap(&TappedEvent::Key { keycode: 56, pressed: false });
        let evs = rec.events();
        // 事件流：a press（无 mods）、alt+a press（mods=ALT）。Alt 本身不记录。
        assert_eq!(evs.len(), 2, "修饰键不记录: {evs:?}");
        match &evs[1] {
            RecordEvent::Key { combo, pressed, .. } => {
                assert!(*pressed);
                assert_eq!(combo.key, "a");
                assert!(combo.modifiers.contains(ModMask::ALT));
            }
            e => panic!("expected Key, got {e:?}"),
        }
    }

    /// Arming 态修饰键：转 Recording 但不记录（原行为保持）。
    #[test]
    fn arming_state_modifier_not_recorded() {
        let mut rec = Recorder::new();
        rec.apply(RecCommand::Arm);
        rec.on_tap(&TappedEvent::Key { keycode: 56, pressed: true }); // Alt
        assert_eq!(rec.events().len(), 0);
        assert_eq!(rec.state(), RecState::Recording);
    }
}

/// 事件流落盘 Recording JSON（version 当前 / pacing 1.0，与 [`Recorder::save`] 同格式）。
///
/// rec 架构重构阶段 2「rec 录制子线程化」：控制平面 rec stop 对事件流做快照后，
/// 交给指令处理子线程（automate src/control/batch.rs 的 worker）调本函数序列化 +
/// 落盘——json 序列化/文件 IO 不阻塞控制平面 TCP 线程。
pub fn save_recording(path: &std::path::Path, events: &[RecordEvent]) -> std::io::Result<()> {
    let rec = Recording {
        version: RECORDING_VERSION,
        events: events.to_vec(),
        pacing: DEFAULT_PACING,
    };
    let json = serde_json::to_string_pretty(&rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}
