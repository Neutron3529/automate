// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! debug.rs —— debug 环境变量统一访问入口（feature gate 隔离，见 DESIGN.md 8.9）。
//!
//! 主人指令：debug env 驱动的代码用 Cargo feature `debug` 隔离——默认关
//! （release 二进制不含这些读取路径与 env 名字符串），`cargo build --features
//! debug` 时开启（debug/test 场景）。所有 debug env 的读取集中本模块：
//! feature 关时对应函数直接返回默认值，读取代码（含 env 名字符串）不编译进
//! 二进制。
//!
//! 覆盖 env 与 feature 关时的默认行为：
//! - AUTOMATE_LOG_FILE：日志落盘路径；关 = 无（日志走 stderr）。
//! - AUTOMATE_NO_BWRAP：跳过 bwrap 沙箱直接起目标；关 = false（永远走 bwrap 沙箱）。
//! - AUTOMATE_EXIT_GRACE：目标退出后整组 SIGKILL 前 grace 秒数；关 = 3。
//! - AUTOMATE_PORT_DIR：控制平面端口落盘目录；关 = 无（control 用默认目录）。
//! - AUTOMATE_BUILD_TIME：构建时间戳（build.rs 编译期注入，见 build.rs）；
//!   关 = "unknown"。
//! - AUTOMATE_PROXY_DEBUG：proxy 内部自含（proxy/mod.rs 的 proxy_debug_enabled，
//!   不破坏 proxy 复用边界，见 DESIGN.md 2）。

use crate::consts::EXIT_GRACE_DEFAULT_SECS;

/// 构建时间戳：debug 构建时 build.rs 注入真实 UTC 时间；feature 关时 "unknown"
/// （build.rs 读 CARGO_FEATURE_DEBUG 决定是否注入，见 build.rs）。
#[cfg(feature = "debug")]
pub const BUILD_TIME: &str = env!("AUTOMATE_BUILD_TIME");
#[cfg(not(feature = "debug"))]
pub const BUILD_TIME: &str = "unknown";

/// debug env 名常量（feature 开时才编译进二进制，release 不含这些字符串）。
#[cfg(feature = "debug")]
const ENV_LOG_FILE: &str = "AUTOMATE_LOG_FILE";
#[cfg(feature = "debug")]
const ENV_NO_BWRAP: &str = "AUTOMATE_NO_BWRAP";
#[cfg(feature = "debug")]
const ENV_EXIT_GRACE: &str = "AUTOMATE_EXIT_GRACE";
#[cfg(feature = "debug")]
const ENV_PORT_DIR: &str = "AUTOMATE_PORT_DIR";

/// 打开日志文件（AUTOMATE_LOG_FILE，Steam 启动场景下 stderr 被吞，日志落盘）。
/// feature 关（默认）恒 None（调用方走 stderr 路径），env 读取与失败提示不编译。
#[cfg(feature = "debug")]
pub fn open_log_file() -> Option<std::fs::File> {
    std::env::var(ENV_LOG_FILE).ok().and_then(|p| {
        match std::fs::OpenOptions::new().create(true).append(true).open(&p) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("AUTOMATE_LOG_FILE open failed: {e}");
                None
            }
        }
    })
}
#[cfg(not(feature = "debug"))]
pub fn open_log_file() -> Option<std::fs::File> {
    None
}

/// AUTOMATE_NO_BWRAP：跳过 bwrap 沙箱直接起目标（隔离「游戏被 bwrap 挂载/uid
/// 搞坏」这类问题）。feature 关（默认）恒 false：永远走 bwrap 沙箱。
#[cfg(feature = "debug")]
pub fn no_bwrap() -> bool {
    std::env::var_os(ENV_NO_BWRAP).is_some()
}
#[cfg(not(feature = "debug"))]
pub fn no_bwrap() -> bool {
    false
}

/// AUTOMATE_EXIT_GRACE：目标退出后整组 SIGKILL 前的 grace 秒数（收尾兜底，
/// 兜住 srt supervisor/wineserver 这类不死 daemon）。feature 关（默认）恒 3。
#[cfg(feature = "debug")]
pub fn exit_grace() -> u64 {
    std::env::var(ENV_EXIT_GRACE)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(EXIT_GRACE_DEFAULT_SECS)
}
#[cfg(not(feature = "debug"))]
pub fn exit_grace() -> u64 {
    EXIT_GRACE_DEFAULT_SECS
}

/// AUTOMATE_PORT_DIR：控制平面端口/pid/info.json 落盘目录覆盖。feature 关
/// （默认）恒 None（control::port_dir 落默认目录 PORT_FILE_DIR）。
#[cfg(feature = "debug")]
pub fn port_dir() -> Option<std::path::PathBuf> {
    std::env::var_os(ENV_PORT_DIR).map(std::path::PathBuf::from)
}
#[cfg(not(feature = "debug"))]
pub fn port_dir() -> Option<std::path::PathBuf> {
    None
}
