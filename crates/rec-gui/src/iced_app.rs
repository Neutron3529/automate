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
//! - 发送录制命令（rec arm / mark start / mark end / rec stop [path] / export）；
//! - 控制命令（clicker DSL：全局 stop / focus on / focus off / focus show /
//!   windows / capture / play 录制；run / run_command / 完整 DSL 由自定义命令框兜底）；
//! - 编辑录制结果（加载 JSON -> 事件列表 -> 删除/interp/移动/插入/Loop/ScaleGap/
//!   pacing/按 Mark 裁剪 -> 保存；rec export 响应 JSON 自动解析加载进编辑器）；
//! - 重放录制结果（rec replay <path> [speed]，经控制平面注入；异步提交语义）。
//!
//! 重排版（主人需求 2026-12-21，与 GPUI 版对齐）：
//! - 区域命名分组：每个功能区域 = 分组标题（命名）+ 说明文字 + 控件行；
//!   两个 stop 分属「录制（rec）」与「控制（clicker）」区域，各自命名消歧；
//! - 标签页：「录制 / 控制」与「编辑」两个 tab（rec 编辑功能独立）；日志常驻底部；
//! - 按钮悬停提示：iced tooltip widget（tooltip::Position::Bottom）；
//! - 路径输入框自适应：端口目录 / 任意命令 / 录制路径不设 width（默认
//!   Length::Fill 随窗口缩放），短字段固定宽；
//! - 鼠标位置显示：mouse_shm 读端 seqlock 读，subscription 后台线程 50ms 轮询、
//!   值变化才发 Message（按需刷新）；
//! - clear 按钮：启动时与点击灰色按钮时检测 automate 异常退出残留
//!   （cleanup::detect），有残留置红，点红清理。
//!
//! 渲染后端 feature gate（src/gpui_ui.rs 为 GPUI 版）：本模块是 iced 渲染；
//! 两个后端共享 control.rs / editor.rs / consts.rs / cleanup.rs / mouse_shm.rs
//! （协议层修复同时生效）。
//!
//! 用法：cargo run -p rec-gui（默认 iced）/ cargo run -p rec-gui --features gpui（GPUI）。

use iced::widget::{button, column, container, row, scrollable, text, text_input, tooltip};
use iced::{Color, Element, Length, Subscription, Task};

use rec_core::{KeyCombo, ModMask, RecordEvent, Recording};

use crate::consts::*;
use crate::control;
use crate::cleanup::{self, ResidueItem};
use crate::editor;
use crate::mouse_shm::{self, MouseShmReader};

// ------------------------------------------------------------------ iced 版专用布局常量
// （字号/间距是 iced 渲染后端的布局参数，GPUI 版用语义化间距 gap_/p_ 与
// text_sm/text_xl，不用这些常量；定义在此处避免 feature gate 下 dead_code
// warning。跨后端共用的常量（高度/输入框宽度/命令/轮询间隔等）在 consts.rs。）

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
/// 区域分组标题字号。
const SECTION_TITLE_FONT_SIZE: u32 = 15;
/// 区域说明文字字号。
const SECTION_HINT_FONT_SIZE: u32 = 11;

/// iced 版 rec-gui 入口（main() 在 feature gate 关闭时调用）。
pub fn run() -> iced::Result {
    iced::application(App::new, App::update, view)
        .subscription(|_state| {
            Subscription::batch(vec![mouse_subscription(), keyboard_subscription()])
        })
        .run()
}

// ------------------------------------------------------------------ 标签页

/// 标签页（主人需求 2026-12-21：rec 编辑功能独立标签页）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// 录制 / 控制：连接 + 录制命令 + 控制命令 + 自定义命令 + 鼠标位置 + clear。
    Rec,
    /// 编辑：录制文件路径 + 事件列表 + 编辑操作 + 参数。
    Edit,
}

// ------------------------------------------------------------------ 鼠标位置订阅（按需刷新）

/// 鼠标位置订阅：后台线程循环读 shm 坐标，**值变化才**发 Message（iced 收到
/// 才 update + 重绘；值不变零消息零重绘）。
///
/// 取舍：worker 用 DEFAULT_PORT_DIR 发现 pid——`Subscription::run` 的 builder
/// 是无参函数指针（拿不到 App 状态），且 port_dir 变化会改变 subscription
/// 身份导致重建（旧线程无法停止而泄漏）。鼠标位置显示跟随默认端口目录；
/// 连接 / 发现端口功能仍用用户输入的 port_dir。
fn mouse_subscription() -> Subscription<Message> {
    Subscription::run(mouse_worker)
}

/// 键盘修饰键订阅（批量选取用，主人需求 2026-12-21 ②）：iced 的鼠标事件不携带
/// 修饰键，故监听 keyboard::Event::ModifiersChanged 维护 shift 按下状态；事件行
/// 点击时据此区分单选（普通点击）/ 扩展选区（shift 点击）。
fn keyboard_subscription() -> Subscription<Message> {
    iced::event::listen_with(|event, _status, _window| match event {
        iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(m)) => {
            Some(Message::ModifiersChanged(m.shift()))
        }
        _ => None,
    })
}

/// 鼠标坐标 worker：std::thread 循环（发现 pid -> 重开/清空 reader -> seqlock
/// 读 -> 值变化才 unbounded_send），经 unbounded mpsc 桥接到 stream::channel。
/// stream Item 直接是 Message（Subscription::run 免 map 映射）。
fn mouse_worker() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(4, async move |mut sender| {
        use iced::futures::sink::SinkExt;
        use iced::futures::StreamExt;
        let (tx, mut rx) = iced::futures::channel::mpsc::unbounded::<Message>();
        std::thread::spawn(move || {
            let mut last: Option<(f64, f64)> = None;
            // 初始 reader：启动时尝试打开（automate 未启动 / shm 不可用则
            // None，循环里 discover_pid 后自动重开）。
            let mut reader = MouseShmReader::open_for_port_dir(DEFAULT_PORT_DIR).ok();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(MOUSE_POLL_MS));
                // 发现存活 automate pid（crash 残留跳过）。
                let pid = mouse_shm::discover_pid(DEFAULT_PORT_DIR).ok();
                // reader 有效性：无存活 automate / pid 变化 -> 重开或清空。
                match pid {
                    Some(p) => {
                        if reader.as_ref().map(MouseShmReader::pid) != Some(p) {
                            reader = MouseShmReader::open(p).ok();
                        }
                    }
                    None => {
                        reader = None;
                    }
                }
                // seqlock 读坐标；值变化才发（按需刷新核心）。
                let pos = reader.as_ref().and_then(MouseShmReader::read);
                if pos != last {
                    last = pos;
                    let _ = tx.unbounded_send(Message::MousePos(pos));
                }
            }
        });
        // stream 侧：桥接收件 -> sender（subscription 取消时 send 报错退出）。
        while let Some(v) = rx.next().await {
            if sender.send(v).await.is_err() {
                break;
            }
        }
    })
}

// ------------------------------------------------------------------ 颜色 helper

/// u32 hex 颜色 -> iced Color（0xRRGGBB；与 GPUI 版 rgb() 常量同值）。
fn hex_color(hex: u32) -> Color {
    Color {
        r: ((hex >> 16) & 0xFF) as f32 / 255.0,
        g: ((hex >> 8) & 0xFF) as f32 / 255.0,
        b: (hex & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
}

// ------------------------------------------------------------------ 状态

struct App {
    // 连接
    host: String,
    port: String,
    port_dir: String,
    log: Vec<String>,
    connected: bool,
    // 标签页
    active_tab: Tab,
    // 录制编辑
    rec_path: String,
    recording: Option<Recording>,
    /// 选区（批量选取，主人需求 2026-12-21 ②）：None = 无选区；Some = 选区
    /// （anchor/focus 闭区间）。shift 点击扩展、普通点击单选。
    selection: Option<editor::Selection>,
    /// 裁剪开关（需求 3.3）：是否处理选区首尾 motion 事件（true = 首事件为
    /// motion 时以它为起点、尾事件为 motion 时以它为终点；false = 删除首尾
    /// 点击事件之外的 motion）。默认 true。
    keep_edge_motion: bool,
    /// 点击合并开关（按钮修复，主人 2026-12-21）：点「裁剪 motion」按钮时
    /// 是否同时把 press/release 配对去重合并成 Click 指令。默认开。
    merge_click: bool,
    /// shift 是否按下（keyboard_subscription 维护；事件行点击时区分单选/扩展）。
    shift_held: bool,
    // 输入缓冲
    custom_cmd: String,
    replay_speed: String,
    loop_count: String,
    gap_factor: String,
    pacing: String,
    new_key: String,
    /// delta 时间编辑输入框（主人 BUG 3；空 = 不应用）。
    delta: String,
    // 鼠标位置（subscription 后台线程读 shm，值变化才更新）
    mouse_pos: Option<(f64, f64)>,
    // automate 异常退出残留（clear 按钮：空 = 灰色，非空 = 红色）
    residue: Vec<ResidueItem>,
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
    /// delta 时间编辑输入框变化（主人 BUG 3）。
    DeltaChanged(String),
    /// 标签页切换。
    TabSelected(Tab),
    /// 鼠标坐标更新（subscription 线程值变化才发）。
    MousePos(Option<(f64, f64)>),
    /// shift 修饰键状态更新（keyboard_subscription 值变化才发）。
    ModifiersChanged(bool),
    /// 裁剪 motion（需求 3.1/3.3）：选区（或全部代码）内 motion 合并成 interp。
    TrimMotion,
    /// 切换「首尾 motion」开关（需求 3.3）。
    ToggleKeepEdgeMotion,
    /// 切换「点击合并」开关（按钮修复，主人 2026-12-21）。
    ToggleMergeClick,
    /// clear 按钮点击（灰 = 重新检测 / 红 = 清理 + 重新检测）。
    ClearResidue,
    DiscoverPort,
    TestConnect,
    /// 发送固定 rec 命令（arm / mark start / mark end / stop / export）。
    SendRec(&'static str),
    /// 发送固定控制命令（全局 stop / focus on / focus off / focus show / windows /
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
    /// 包裹选区为循环（主人 BUG 4）：选区首尾插 LoopStart/LoopEnd。
    InsertLoop,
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
        // 启动残留检测（主人需求：程序启动时进行一次 automate 不正常退出检测，
        // 有残留 clear 按钮置红）。
        let residue = cleanup::detect(&port_dir);
        let mut log = vec![
            "rec-gui 启动（连接控制平面 -> 录制命令 -> 编辑 -> 重放）".to_string(),
            "rec stop 用录制路径输入框作为保存路径（异步落盘）；rec replay 异步提交（stop 可取消）；play 录制转 BatchPlan JSON 发送".to_string(),
        ];
        if residue.is_empty() {
            log.push("残留检测：无 automate 异常退出残留（clear 按钮灰色）".to_string());
        } else {
            log.push(format!(
                "残留检测：发现 {} 项 automate 异常退出残留（clear 按钮置红，点击清理）",
                residue.len()
            ));
        }
        Self {
            host: DEFAULT_HOST.to_string(),
            port,
            port_dir,
            log,
            connected: false,
            active_tab: Tab::Rec,
            rec_path: DEFAULT_REC_PATH.to_string(),
            recording: None,
            selection: None,
            keep_edge_motion: true,
            merge_click: true,
            shift_held: false,
            custom_cmd: String::new(),
            replay_speed: "1".to_string(),
            loop_count: "2".to_string(),
            gap_factor: "1".to_string(),
            pacing: "1".to_string(),
            new_key: "a".to_string(),
            delta: String::new(),
            mouse_pos: None,
            residue,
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
            Message::DeltaChanged(v) => self.delta = v,
            Message::TabSelected(tab) => self.active_tab = tab,
            // 鼠标坐标：subscription 线程值变化才发，这里直接更新（按需刷新）。
            Message::MousePos(pos) => self.mouse_pos = pos,
            // shift 修饰键状态：keyboard_subscription 值变化才发（批量选取用）。
            Message::ModifiersChanged(shift) => self.shift_held = shift,
            Message::TrimMotion => {
                // 裁剪 motion（需求 3.1/3.3）：生效区域 = 选区（有选区时）或全部
                // 代码（无选区）；keep_edge_motion 开关决定首尾 motion 处理；
                // merge_click 开关（按钮修复）决定同时合并 press/release 为 Click。
                if let Some(rec) = self.recording.as_mut() {
                    let range = self.selection.map(|s| s.range());
                    let merge_click = self.merge_click;
                    // 消息先收集（rec 借用期间不能调 self.log），结束后统一输出。
                    let mut msgs: Vec<String> = Vec::new();
                    match rec_core::edit::trim_motion_to_interp(rec, range, self.keep_edge_motion) {
                        Ok(msg) => {
                            msgs.push(msg);
                            // 全局合并（trim 后索引已偏移，选区 range 不再适用；
                            // 重复记录通常遍布整个录制）。
                            if merge_click {
                                match rec_core::edit::merge_clicks(rec, None) {
                                    Ok(msg2) => msgs.push(msg2),
                                    Err(e) => msgs.push(format!("点击合并失败: {e}")),
                                }
                            }
                        }
                        Err(e) => msgs.push(format!("裁剪失败: {e}")),
                    }
                    self.selection = None;
                    for m in msgs {
                        self.log(m);
                    }
                } else {
                    self.log("裁剪失败: 未加载录制（先加载）");
                }
            }
            Message::ToggleKeepEdgeMotion => {
                self.keep_edge_motion = !self.keep_edge_motion;
                self.log(format!(
                    "首尾 motion 处理: {}",
                    if self.keep_edge_motion {
                        "开（首事件为 motion 以它为起点、尾事件为 motion 以它为终点）"
                    } else {
                        "关（删除第一个点击事件之前、最后一个点击事件之后的 motion）"
                    }
                ));
            }
            Message::ToggleMergeClick => {
                self.merge_click = !self.merge_click;
                self.log(format!(
                    "点击合并: {}",
                    if self.merge_click { "开（裁剪 motion 时同时合并 press/release 为 Click）" } else { "关" }
                ));
            }
            Message::ClearResidue => {
                if self.residue.is_empty() {
                    // 灰色：再检测一次（主人需求：点击灰色 clear 时进行一次检测）。
                    self.residue = cleanup::detect(&self.port_dir);
                    if self.residue.is_empty() {
                        self.log("残留检测：无 automate 异常退出残留");
                    } else {
                        self.log(format!(
                            "残留检测：发现 {} 项残留（按钮置红，再点清理）",
                            self.residue.len()
                        ));
                    }
                } else {
                    // 红色：清理残留文件 + 重新检测。
                    let logs = cleanup::clean(&self.port_dir, &self.residue);
                    for l in logs {
                        self.log(l);
                    }
                    self.residue = cleanup::detect(&self.port_dir);
                    if self.residue.is_empty() {
                        self.log("残留清理完成：已无残留（按钮恢复灰色）");
                    } else {
                        self.log(format!(
                            "残留清理后仍有 {} 项残留（请检查端口目录 / /dev/shm 权限）",
                            self.residue.len()
                        ));
                    }
                }
            }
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
                // 固定控制命令（全局 stop / focus on / focus off / focus show /
                // windows / capture）直接发送；run / run_command / 完整 DSL 用自定义
                // 命令框兜底。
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
                        self.selection = None;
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
                // shift 点击 = 扩展选区（锚点不变）；普通点击 = 单选（需求 2026-12-21 ②）。
                if self.shift_held {
                    match self.selection {
                        Some(sel) => {
                            self.selection = Some(sel.extend_to(idx));
                            let (a, b) = self.selection.unwrap().range();
                            self.log(format!("选区扩展: [{a}, {b}]（{} 事件）", b - a + 1));
                        }
                        None => {
                            self.selection = Some(editor::Selection::single(idx));
                            if let Some(rec) = &self.recording {
                                self.log(editor::event_line(rec, idx));
                            }
                        }
                    }
                } else {
                    self.selection = Some(editor::Selection::single(idx));
                    if let Some(rec) = &self.recording {
                        self.log(editor::event_line(rec, idx));
                    }
                }
            }
            Message::DeleteSelected => {
                // 批量删除：删除选区内全部事件（从后往前，避免索引错位）。
                match self.selection {
                    Some(sel) => {
                        if let Some(rec) = self.recording.as_mut() {
                            let (a, b) = sel.range();
                            let mut deleted = 0usize;
                            for idx in (a..=b).rev() {
                                if idx < rec.events.len() && rec_core::edit::delete_event(rec, idx) {
                                    deleted += 1;
                                }
                            }
                            self.selection = None;
                            self.log(format!("删除选区: {deleted} 事件（原索引 [{a}, {b}]）"));
                        }
                    }
                    None => self.log("删除失败: 未选中事件"),
                }
            }
            Message::ToggleInterp => {
                // 批量切换：选区内所有 Motion 事件切换 interp（非 Motion 跳过）。
                match self.selection {
                    Some(sel) => {
                        if let Some(rec) = self.recording.as_mut() {
                            let (a, b) = sel.range();
                            let mut toggled = 0usize;
                            let mut skipped = 0usize;
                            for idx in a..=b {
                                if idx >= rec.events.len() {
                                    continue;
                                }
                                let new_val = !matches!(rec.events.get(idx), Some(RecordEvent::Motion { interp: true, .. }));
                                if rec_core::edit::set_interp(rec, idx, new_val) {
                                    toggled += 1;
                                } else {
                                    skipped += 1;
                                }
                            }
                            self.log(format!("切换 interp: {toggled} 个 Motion（跳过 {skipped} 个非 Motion）"));
                        }
                    }
                    None => self.log("interp 切换失败: 未选中事件"),
                }
            }
            Message::MoveSelectedUp => {
                // 选区整体上移：选区前一个事件越过选区到选区末尾。
                match self.selection {
                    Some(sel) => {
                        if let Some(rec) = self.recording.as_mut() {
                            let (a, b) = sel.range();
                            if a == 0 {
                                self.log("移动失败: 选区已在顶部");
                            } else if rec_core::edit::move_event(rec, a - 1, b) {
                                self.selection = Some(editor::Selection { anchor: a - 1, focus: b - 1 });
                                self.log(format!("选区上移: [{a}, {b}] -> [{}, {}]", a - 1, b - 1));
                            }
                        }
                    }
                    None => self.log("移动失败: 未选中事件"),
                }
            }
            Message::MoveSelectedDown => {
                // 选区整体下移：选区后一个事件越过选区到选区起点。
                match self.selection {
                    Some(sel) => {
                        if let Some(rec) = self.recording.as_mut() {
                            let (a, b) = sel.range();
                            if b + 1 >= rec.events.len() {
                                self.log("移动失败: 选区已在底部");
                            } else if rec_core::edit::move_event(rec, b + 1, a) {
                                self.selection = Some(editor::Selection { anchor: a + 1, focus: b + 1 });
                                self.log(format!("选区下移: [{a}, {b}] -> [{}, {}]", a + 1, b + 1));
                            }
                        }
                    }
                    None => self.log("移动失败: 未选中事件"),
                }
            }
            Message::InsertMotion => {
                if let Some(rec) = self.recording.as_mut() {
                    // 插入位置 = 选区起点（无选区 = 末尾）。
                    let idx = self.selection.map(|s| s.range().0).unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Motion { x: 0.0, y: 0.0, delta_ms: 0, interp: false },
                    );
                    self.selection = Some(editor::Selection::single(idx));
                    self.log(format!("插入 Motion @ {idx}"));
                }
            }
            Message::InsertButton => {
                if let Some(rec) = self.recording.as_mut() {
                    let idx = self.selection.map(|s| s.range().0).unwrap_or(rec.events.len());
                    // 主人 BUG 2：Button 带点击坐标 pos——取当前显示的鼠标位置
                    // （mouse_shm 订阅）；未连接（None）则 pos=None（回放用光标）。
                    let pos = self.mouse_pos.map(|(x, y)| [x, y]);
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Button { btn: BTN_LEFT, pressed: true, delta_ms: 0, pos },
                    );
                    self.selection = Some(editor::Selection::single(idx));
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
                    let idx = self.selection.map(|s| s.range().0).unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Key {
                            combo: KeyCombo { modifiers: ModMask::EMPTY, key },
                            pressed: true,
                            delta_ms: 0,
                        },
                    );
                    self.selection = Some(editor::Selection::single(idx));
                    self.log(format!("插入 Key @ {idx}"));
                }
            }
            Message::InsertLoop => {
                // 包裹选区为循环（主人 BUG 4）：选区第一条之前插 LoopStart、
                // 最后一条之后插 LoopEnd——回放时两标记之间的段（= 原选区）
                // 重复 count 次。无选区报错。
                let Some(sel) = self.selection else {
                    self.log("添加循环指令失败: 未选中事件（先 shift 多选要循环的段）");
                    return Task::none();
                };
                let Ok(count) = self.loop_count.trim().parse::<usize>() else {
                    self.log("添加循环指令失败: loop count 必须是数字");
                    return Task::none();
                };
                let Some(rec) = self.recording.as_mut() else {
                    self.log("添加循环指令失败: 未加载录制（先加载）");
                    return Task::none();
                };
                let (a, b) = sel.range();
                if b >= rec.events.len() {
                    let msg = format!("添加循环指令失败: 选区越界 [{a}, {b}]（共 {} 事件）", rec.events.len());
                    self.log(msg);
                    return Task::none();
                }
                // 先插 LoopStart @ a；原选区 [a, b] 后移到 [a+1, b+1]。
                rec_core::edit::insert_event(rec, a, RecordEvent::LoopStart { count });
                // 再插 LoopEnd @ b+2（LoopStart 使索引 +1）。
                rec_core::edit::insert_event(rec, b + 2, RecordEvent::LoopEnd);
                // 选区 = loop 内事件 [a+1, b+1]。
                self.selection = Some(editor::Selection { anchor: a + 1, focus: b + 1 });
                let msg = format!(
                    "包裹选区为循环 Loop x{count}: LoopStart @ {a} / LoopEnd @ {}（loop 内 = [{}, {}]）",
                    b + 2,
                    a + 1,
                    b + 1
                );
                self.log(msg);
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
                    // 批量应用：遍历选区，Loop 事件设 count、ScaleGap 事件设 factor。
                    if let Some(sel) = self.selection {
                        let (a, b) = sel.range();
                        let mut loop_n = 0usize;
                        let mut gap_n = 0usize;
                        let mut delta_n = 0usize;
                        if let Ok(c) = self.loop_count.trim().parse::<usize>() {
                            for idx in a..=b {
                                if idx < rec.events.len() && rec_core::edit::set_loop_count(rec, idx, c) {
                                    loop_n += 1;
                                }
                            }
                            if loop_n > 0 {
                                msgs.push(format!("Loop count = {c}（{loop_n} 个）"));
                            }
                        }
                        if let Ok(f) = self.gap_factor.trim().parse::<f32>() {
                            for idx in a..=b {
                                if idx < rec.events.len() && rec_core::edit::set_scale_gap(rec, idx, f) {
                                    gap_n += 1;
                                }
                            }
                            if gap_n > 0 {
                                msgs.push(format!("ScaleGap factor = {f}（{gap_n} 个）"));
                            }
                        }
                        // delta（主人 BUG 3）：输入框非空且是数字时，选区内所有
                        // 可编辑 delta 的事件设为该值；单选直接编辑、多选批量。
                        let d = self.delta.trim();
                        if !d.is_empty() {
                            match d.parse::<u64>() {
                                Ok(ms) => {
                                    for idx in a..=b {
                                        if idx < rec.events.len() && rec_core::edit::set_delta_ms(rec, idx, ms) {
                                            delta_n += 1;
                                        }
                                    }
                                    if delta_n > 0 {
                                        msgs.push(format!("delta = {ms}ms（{delta_n} 个）"));
                                    } else {
                                        msgs.push("delta 未应用: 选区内无可编辑 delta 的事件".to_string());
                                    }
                                }
                                Err(_) => msgs.push("delta 输入无效: 必须是数字（ms）".to_string()),
                            }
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
                            RecordEvent::Mark { start, delta_ms } => Some((*start, *delta_ms)),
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
                    self.selection = None;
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
                                    self.selection = None;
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

    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let drop = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..drop);
        }
    }
}

// ------------------------------------------------------------------ 视图

fn view(app: &App) -> Element<'_, Message> {
    let header = text("automate 录制 GUI（rec-gui）").size(TITLE_FONT_SIZE);

    // 标签页栏：选中 primary / 未选中 secondary 风格区分。
    let tab_bar = row![
        tab_button(app, "录制 / 控制", Tab::Rec),
        tab_button(app, "编辑", Tab::Edit),
    ]
    .spacing(ROW_SPACING);

    // tab 内容区：scrollable + Fill 占剩余空间；日志常驻底部（两 tab 共享反馈）。
    let content: Element<'_, Message> = match app.active_tab {
        Tab::Rec => rec_tab(app),
        Tab::Edit => edit_tab(app),
    };

    let log = log_view(app);

    container(
        column![
            header,
            tab_bar,
            scrollable(content).height(Length::Fill),
            log,
        ]
        .spacing(COL_SPACING)
        .padding(PADDING),
    )
    .into()
}

// ------------------------------------------------------------------ 视图 helper

/// 区域分组标题（命名；与 GPUI 版 section_title 对齐）。
fn section_title(title: &'static str) -> Element<'static, Message> {
    text(title).size(SECTION_TITLE_FONT_SIZE).into()
}

/// 区域说明文字（解释区域内控件用途；与 GPUI 版 section_hint 对齐）。
fn section_hint(hint: &'static str) -> Element<'static, Message> {
    text(hint).size(SECTION_HINT_FONT_SIZE).into()
}

/// 带悬停提示的按钮（iced tooltip widget；与 GPUI 版 button_view + tip 对齐）。
fn tip_button(label: &'static str, tip: &'static str, on_press: Message) -> Element<'static, Message> {
    tooltip(
        button(label).on_press(on_press),
        text(tip),
        tooltip::Position::Bottom,
    )
    .into()
}

/// 标签页按钮（选中 primary / 未选中 secondary 风格）。
fn tab_button(app: &App, label: &'static str, tab: Tab) -> Element<'static, Message> {
    let active = app.active_tab == tab;
    button(text(label))
        .on_press(Message::TabSelected(tab))
        .style(move |theme, status| {
            if active {
                button::primary(theme, status)
            } else {
                button::secondary(theme, status)
            }
        })
        .into()
}

/// 状态行鼠标位置显示文本。
fn mouse_pos_text(app: &App) -> String {
    match app.mouse_pos {
        Some((x, y)) => format!("鼠标: ({x:.1}, {y:.1})"),
        None => "鼠标: 未连接（automate 未启动或 shm 不可用）".to_string(),
    }
}

/// clear 按钮（灰 = 无残留 / 红 = 有残留；带悬停提示）。
fn clear_button(app: &App) -> Element<'static, Message> {
    let (label, bg, tip) = if app.residue.is_empty() {
        (
            "clear",
            CLEAR_BTN_BG_GRAY,
            "检测 automate 异常退出残留（ports/<port> + /dev/shm）；无残留保持灰色",
        )
    } else {
        (
            "clear（有残留）",
            CLEAR_BTN_BG_RED,
            "点击清理 automate 异常退出残留文件（ports/<port> + /dev/shm/automate-mouse-*）",
        )
    };
    tooltip(
        button(text(label))
            .on_press(Message::ClearResidue)
            .style(move |_theme, _status| button::Style {
                background: Some(iced::Background::Color(hex_color(bg))),
                text_color: Color::WHITE,
                ..button::Style::default()
            }),
        text(tip),
        tooltip::Position::Bottom,
    )
    .into()
}

/// 「首尾 motion」开关按钮（需求 3.3）：绿 = 开 / 灰 = 关；带悬停提示。
fn merge_click_button(app: &App) -> Element<'static, Message> {
    let (label, bg, tip) = if app.merge_click {
        (
            "点击合并: 开",
            0x2e8b57,
            "点击合并开关（按钮修复）。开：点「裁剪 motion」时同时把连续的 press/release 配对去重合并成 Click 指令（输入源对一次点击可能发多次 button 事件，press×2 + release×2 去重成单个 click；press/release 之间有 motion 的 drag 不合并）；关：只做 motion 合并",
        )
    } else {
        (
            "点击合并: 关",
            0x555555,
            "点击合并开关（按钮修复）。关：点「裁剪 motion」只做 motion 合并，不合并 press/release 为 Click",
        )
    };
    tooltip(
        button(text(label))
            .on_press(Message::ToggleMergeClick)
            .style(move |_theme, _status| button::Style {
                background: Some(iced::Background::Color(hex_color(bg))),
                text_color: Color::WHITE,
                ..button::Style::default()
            }),
        text(tip),
        tooltip::Position::Bottom,
    )
    .into()
}

fn keep_edge_button(app: &App) -> Element<'static, Message> {
    let (label, bg, tip) = if app.keep_edge_motion {
        (
            "首尾 motion: 开",
            0x2e8b57,
            "裁剪 motion 时的首尾 motion 处理开关（需求 3.3）。开：选区首事件为 motion 以它为起点、尾事件为 motion 以它为终点",
        )
    } else {
        (
            "首尾 motion: 关",
            0x555555,
            "裁剪 motion 时的首尾 motion 处理开关（需求 3.3）。关：删除选区内第一个点击事件之前、最后一个点击事件之后的 motion 事件",
        )
    };
    tooltip(
        button(text(label))
            .on_press(Message::ToggleKeepEdgeMotion)
            .style(move |_theme, _status| button::Style {
                background: Some(iced::Background::Color(hex_color(bg))),
                text_color: Color::WHITE,
                ..button::Style::default()
            }),
        text(tip),
        tooltip::Position::Bottom,
    )
    .into()
}

// ------------------------------------------------------------------ Tab 1：录制 / 控制

fn rec_tab(app: &App) -> Element<'_, Message> {
    column![
        section_title("连接"),
        section_hint("控制平面 TCP 连接；端口目录用于发现 automate 端口"),
        row![
            text("host"),
            text_input(DEFAULT_HOST, &app.host)
                .on_input(Message::HostChanged)
                .width(HOST_INPUT_WIDTH),
            text("port"),
            text_input("端口", &app.port)
                .on_input(Message::PortChanged)
                .width(PORT_INPUT_WIDTH),
            text("端口目录"),
            // 端口目录：不设 width（默认 Length::Fill 随窗口自适应）。
            text_input(DEFAULT_PORT_DIR, &app.port_dir)
                .on_input(Message::PortDirChanged),
            tip_button(
                "发现端口",
                "读取端口目录，发现存活的 automate 控制平面端口并填入 port",
                Message::DiscoverPort
            ),
            tip_button(
                "测试连接",
                "连接控制平面 host:port，验证可达并显示 banner",
                Message::TestConnect
            ),
            text(if app.connected { "[已连接]" } else { "[未连接]" }),
        ]
        .spacing(ROW_SPACING),
        section_title("录制（rec）"),
        section_hint("arm 开始录制；mark start/end 录制中打标记（导出后可按 Mark 裁剪）；rec stop 结束录制并保存（保存路径用编辑页的录制路径框）；export 导出 JSON 并自动加载进编辑器"),
        row![
            tip_button(
                "rec arm",
                "开始录制（进入待录状态，之后的输入事件被记录）",
                Message::SendRec("arm")
            ),
            tip_button(
                "mark start",
                "录制过程中打起点标记（Mark 事件，导出后可在编辑页按 Mark 裁剪）",
                Message::SendRec("mark start")
            ),
            tip_button(
                "mark end",
                "录制过程中打终点标记（与 mark start 配对，用于按 Mark 裁剪）",
                Message::SendRec("mark end")
            ),
            tip_button(
                "rec stop",
                "结束录制并异步保存 JSON（保存路径 = 编辑页的录制路径框；只停录制，停全部执行用控制区的「全局停止」）",
                Message::SendRec("stop")
            ),
            tip_button(
                "export",
                "导出当前录制为单行 JSON（rec export: {...}），自动解析加载进编辑器",
                Message::SendRec("export")
            ),
        ]
        .spacing(ROW_SPACING),
        section_title("控制（clicker）"),
        section_hint("全局停止停止所有正在执行的指令 / 回放（与录制区的 rec stop 不同）；focus 控制窗口聚焦；windows 查询窗口；capture 截图；play 回放编辑器录制"),
        row![
            tip_button(
                "全局停止",
                "停止所有正在执行的 clicker 指令 / 批量回放（rec stop 只停录制，这里停全部执行）",
                Message::SendControl(CMD_STOP)
            ),
            tip_button(
                "focus on",
                "激活目标窗口（surface 缺省 = proxy 选当前最佳）",
                Message::SendControl(CMD_FOCUS_ON)
            ),
            tip_button(
                "focus off",
                "失活目标窗口（surface 缺省 = 当前聚焦）",
                Message::SendControl(CMD_FOCUS_OFF)
            ),
            tip_button(
                "focus show",
                "查询窗口过滤策略 + 聚焦状态",
                Message::SendControl(CMD_FOCUS_SHOW)
            ),
            tip_button(
                "windows",
                "查询可用窗口列表（响应多行 uuid）",
                Message::SendControl(CMD_WINDOWS)
            ),
            tip_button(
                "capture",
                "截图保存 PNG（path 缺省 server 默认路径）",
                Message::SendControl(CMD_CAPTURE)
            ),
            tip_button(
                "play 录制",
                "把编辑器当前录制转 BatchPlan JSON 发送回放（loop/pacing 用参数区输入框值）",
                Message::SendPlay
            ),
        ]
        .spacing(ROW_SPACING),
        section_title("命令"),
        section_hint("任意命令框发 clicker DSL / run <path> / run_command <dsl>；重放 = rec replay <path> [speed]（speed >1 加速，stop 可取消）"),
        row![
            // 任意命令：不设 width（默认 Length::Fill 随窗口自适应）。
            text_input(
                "任意命令（clicker DSL / run <path> / run_command <dsl>）",
                &app.custom_cmd
            )
            .on_input(Message::CustomCmdChanged)
            .on_submit(Message::SendCustom),
            tip_button(
                "发送",
                "把输入框内容作为一条命令发送到控制平面",
                Message::SendCustom
            ),
            text("speed"),
            text_input("1", &app.replay_speed)
                .on_input(Message::ReplaySpeedChanged)
                .width(SPEED_INPUT_WIDTH),
            tip_button(
                "重放",
                "rec replay <录制路径> [speed]：异步回放录制文件（speed >1 加速，stop 可取消）",
                Message::SendReplay
            ),
        ]
        .spacing(ROW_SPACING),
        // 状态行：鼠标位置（shm 读端，按需刷新）+ clear 按钮（残留检测/清理）。
        row![
            text(mouse_pos_text(app)).size(LOG_FONT_SIZE),
            clear_button(app),
        ]
        .spacing(ROW_SPACING),
    ]
    .spacing(ROW_SPACING)
    .into()
}

// ------------------------------------------------------------------ Tab 2：编辑

fn edit_tab(app: &App) -> Element<'_, Message> {
    column![
        section_title("录制文件"),
        section_hint("加载 / 保存录制 JSON；rec stop 的保存路径也用它"),
        row![
            // 录制路径：不设 width（默认 Length::Fill 随窗口自适应）。
            text_input("录制文件路径", &app.rec_path)
                .on_input(Message::RecPathChanged),
            tip_button(
                "加载",
                "从录制路径框读取 JSON 加载进编辑器（自动校验版本/结构）",
                Message::LoadRecording
            ),
            tip_button(
                "保存",
                "把编辑器当前录制写回录制路径框（先校验，校验失败不写盘）",
                Message::SaveRecording
            ),
        ]
        .spacing(ROW_SPACING),
        section_title("事件"),
        section_hint("点击事件选中；shift 点击扩展选区（相邻多条）；删除 / interp / 移动 / 插入 / 裁剪作用于选区（批量）"),
        event_list(app),
        row![
            tip_button(
                "删除",
                "删除选区内全部事件（shift 多选后批量删除；未选中无操作）",
                Message::DeleteSelected
            ),
            tip_button(
                "interp",
                "切换选区内所有 Motion 事件的插值开关（非 Motion 跳过）",
                Message::ToggleInterp
            ),
            tip_button(
                "上移",
                "选区整体上移一位（与前一个事件交换）",
                Message::MoveSelectedUp
            ),
            tip_button(
                "下移",
                "选区整体下移一位（与后一个事件交换）",
                Message::MoveSelectedDown
            ),
            tip_button(
                "插入 Motion",
                "在选中位置插入 Motion(0,0) 事件并选中",
                Message::InsertMotion
            ),
            tip_button(
                "插入 Button",
                "在选中位置插入 Button(BTN_LEFT) 按下事件并选中",
                Message::InsertButton
            ),
            text_input("key", &app.new_key)
                .on_input(Message::NewKeyChanged)
                .width(NEW_KEY_INPUT_WIDTH),
            tip_button(
                "插入 Key",
                "在选中位置插入 Key 按下事件（键名 = 左侧输入框）并选中",
                Message::InsertKey
            ),
            tip_button(
                "包裹选区为循环",
                "把选区包裹为循环（主人 BUG 4）：选区第一条之前插 Loop 开始、最后一条之后插 Loop 结束（count = 参数区 loop 输入框），回放时选区块重复 count 次；需先 shift 多选要循环的段",
                Message::InsertLoop
            ),
            tip_button(
                "按 Mark 裁剪",
                "按录制中 mark start/end 标记的时间区间裁剪事件",
                Message::TrimToMarks
            ),
            tip_button(
                "裁剪 motion",
                "把生效区域（有选区=选区内部，无选区=全部代码）内相邻点击事件之间的 motion 合并成 interp 指令；起点/终点 = 点击事件发生时鼠标位置，持续时间 = 段时间跨度；受「首尾 motion」开关影响；「点击合并」开关开时同时把 press/release 配对去重合并成 Click（全局）",
                Message::TrimMotion
            ),
            keep_edge_button(app),
            merge_click_button(app),
        ]
        .spacing(ROW_SPACING),
        section_title("参数"),
        section_hint("loop / gap / delta 作用于选中事件，pacing 全局；delta = 时间增量直接/批量编辑（ms）；点应用参数生效"),
        row![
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
            text("delta"),
            text_input("ms", &app.delta)
                .on_input(Message::DeltaChanged)
                .width(PARAM_INPUT_WIDTH),
            tip_button(
                "应用参数",
                "把 loop / gap / delta / pacing 输入框值应用到录制（loop/gap/delta 需选中事件；delta = 时间增量直接/批量编辑，单选直接改、多选批量设）",
                Message::ApplyParams
            ),
        ]
        .spacing(ROW_SPACING),
        section_title("调试播放"),
        section_hint("播放 = 把编辑器当前录制转 BatchPlan 发送回放（loop/pacing 用参数区输入框值，无需保存文件）；停止 = 全局停止（取消回放 / 指令执行）；高效调试编辑结果"),
        row![
            tip_button(
                "播放",
                "把编辑器当前录制转 BatchPlan JSON 发送回放（loop/pacing 用参数区输入框值；无需保存文件，直接调试编辑结果）",
                Message::SendPlay
            ),
            tip_button(
                "停止",
                "全局停止：停止所有正在执行的 clicker 指令 / 批量回放（取消当前调试播放）",
                Message::SendControl(CMD_STOP)
            ),
        ]
        .spacing(ROW_SPACING),
    ]
    .spacing(ROW_SPACING)
    .into()
}

// ------------------------------------------------------------------ 事件列表 / 日志

/// 事件列表（点击选中 / shift 点击扩展选区；scrollable 固定高）。
fn event_list(app: &App) -> Element<'_, Message> {
    match &app.recording {
        Some(rec) => {
            // loop 层级扫描（主人 BUG 4，与 GPUI 版一致）：LoopStart..LoopEnd
            // 配对，内部事件缩进显示层级；LoopStart/LoopEnd 自身在外层缩进，
            // ▶/◀ 标记区分「何时开始/何时结束」。
            let mut depths: Vec<usize> = Vec::with_capacity(rec.events.len());
            let mut depth = 0usize;
            for ev in &rec.events {
                match ev {
                    RecordEvent::LoopStart { .. } => {
                        depths.push(depth);
                        depth += 1;
                    }
                    RecordEvent::LoopEnd => {
                        depth = depth.saturating_sub(1);
                        depths.push(depth);
                    }
                    _ => depths.push(depth),
                }
            }
            let mut col = column![].spacing(EVENT_LIST_SPACING);
            for (idx, ev) in rec.events.iter().enumerate() {
                // 选区内高亮（批量选取，需求 2026-12-21 ②）。
                let selected = app.selection.is_some_and(|s| s.contains(idx));
                let d = depths[idx];
                let prefix = match ev {
                    RecordEvent::LoopStart { .. } => "▶ ",
                    RecordEvent::LoopEnd => "◀ ",
                    _ => "",
                };
                // 层级缩进（空格前缀；iced 默认字体下仍可辨层级）。
                let indent = " ".repeat(d * 4);
                let summary = rec_core::edit::event_summary(ev);
                let line = format!(
                    "{} {}{}{idx} {summary}",
                    if selected { ">" } else { " " },
                    indent,
                    prefix
                );
                let btn = button(text(line).size(EVENT_FONT_SIZE)).on_press(Message::SelectEvent(idx));
                col = col.push(btn);
            }
            scrollable(col).height(Length::Fixed(EVENT_LIST_HEIGHT)).into()
        }
        None => text("（未加载录制：输入路径后点「加载」）").into(),
    }
}

/// 日志区（最新在上；scrollable 固定高）。
fn log_view(app: &App) -> Element<'_, Message> {
    let mut col = column![].spacing(LOG_SPACING);
    for line in app.log.iter().rev() {
        col = col.push(text(line.clone()).size(LOG_FONT_SIZE));
    }
    scrollable(col).height(Length::Fixed(LOG_VIEW_HEIGHT)).into()
}
