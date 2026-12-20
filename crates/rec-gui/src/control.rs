// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! control.rs —— automate 控制平面 TCP 客户端（短连接模式）。
//!
//! 协议（与 automate/src/control/mod.rs 当前状态一致，2026-12-21 修复对齐）：
//! - 连接后 server 发 2 行 banner（ready + commands）；
//! - 每行一条指令，响应按行写回，**批次响应一次性 write_all**：
//!   - 动作命令（click/cr/m/k/press/release/t/s/label/goto）：2 行（ok + 执行结果）；
//!   - run / run_command：整批指令结果 + 结尾 `exec done (curr=N)`；
//!   - rec arm/mark：单行；rec stop：单行（含保存路径；保存子线程化）；
//!   - rec replay：单行异步提交（`replay submitted: ... (async; stop to cancel)`）；
//!   - rec export：单行 JSON（`rec export: {...}`，GUI 解析加载进编辑器）；
//!   - play：单行异步提交（`play submitted: ...`）；
//!   - focus on/off/filter/show：单行；windows：多行（`windows: N found` + 每行 uuid）；
//!   - capture / capture_select / capture_with_pointing：单行；
//!   - stop：单行（`stop requested`）；
//! - 端口发现：读 ports 文件夹（默认 /me/fakehome/automate/ports/，文件名 = 端口号，
//!   内容 = pid；旧版 port 单文件已废弃，主人裁定 2026-12-11）。
//!
//! 短连接模式：每条命令独立连接（connect -> banner -> send -> read -> close）。
//! automate 控制平面每连接一个独立会话（AutoDevice/Session），rec 状态是 app 级
//! 共享（Arc<Mutex<Recorder>>），重复连接无副作用（attach_recorder 幂等）。
//!
//! 短连接已知副作用（automate 侧问题，rec-gui 无法消除）：handle_client 每连接
//! push 一个 LocTrackerTap（set_tap 为 push 非覆盖，taps Vec 累积），短连接下
//! tap 随连接次数累积（值同写同一 loc，功能无害但浪费）；持久连接可缓解
//! （一条连接发多条命令）。日后若 automate 修 set_tap（覆盖/去重）则无此问题。
//!
//! 响应读取限制：批次行一次性到达（server write_all），客户端读满批次窗口
//! （RESPONSE_GAP，见 consts.rs）无新行即视为批次结束；长命令（sleep 等）的
//! 批次后续行延迟到达会错过（只拿到首行 ok）——TCP 行协议固有约束，server
//! 无法在响应里标注批次长度，GUI 场景（短命令为主）可接受。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;

use crate::consts::{BANNER_LINE_COUNT, IO_TIMEOUT, PORTS_DIR_NAME, RESPONSE_GAP};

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

/// 发送一条指令，返回**完整响应行列表**（多行响应全量读取；见模块头注释的
/// 响应格式说明）。首行用 IO_TIMEOUT 读（连接/挂起兜底）；后续行用批次窗口
/// （RESPONSE_GAP）循环读：窗口内无新行 = 批次结束（server 批次一次性 write）。
pub fn send_cmd(host: &str, port: &str, cmd: &str) -> Result<Vec<String>, String> {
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
    // 首行（IO_TIMEOUT：连接/挂起兜底）。
    let mut resp: Vec<String> = Vec::new();
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => Err("connection closed before response".to_string()),
        Ok(_) => {
            resp.push(line.trim().to_string());
            Ok(())
        }
        Err(e) => Err(format!("read resp: {e}")),
    }?;
    // 后续行：批次窗口循环（超时/EOF/连接重置 = 批次结束，已读行保留）。
    reader
        .get_mut()
        .set_read_timeout(Some(RESPONSE_GAP))
        .map_err(|e| e.to_string())?;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF：server 响应完关闭连接
            Ok(_) => resp.push(line.trim().to_string()),
            // 超时（批次结束）或连接错误（重置等）：结束读取。
            Err(_) => break,
        }
    }
    Ok(resp)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// send_cmd 多行响应：mock server 写 banner 2 行 + 3 行批次响应（模拟
    /// 动作命令 ok + 执行结果 + 后续行），客户端应读回全部 3 行（完整响应，
    /// 不再是只读第一行）。
    #[test]
    fn send_cmd_reads_multi_line_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            // banner 2 行（ready + commands）。
            writeln!(writer, "automate control plane ready").unwrap();
            writeln!(writer, "commands: click [x y] | ... | stop").unwrap();
            writer.flush().unwrap();
            // 读命令行。
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            // 3 行批次响应（一次性 write_all 模拟 server 行为）。
            writeln!(writer, "ok click 100,200").unwrap();
            writeln!(writer, "click 100,200").unwrap();
            writeln!(writer, "exec done (curr=1)").unwrap();
            writer.flush().unwrap();
            // 保持连接直到客户端断开（读 EOF）。
            let mut sink = Vec::new();
            let _ = reader.read_to_end(&mut sink);
        });
        let resp = send_cmd("127.0.0.1", &port.to_string(), "click 100 200").unwrap();
        assert_eq!(
            resp,
            vec!["ok click 100,200", "click 100,200", "exec done (curr=1)"]
        );
    }

    /// send_cmd 单行响应（rec 指令语义）：单行响应读回 1 行。
    #[test]
    fn send_cmd_reads_single_line_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            writeln!(writer, "automate control plane ready").unwrap();
            writeln!(writer, "commands: rec arm|mark start|...|export").unwrap();
            writer.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            // rec stop 单行响应（含保存路径）。
            writeln!(
                writer,
                "rec stopped, saved to /me/fakehome/automate/recording.json"
            )
            .unwrap();
            writer.flush().unwrap();
            let mut sink = Vec::new();
            let _ = reader.read_to_end(&mut sink);
        });
        let resp = send_cmd("127.0.0.1", &port.to_string(), "rec stop").unwrap();
        assert_eq!(resp.len(), 1);
        assert!(resp[0].starts_with("rec stopped, saved to "));
    }
}
