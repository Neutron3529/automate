// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! gpui_ui.rs —— rec-gui 的 GPUI 渲染版本（feature gate：`--features gpui`）。
//!
//! 主人要求（2026-12-21）：「尝试给 rec-gui 做一个 gpui 渲染的版本（使用
//! feature gate 切换）」。功能对齐 iced 版（src/iced_app.rs）：
//! - 连接控制平面（host/port/端口目录输入 + 发现端口 + 测试连接）；
//! - 录制命令（rec arm / mark start / mark end / rec stop [path] / export）；
//! - 控制命令（clicker DSL：全局 stop / focus on / focus off / focus show /
//!   windows / capture / play 录制；run / run_command / 完整 DSL 由自定义命令框兜底）；
//! - 编辑录制结果（加载 JSON -> 事件列表 -> 删除/interp/移动/插入/Loop/
//!   ScaleGap/pacing/按 Mark 裁剪 -> 保存；rec export 响应 JSON 自动解析加载）；
//! - 重放录制结果（rec replay <path> [speed]，异步提交语义）。
//!
//! 重排版（主人需求 2026-12-21）：
//! - 区域命名分组：每个功能区域 = 分组标题（命名）+ 说明文字 + 控件行；
//!   两个 stop 分属「录制（rec）」与「控制（clicker）」区域，各自命名消歧；
//! - 标签页：「录制 / 控制」与「编辑」两个 tab（rec 编辑功能独立，不与录制/
//!   发送简单命令混排）；日志区常驻底部（两 tab 共享反馈）；
//! - 按钮悬停提示：GPUI 原生 tooltip（StatefulInteractiveElement::tooltip，
//!   内容用 TipView 实体承载文本）；
//! - 路径输入框自适应：端口目录 / 任意命令 / 录制路径用 flex_1 随窗口缩放，
//!   短字段（host/port/speed/loop/gap/pacing/key）固定宽；
//! - 鼠标位置显示：mouse_shm 读端 seqlock 读，50ms 轮询、值变化才 notify
//!   重绘（按需刷新）；
//! - clear 按钮：启动时与点击灰色按钮时检测 automate 异常退出残留
//!   （cleanup::detect：ports/<port> + /dev/shm），有残留置红，点红清理。
//!
//! 渲染后端：GPUI（Zed 编辑器渲染框架，Linux 走 wayland/x11 + wgpu GPU 渲染）。
//!
//! 与 iced 版共享：control.rs（TCP 客户端）、editor.rs（录制 IO）、consts.rs
//! （常量）、cleanup.rs（残留检测清理）、mouse_shm.rs（鼠标坐标 shm 读端）。

use std::time::Duration;

use gpui::{
    App, Bounds, ClickEvent, Context, Entity, FocusHandle, Render, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;

use rec_core::{KeyCombo, ModMask, RecordEvent, Recording};

use crate::consts::*;
use crate::control;
use crate::cleanup::{self, ResidueItem};
use crate::editor;
use crate::mouse_shm::{self, MouseShmReader};

// ------------------------------------------------------------------ GPUI 版专用布局常量

// 区域标题/说明颜色与标签页背景色（GPUI 深色主题手动设色；iced 版用内置
// 按钮风格 + 默认 text 样式，不用这些常量，故定义在本文件而非 consts.rs）。

/// 区域分组标题 / 说明文字颜色（深色主题；标题稍亮、说明灰暗）。
const SECTION_TITLE_COLOR: u32 = 0xe8e8e8;
const SECTION_HINT_COLOR: u32 = 0x9a9a9a;

/// 标签页选中 / 未选中背景色。
const TAB_ACTIVE_BG: u32 = 0x3e7bfa;
const TAB_INACTIVE_BG: u32 = 0x2d2d2d;

/// GPUI 版 rec-gui 入口（main() 在 `--features gpui` 时调用）。
pub fn run() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1000.), px(820.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("automate 录制 GUI（rec-gui / GPUI）".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| cx.new(RecGuiApp::new),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

// ------------------------------------------------------------------ 标签页

/// 标签页（主人需求 2026-12-21：rec 编辑功能独立标签页，不与录制/发送简单
/// 命令功能放在一起）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// 录制 / 控制：连接 + 录制命令 + 控制命令 + 自定义命令 + 鼠标位置 + clear。
    Rec,
    /// 编辑：录制文件路径 + 事件列表 + 编辑操作 + 参数。
    Edit,
}

// ------------------------------------------------------------------ tooltip 承载视图

/// 按钮 tips 的承载视图（GPUI tooltip 闭包返回 AnyView，需要一个 Render 实体
/// 承载提示文本；深色底 + 小字号，与输入框风格一致）。
struct TipView {
    text: String,
}

impl Render for TipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl gpui::IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(rgb(0x2d2d2d))
            .text_color(rgb(0xd4d4d4))
            .text_sm()
            .child(self.text.clone())
    }
}

// ------------------------------------------------------------------ 文本输入框标识

/// 文本输入框标识（每个输入框一个焦点句柄 + 一个字段；键盘事件按 id 分发到
/// 对应字段，避免每个输入框重复写 on_key_down 闭包）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextField {
    Host,
    Port,
    PortDir,
    CustomCmd,
    RecPath,
    ReplaySpeed,
    LoopCount,
    GapFactor,
    Pacing,
    NewKey,
    /// delta 时间编辑输入框（主人 BUG 3：delta 直接/批量编辑，单位 ms）。
    Delta,
}

impl TextField {
    /// 元素 id（GPUI 交互元素需要稳定 id 才能注册事件/焦点）。
    fn element_id(self) -> &'static str {
        match self {
            TextField::Host => "host",
            TextField::Port => "port",
            TextField::PortDir => "port-dir",
            TextField::CustomCmd => "custom-cmd",
            TextField::RecPath => "rec-path",
            TextField::ReplaySpeed => "replay-speed",
            TextField::LoopCount => "loop-count",
            TextField::GapFactor => "gap-factor",
            TextField::Pacing => "pacing",
            TextField::NewKey => "new-key",
            TextField::Delta => "delta",
        }
    }
}

// ------------------------------------------------------------------ 状态

struct RecGuiApp {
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
    // 输入缓冲
    custom_cmd: String,
    replay_speed: String,
    loop_count: String,
    gap_factor: String,
    pacing: String,
    new_key: String,
    /// delta 时间编辑输入框（主人 BUG 3；空 = 不应用）。
    delta: String,
    // 鼠标位置（shm 读端，按需刷新：值变化才 notify）
    mouse_reader: Option<MouseShmReader>,
    mouse_pos: Option<(f64, f64)>,
    // automate 异常退出残留（clear 按钮：空 = 灰色，非空 = 红色）
    residue: Vec<ResidueItem>,
    // 输入框焦点句柄（渲染时 track_focus + on_click 聚焦；键盘事件按 TextField 分发）
    host_focus: FocusHandle,
    port_focus: FocusHandle,
    port_dir_focus: FocusHandle,
    custom_cmd_focus: FocusHandle,
    rec_path_focus: FocusHandle,
    replay_speed_focus: FocusHandle,
    loop_count_focus: FocusHandle,
    gap_factor_focus: FocusHandle,
    pacing_focus: FocusHandle,
    new_key_focus: FocusHandle,
    delta_focus: FocusHandle,
}

impl RecGuiApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let port_dir = DEFAULT_PORT_DIR.to_string();
        // 启动即发现端口（ports/ 文件夹有存活端口文件则填入）。
        let port = control::discover_port(&port_dir).unwrap_or_default();
        // 启动残留检测（主人需求：程序启动时进行一次 automate 不正常退出检测，
        // 有残留 clear 按钮置红）。
        let residue = cleanup::detect(&port_dir);
        // 鼠标 shm 读端：尝试打开（automate 未启动 / shm 不可用则 None，
        // 状态行显示「未连接」；轮询循环里 pid 变化 / 出现后自动重开）。
        let mouse_reader = MouseShmReader::open_for_port_dir(&port_dir).ok();
        let mut log = vec![
            "rec-gui（GPUI 版）启动：连接控制平面 -> 录制命令 -> 编辑 -> 重放".to_string(),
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
        let mut this = Self {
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
            custom_cmd: String::new(),
            replay_speed: "1".to_string(),
            loop_count: "2".to_string(),
            gap_factor: "1".to_string(),
            pacing: "1".to_string(),
            new_key: "a".to_string(),
            delta: String::new(),
            mouse_reader,
            mouse_pos: None,
            residue,
            host_focus: cx.focus_handle(),
            port_focus: cx.focus_handle(),
            port_dir_focus: cx.focus_handle(),
            custom_cmd_focus: cx.focus_handle(),
            rec_path_focus: cx.focus_handle(),
            replay_speed_focus: cx.focus_handle(),
            loop_count_focus: cx.focus_handle(),
            gap_factor_focus: cx.focus_handle(),
            pacing_focus: cx.focus_handle(),
            new_key_focus: cx.focus_handle(),
            delta_focus: cx.focus_handle(),
        };
        // 启动鼠标位置轮询循环（按需刷新：值变化才 notify 重绘）。
        this.spawn_mouse_poll(cx);
        this
    }

    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let drop = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..drop);
        }
    }

    /// TextField -> 字段可变引用（键盘事件分发用）。
    fn field_mut(&mut self, id: TextField) -> &mut String {
        match id {
            TextField::Host => &mut self.host,
            TextField::Port => &mut self.port,
            TextField::PortDir => &mut self.port_dir,
            TextField::CustomCmd => &mut self.custom_cmd,
            TextField::RecPath => &mut self.rec_path,
            TextField::ReplaySpeed => &mut self.replay_speed,
            TextField::LoopCount => &mut self.loop_count,
            TextField::GapFactor => &mut self.gap_factor,
            TextField::Pacing => &mut self.pacing,
            TextField::NewKey => &mut self.new_key,
            TextField::Delta => &mut self.delta,
        }
    }

    /// TextField -> 字段只读引用（渲染用）。
    fn field_str(&self, id: TextField) -> &str {
        match id {
            TextField::Host => &self.host,
            TextField::Port => &self.port,
            TextField::PortDir => &self.port_dir,
            TextField::CustomCmd => &self.custom_cmd,
            TextField::RecPath => &self.rec_path,
            TextField::ReplaySpeed => &self.replay_speed,
            TextField::LoopCount => &self.loop_count,
            TextField::GapFactor => &self.gap_factor,
            TextField::Pacing => &self.pacing,
            TextField::NewKey => &self.new_key,
            TextField::Delta => &self.delta,
        }
    }

    /// TextField -> 焦点句柄引用（track_focus / on_click 聚焦用）。
    fn focus_of(&self, id: TextField) -> &FocusHandle {
        match id {
            TextField::Host => &self.host_focus,
            TextField::Port => &self.port_focus,
            TextField::PortDir => &self.port_dir_focus,
            TextField::CustomCmd => &self.custom_cmd_focus,
            TextField::RecPath => &self.rec_path_focus,
            TextField::ReplaySpeed => &self.replay_speed_focus,
            TextField::LoopCount => &self.loop_count_focus,
            TextField::GapFactor => &self.gap_factor_focus,
            TextField::Pacing => &self.pacing_focus,
            TextField::NewKey => &self.new_key_focus,
            TextField::Delta => &self.delta_focus,
        }
    }

    /// 输入框键盘事件：字符输入（key_char）追加；backspace 删除末字符；
    /// 编辑键（enter/tab/方向键等）不处理（简化输入框：光标永远在末尾）。
    fn on_field_key(&mut self, id: TextField, event: &gpui::KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "backspace" | "delete" => {
                self.field_mut(id).pop();
                cx.notify();
            }
            // 编辑键/组合键：忽略字符输入（key_char 为空或修饰键组合）。
            "enter" | "tab" | "escape" | "left" | "right" | "up" | "down" | "home" | "end" => {}
            _ => {
                if let Some(ch) = &event.keystroke.key_char
                    && ch != "\n"
                    && ch != "\r"
                {
                    self.field_mut(id).push_str(ch);
                    cx.notify();
                }
            }
        }
    }

    // ------------------------------------------------------------------ 命令发送

    /// 发送命令（异步：cx.spawn 后台线程池跑同步 TCP，UI 不阻塞；响应回来
    /// 经 Entity update 写日志 + 处理 rec export JSON 加载）。
    fn send(&mut self, cmd: &str, cx: &mut Context<Self>) {
        self.log(format!("-> {cmd}"));
        let host = self.host.clone();
        let port = self.port.clone();
        let cmd = cmd.to_string();
        let app: Entity<RecGuiApp> = cx.entity();
        // Context::spawn 闭包签名：(WeakEntity<T>, &mut AsyncApp)——第一参数是
        // 实体弱句柄（防泄漏设计），本任务用外部 clone 的 Entity 更新状态。
        cx.spawn(async move |_view, cx| {
            let result = control::send_cmd(&host, &port, &cmd);
            app.update(cx, |app, _cx| {
                match result {
                    Ok(lines) => app.handle_response_lines(&lines),
                    Err(e) => app.log(format!("命令失败: {e}")),
                }
            });
        })
        .detach();
    }

    /// 响应行处理：逐行日志；`rec export: {json}` 解析 JSON 加载进编辑器。
    fn handle_response_lines(&mut self, lines: &[String]) {
        for line in lines {
            self.log(format!("> {line}"));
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

    fn send_rec(&mut self, kind: &str, cx: &mut Context<Self>) {
        let cmd = match kind {
            "arm" => REC_ARM.to_string(),
            "mark start" => REC_MARK_START.to_string(),
            "mark end" => REC_MARK_END.to_string(),
            "stop" => {
                // rec stop [path]：path 用录制文件路径输入框（非空时带上）。
                let p = self.rec_path.trim();
                if p.is_empty() {
                    REC_STOP.to_string()
                } else {
                    format!("{REC_STOP} {p}")
                }
            }
            "export" => REC_EXPORT.to_string(),
            _ => return,
        };
        self.send(&cmd, cx);
    }

    fn send_custom(&mut self, cx: &mut Context<Self>) {
        let cmd = self.custom_cmd.trim().to_string();
        if cmd.is_empty() {
            self.log("自定义命令为空");
            return;
        }
        self.send(&cmd, cx);
    }

    fn send_replay(&mut self, cx: &mut Context<Self>) {
        let path = self.rec_path.trim().to_string();
        let speed = self.replay_speed.trim().to_string();
        if path.is_empty() {
            self.log("重放失败: 录制文件路径为空（先填路径）");
            return;
        }
        let cmd = if speed.is_empty() {
            format!("{REC_REPLAY} {path}")
        } else {
            format!("{REC_REPLAY} {path} {speed}")
        };
        self.log("rec replay 为异步提交：stop 可取消回放（speed >1 加速）");
        self.send(&cmd, cx);
    }

    fn send_play(&mut self, cx: &mut Context<Self>) {
        // play <json>：当前编辑器录制转 BatchPlan JSON（loop/pacing 用输入框值；
        // Loop/ScaleGap/Mark 标记由 server 子线程展开）。
        let Some(rec) = self.recording.as_ref() else {
            self.log("play 失败: 未加载录制（先加载再 play）");
            return;
        };
        let loop_n = match self.loop_count.trim().parse::<usize>() {
            Ok(n) => n, // 0 = 无限循环（server 语义）
            Err(_) => {
                self.log("play 失败: loop count 必须是数字（0 = 无限循环）");
                return;
            }
        };
        let pacing = match self.pacing.trim().parse::<f32>() {
            Ok(p) => p,
            Err(_) => {
                self.log("play 失败: pacing 必须是数字");
                return;
            }
        };
        let plan = serde_json::json!({
            "version": rec_core::RECORDING_VERSION,
            "loop": loop_n,
            "events": rec.events,
            "pacing": pacing,
        });
        let cmd = format!("{CMD_PLAY} {plan}");
        self.send(&cmd, cx);
    }

    fn discover_port(&mut self) {
        match control::discover_port(&self.port_dir) {
            Ok(port) => {
                self.port = port.clone();
                self.log(format!("发现端口: {port}（{}）", self.port_dir));
            }
            Err(e) => self.log(format!("发现端口失败: {e}")),
        }
    }

    fn test_connect(&mut self, cx: &mut Context<Self>) {
        let host = self.host.clone();
        let port = self.port.clone();
        let app: Entity<RecGuiApp> = cx.entity();
        // Context::spawn 闭包签名：(WeakEntity<T>, &mut AsyncApp)（见 send 注释）。
        cx.spawn(async move |_view, cx| {
            let result = control::test_connect(&host, &port);
            app.update(cx, |app, _cx| {
                match result {
                    Ok(banner) => {
                        app.connected = true;
                        app.log(format!("连接成功: {}", banner.join(" | ")));
                    }
                    Err(e) => {
                        app.connected = false;
                        app.log(format!("连接失败: {e}"));
                    }
                }
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 鼠标位置（按需刷新）

    /// 启动鼠标位置轮询循环：每 MOUSE_POLL_MS 读一次 shm 坐标，**值变化才**
    /// 写状态 + notify 重绘（按需刷新，值不变零重绘）。
    ///
    /// 闭包第一参数是实体弱句柄（WeakEntity）：实体 drop（窗口关闭）后
    /// upgrade 失败 -> break 退出循环，防止对已 drop 实体调 update 导致 panic。
    fn spawn_mouse_poll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(MOUSE_POLL_MS))
                    .await;
                let Some(app) = view.upgrade() else { break };
                app.update(cx, |app, cx| app.poll_mouse(cx));
            }
        })
        .detach();
    }

    /// 轮询一次鼠标坐标：发现 pid -> pid 变化（automate 重启）/ 无存活
    /// automate 时重开 / 清空 reader -> seqlock 读坐标 -> 与缓存比较，
    /// 变化才写状态 + notify。
    fn poll_mouse(&mut self, cx: &mut Context<Self>) {
        // 1. 发现当前存活 automate pid（ports/<port> 内容，crash 残留跳过）。
        let pid = mouse_shm::discover_pid(&self.port_dir).ok();
        // 2. reader 有效性：无存活 automate / pid 变化 -> 重开或清空。
        match pid {
            Some(p) => {
                if self.mouse_reader.as_ref().map(MouseShmReader::pid) != Some(p) {
                    self.mouse_reader = MouseShmReader::open(p).ok();
                }
            }
            None => {
                self.mouse_reader = None;
            }
        }
        // 3. 读坐标（seqlock 无锁读，零系统调用；写端崩溃 seq 停奇数时
        //    seqlock_read 重试上限兜底返回 None）。
        let pos = self.mouse_reader.as_ref().and_then(MouseShmReader::read);
        // 4. 按需刷新：值变化才写状态 + notify（不变零重绘）。
        if pos != self.mouse_pos {
            self.mouse_pos = pos;
            cx.notify();
        }
    }

    /// 状态行鼠标位置显示文本。
    fn mouse_pos_text(&self) -> String {
        match self.mouse_pos {
            Some((x, y)) => format!("鼠标: ({x:.1}, {y:.1})"),
            None => "鼠标: 未连接（automate 未启动或 shm 不可用）".to_string(),
        }
    }

    // ------------------------------------------------------------------ clear 按钮（残留检测/清理）

    /// clear 按钮点击：灰色（无残留）-> 重新检测一次（主人需求：点击灰色
    /// clear 时进行一次检测）；红色（有残留）-> 清理残留 + 重新检测（应回灰）。
    fn on_clear_click(&mut self, cx: &mut Context<Self>) {
        if self.residue.is_empty() {
            // 灰色：再检测一次。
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
        cx.notify();
    }

    // ------------------------------------------------------------------ 编辑操作

    fn load_recording(&mut self) {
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
                self.pacing = self
                    .recording
                    .as_ref()
                    .map(|r| r.pacing.to_string())
                    .unwrap_or_else(|| "1".to_string());
            }
            Err(e) => self.log(format!("加载失败: {e}")),
        }
    }

    fn save_recording(&mut self) {
        let path = self.rec_path.trim().to_string();
        match self.recording.as_ref() {
            Some(rec) => match editor::save_recording(&path, rec) {
                Ok(()) => self.log(format!("保存录制: {path}")),
                Err(e) => self.log(format!("保存失败: {e}")),
            },
            None => self.log("没有可保存的录制（先加载）"),
        }
    }

    fn select_event(&mut self, idx: usize) {
        // 普通点击：单选（锚点重置为 idx）。
        self.selection = Some(editor::Selection::single(idx));
        if let Some(rec) = &self.recording {
            self.log(editor::event_line(rec, idx));
        }
    }

    /// shift 点击：扩展选区（锚点不变，焦点移到 idx；需求 2026-12-21 ②）。
    fn extend_selection(&mut self, idx: usize) {
        let Some(sel) = self.selection else {
            // 无选区时 shift 点击 = 单选。
            self.selection = Some(editor::Selection::single(idx));
            if let Some(rec) = &self.recording {
                self.log(editor::event_line(rec, idx));
            }
            return;
        };
        self.selection = Some(sel.extend_to(idx));
        if self.recording.is_some() {
            let (a, b) = self.selection.unwrap().range();
            self.log(format!("选区扩展: [{a}, {b}]（{} 事件）", b - a + 1));
        }
    }

    fn delete_selected(&mut self) {
        // 批量删除：删除选区内全部事件（从后往前，避免索引错位）。
        let Some(sel) = self.selection else {
            self.log("删除失败: 未选中事件");
            return;
        };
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

    fn toggle_interp(&mut self) {
        // 批量切换：选区内所有 Motion 事件切换 interp（非 Motion 跳过）。
        let Some(sel) = self.selection else {
            self.log("interp 切换失败: 未选中事件");
            return;
        };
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

    fn move_selected(&mut self, delta: i32) {
        // 选区整体移动：上移 = 选区前一个事件越过选区到选区末尾；下移 = 选区后
        // 一个事件越过选区到选区起点（单选时等价于原「与前/后一个交换」）。
        let Some(sel) = self.selection else {
            self.log("移动失败: 未选中事件");
            return;
        };
        if let Some(rec) = self.recording.as_mut() {
            let (a, b) = sel.range();
            if delta < 0 {
                // 上移：需要 a > 0。
                if a == 0 {
                    self.log("移动失败: 选区已在顶部");
                    return;
                }
                if rec_core::edit::move_event(rec, a - 1, b) {
                    self.selection = Some(editor::Selection { anchor: a - 1, focus: b - 1 });
                    self.log(format!("选区上移: [{a}, {b}] -> [{}, {}]", a - 1, b - 1));
                }
            } else {
                // 下移：需要 b + 1 < len。
                if b + 1 >= rec.events.len() {
                    self.log("移动失败: 选区已在底部");
                    return;
                }
                if rec_core::edit::move_event(rec, b + 1, a) {
                    self.selection = Some(editor::Selection { anchor: a + 1, focus: b + 1 });
                    self.log(format!("选区下移: [{a}, {b}] -> [{}, {}]", a + 1, b + 1));
                }
            }
        }
    }

    fn insert_motion(&mut self) {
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

    fn insert_button(&mut self) {
        if let Some(rec) = self.recording.as_mut() {
            let idx = self.selection.map(|s| s.range().0).unwrap_or(rec.events.len());
            // 主人 BUG 2：Button 带点击坐标 pos——取当前显示的鼠标位置
            // （mouse_shm 读端）；未连接（None）则 pos=None（回放用光标坐标）。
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

    fn insert_key(&mut self) {
        if let Some(rec) = self.recording.as_mut() {
            let key = self.new_key.trim().to_string();
            if key.is_empty() {
                self.log("插入 Key 失败: 键名为空");
                return;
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

    /// 包裹选区为循环（主人 BUG 4，替代旧「选区末尾插 Loop 标记」）：在选区
    /// 第一条之前插入 LoopStart{count}、最后一条之后插入 LoopEnd——回放时
    /// 两标记之间的段（= 原选区）重复 count 次。count 取参数区 loop 输入框
    /// 值（解析失败报错）。无选区报错（重复默认从选区第一条包裹到最后一条）。
    /// 包裹后选区 = loop 内的事件（LoopStart..LoopEnd 之间）。
    fn insert_loop(&mut self) {
        // 无冲突检查先行（不持有 recording 借用时才能调 self.log）。
        let Some(sel) = self.selection else {
            self.log("添加循环指令失败: 未选中事件（先 shift 多选要循环的段）");
            return;
        };
        let Ok(count) = self.loop_count.trim().parse::<usize>() else {
            self.log("添加循环指令失败: loop count 必须是数字");
            return;
        };
        let Some(rec) = self.recording.as_mut() else {
            self.log("添加循环指令失败: 未加载录制（先加载）");
            return;
        };
        let (a, b) = sel.range();
        if b >= rec.events.len() {
            // 消息先存变量（format! 求值后 rec 借用即结束，NLL 允许随后 self.log）。
            let msg = format!("添加循环指令失败: 选区越界 [{a}, {b}]（共 {} 事件）", rec.events.len());
            self.log(msg);
            return;
        }
        // 先插 LoopStart @ a（选区首之前）；原选区 [a, b] 后移到 [a+1, b+1]。
        rec_core::edit::insert_event(rec, a, RecordEvent::LoopStart { count });
        // 再插 LoopEnd @ b+2（原 b 之后；LoopStart 使索引 +1）。
        rec_core::edit::insert_event(rec, b + 2, RecordEvent::LoopEnd);
        // 选区 = loop 内事件 [a+1, b+1]（字段赋值与 rec 借用不冲突）。
        self.selection = Some(editor::Selection { anchor: a + 1, focus: b + 1 });
        // rec 最后一次使用在 insert_event，借用到此结束（NLL），msg 不引用 rec。
        let msg = format!(
            "包裹选区为循环 Loop x{count}: LoopStart @ {a} / LoopEnd @ {}（loop 内 = [{}, {}]）",
            b + 2,
            a + 1,
            b + 1
        );
        self.log(msg);
    }

    fn apply_params(&mut self) {
        let mut msgs: Vec<String> = Vec::new();
        if let Some(rec) = self.recording.as_mut() {
            if let Ok(p) = self.pacing.trim().parse::<f32>() {
                rec_core::edit::set_pacing(rec, p);
                msgs.push(format!("pacing = {p}"));
            }
            // 批量应用：遍历选区，LoopStart 设 count、ScaleGap 设 factor、
            // delta 输入框设 delta_ms（主人 BUG 3：直接/批量编辑）。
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
                // delta（主人 BUG 3）：输入框非空且是数字时，选区内所有可编辑
                // delta 的事件（Motion/Button/Key/Mark/InterpMotion）设为该值；
                // 单选 = 直接编辑，多选 = 批量编辑。LoopStart/LoopEnd/ScaleGap
                // 无时间增量，set_delta_ms 返回 false 自动跳过。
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

    fn trim_to_marks(&mut self) {
        if let Some(rec) = self.recording.as_mut() {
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
                return;
            }
            rec_core::edit::trim(rec, start, end);
            self.selection = None;
            self.log(format!("按 Mark 裁剪: [{start}, {end}]ms"));
        }
    }

    /// 裁剪 motion（需求 3.1/3.3）：把生效区域内相邻点击事件之间的 motion 合并
    /// 成 InterpMotion 指令。生效区域 = 选区（有选区时）或全部代码（无选区）；
    /// keep_edge_motion 开关决定首尾 motion 事件处理。裁剪后选区索引失效，清空。
    fn trim_motion(&mut self) {
        let Some(rec) = self.recording.as_mut() else {
            self.log("裁剪失败: 未加载录制（先加载）");
            return;
        };
        let range = self.selection.map(|s| s.range());
        let merge_click = self.merge_click;
        // 消息先收集（rec 借用期间不能调 self.log），借用结束后统一输出。
        let mut msgs: Vec<String> = Vec::new();
        match rec_core::edit::trim_motion_to_interp(rec, range, self.keep_edge_motion) {
            Ok(msg) => {
                msgs.push(msg);
                // 按钮修复开关（主人 2026-12-21）：按开关决定是否同时把
                // press/release 配对去重合并成 Click。全局生效（trim 后索引
                // 已偏移，选区 range 不再适用；重复记录通常遍布整个录制）。
                if merge_click {
                    match rec_core::edit::merge_clicks(rec, None) {
                        Ok(msg2) => msgs.push(msg2),
                        Err(e) => msgs.push(format!("点击合并失败: {e}")),
                    }
                }
            }
            Err(e) => msgs.push(format!("裁剪失败: {e}")),
        }
        // rec 借用结束（msgs 不引用 rec），统一输出。
        self.selection = None;
        for m in msgs {
            self.log(m);
        }
    }

    /// 切换「首尾 motion」开关（需求 3.3）。
    fn toggle_keep_edge_motion(&mut self) {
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
}

// ------------------------------------------------------------------ 视图

impl Render for RecGuiApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_bar = self.render_tab_bar(cx);
        // tab 内容区：flex_1 占剩余空间 + overflow_scroll（日志常驻底部）。
        // 注意：gpui 的 .id() 返回 Stateful<Div>（实现 StatefulInteractiveElement，
        // overflow_scroll 等方法在其上）；裸 Div 的 Styled 方法链（flex_1/w 等）
        // 没有 scroll 方法，故先 .id() 进入 Stateful 链（与事件列表/日志区一致）。
        let content = match self.active_tab {
            Tab::Rec => self.render_rec_tab(cx),
            Tab::Edit => self.render_edit_tab(cx),
        };
        let log_view = self.render_log();

        div()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xd4d4d4))
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(div().text_xl().child("automate 录制 GUI（rec-gui / GPUI 版）"))
            .child(tab_bar)
            .child(div().id("tab-content").flex_1().overflow_scroll().child(content))
            .child(log_view)
    }
}

impl RecGuiApp {
    // ------------------------------------------------------------------ 区域分组 helper

    /// 区域分组标题（命名；稍亮大字号）。
    fn section_title(title: &'static str) -> gpui::AnyElement {
        div()
            .text_lg()
            .text_color(rgb(SECTION_TITLE_COLOR))
            .child(title)
            .into_any_element()
    }

    /// 区域说明文字（灰色小字，解释区域内控件用途）。
    fn section_hint(hint: &'static str) -> gpui::AnyElement {
        div()
            .text_sm()
            .text_color(rgb(SECTION_HINT_COLOR))
            .child(hint)
            .into_any_element()
    }

    /// 文本输入框（track_focus + 键盘事件分发 + 点击聚焦；空值显示 placeholder）。
    /// width：Some(w) 固定宽（短字段）；None 用 flex_1 随窗口自适应（路径 /
    /// 长文本字段：端口目录 / 任意命令 / 录制路径）。
    fn field_view(
        &mut self,
        id: TextField,
        width: Option<f32>,
        placeholder: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let value = self.field_str(id).to_string();
        let focus = self.focus_of(id).clone();
        let display = if value.is_empty() { placeholder } else { &value };
        let mut el = div()
            .id(id.element_id())
            .track_focus(&focus)
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(rgb(0x2d2d2d))
            .border_1()
            .border_color(rgb(0x555555))
            .text_color(rgb(0xd4d4d4))
            .cursor_text()
            .on_key_down(cx.listener(move |this, event, window, cx| {
                this.on_field_key(id, event, window, cx);
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                window.focus(this.focus_of(id), cx);
            }))
            .child(display.to_string());
        match width {
            Some(w) => el = el.w(px(w)),
            None => el = el.flex_1(),
        }
        el
    }

    /// 按钮（cursor_pointer + 点击回调 + 可选悬停提示）。
    /// id 用 &'static str（调用方全部是字符串字面量；Div::id 的 ElementId 转换
    /// 只有 &'static str / String / SharedString 实现，&str 非 static 会逃逸）。
    /// tip：Some(提示文本) 时挂 GPUI 原生 tooltip（内容用 TipView 实体承载）。
    fn button_view(
        &mut self,
        id: &'static str,
        label: &str,
        tip: Option<&'static str>,
        on_click: impl Fn(&mut RecGuiApp, &ClickEvent, &mut Window, &mut Context<RecGuiApp>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let el = div()
            .id(id)
            .px_3()
            .py_1()
            .rounded_sm()
            .bg(rgb(0x3e7bfa))
            .text_color(rgb(0xffffff))
            .cursor_pointer()
            .child(label.to_string())
            .on_click(cx.listener(on_click));
        match tip {
            Some(tip) => el.tooltip(move |_, cx| cx.new(|_| TipView { text: tip.into() }).into()),
            None => el,
        }
    }

    // ------------------------------------------------------------------ 标签页栏

    fn render_tab_bar(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(self.tab_button("tab-rec", "录制 / 控制", Tab::Rec, cx))
            .child(self.tab_button("tab-edit", "编辑", Tab::Edit, cx))
            .into_any_element()
    }

    fn tab_button(&mut self, id: &'static str, label: &'static str, tab: Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let active = self.active_tab == tab;
        div()
            .id(id)
            .px_4()
            .py_2()
            .rounded_sm()
            .bg(rgb(if active { TAB_ACTIVE_BG } else { TAB_INACTIVE_BG }))
            .text_color(rgb(0xffffff))
            .cursor_pointer()
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.active_tab = tab;
                cx.notify();
            }))
            .into_any_element()
    }

    // ------------------------------------------------------------------ Tab 1：录制 / 控制

    fn render_rec_tab(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_conn(cx))
            .child(self.render_rec_section(cx))
            .child(self.render_control_section(cx))
            .child(self.render_custom_section(cx))
            .child(self.render_status_row(cx))
            .into_any_element()
    }

    /// 连接区：host / port / 端口目录（自适应）/ 发现端口 / 测试连接 / 状态。
    fn render_conn(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let status = if self.connected { "[已连接]" } else { "[未连接]" };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("连接"))
            .child(Self::section_hint("控制平面 TCP 连接；端口目录用于发现 automate 端口"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().child("host"))
                    .child(self.field_view(TextField::Host, Some(HOST_INPUT_WIDTH as f32), DEFAULT_HOST, cx))
                    .child(div().child("port"))
                    .child(self.field_view(TextField::Port, Some(PORT_INPUT_WIDTH as f32), "端口", cx))
                    .child(div().child("端口目录"))
                    .child(self.field_view(TextField::PortDir, None, DEFAULT_PORT_DIR, cx))
                    .child(self.button_view("btn-discover", "发现端口", Some("读取端口目录，发现存活的 automate 控制平面端口并填入 port"), |this, _, _, _| {
                        this.discover_port();
                    }, cx))
                    .child(self.button_view("btn-test", "测试连接", Some("连接控制平面 host:port，验证可达并显示 banner"), |this, _, _, cx| {
                        this.test_connect(cx);
                    }, cx))
                    .child(div().child(status))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 录制（rec）区：rec arm / mark start / mark end / rec stop / export。
    fn render_rec_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("录制（rec）"))
            .child(Self::section_hint("arm 开始录制；mark start/end 录制中打标记（导出后可按 Mark 裁剪）；rec stop 结束录制并保存（保存路径用编辑页的录制路径框）；export 导出 JSON 并自动加载进编辑器"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(self.button_view("btn-arm", "rec arm", Some("开始录制（进入待录状态，之后的输入事件被记录）"), |this, _, _, cx| this.send_rec("arm", cx), cx))
                    .child(self.button_view("btn-mark-start", "mark start", Some("录制过程中打起点标记（Mark 事件，导出后可在编辑页按 Mark 裁剪）"), |this, _, _, cx| this.send_rec("mark start", cx), cx))
                    .child(self.button_view("btn-mark-end", "mark end", Some("录制过程中打终点标记（与 mark start 配对，用于按 Mark 裁剪）"), |this, _, _, cx| this.send_rec("mark end", cx), cx))
                    .child(self.button_view("btn-rec-stop", "rec stop", Some("结束录制并异步保存 JSON（保存路径 = 编辑页的录制路径框；只停录制，停全部执行用控制区的「全局停止」）"), |this, _, _, cx| this.send_rec("stop", cx), cx))
                    .child(self.button_view("btn-export", "export", Some("导出当前录制为单行 JSON（rec export: {...}），自动解析加载进编辑器"), |this, _, _, cx| this.send_rec("export", cx), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 控制（clicker）区：全局停止 / focus on / focus off / focus show / windows / capture / play 录制。
    fn render_control_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("控制（clicker）"))
            .child(Self::section_hint("全局停止停止所有正在执行的指令 / 回放（与录制区的 rec stop 不同）；focus 控制窗口聚焦；windows 查询窗口；capture 截图；play 回放编辑器录制"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(self.button_view("btn-stop", "全局停止", Some("停止所有正在执行的 clicker 指令 / 批量回放（rec stop 只停录制，这里停全部执行）"), |this, _, _, cx| this.send(CMD_STOP, cx), cx))
                    .child(self.button_view("btn-focus-on", "focus on", Some("激活目标窗口（surface 缺省 = proxy 选当前最佳）"), |this, _, _, cx| this.send(CMD_FOCUS_ON, cx), cx))
                    .child(self.button_view("btn-focus-off", "focus off", Some("失活目标窗口（surface 缺省 = 当前聚焦）"), |this, _, _, cx| this.send(CMD_FOCUS_OFF, cx), cx))
                    .child(self.button_view("btn-focus-show", "focus show", Some("查询窗口过滤策略 + 聚焦状态"), |this, _, _, cx| this.send(CMD_FOCUS_SHOW, cx), cx))
                    .child(self.button_view("btn-windows", "windows", Some("查询可用窗口列表（响应多行 uuid）"), |this, _, _, cx| this.send(CMD_WINDOWS, cx), cx))
                    .child(self.button_view("btn-capture", "capture", Some("截图保存 PNG（path 缺省 server 默认路径）"), |this, _, _, cx| this.send(CMD_CAPTURE, cx), cx))
                    .child(self.button_view("btn-play", "play 录制", Some("把编辑器当前录制转 BatchPlan JSON 发送回放（loop/pacing 用参数区输入框值）"), |this, _, _, cx| this.send_play(cx), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 命令区：任意命令（自适应）/ 发送 / speed / 重放。
    fn render_custom_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("命令"))
            .child(Self::section_hint("任意命令框发 clicker DSL / run <path> / run_command <dsl>；重放 = rec replay <path> [speed]（speed >1 加速，stop 可取消）"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.field_view(TextField::CustomCmd, None, "任意命令（clicker DSL / run <path> / run_command <dsl>）", cx))
                    .child(self.button_view("btn-send-custom", "发送", Some("把输入框内容作为一条命令发送到控制平面"), |this, _, _, cx| this.send_custom(cx), cx))
                    .child(div().child("speed"))
                    .child(self.field_view(TextField::ReplaySpeed, Some(SPEED_INPUT_WIDTH as f32), "1", cx))
                    .child(self.button_view("btn-replay", "重放", Some("rec replay <录制路径> [speed]：异步回放录制文件（speed >1 加速，stop 可取消）"), |this, _, _, cx| this.send_replay(cx), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 状态行：鼠标位置（shm 读端，按需刷新）+ clear 按钮（残留检测/清理）。
    fn render_status_row(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mouse_text = self.mouse_pos_text();
        let clear_bg = if self.residue.is_empty() { CLEAR_BTN_BG_GRAY } else { CLEAR_BTN_BG_RED };
        let clear_label = if self.residue.is_empty() { "clear" } else { "clear（有残留）" };
        let clear_tip = if self.residue.is_empty() {
            "检测 automate 异常退出残留（ports/<port> + /dev/shm）；无残留保持灰色"
        } else {
            "点击清理 automate 异常退出残留文件（ports/<port> + /dev/shm/automate-mouse-*）"
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(div().text_sm().child(mouse_text))
            .child(
                div()
                    .id("btn-clear")
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(clear_bg))
                    .text_color(rgb(0xffffff))
                    .cursor_pointer()
                    .child(clear_label)
                    .tooltip(move |_, cx| cx.new(|_| TipView { text: clear_tip.to_string() }).into())
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| this.on_clear_click(cx)))
                    .into_any_element(),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ Tab 2：编辑

    fn render_edit_tab(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_edit_path_section(cx))
            .child(self.render_event_section(cx))
            .child(self.render_params_section(cx))
            .child(self.render_debug_section(cx))
            .into_any_element()
    }

    /// 录制文件区：录制路径（自适应）/ 加载 / 保存。
    fn render_edit_path_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("录制文件"))
            .child(Self::section_hint("加载 / 保存录制 JSON；rec stop 的保存路径也用它"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.field_view(TextField::RecPath, None, "录制文件路径", cx))
                    .child(self.button_view("btn-load", "加载", Some("从录制路径框读取 JSON 加载进编辑器（自动校验版本/结构）"), |this, _, _, _| this.load_recording(), cx))
                    .child(self.button_view("btn-save", "保存", Some("把编辑器当前录制写回录制路径框（先校验，校验失败不写盘）"), |this, _, _, _| this.save_recording(), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 事件区：事件列表 + 编辑操作。
    fn render_event_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("事件"))
            .child(Self::section_hint("点击事件选中；shift 点击扩展选区（相邻多条）；删除 / interp / 移动 / 插入 / 裁剪作用于选区（批量）"))
            .child(self.render_event_list(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(self.button_view("btn-del", "删除", Some("删除选区内全部事件（shift 多选后批量删除；未选中无操作）"), |this, _, _, _| this.delete_selected(), cx))
                    .child(self.button_view("btn-interp", "interp", Some("切换选区内所有 Motion 事件的插值开关（非 Motion 跳过）"), |this, _, _, _| this.toggle_interp(), cx))
                    .child(self.button_view("btn-up", "上移", Some("选区整体上移一位（与前一个事件交换）"), |this, _, _, _| this.move_selected(-1), cx))
                    .child(self.button_view("btn-down", "下移", Some("选区整体下移一位（与后一个事件交换）"), |this, _, _, _| this.move_selected(1), cx))
                    .child(self.button_view("btn-ins-motion", "插入 Motion", Some("在选中位置插入 Motion(0,0) 事件并选中"), |this, _, _, _| this.insert_motion(), cx))
                    .child(self.button_view("btn-ins-button", "插入 Button", Some("在选中位置插入 Button(BTN_LEFT) 按下事件并选中"), |this, _, _, _| this.insert_button(), cx))
                    .child(self.field_view(TextField::NewKey, Some(NEW_KEY_INPUT_WIDTH as f32), "key", cx))
                    .child(self.button_view("btn-ins-key", "插入 Key", Some("在选中位置插入 Key 按下事件（键名 = 左侧输入框）并选中"), |this, _, _, _| this.insert_key(), cx))
                    .child(self.button_view("btn-insert-loop", "包裹选区为循环", Some("把选区包裹为循环（主人 BUG 4）：选区第一条之前插 Loop 开始、最后一条之后插 Loop 结束（count = 参数区 loop 输入框），回放时选区块重复 count 次；需先 shift 多选要循环的段"), |this, _, _, _| this.insert_loop(), cx))
                    .child(self.button_view("btn-trim", "按 Mark 裁剪", Some("按录制中 mark start/end 标记的时间区间裁剪事件"), |this, _, _, _| this.trim_to_marks(), cx))
                    .child(self.button_view("btn-trim-motion", "裁剪 motion", Some("把生效区域（有选区=选区内部，无选区=全部代码）内相邻点击事件之间的 motion 合并成 interp 指令；起点/终点 = 点击事件发生时鼠标位置，持续时间 = 段时间跨度；受「首尾 motion」开关影响；「点击合并」开关开时同时把 press/release 配对去重合并成 Click（全局）"), |this, _, _, _| this.trim_motion(), cx))
                    .child({
                        // 「首尾 motion」开关（需求 3.3）：绿 = 开 / 灰 = 关。
                        let (label, bg) = if self.keep_edge_motion {
                            ("首尾 motion: 开", 0x2e8b57u32)
                        } else {
                            ("首尾 motion: 关", 0x555555u32)
                        };
                        div()
                            .id("btn-keep-edge")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(bg))
                            .text_color(rgb(0xffffff))
                            .cursor_pointer()
                            .child(label)
                            .tooltip(move |_, cx| cx.new(|_| TipView {
                                text: "裁剪 motion 时的首尾 motion 处理开关（需求 3.3）。开：选区首事件为 motion 以它为起点、尾事件为 motion 以它为终点；关：删除选区内第一个点击事件之前、最后一个点击事件之后的 motion 事件".to_string(),
                            }).into())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_keep_edge_motion();
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                    .child({
                        // 「点击合并」开关（按钮修复，主人 2026-12-21）：
                        // 绿 = 开 / 灰 = 关。
                        let (label, bg) = if self.merge_click {
                            ("点击合并: 开", 0x2e8b57u32)
                        } else {
                            ("点击合并: 关", 0x555555u32)
                        };
                        div()
                            .id("btn-merge-click")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(bg))
                            .text_color(rgb(0xffffff))
                            .cursor_pointer()
                            .child(label)
                            .tooltip(move |_, cx| cx.new(|_| TipView {
                                text: "点击合并开关（按钮修复）。开：点「裁剪 motion」时同时把连续的 press/release 配对去重合并成 Click 指令（输入源对一次点击可能发多次 button 事件，press×2 + release×2 去重成单个 click；press/release 之间有 motion 的 drag 不合并）；关：只做 motion 合并".to_string(),
                            }).into())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.merge_click = !this.merge_click;
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 参数区：loop / gap / pacing / 应用参数。
    fn render_params_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("参数"))
        .child(Self::section_hint("loop / gap / delta 作用于选中事件，pacing 全局；delta = 时间增量直接/批量编辑（ms）；点应用参数生效"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().child("loop"))
                    .child(self.field_view(TextField::LoopCount, Some(PARAM_INPUT_WIDTH as f32), "count", cx))
                    .child(div().child("gap"))
                    .child(self.field_view(TextField::GapFactor, Some(PARAM_INPUT_WIDTH as f32), "factor", cx))
                .child(div().child("pacing"))
                .child(self.field_view(TextField::Pacing, Some(PARAM_INPUT_WIDTH as f32), "pacing", cx))
                .child(div().child("delta"))
                .child(self.field_view(TextField::Delta, Some(PARAM_INPUT_WIDTH as f32), "ms", cx))
                .child(self.button_view("btn-apply", "应用参数", Some("把 loop / gap / delta / pacing 输入框值应用到录制（loop/gap/delta 需选中事件；delta = 时间增量直接/批量编辑，单选直接改、多选批量设）"), |this, _, _, _| this.apply_params(), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    /// 调试播放区（需求 3.6）：播放 = 把编辑器当前录制转 BatchPlan 发送回放
    /// （无需保存文件，直接调试编辑结果）；停止 = 全局停止（取消回放/指令执行）。
    fn render_debug_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::section_title("调试播放"))
            .child(Self::section_hint("播放 = 把编辑器当前录制转 BatchPlan 发送回放（loop/pacing 用参数区输入框值，无需保存文件）；停止 = 全局停止（取消回放 / 指令执行）；高效调试编辑结果"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(self.button_view("btn-debug-play", "播放", Some("把编辑器当前录制转 BatchPlan JSON 发送回放（loop/pacing 用参数区输入框值；无需保存文件，直接调试编辑结果）"), |this, _, _, cx| this.send_play(cx), cx))
                    .child(self.button_view("btn-debug-stop", "停止", Some("全局停止：停止所有正在执行的 clicker 指令 / 批量回放（取消当前调试播放）"), |this, _, _, cx| this.send(CMD_STOP, cx), cx))
                    .into_any_element(),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ 事件列表 / 日志

    fn render_event_list(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let list: Vec<gpui::AnyElement> = match &self.recording {
            Some(rec) => {
                // loop 层级扫描（主人 BUG 4）：LoopStart..LoopEnd 配对，内部
                // 事件缩进显示层级（嵌套可叠加）；LoopStart/LoopEnd 自身在
                // 外层缩进，特殊色 + ▶/◀ 标记区分「何时开始/何时结束」。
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
                rec.events
                    .iter()
                    .enumerate()
                    .map(|(idx, ev)| {
                        // 选区内高亮（批量选取，需求 2026-12-21 ②）。
                        let selected = self.selection.is_some_and(|s| s.contains(idx));
                        let d = depths[idx];
                        let marker = if selected { ">" } else { " " };
                        // 行样式：Loop 标记特殊色 + 方向标记；loop 内事件缩进
                        // + 略深背景区分层级；选中高亮优先。
                        let (base_bg, prefix) = match ev {
                            RecordEvent::LoopStart { .. } => (0x2e5b3au32, "▶ "),
                            RecordEvent::LoopEnd => (0x5b3a2eu32, "◀ "),
                            _ if d > 0 => (0x33333du32, ""),
                            _ => (0x2d2d2du32, ""),
                        };
                        let bg = if selected { 0x3e5bfa } else { base_bg };
                        let line = format!(
                            "{marker} {} {prefix}{}",
                            idx,
                            rec_core::edit::event_summary(ev)
                        );
                        // 事件行按钮：直接写 div（选中高亮背景；button_view 返回
                        // impl IntoElement 无法链式 .bg()，故不复用）。
                        div()
                            .id(format!("btn-event-{idx}"))
                            .px_3()
                            .py_1()
                            .ml(px(d as f32 * 14.0))
                            .rounded_sm()
                            .bg(rgb(bg))
                            .text_color(rgb(0xd4d4d4))
                            .text_sm()
                            .cursor_pointer()
                            .child(line)
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, _| {
                                // shift 点击 = 扩展选区（锚点不变）；普通点击 = 单选。
                                let shift = matches!(event, ClickEvent::Mouse(mc) if mc.down.modifiers.shift);
                                if shift {
                                    this.extend_selection(idx);
                                } else {
                                    this.select_event(idx);
                                }
                            }))
                            .into_any_element()
                    })
                    .collect()
            }
            None => vec![],
        };
        let content = if list.is_empty() {
            div().child("（未加载录制：输入路径后点「加载」）").into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(list)
                .into_any_element()
        };
        div()
            .id("event-list")
            .h(px(EVENT_LIST_HEIGHT))
            .overflow_scroll()
            .child(content)
            .into_any_element()
    }

    fn render_log(&self) -> gpui::AnyElement {
        // 最新在上（与 iced 版一致：log 逆序渲染）。
        let lines: Vec<gpui::AnyElement> = self
            .log
            .iter()
            .rev()
            .enumerate()
            .map(|(i, line)| {
                div()
                    .id(format!("log-{i}"))
                    .text_sm()
                    .child(line.clone())
                    .into_any_element()
            })
            .collect();
        div()
            .id("log-view")
            .h(px(LOG_VIEW_HEIGHT))
            .overflow_scroll()
            .bg(rgb(0x141414))
            .rounded_sm()
            .p_2()
            .child(div().flex().flex_col().gap_1().children(lines))
            .into_any_element()
    }
}
