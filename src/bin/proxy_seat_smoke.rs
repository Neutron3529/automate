// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! proxy_seat_smoke.rs —— 起 ProxySeat（proxy socket）保持运行，等外部程序连入。
//!
//! 用途（主人指令 2026-12-11：验证 automate Wayland 路对真实 Wayland 程序的支持）：
//! 绕过 automate launcher 的 bwrap 嵌套，让真实 Wayland 程序（es2gears_wayland 等）
//! 直连 proxy seat socket，区分「proxy 转发问题」vs「bwrap 嵌套环境问题」。
//!
//! 用法：XDG_RUNTIME_DIR=<可写目录> cargo run --bin proxy_seat_smoke
//!   然后另开 shell：WAYLAND_DISPLAY=<socket 名> XDG_RUNTIME_DIR=<同目录> es2gears_wayland

use std::time::Duration;

use automate::proxy::{ProxySeat, SeatConfig};

fn main() {
    let seat = ProxySeat::start(SeatConfig::default()).expect("ProxySeat::start");
    eprintln!(
        "proxy_seat_smoke: seat={} path={} (external program: WAYLAND_DISPLAY={} XDG_RUNTIME_DIR=<dir> <program>)",
        seat.socket_name(),
        seat.socket_path().display(),
        seat.socket_name(),
    );
    // 保持运行（等外部程序连入验证）；Ctrl+C / kill 退出。
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}