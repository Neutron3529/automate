// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! iced_app.rs —— rec-gui 的 iced 渲染版本（默认后端；feature gate 关闭时编译）。
//!
//! 功能（主人中期目标「编辑录制内容的图形界面」交付物，2026-12-11）：
//! - 连接控制平面（host/port 输入 + 端口发现（ports 文件夹） + 测试连接）；
//! - 发送录制命令（rec arm / mark start / mark end / stop [path] / export）；
//! - 控制命令（clicker DSL：stop / focus on / focus off / focus show / windows /
//!   capture / play 录制；run / run_command / 完整 DSL 由自定义命令框兜底）；
//! - 编辑录制结果（加载 JSON -> 事件列表 -> 删除/interp/移动/插入/Loop/ScaleGap/
//!   pacing/按 Mark 裁剪 -> 保存；rec export 响应 JSON 自动解析加载进编辑器）；
//! - 重放录制结果（rec replay <path> [speed]，经控制平面注入；异步提交语义）。
//!
//! 渲染后端 feature gate（src/gpui_ui.rs 为 GPUI 版）：本模块是 iced 渲染；
//! 两个后端共享 control.rs / editor.rs / consts.rs（协议层修复同时生效）。
//!
//! 用法：cargo run -p rec-gui（默认 iced）/ cargo run -p rec-gui --features gpui（GPUI）。

use iced::widget::{button, column, container, row, scrollable, text, text_input};
use iced::{Element, Task};

use rec_core::{KeyCombo, ModMask, RecordEvent, Recording};

use crate::consts::*;
use crate::control;
use crate::editor;

// ------------------------------------------------------------------ iced 版专用布局常量
// （字号/间距是 iced 渲染后端的布局参数，GPUI 版用语义化间距 gap_/p_ 与
// text_sm/text_xl，不用这些常量；定义在此处避免 feature gate 下 dead_code
// warning。跨后端共用的常量（高度/输入框宽度/命令等）在 consts.rs。）

/// 标题字号。
const TITLE_FONT_SIZE: u32 = 18;
/// 事件列表字号。
const EVENT_FONT_SIZE: u32 = 13;
/// 日志字号。
const LOG_FONT_SIZE: u32 = 12;
/// 行内元素间距（连接/命令/自定义/编辑/参数区共用）。
const ROW_SPACING: u32 = 8;
/// 事件列表行间距。
const EVENT_LIST_SPACING: u32 = 2;
/// 日志行间距。
const LOG_SPACING: u32 = 1;
/// 主列间距。
const COL_SPACING: u32 = 10;
/// 外边距。
const PADDING: u16 = 12;

/// iced 版 rec-gui 入口（main() 在 feature gate 关闭时调用）。
pub fn run() -> iced::Result {
    iced::application(App::new, App::update, view).run()
}

// ------------------------------------------------------------------ 状态

struct App {
    // 连接
    host: String,
    port: String,
    port_dir: String,
    log: Vec<String>,
    connected: bool,
    // 录制编辑
    rec_path: String,
    recording: Option<Recording>,
    selected: Option<usize>,
    // 输入缓冲
    custom_cmd: String,
    replay_speed: String,
    loop_count: String,
    gap_factor: String,
    pacing: String,
    new_key: String,
}

#[derive(Debug, Clone)]
enum Message {
    HostChanged(String),
    PortChanged(String),
    PortDirChanged(String),
    CustomCmdChanged(String),
    RecPathChanged(String),
    ReplaySpeedChanged(String),
    LoopCountChanged(String),
    GapFactorChanged(String),
    PacingChanged(String),
    NewKeyChanged(String),
    DiscoverPort,
    TestConnect,
    /// 发送固定 rec 命令（arm / mark start / mark end / stop / export）。
    SendRec(&'static str),
    /// 发送固定控制命令（stop / focus on / focus off / focus show / windows /
    /// capture；play 单独走 SendPlay——需要把编辑器录制转 BatchPlan JSON）。
    SendControl(&'static str),
    SendCustom,
    SendReplay,
    /// play 当前编辑器录制（转 BatchPlan JSON 发送；loop/pacing 用输入框值）。
    SendPlay,
    LoadRecording,
    SaveRecording,
    SelectEvent(usize),
    DeleteSelected,
    ToggleInterp,
    MoveSelectedUp,
    MoveSelectedDown,
    InsertMotion,
    InsertButton,
    InsertKey,
    /// 应用参数输入（loop count / gap factor / pacing）。
    ApplyParams,
    /// 按 Mark 起终点裁剪。
    TrimToMarks,
    ConnectDone(Result<Vec<String>, String>),
    /// 命令响应（多行全量；见 control.rs send_cmd 注释）。
    CmdDone(Result<Vec<String>, String>),
}

impl App {
    fn new() -> Self {
        let port_dir = DEFAULT_PORT_DIR.to_string();
        // 启动即发现端口（ports/ 文件夹有存活端口文件则填入；旧 port 文件已废弃）。
        let port = control::discover_port(&port_dir).unwrap_or_default();
        Self {
            host: DEFAULT_HOST.to_string(),
            port,
            port_dir,
            log: vec![
                "rec-gui 启动（连接控制平面 -> 录制命令 -> 编辑 -> 重放）".to_string(),
                "rec stop 用录制路径输入框作为保存路径（异步落盘）；rec replay 异步提交（stop 可取消）；play 录制转 BatchPlan JSON 发送".to_string(),
            ],
            connected: false,
            rec_path: DEFAULT_REC_PATH.to_string(),
            recording: None,
            selected: None,
            custom_cmd: String::new(),
            replay_speed: "1".to_string(),
            loop_count: "2".to_string(),
            gap_factor: "1".to_string(),
            pacing: "1".to_string(),
            new_key: "a".to_string(),
        }
    }

    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let drop = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..drop);
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::HostChanged(v) => self.host = v,
            Message::PortChanged(v) => self.port = v,
            Message::PortDirChanged(v) => self.port_dir = v,
            Message::CustomCmdChanged(v) => self.custom_cmd = v,
            Message::RecPathChanged(v) => self.rec_path = v,
            Message::ReplaySpeedChanged(v) => self.replay_speed = v,
            Message::LoopCountChanged(v) => self.loop_count = v,
            Message::GapFactorChanged(v) => self.gap_factor = v,
            Message::PacingChanged(v) => self.pacing = v,
            Message::NewKeyChanged(v) => self.new_key = v,
            Message::DiscoverPort => {
                match control::discover_port(&self.port_dir) {
                    Ok(port) => {
                        self.port = port.clone();
                        self.log(format!("发现端口: {port}（{}）", self.port_dir));
                    }
                    Err(e) => self.log(format!("发现端口失败: {e}")),
                }
            }
            Message::TestConnect => {
                let host = self.host.clone();
                let port = self.port.clone();
                return Task::perform(async move { control::test_connect(&host, &port) }, Message::ConnectDone);
            }
            Message::ConnectDone(res) => match res {
                Ok(banner) => {
                    self.connected = true;
                    self.log(format!("连接成功: {}", banner.join(" | ")));
                }
                Err(e) => {
                    self.connected = false;
                    self.log(format!("连接失败: {e}"));
                }
            },
            Message::SendRec(kind) => {
                let cmd = match kind {
                    "arm" => REC_ARM.to_string(),
                    "mark start" => REC_MARK_START.to_string(),
                    "mark end" => REC_MARK_END.to_string(),
                    "stop" => {
                        // rec stop [path]：path 用录制文件路径输入框（非空时带上；
                        // 空 = 不带 path 走 server 默认录制路径）。server 异步保存
                        // （事件快照 -> 子线程 json 序列化 + 落盘），响应 = 保存结果。
                        let p = self.rec_path.trim();
                        if p.is_empty() {
                            REC_STOP.to_string()
                        } else {
                            format!("{REC_STOP} {p}")
                        }
                    }
                    "export" => REC_EXPORT.to_string(),
                    _ => return Task::none(),
                };
                return self.send(&cmd);
            }
            Message::SendControl(cmd) => {
                // 固定控制命令（stop / focus on / focus off / focus show / windows /
                // capture）直接发送；run / run_command / 完整 DSL 用自定义命令框兜底。
                return self.send(cmd);
            }
            Message::SendCustom => {
                let cmd = self.custom_cmd.trim().to_string();
                if cmd.is_empty() {
                    self.log("自定义命令为空");
                    return Task::none();
                }
                return self.send(&cmd);
            }
            Message::SendReplay => {
                let path = self.rec_path.trim().to_string();
                let speed = self.replay_speed.trim().to_string();
                if path.is_empty() {
                    self.log("重放失败: 录制文件路径为空（先填路径）");
                    return Task::none();
                }
                let cmd = if speed.is_empty() {
                    format!("{REC_REPLAY} {path}")
                } else {
                    format!("{REC_REPLAY} {path} {speed}")
                };
                // 异步语义提示：server 解析录制 -> 转 BatchPlan（loop=1 单轮；
                // speed 缩放 pacing）-> 提交指令处理子线程回放，非阻塞立即响应。
                self.log("rec replay 为异步提交：stop 可取消回放（speed >1 加速）");
                return self.send(&cmd);
            }
            Message::SendPlay => {
                // play <json>：把当前编辑器录制转 BatchPlan JSON 发送（loop 用
                // loop_count 输入框，pacing 用 pacing 输入框；Loop/ScaleGap/Mark
                // 标记由 server 子线程展开，与 rec replay 同路径）。
                let Some(rec) = self.recording.as_ref() else {
                    self.log("play 失败: 未加载录制（先加载再 play）");
                    return Task::none();
                };
                let loop_n = match self.loop_count.trim().parse::<usize>() {
                    Ok(n) => n, // 0 = 无限循环（server 语义：loop 0 = infinite）
                    Err(_) => {
                        self.log("play 失败: loop count 必须是数字（0 = 无限循环）");
                        return Task::none();
                    }
                };
                let pacing = match self.pacing.trim().parse::<f32>() {
                    Ok(p) => p,
                    Err(_) => {
                        self.log("play 失败: pacing 必须是数字");
                        return Task::none();
                    }
                };
                let plan = serde_json::json!({
                    "version": rec_core::RECORDING_VERSION,
                    "loop": loop_n,
                    "events": rec.events,
                    "pacing": pacing,
                });
                let cmd = format!("{CMD_PLAY} {plan}");
                return self.send(&cmd);
            }
            Message::LoadRecording => {
                let path = self.rec_path.trim().to_string();
                match editor::load_recording(&path) {
                    Ok(rec) => {
                        self.log(format!(
                            "加载录制: {} 事件（pacing={}）",
                            rec.events.len(),
                            rec.pacing
                        ));
                        self.recording = Some(rec);
                        self.selected = None;
                        self.pacing = self.recording.as_ref().map(|r| r.pacing.to_string()).unwrap_or_else(|| "1".to_string());
                    }
                    Err(e) => self.log(format!("加载失败: {e}")),
                }
            }
            Message::SaveRecording => {
                let path = self.rec_path.trim().to_string();
                match self.recording.as_ref() {
                    Some(rec) => match editor::save_recording(&path, rec) {
                        Ok(()) => self.log(format!("保存录制: {path}")),
                        Err(e) => self.log(format!("保存失败: {e}")),
                    },
                    None => self.log("没有可保存的录制（先加载）"),
                }
            }
            Message::SelectEvent(idx) => {
                self.selected = Some(idx);
                if let Some(rec) = &self.recording {
                    self.log(editor::event_line(rec, idx));
                }
            }
            Message::DeleteSelected => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if rec_core::edit::delete_event(rec, idx) {
                        self.log(format!("删除事件 {idx}"));
                        self.selected = None;
                    } else {
                        self.log(format!("删除失败: 下标 {idx} 越界"));
                    }
                }
            }
            Message::ToggleInterp => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if rec_core::edit::set_interp(rec, idx, !matches!(rec.events.get(idx), Some(RecordEvent::Motion { interp: true, .. }))) {
                        self.log(format!("切换 interp @ {idx}"));
                    } else {
                        self.log(format!("interp 切换失败: 事件 {idx} 不是 Motion"));
                    }
                }
            }
            Message::MoveSelectedUp => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected)
                    && idx > 0
                    && rec_core::edit::move_event(rec, idx, idx - 1)
                {
                    self.selected = Some(idx - 1);
                    self.log(format!("移动事件 {idx} -> {}", idx - 1));
                }
            }
            Message::MoveSelectedDown => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected)
                    && idx + 1 < rec.events.len()
                    && rec_core::edit::move_event(rec, idx, idx + 1)
                {
                    self.selected = Some(idx + 1);
                    self.log(format!("移动事件 {idx} -> {}", idx + 1));
                }
            }
            Message::InsertMotion => {
                if let Some(rec) = self.recording.as_mut() {
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Motion { x: 0.0, y: 0.0, ts_ms: 0, interp: false },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Motion @ {idx}"));
                }
            }
            Message::InsertButton => {
                if let Some(rec) = self.recording.as_mut() {
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Button { btn: BTN_LEFT, pressed: true, ts_ms: 0 },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Button(BTN_LEFT) @ {idx}"));
                }
            }
            Message::InsertKey => {
                if let Some(rec) = self.recording.as_mut() {
                    let key = self.new_key.trim().to_string();
                    if key.is_empty() {
                        self.log("插入 Key 失败: 键名为空");
                        return Task::none();
                    }
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Key {
                            combo: KeyCombo { modifiers: ModMask::EMPTY, key },
                            pressed: true,
                            ts_ms: 0,
                        },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Key @ {idx}"));
                }
            }
            Message::ApplyParams => {
                // 先收集日志消息（避免 as_mut 借用期间调 self.log 双重借用）。
                let mut msgs: Vec<String> = Vec::new();
                if let Some(rec) = self.recording.as_mut() {
                    // pacing（全局）。
                    if let Ok(p) = self.pacing.trim().parse::<f32>() {
                        rec_core::edit::set_pacing(rec, p);
                        msgs.push(format!("pacing = {p}"));
                    }
                    // 选中事件：Loop count / ScaleGap factor。
                    if let Some(idx) = self.selected {
                        if let Ok(c) = self.loop_count.trim().parse::<usize>()
                            && rec_core::edit::set_loop_count(rec, idx, c)
                        {
                            msgs.push(format!("Loop count = {c} @ {idx}"));
                        }
                        if let Ok(f) = self.gap_factor.trim().parse::<f32>()
                            && rec_core::edit::set_scale_gap(rec, idx, f)
                        {
                            msgs.push(format!("ScaleGap factor = {f} @ {idx}"));
                        }
                    }
                }
                for m in msgs {
                    self.log(m);
                }
            }
            Message::TrimToMarks => {
                if let Some(rec) = self.recording.as_mut() {
                    // 找 Mark start/end 的 ts，按 [start, end] 裁剪。
                    let marks: Vec<(bool, u64)> = rec
                        .events
                        .iter()
                        .filter_map(|ev| match ev {
                            RecordEvent::Mark { start, ts_ms } => Some((*start, *ts_ms)),
                            _ => None,
                        })
                        .collect();
                    let start = marks.iter().find(|(s, _)| !*s).map(|(_, t)| *t).unwrap_or(0);
                    let end = marks.iter().find(|(s, _)| *s).map(|(_, t)| *t).unwrap_or(u64::MAX);
                    if start > end {
                        self.log("裁剪失败: Mark 顺序不对（start 应 < end）");
                        return Task::none();
                    }
                    rec_core::edit::trim(rec, start, end);
                    self.selected = None;
                    self.log(format!("按 Mark 裁剪: [{start}, {end}]ms"));
                }
            }
            Message::CmdDone(res) => match res {
                Ok(lines) => {
                    for line in &lines {
                        self.log(format!("> {line}"));
                        // rec export 响应：`rec export: {json}` 单行紧凑 JSON
                        // （automate run_rec export；Recording 序列化，与编辑器
                        // 加载格式一致）——解析加载进编辑器，可直接编辑/保存。
                        if let Some(json) = line.strip_prefix("rec export: ") {
                            match serde_json::from_str::<Recording>(json) {
                                Ok(rec) => {
                                    self.log(format!(
                                        "rec export 已加载进编辑器: {} 事件（pacing={}），可编辑/保存",
                                        rec.events.len(),
                                        rec.pacing
                                    ));
                                    self.recording = Some(rec);
                                    self.selected = None;
                                    self.pacing = self
                                        .recording
                                        .as_ref()
                                        .map(|r| r.pacing.to_string())
                                        .unwrap_or_else(|| "1".to_string());
                                }
                                Err(e) => self.log(format!("rec export JSON 解析失败: {e}")),
                            }
                        }
                    }
                }
                Err(e) => self.log(format!("命令失败: {e}")),
            },
        }
        Task::none()
    }

    /// 发送命令（短连接，异步 Task）。
    fn send(&mut self, cmd: &str) -> Task<Message> {
        let host = self.host.clone();
        let port = self.port.clone();
        let cmd = cmd.to_string();
        self.log(format!("-> {cmd}"));
        Task::perform(async move { control::send_cmd(&host, &port, &cmd) }, Message::CmdDone)
    }
}

// ------------------------------------------------------------------ 视图

fn view(app: &App) -> Element<'_, Message> {
    let header = text("automate 录制 GUI（rec-gui）").size(TITLE_FONT_SIZE);

    // 连接区
    let conn = row![
        text("host"),
        text_input(DEFAULT_HOST, &app.host)
            .on_input(Message::HostChanged)
            .width(HOST_INPUT_WIDTH),
        text("port"),
        text_input("端口", &app.port)
            .on_input(Message::PortChanged)
            .width(PORT_INPUT_WIDTH),
        text("端口目录"),
        text_input(DEFAULT_PORT_DIR, &app.port_dir)
            .on_input(Message::PortDirChanged)
            .width(PORT_DIR_INPUT_WIDTH),
        button("发现端口").on_press(Message::DiscoverPort),
        button("测试连接").on_press(Message::TestConnect),
        text(if app.connected { "[已连接]" } else { "[未连接]" }),
    ]
    .spacing(ROW_SPACING);

    // 录制命令区
    let rec_cmds = row![
        button("rec arm").on_press(Message::SendRec("arm")),
        button("mark start").on_press(Message::SendRec("mark start")),
        button("mark end").on_press(Message::SendRec("mark end")),
        button("stop").on_press(Message::SendRec("stop")),
        button("export").on_press(Message::SendRec("export")),
    ]
    .spacing(ROW_SPACING);

    // 控制命令区（clicker DSL 非 rec 命令；run/run_command/完整 DSL 用自定义
    // 命令框兜底；play 把编辑器录制转 BatchPlan JSON 发送）。
    let control_cmds = row![
        button("stop").on_press(Message::SendControl(CMD_STOP)),
        button("focus on").on_press(Message::SendControl(CMD_FOCUS_ON)),
        button("focus off").on_press(Message::SendControl(CMD_FOCUS_OFF)),
        button("focus show").on_press(Message::SendControl(CMD_FOCUS_SHOW)),
        button("windows").on_press(Message::SendControl(CMD_WINDOWS)),
        button("capture").on_press(Message::SendControl(CMD_CAPTURE)),
        button("play 录制").on_press(Message::SendPlay),
    ]
    .spacing(ROW_SPACING);

    // 自定义命令 + 重放
    let custom = row![
        text_input("任意命令（clicker DSL / run <path> / run_command <dsl>）", &app.custom_cmd)
            .on_input(Message::CustomCmdChanged)
            .on_submit(Message::SendCustom)
            .width(CUSTOM_CMD_INPUT_WIDTH),
        button("发送").on_press(Message::SendCustom),
        text("speed"),
        text_input("1", &app.replay_speed)
            .on_input(Message::ReplaySpeedChanged)
            .width(SPEED_INPUT_WIDTH),
        button("重放").on_press(Message::SendReplay),
    ]
    .spacing(ROW_SPACING);

    // 编辑区：路径 + 加载/保存
    let edit_path = row![
        text_input("录制文件路径", &app.rec_path)
            .on_input(Message::RecPathChanged)
            .width(REC_PATH_INPUT_WIDTH),
        button("加载").on_press(Message::LoadRecording),
        button("保存").on_press(Message::SaveRecording),
    ]
    .spacing(ROW_SPACING);

    // 事件列表（点击选中）
    let event_list: Element<'_, Message> = match &app.recording {
        Some(rec) => {
            let mut col = column![].spacing(EVENT_LIST_SPACING);
            for (idx, ev) in rec.events.iter().enumerate() {
                let selected = app.selected == Some(idx);
                let line = format!("{} {}", if selected { ">" } else { " " }, rec_core::edit::event_summary(ev));
                let btn = button(text(line).size(EVENT_FONT_SIZE)).on_press(Message::SelectEvent(idx));
                col = col.push(btn);
            }
            scrollable(col).height(iced::Length::Fixed(EVENT_LIST_HEIGHT)).into()
        }
        None => text("（未加载录制：输入路径后点「加载」）").into(),
    };

    // 编辑操作
    let edit_ops = row![
        button("删除").on_press(Message::DeleteSelected),
        button("interp").on_press(Message::ToggleInterp),
        button("上移").on_press(Message::MoveSelectedUp),
        button("下移").on_press(Message::MoveSelectedDown),
        button("插入 Motion").on_press(Message::InsertMotion),
        button("插入 Button").on_press(Message::InsertButton),
        text_input("key", &app.new_key)
            .on_input(Message::NewKeyChanged)
            .width(NEW_KEY_INPUT_WIDTH),
        button("插入 Key").on_press(Message::InsertKey),
        button("按 Mark 裁剪").on_press(Message::TrimToMarks),
    ]
    .spacing(ROW_SPACING);

    // 参数编辑
    let params = row![
        text("loop"),
        text_input("count", &app.loop_count)
            .on_input(Message::LoopCountChanged)
            .width(PARAM_INPUT_WIDTH),
        text("gap"),
        text_input("factor", &app.gap_factor)
            .on_input(Message::GapFactorChanged)
            .width(PARAM_INPUT_WIDTH),
        text("pacing"),
        text_input("pacing", &app.pacing)
            .on_input(Message::PacingChanged)
            .width(PARAM_INPUT_WIDTH),
        button("应用参数").on_press(Message::ApplyParams),
    ]
    .spacing(ROW_SPACING);

    // 日志区
    let log: Element<'_, Message> = {
        let mut col = column![].spacing(LOG_SPACING);
        for line in app.log.iter().rev() {
            col = col.push(text(line.clone()).size(LOG_FONT_SIZE));
        }
        scrollable(col).height(iced::Length::Fixed(LOG_VIEW_HEIGHT)).into()
    };

    container(
        column![
            header,
            conn,
            rec_cmds,
            control_cmds,
            custom,
            edit_path,
            event_list,
            edit_ops,
            params,
            log,
        ]
        .spacing(COL_SPACING)
        .padding(PADDING),
    )
    .into()
}