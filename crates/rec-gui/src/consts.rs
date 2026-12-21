// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! rec-gui 常量集中处（独立 consts.rs，与 automate 的 src/consts.rs 对应）。
//!
//! 协议常量与 automate/src/control/mod.rs 当前状态对齐（2026-12-21 修复）：
//! banner 2 行（ready + commands）、动作命令多行响应（ok + 执行结果）、
//! rec 命令语义（stop [path] / replay 异步提交 / export 单行 JSON）、
//! clicker DSL 命令集（stop / focus / windows / capture / play / run /
//! run_command 等，自定义命令框兜底）。
//!
//! rec-gui 是独立 crate（依赖 rec-core + iced，不依赖 automate 主 crate），无法读
//! automate 的 src/consts.rs。环境特定路径（DEFAULT_PORT_DIR / DEFAULT_REC_PATH）
//! 与 automate 的 consts 跨 crate 重复，改默认值需人工同步（主人裁定 2026-12-16：
//! rec-gui 建独立 consts.rs 集中常量）。

use std::time::Duration;

// ------------------------------------------------------------------ 配置 / 默认值

/// 控制平面默认主机（连接输入框默认值 / placeholder）。
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// 默认端口落盘目录（automate consts::PORT_FILE_DIR，见 automate/src/consts.rs；
/// 端口占用标记在该目录的 ports/ 子文件夹。跨 crate 重复，改默认值需人工同步）。
pub const DEFAULT_PORT_DIR: &str = "/me/fakehome/automate";

/// 默认录制文件路径（录制编辑区输入框默认值；基于 DEFAULT_PORT_DIR 派生）。
pub const DEFAULT_REC_PATH: &str = "/me/fakehome/automate/recording.json";

/// 端口占用标记文件夹名（与 automate control::PORTS_DIR_NAME 一致）。
pub const PORTS_DIR_NAME: &str = "ports";

/// 控制平面读/写超时（读 banner/响应 + 写命令共用；避免 GUI 卡死在不可达端口）。
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// 响应批次内行间等待窗口（send_cmd 读完整多行响应用）：server 端批次响应
/// 一次性 write_all（control/mod.rs handle_client 注释），读满该窗口无新行
/// 即视为批次结束。长命令（sleep 等）批次后续行延迟到达，只能拿到首行——
/// TCP 行协议固有约束，见 control.rs 模块头注释。
pub const RESPONSE_GAP: Duration = Duration::from_millis(200);

/// banner 行数（协议规定：ready + commands 共 2 行，见 control.rs 模块头注释）。
pub const BANNER_LINE_COUNT: usize = 2;

/// 日志缓冲行数上限（超出时丢弃最旧行）。
pub const MAX_LOG_LINES: usize = 500;

/// 演示插入按钮的键码（Linux input 码 BTN_LEFT = 0x110）。
pub const BTN_LEFT: u32 = 0x110;

// ------------------------------------------------------------------ rec 命令

// 控制平面 rec 命令（与 automate src/control/mod.rs 协议契约一致）。
/// rec arm：开始录制（进入待录）。
pub const REC_ARM: &str = "rec arm";
/// rec mark start：打起点标记。
pub const REC_MARK_START: &str = "rec mark start";
/// rec mark end：打终点标记。
pub const REC_MARK_END: &str = "rec mark end";
/// rec stop [path]：结束录制 + 异步落盘 JSON（path 缺省 = server 默认录制路径；
/// GUI 用录制文件路径输入框的值作为 path，空 = 不带 path 走 server 默认）。
pub const REC_STOP: &str = "rec stop";
/// rec export：结构化导出（单行紧凑 JSON；响应 = `rec export: {...}`，
/// GUI 解析 JSON 加载进编辑器，可直接编辑/保存）。
pub const REC_EXPORT: &str = "rec export";
/// rec replay <path> [speed]：异步回放（server 解析录制 -> 转 BatchPlan ->
/// 提交指令处理子线程，非阻塞立即响应；speed >1 加速；stop 可取消）。
pub const REC_REPLAY: &str = "rec replay";

// ------------------------------------------------------------------ 控制命令（clicker DSL，非 rec）

// 控制平面 clicker DSL 命令（与 automate/src/control/mod.rs run_line 命令集一致；
// GUI 固定按钮直接发送；run <path> / run_command <dsl> 与完整 DSL 由自定义
// 命令框兜底，不单独建常量）。

/// stop：全局停止（clicker 循环 + 批量回放；注意与 rec stop 不同——rec stop 只停录制）。
pub const CMD_STOP: &str = "stop";
/// focus on：激活窗口（surface 缺省 = proxy 选当前最佳）。
pub const CMD_FOCUS_ON: &str = "focus on";
/// focus off：失活窗口（surface 缺省 = 当前聚焦）。
pub const CMD_FOCUS_OFF: &str = "focus off";
/// focus show：查询过滤策略 + 聚焦状态。
pub const CMD_FOCUS_SHOW: &str = "focus show";
/// windows：窗口查询（kwin feature，响应多行 uuid 列表）。
pub const CMD_WINDOWS: &str = "windows";
/// capture：截图（kwin ScreenShot2 / app 帧捕获，保存 PNG；path 缺省 server 默认）。
pub const CMD_CAPTURE: &str = "capture";
/// play：批量指令回放（play <json>；GUI 把编辑器录制转 BatchPlan JSON 发送）。
pub const CMD_PLAY: &str = "play";
// ------------------------------------------------------------------ UI 布局

// UI 布局参数（固定高度；两个渲染后端共用——GPUI 版事件列表/日志区高度同值）。
/// 事件列表区高度。
pub const EVENT_LIST_HEIGHT: f32 = 220.0;
/// 日志区高度。
pub const LOG_VIEW_HEIGHT: f32 = 160.0;

// UI 布局参数（输入框宽度；两个渲染后端共用）。
// 注：端口目录 / 任意命令 / 录制路径三个长字段改随窗口自适应（GPUI flex_1 /
// iced 默认 Length::Fill），不再需要固定宽度常量；以下为仍固定宽的短字段。
/// host 输入框宽度。
pub const HOST_INPUT_WIDTH: u32 = 120;
/// port 输入框宽度。
pub const PORT_INPUT_WIDTH: u32 = 80;
/// speed 输入框宽度。
pub const SPEED_INPUT_WIDTH: u32 = 60;
/// key 输入框宽度。
pub const NEW_KEY_INPUT_WIDTH: u32 = 70;
/// 参数输入框宽度（loop count / gap factor / pacing 共用）。
pub const PARAM_INPUT_WIDTH: u32 = 60;

// ------------------------------------------------------------------ 重排版 UI 常量（2026-12-21）

// 区域命名分组 / 标签页 / 鼠标位置 / clear 按钮的重排版常量。
// MOUSE_POLL_MS / CLEAR_BTN_BG_* 两个渲染后端共用；区域标题/说明颜色与
// 标签页背景色是 GPUI 版专用（gpui_ui.rs 本地定义——GPUI 深色主题手动设色，
// iced 版用内置按钮风格 + 默认 text 样式）。

/// 鼠标位置轮询间隔（毫秒）：GPUI spawn 循环 / iced subscription 线程用。
/// 值变化才 notify 重绘（按需刷新），间隔只决定检测频率。
pub const MOUSE_POLL_MS: u64 = 50;

/// clear 按钮背景色：灰色 = 无残留（默认）/ 红色 = 检测到 automate 残留。
pub const CLEAR_BTN_BG_GRAY: u32 = 0x555555;
pub const CLEAR_BTN_BG_RED: u32 = 0xd43b3b;

// 注：字号（TITLE_FONT_SIZE / EVENT_FONT_SIZE / LOG_FONT_SIZE）与间距
// （ROW_SPACING / EVENT_LIST_SPACING / LOG_SPACING / COL_SPACING / PADDING）
// 是 iced 版专用布局参数（GPUI 版用语义化间距 gap_/p_ 与 text_sm/text_xl），
// 定义在 iced_app.rs 顶部（feature gate 下避免 dead_code warning）。
