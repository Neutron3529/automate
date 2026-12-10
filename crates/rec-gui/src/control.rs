//! control.rs —— automate 控制平面 TCP 客户端（短连接模式）。
//!
//! 协议（与 automate/src/control/mod.rs 一致）：
//! - 连接后 server 发 2 行 banner（ready + commands）；
//! - 每行一条指令，响应按行写回（rec 指令单行响应）；
//! - 端口发现：读 port 文件（默认 /me/fakehome/automate/port）。
//!
//! 短连接模式：每条命令独立连接（connect -> banner -> send -> read -> close）。
//! automate 控制平面每连接一个独立会话（AutoDevice/Session），rec 状态是 app 级
//! 共享（Arc<Mutex<Recorder>>），重复连接无副作用（attach_recorder 幂等）。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

/// 默认端口文件目录（automate PORT_FILE_DIR，见 automate/src/control/mod.rs）。
pub const DEFAULT_PORT_DIR: &str = "/me/fakehome/automate";

/// 从端口文件目录发现控制平面端口（读 `port` 文件，内容形如 "44135\n"）。
pub fn discover_port(port_dir: &str) -> Result<String, String> {
    let path = Path::new(port_dir).join("port");
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let port = content.trim().to_string();
    if port.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(port)
}

/// 测试连接：连接控制平面，返回 banner 行（ready + commands）。
pub fn test_connect(host: &str, port: &str) -> Result<Vec<String>, String> {
    let stream = connect(host, port)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut banner = Vec::new();
    for _ in 0..2 {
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
    for _ in 0..2 {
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
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}