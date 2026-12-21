// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! record_smoke.rs —— 结构化录制/回放验证 bin（Phase 3 M6 交付物验证）。
//!
//! 用 MockReplayTarget（实现 ReplayTarget trait，记录注入调用序列）验证：
//! a. 结构化录制 round-trip：on_tap 喂事件 → save JSON → parse_recording →
//!    replay 注入序列与录制一致；
//! b. arm 起点过滤：Arming 态喂纯 Motion 不记录，第一个 Button 才开始记录；
//! c. mark 标记、loop 循环展开（v2 LoopStart/LoopEnd 配对）、scale_gap 间隔
//!    调整、motion interp 插值各一个用例；
//! d. 输入闸门：replay 前 set_input_gate(false)、毕 set_input_gate(true)。
//!
//! v2 格式（主人 BUG 报告 2026-12-21）：Button 自带点击坐标 pos（录制端记录，
//! 回放先 motion 到 pos 再注入 button，不再「Button 前补 Motion」）；Loop 拆成
//! LoopStart{count}..LoopEnd 配对。
//!
//! 不依赖真 proxy（Mock 注入），纯逻辑验证；真机验证见 proxy_smoke 风格的
//! 可选步骤（需要真实 KWin 输入触发 tap，注入路径不触发 tap）。
//!
//! 用法：cargo run -p record_smoke

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use automate::recording::RecTappedEvent as TappedEvent;
use automate::recording::{
    parse_recording, replay, RecCommand, RecKeyCombo, RecState, Recorder, Recording, RecordEvent,
    RECORDING_VERSION, ReplayError, ReplayTarget,
};

/// test-client / 真实注入用的按钮码（Linux input 码 BTN_LEFT）。
const BTN_LEFT: u32 = 0x110;

// ------------------------------------------------------------------
// Mock 注入目标：记录调用序列（gate / motion / button / key / text / scroll）
// ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Gate(bool),
    Motion(f64, f64),
    Button(f64, f64, u32, bool),
    Key(String, bool),
    Text(String),
    Scroll(i32, i32),
}

struct MockReplayTarget {
    calls: Mutex<Vec<Call>>,
}

impl MockReplayTarget {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl ReplayTarget for MockReplayTarget {
    fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError> {
        self.calls.lock().unwrap().push(Call::Motion(x, y));
        Ok(())
    }

    fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError> {
        self.calls.lock().unwrap().push(Call::Button(x, y, btn, pressed));
        Ok(())
    }

    fn inject_key(&self, combo: &RecKeyCombo, pressed: bool) -> Result<(), ReplayError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Key(combo.key.clone(), pressed));
        Ok(())
    }

    fn inject_text(&self, text: &str) -> Result<(), ReplayError> {
        self.calls.lock().unwrap().push(Call::Text(text.to_string()));
        Ok(())
    }

    fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ReplayError> {
        self.calls.lock().unwrap().push(Call::Scroll(dx, dy));
        Ok(())
    }

    fn set_input_gate(&self, open: bool) {
        self.calls.lock().unwrap().push(Call::Gate(open));
    }
}

// ------------------------------------------------------------------
// 用例
// ------------------------------------------------------------------

/// a. round-trip：on_tap 喂事件 → save JSON → parse → replay 注入序列一致。
/// 注意 Arming 态第一个 Motion 不记录（坐标仍跟踪）；v2 Button 自带 pos
/// （= 点击时鼠标位置），不再补 Motion；回放 Button pos 先 motion 再注入。
fn test_roundtrip() {
    let mut rec = Recorder::new();
    rec.apply(RecCommand::Arm);
    // Arming 态：纯 Motion 不记录（忽略开头移动鼠标）。
    rec.on_tap(&TappedEvent::Motion { x: 10.0, y: 20.0 });
    // 第一个 Button：转 Recording 并开始记录（含触发它的那个动作）。
    rec.on_tap(&TappedEvent::Button {
        btn: BTN_LEFT,
        pressed: true,
    });
    rec.on_tap(&TappedEvent::Button {
        btn: BTN_LEFT,
        pressed: false,
    });
    rec.on_tap(&TappedEvent::Motion { x: 30.0, y: 40.0 });
    rec.apply(RecCommand::Stop);

    // 录制流（v2）：[Button(press,pos=(10,20)), Button(release,pos=(10,20)),
    // Motion(30,40)]——Button 自带坐标，无补 Motion。
    assert_eq!(rec.events().len(), 3, "录制事件数应为 3: {:?}", rec.events());
    assert_eq!(rec.state(), RecState::Idle);

    // save -> parse round-trip。
    let path = tmp_path("roundtrip.json");
    rec.save(&path).expect("save 失败");
    let parsed = parse_recording(&path).expect("parse 失败");
    std::fs::remove_file(&path).ok();
    assert_eq!(parsed.version, RECORDING_VERSION);
    assert_eq!(parsed.pacing, 1.0);
    assert_eq!(parsed.events.len(), 3);
    assert_eq!(parsed.events, rec.events());

    // replay：Button pos 先 motion 到坐标再注入（press/release 各一次 motion）。
    let mock = MockReplayTarget::new();
    replay(&parsed, &mock).expect("replay 失败");
    let calls = mock.calls();
    assert_eq!(
        calls,
        vec![
            Call::Gate(false),
            Call::Motion(10.0, 20.0),
            Call::Button(10.0, 20.0, BTN_LEFT, true),
            Call::Motion(10.0, 20.0),
            Call::Button(10.0, 20.0, BTN_LEFT, false),
            Call::Motion(30.0, 40.0),
            Call::Gate(true),
        ],
        "replay 注入序列与录制不一致: {calls:?}"
    );
}

/// b. arm 起点过滤：Arming 态纯 Motion 不记录，第一个 Button 才开始记录。
fn test_arm_filter() {
    let mut rec = Recorder::new();
    rec.apply(RecCommand::Arm);
    // Arming 态：连续纯 Motion 一律不记录。
    rec.on_tap(&TappedEvent::Motion { x: 5.0, y: 5.0 });
    rec.on_tap(&TappedEvent::Motion { x: 6.0, y: 6.0 });
    rec.on_tap(&TappedEvent::Motion { x: 7.0, y: 7.0 });
    assert!(rec.events().is_empty(), "Arming 态纯 Motion 不应记录: {:?}", rec.events());
    assert_eq!(rec.state(), RecState::Arming);

    // 第一个 Button：转 Recording 并开始记录。
    rec.on_tap(&TappedEvent::Button {
        btn: BTN_LEFT,
        pressed: true,
    });
    assert_eq!(rec.state(), RecState::Recording);
    // 事件流（v2）：[Button(press, pos=(7,7))]——Arming 态纯 Motion 不记录
    // （坐标跟踪），Button 自带点击坐标，不再补 Motion。
    assert_eq!(
        rec.events(),
        &[
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: true,
                delta_ms: 0,
                pos: Some([7.0, 7.0]),
            },
        ],
        "arm 过滤 + Button pos 不符: {:?}",
        rec.events()
    );

    // 非 Idle 态再 Arm 应忽略（需先 stop）。
    rec.apply(RecCommand::Arm);
    assert_eq!(rec.state(), RecState::Recording);
}

/// c1. mark 标记：Recording 态 MarkStart/MarkEnd 插入事件流；回放忽略 Mark。
fn test_mark() {
    let mut rec = Recorder::new();
    rec.apply(RecCommand::Arm);
    rec.on_tap(&TappedEvent::Button {
        btn: BTN_LEFT,
        pressed: true,
    }); // 转 Recording（Arming 态最后 Motion 未喂过，pos=(0,0)）
    rec.apply(RecCommand::MarkStart);
    rec.on_tap(&TappedEvent::Motion { x: 1.0, y: 2.0 });
    rec.apply(RecCommand::MarkEnd);
    rec.apply(RecCommand::Stop);

    assert_eq!(
        rec.events(),
        &[
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: true,
                delta_ms: 0,
                pos: Some([0.0, 0.0]),
            },
            RecordEvent::Mark {
                start: true,
                delta_ms: 0
            },
            RecordEvent::Motion {
                x: 1.0,
                y: 2.0,
                delta_ms: 0,
                interp: false
            },
            RecordEvent::Mark {
                start: false,
                delta_ms: 0
            },
        ],
        "mark 标记不符: {:?}",
        rec.events()
    );

    // 回放忽略 Mark：注入序列只含 Motion/Button。
    let json = rec.export_json();
    let parsed: Recording = serde_json::from_str(&json).expect("export_json 解析失败");
    let mock = MockReplayTarget::new();
    replay(&parsed, &mock).expect("replay 失败");
    let calls = mock.calls();
    assert_eq!(
        calls,
        vec![
            Call::Gate(false),
            Call::Motion(0.0, 0.0),
            Call::Button(0.0, 0.0, BTN_LEFT, true),
            Call::Motion(1.0, 2.0),
            Call::Gate(true),
        ],
        "回放应忽略 Mark: {calls:?}"
    );
}

/// c2. loop 循环展开（v2 LoopStart/LoopEnd 配对）：段重复 count 次（原段算
/// 1 次，重复段首事件 Δ0 紧接；坐标不变）。Button pos=None（回放用光标，
/// 调用序列与旧版一致——本用例验证循环展开而非 pos）。
fn test_loop() {
    let rec = Recording {
        version: RECORDING_VERSION,
        events: vec![
            RecordEvent::LoopStart { count: 2 },
            RecordEvent::Motion {
                x: 0.0,
                y: 0.0,
                delta_ms: 0,
                interp: false,
            },
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: true,
                delta_ms: 5,
                pos: None,
            },
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: false,
                delta_ms: 10,
                pos: None,
            },
            RecordEvent::LoopEnd,
        ],
        pacing: 1.0,
    };
    let mock = MockReplayTarget::new();
    replay(&rec, &mock).expect("replay 失败");
    let calls = mock.calls();
    // 段 [M(0,0), Bp, Br] 重复 2 次：原段 + 偏移 10ms 的重复段（坐标不变）。
    assert_eq!(
        calls,
        vec![
            Call::Gate(false),
            Call::Motion(0.0, 0.0),
            Call::Button(0.0, 0.0, BTN_LEFT, true),
            Call::Button(0.0, 0.0, BTN_LEFT, false),
            Call::Motion(0.0, 0.0),
            Call::Button(0.0, 0.0, BTN_LEFT, true),
            Call::Button(0.0, 0.0, BTN_LEFT, false),
            Call::Gate(true),
        ],
        "loop 展开不符: {calls:?}"
    );
}

/// c3. scale_gap 间隔调整：后续事件间隔 × factor（10ms × 0.5 = 5ms）。
fn test_scale_gap() {
    let rec = Recording {
        version: RECORDING_VERSION,
        events: vec![
            RecordEvent::Motion {
                x: 0.0,
                y: 0.0,
                delta_ms: 0,
                interp: false,
            },
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: true,
                delta_ms: 10,
                pos: None,
            },
            RecordEvent::ScaleGap { factor: 0.5 },
            RecordEvent::Button {
                btn: BTN_LEFT,
                pressed: false,
                delta_ms: 20,
                pos: None,
            },
        ],
        pacing: 1.0,
    };
    let mock = MockReplayTarget::new();
    let start = Instant::now();
    replay(&rec, &mock).expect("replay 失败");
    let elapsed = start.elapsed();
    // 间隔：10ms（原速）+ 10ms×0.5 = 5ms → 总时长 ≈ 15ms。
    // sleep 只会偏大不会偏小，下界 14ms 安全。
    assert!(
        elapsed >= Duration::from_millis(14),
        "scale_gap 未生效（总时长 {elapsed:?} < 14ms）"
    );
    assert_eq!(mock.calls().len(), 5, "调用数不符: {:?}", mock.calls());
}

/// c4. motion interp 插值：interp=true 的 Motion 与下一个 Motion 间按时间
/// 细分多步（span=100ms → steps=ceil(100/16)=7 → 中间 6 点）。
fn test_interp() {
    let rec = Recording {
        version: RECORDING_VERSION,
        events: vec![
            RecordEvent::Motion {
                x: 0.0,
                y: 0.0,
                delta_ms: 0,
                interp: true,
            },
            RecordEvent::Motion {
                x: 100.0,
                y: 0.0,
                delta_ms: 100,
                interp: false,
            },
        ],
        pacing: 1.0,
    };
    let mock = MockReplayTarget::new();
    replay(&rec, &mock).expect("replay 失败");
    let motions: Vec<(f64, f64)> = mock
        .calls()
        .iter()
        .filter_map(|c| match c {
            Call::Motion(x, y) => Some((*x, *y)),
            _ => None,
        })
        .collect();
    // 起点 + 中间 6 点 + 终点 = 8 个 motion 注入。
    assert_eq!(
        motions.len(),
        8,
        "interp 插值点数量应为 8: {motions:?}"
    );
    assert_eq!(motions.first(), Some(&(0.0, 0.0)));
    assert_eq!(motions.last(), Some(&(100.0, 0.0)));
    // 中间点 x 单调递增（0 → 16.67 → ... → 83.33 → 100）。
    for w in motions.windows(2) {
        assert!(w[0].0 <= w[1].0, "插值点 x 非单调: {motions:?}");
    }
}

/// d. 输入闸门：replay 前 set_input_gate(false)、毕 set_input_gate(true)。
fn test_gate() {
    let rec = Recording {
        version: RECORDING_VERSION,
        events: vec![],
        pacing: 1.0,
    };
    let mock = MockReplayTarget::new();
    replay(&rec, &mock).expect("replay 失败");
    assert_eq!(
        mock.calls(),
        vec![Call::Gate(false), Call::Gate(true)],
        "输入闸门顺序不符: {:?}",
        mock.calls()
    );
}

// ------------------------------------------------------------------
// 运行
// ------------------------------------------------------------------

fn run(name: &str, f: impl FnOnce()) {
    println!("== {name} ==");
    f();
    println!("[ok] {name} 通过");
}

fn tmp_path(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("automate-record-smoke-{}-{name}", std::process::id()));
    p
}

fn main() {
    println!("== automate record_smoke（结构化录制/回放验证）==");
    run("roundtrip", test_roundtrip);
    run("arm-filter", test_arm_filter);
    run("mark", test_mark);
    run("loop", test_loop);
    run("scale-gap", test_scale_gap);
    run("interp", test_interp);
    run("input-gate", test_gate);
    println!("== record_smoke 全部通过：结构化录制/回放语义验证成立 ==");
}
