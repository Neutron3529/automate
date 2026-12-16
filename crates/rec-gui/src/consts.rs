// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! rec-gui 常量集中处（独立 consts.rs，与 automate 的 src/consts.rs 对应）。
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
/// rec stop：结束录制。
pub const REC_STOP: &str = "rec stop";
/// rec export：导出录制。
pub const REC_EXPORT: &str = "rec export";
/// rec replay：重放录制（带 path [speed]）。
pub const REC_REPLAY: &str = "rec replay";

// ------------------------------------------------------------------ UI 布局

// UI 布局参数（字号）。
/// 标题字号。
pub const TITLE_FONT_SIZE: u32 = 18;
/// 事件列表字号。
pub const EVENT_FONT_SIZE: u32 = 13;
/// 日志字号。
pub const LOG_FONT_SIZE: u32 = 12;

// UI 布局参数（固定高度）。
/// 事件列表区高度。
pub const EVENT_LIST_HEIGHT: f32 = 220.0;
/// 日志区高度。
pub const LOG_VIEW_HEIGHT: f32 = 160.0;

// UI 布局参数（输入框宽度）。
/// host 输入框宽度。
pub const HOST_INPUT_WIDTH: u32 = 120;
/// port 输入框宽度。
pub const PORT_INPUT_WIDTH: u32 = 80;
/// 端口目录输入框宽度。
pub const PORT_DIR_INPUT_WIDTH: u32 = 200;
/// 自定义命令输入框宽度。
pub const CUSTOM_CMD_INPUT_WIDTH: u32 = 280;
/// speed 输入框宽度。
pub const SPEED_INPUT_WIDTH: u32 = 60;
/// 录制文件路径输入框宽度。
pub const REC_PATH_INPUT_WIDTH: u32 = 320;
/// key 输入框宽度。
pub const NEW_KEY_INPUT_WIDTH: u32 = 70;
/// 参数输入框宽度（loop count / gap factor / pacing 共用）。
pub const PARAM_INPUT_WIDTH: u32 = 60;

// UI 布局参数（间距/内边距）。
/// 行内元素间距（连接/命令/自定义/编辑/参数区共用）。
pub const ROW_SPACING: u32 = 8;
/// 事件列表行间距。
pub const EVENT_LIST_SPACING: u32 = 2;
/// 日志行间距。
pub const LOG_SPACING: u32 = 1;
/// 主列间距。
pub const COL_SPACING: u32 = 10;
/// 外边距。
pub const PADDING: u16 = 12;