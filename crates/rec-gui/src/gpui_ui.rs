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
//! - 录制命令（rec arm / mark start / mark end / stop [path] / export）；
//! - 控制命令（stop / focus on / focus off / focus show / windows / capture /
//!   play 录制；run / run_command / 完整 DSL 由自定义命令框兜底）；
//! - 编辑录制结果（加载 JSON -> 事件列表 -> 删除/interp/移动/插入/Loop/
//!   ScaleGap/pacing/按 Mark 裁剪 -> 保存；rec export 响应 JSON 自动解析加载）；
//! - 重放录制结果（rec replay <path> [speed]，异步提交语义）。
//!
//! 渲染后端：GPUI（Zed 编辑器渲染框架，Linux 走 wayland/x11 + wgpu GPU 渲染）。
//! 依赖：gpui + gpui_platform（git 依赖，未发布 crates.io；rev 固定可复现）。
//!
//! 与 iced 版共享：control.rs（TCP 客户端）、editor.rs（录制 IO）、consts.rs
//! （常量）——协议层修复对两个渲染后端同时生效。

use gpui::{
    App, Bounds, ClickEvent, Context, Entity, FocusHandle, Render, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;

use rec_core::{KeyCombo, ModMask, RecordEvent, Recording};

use crate::consts::*;
use crate::control;
use crate::editor;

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
}

impl RecGuiApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let port_dir = DEFAULT_PORT_DIR.to_string();
        // 启动即发现端口（ports/ 文件夹有存活端口文件则填入）。
        let port = control::discover_port(&port_dir).unwrap_or_default();
        Self {
            host: DEFAULT_HOST.to_string(),
            port,
            port_dir,
            log: vec![
                "rec-gui（GPUI 版）启动：连接控制平面 -> 录制命令 -> 编辑 -> 重放".to_string(),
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
        }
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
                self.selected = None;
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
        self.selected = Some(idx);
        if let Some(rec) = &self.recording {
            self.log(editor::event_line(rec, idx));
        }
    }

    fn delete_selected(&mut self) {
        if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
            if rec_core::edit::delete_event(rec, idx) {
                self.log(format!("删除事件 {idx}"));
                self.selected = None;
            } else {
                self.log(format!("删除失败: 下标 {idx} 越界"));
            }
        }
    }

    fn toggle_interp(&mut self) {
        if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
            if rec_core::edit::set_interp(rec, idx, !matches!(rec.events.get(idx), Some(RecordEvent::Motion { interp: true, .. }))) {
                self.log(format!("切换 interp @ {idx}"));
            } else {
                self.log(format!("interp 切换失败: 事件 {idx} 不是 Motion"));
            }
        }
    }

    fn move_selected(&mut self, delta: i32) {
        if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
            let new_idx = idx as i32 + delta;
            if new_idx < 0 {
                return;
            }
            let new_idx = new_idx as usize;
            if new_idx >= rec.events.len() {
                return;
            }
            if rec_core::edit::move_event(rec, idx, new_idx) {
                self.selected = Some(new_idx);
                self.log(format!("移动事件 {idx} -> {new_idx}"));
            }
        }
    }

    fn insert_motion(&mut self) {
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

    fn insert_button(&mut self) {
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

    fn insert_key(&mut self) {
        if let Some(rec) = self.recording.as_mut() {
            let key = self.new_key.trim().to_string();
            if key.is_empty() {
                self.log("插入 Key 失败: 键名为空");
                return;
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

    fn apply_params(&mut self) {
        let mut msgs: Vec<String> = Vec::new();
        if let Some(rec) = self.recording.as_mut() {
            if let Ok(p) = self.pacing.trim().parse::<f32>() {
                rec_core::edit::set_pacing(rec, p);
                msgs.push(format!("pacing = {p}"));
            }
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

    fn trim_to_marks(&mut self) {
        if let Some(rec) = self.recording.as_mut() {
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
                return;
            }
            rec_core::edit::trim(rec, start, end);
            self.selected = None;
            self.log(format!("按 Mark 裁剪: [{start}, {end}]ms"));
        }
    }
}

// ------------------------------------------------------------------ 视图

impl Render for RecGuiApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let conn = self.render_conn(cx);
        let rec_cmds = self.render_rec_cmds(cx);
        let control_cmds = self.render_control_cmds(cx);
        let custom = self.render_custom(cx);
        let edit_path = self.render_edit_path(cx);
        let event_list = self.render_event_list(cx);
        let edit_ops = self.render_edit_ops(cx);
        let params = self.render_params(cx);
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
            .child(conn)
            .child(rec_cmds)
            .child(control_cmds)
            .child(custom)
            .child(edit_path)
            .child(event_list)
            .child(edit_ops)
            .child(params)
            .child(log_view)
    }
}

impl RecGuiApp {
    /// 文本输入框（track_focus + 键盘事件分发 + 点击聚焦；空值显示 placeholder）。
    fn field_view(
        &mut self,
        id: TextField,
        width: f32,
        placeholder: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let value = self.field_str(id).to_string();
        let focus = self.focus_of(id).clone();
        let display = if value.is_empty() { placeholder } else { &value };
        div()
            .id(id.element_id())
            .track_focus(&focus)
            .w(px(width))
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
            .child(display.to_string())
    }

    /// 按钮（cursor_pointer + 点击回调）。
    /// id 用 &'static str（调用方全部是字符串字面量；Div::id 的 ElementId 转换
    /// 只有 &'static str / String / SharedString 实现，&str 非 static 会逃逸）。
    fn button_view(
        &mut self,
        id: &'static str,
        label: &str,
        on_click: impl Fn(&mut RecGuiApp, &ClickEvent, &mut Window, &mut Context<RecGuiApp>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_3()
            .py_1()
            .rounded_sm()
            .bg(rgb(0x3e7bfa))
            .text_color(rgb(0xffffff))
            .cursor_pointer()
            .child(label.to_string())
            .on_click(cx.listener(on_click))
    }

    fn render_conn(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let status = if self.connected { "[已连接]" } else { "[未连接]" };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(div().child("host"))
            .child(self.field_view(TextField::Host, HOST_INPUT_WIDTH as f32, DEFAULT_HOST, cx))
            .child(div().child("port"))
            .child(self.field_view(TextField::Port, PORT_INPUT_WIDTH as f32, "端口", cx))
            .child(div().child("端口目录"))
            .child(self.field_view(TextField::PortDir, PORT_DIR_INPUT_WIDTH as f32, DEFAULT_PORT_DIR, cx))
            .child(self.button_view("btn-discover", "发现端口", |this, _, _, _| {
                this.discover_port();
            }, cx))
            .child(self.button_view("btn-test", "测试连接", |this, _, _, cx| {
                this.test_connect(cx);
            }, cx))
            .child(div().child(status))
            .into_any_element()
    }

    fn render_rec_cmds(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(self.button_view("btn-arm", "rec arm", |this, _, _, cx| this.send_rec("arm", cx), cx))
            .child(self.button_view("btn-mark-start", "mark start", |this, _, _, cx| this.send_rec("mark start", cx), cx))
            .child(self.button_view("btn-mark-end", "mark end", |this, _, _, cx| this.send_rec("mark end", cx), cx))
            .child(self.button_view("btn-rec-stop", "stop", |this, _, _, cx| this.send_rec("stop", cx), cx))
            .child(self.button_view("btn-export", "export", |this, _, _, cx| this.send_rec("export", cx), cx))
            .into_any_element()
    }

    fn render_control_cmds(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(self.button_view("btn-stop", "stop", |this, _, _, cx| this.send(CMD_STOP, cx), cx))
            .child(self.button_view("btn-focus-on", "focus on", |this, _, _, cx| this.send(CMD_FOCUS_ON, cx), cx))
            .child(self.button_view("btn-focus-off", "focus off", |this, _, _, cx| this.send(CMD_FOCUS_OFF, cx), cx))
            .child(self.button_view("btn-focus-show", "focus show", |this, _, _, cx| this.send(CMD_FOCUS_SHOW, cx), cx))
            .child(self.button_view("btn-windows", "windows", |this, _, _, cx| this.send(CMD_WINDOWS, cx), cx))
            .child(self.button_view("btn-capture", "capture", |this, _, _, cx| this.send(CMD_CAPTURE, cx), cx))
            .child(self.button_view("btn-play", "play 录制", |this, _, _, cx| this.send_play(cx), cx))
            .into_any_element()
    }

    fn render_custom(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(self.field_view(TextField::CustomCmd, CUSTOM_CMD_INPUT_WIDTH as f32, "任意命令（clicker DSL / run <path> / run_command <dsl>）", cx))
            .child(self.button_view("btn-send-custom", "发送", |this, _, _, cx| this.send_custom(cx), cx))
            .child(div().child("speed"))
            .child(self.field_view(TextField::ReplaySpeed, SPEED_INPUT_WIDTH as f32, "1", cx))
            .child(self.button_view("btn-replay", "重放", |this, _, _, cx| this.send_replay(cx), cx))
            .into_any_element()
    }

    fn render_edit_path(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(self.field_view(TextField::RecPath, REC_PATH_INPUT_WIDTH as f32, "录制文件路径", cx))
            .child(self.button_view("btn-load", "加载", |this, _, _, _| this.load_recording(), cx))
            .child(self.button_view("btn-save", "保存", |this, _, _, _| this.save_recording(), cx))
            .into_any_element()
    }

    fn render_event_list(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let list: Vec<gpui::AnyElement> = match &self.recording {
            Some(rec) => rec
                .events
                .iter()
                .enumerate()
                .map(|(idx, ev)| {
                    let selected = self.selected == Some(idx);
                    let marker = if selected { ">" } else { " " };
                    let line = format!(
                        "{marker} {} {}",
                        idx,
                        rec_core::edit::event_summary(ev)
                    );
                    // 事件行按钮：直接写 div（选中高亮背景；button_view 返回
                    // impl IntoElement 无法链式 .bg()，故不复用）。
                    div()
                        .id(format!("btn-event-{idx}"))
                        .px_3()
                        .py_1()
                        .rounded_sm()
                        .bg(if selected { rgb(0x3e5bfa) } else { rgb(0x2d2d2d) })
                        .text_color(rgb(0xd4d4d4))
                        .text_sm()
                        .cursor_pointer()
                        .child(line)
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.select_event(idx);
                        }))
                        .into_any_element()
                })
                .collect(),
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

    fn render_edit_ops(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(self.button_view("btn-del", "删除", |this, _, _, _| this.delete_selected(), cx))
            .child(self.button_view("btn-interp", "interp", |this, _, _, _| this.toggle_interp(), cx))
            .child(self.button_view("btn-up", "上移", |this, _, _, _| this.move_selected(-1), cx))
            .child(self.button_view("btn-down", "下移", |this, _, _, _| this.move_selected(1), cx))
            .child(self.button_view("btn-ins-motion", "插入 Motion", |this, _, _, _| this.insert_motion(), cx))
            .child(self.button_view("btn-ins-button", "插入 Button", |this, _, _, _| this.insert_button(), cx))
            .child(self.field_view(TextField::NewKey, NEW_KEY_INPUT_WIDTH as f32, "key", cx))
            .child(self.button_view("btn-ins-key", "插入 Key", |this, _, _, _| this.insert_key(), cx))
            .child(self.button_view("btn-trim", "按 Mark 裁剪", |this, _, _, _| this.trim_to_marks(), cx))
            .into_any_element()
    }

    fn render_params(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(div().child("loop"))
            .child(self.field_view(TextField::LoopCount, PARAM_INPUT_WIDTH as f32, "count", cx))
            .child(div().child("gap"))
            .child(self.field_view(TextField::GapFactor, PARAM_INPUT_WIDTH as f32, "factor", cx))
            .child(div().child("pacing"))
            .child(self.field_view(TextField::Pacing, PARAM_INPUT_WIDTH as f32, "pacing", cx))
            .child(self.button_view("btn-apply", "应用参数", |this, _, _, _| this.apply_params(), cx))
            .into_any_element()
    }

    fn render_log(&mut self) -> gpui::AnyElement {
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