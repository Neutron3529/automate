// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! control.rs —— automate 控制平面 TCP 客户端（短连接模式）。
//!
//! 协议（与 automate/src/control/mod.rs 一致）：
//! - 连接后 server 发 2 行 banner（ready + commands）；
//! - 每行一条指令，响应按行写回（rec 指令单行响应）；
//! - 端口发现：读 ports 文件夹（默认 /me/fakehome/automate/ports/，文件名 = 端口号，
//!   内容 = pid；旧版 port 单文件已废弃，主人裁定 2026-12-11）。
//!
//! 短连接模式：每条命令独立连接（connect -> banner -> send -> read -> close）。
//! automate 控制平面每连接一个独立会话（AutoDevice/Session），rec 状态是 app 级
//! 共享（Arc<Mutex<Recorder>>），重复连接无副作用（attach_recorder 幂等）。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;

use crate::consts::{BANNER_LINE_COUNT, IO_TIMEOUT, PORTS_DIR_NAME};

/// 检查 pid 是否存活（Linux /proc/<pid> 存在 = 存活；不存在 = 进程已退出）。
///
/// 用途：端口文件（ports/<port>）内容 = automate 进程 pid，读取方据此判断
/// 文件是否 crash 残留（automate 正常退出会删自己的端口标记，残留文件 =
/// crash 场景；pid 不存活即残留）。
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// 从端口落盘目录发现控制平面端口（读 `ports/` 文件夹，文件名 = 端口号，
/// 内容 = pid，如 ports/41419）。
///
/// 多端口处理（未来多 control plane）：收集所有端口文件，按端口号升序取第一个
/// pid 存活的。crash 残留（pid 不存活）的文件跳过；内容非数字 pid 的文件
/// （无效）跳过。全部无效/无文件 -> Err（提示 automate 未启动或版本过旧）。
pub fn discover_port(port_dir: &str) -> Result<String, String> {
    let ports_dir = Path::new(port_dir).join(PORTS_DIR_NAME);
    let entries = std::fs::read_dir(&ports_dir)
        .map_err(|e| format!("read {}: {e}", ports_dir.display()))?;
    let mut found: Vec<u16> = Vec::new();
    for entry in entries.flatten() {
        // 文件名 = 端口号（必须是数字；其他文件/隐藏文件跳过）。
        let name = entry.file_name().to_string_lossy().to_string();
        let port: u16 = match name.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        // 内容 = 进程 pid（crash 残留检测：pid 不存活 = 残留，跳过）。
        let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let pid: u32 = match content.trim().parse() {
            Ok(p) => p,
            Err(_) => continue, // 内容非 pid（空/乱写）：无效文件，跳过
        };
        if !pid_alive(pid) {
            continue; // crash 残留：automate 已退出，端口文件不反映真实占用
        }
        found.push(port);
    }
    if found.is_empty() {
        return Err(format!(
            "{} 下无有效端口文件（automate 未启动，或端口文件全是 crash 残留）",
            ports_dir.display()
        ));
    }
    found.sort_unstable();
    Ok(found[0].to_string())
}

/// 测试连接：连接控制平面，返回 banner 行（ready + commands）。
pub fn test_connect(host: &str, port: &str) -> Result<Vec<String>, String> {
    let stream = connect(host, port)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut banner = Vec::new();
    for _ in 0..BANNER_LINE_COUNT {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => banner.push(line.trim().to_string()),
            Err(e) => return Err(format!("read banner: {e}")),
        }
    }
    Ok(banner)
}

/// 发送一条指令，返回第一行响应（rec 指令单行响应；clicker 执行类指令多行响应
/// 只取第一行——GUI 重点是 rec 指令，见协议注释）。
pub fn send_cmd(host: &str, port: &str, cmd: &str) -> Result<String, String> {
    let stream = connect(host, port)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    // 读 banner（2 行）。
    for _ in 0..BANNER_LINE_COUNT {
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
    }
    // 发指令 + 读响应。
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    writeln!(writer, "{cmd}").map_err(|e| format!("write cmd: {e}"))?;
    writer.flush().map_err(|e| format!("flush: {e}"))?;
    let mut resp = String::new();
    match reader.read_line(&mut resp) {
        Ok(0) => Err("connection closed before response".to_string()),
        Ok(_) => Ok(resp.trim().to_string()),
        Err(e) => Err(format!("read resp: {e}")),
    }
}

/// 建立 TCP 连接（带超时，避免 GUI 卡死在不可达端口）。
fn connect(host: &str, port: &str) -> Result<TcpStream, String> {
    let addr = format!("{host}:{port}");
    let stream = TcpStream::connect(&addr)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}
