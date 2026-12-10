//! x11_relay.rs —— X11 协议转发原型（主人架构想法验证，2026-12-11）。
//!
//! 主人想法：automate **不启动 Xwayland**，只转发 X11 协议到外部 Xwayland：
//! - 最开始不启动 wayland/xwayland，先接收程序发过来的指令；
//! - 程序宣称自己是 X11 程序（连 automate 监听的 X socket）时，automate 转发
//!   X11 协议到外部 Xwayland（KWin 的，abstract socket @/tmp/.X11-unix/X0）；
//! - 程序宣称自己是 Wayland 程序时，automate 转发 Wayland 协议（现有 proxy 路）。
//!
//! 认证问题（实测）：KWin Xwayland 带 -auth 启动（要 MIT-MAGIC-COOKIE-1），
//! 程序无 cookie 连 relay 会被 KWin Xwayland 拒（NeedsAuth）。解法 = **最小握手
//! MITM**：relay 消费程序的 Xconnect 请求（不转发），自己构造带 cookie 的
//! Xconnect 连 KWin Xwayland，把 KWin Xwayland 的 ConnectionSetup 响应转回程序；
//! 之后 A<->B 字节透明代理（X11 协议主体纯转发，只有握手特殊处理）。
//!
//! 连接模型（两条独立连接，不是同一条字节代理）：
//! - 连接 A：程序 <-> relay（relay 当 X server 前端）
//! - 连接 B：relay <-> KWin Xwayland（relay 当 X client，带 cookie 认证）
//! - relay 消费 A 的 Xconnect + 发 B 的 Xconnect + 转 B 的 ConnectionSetup 给 A，
//!   之后程序在 A 上的请求字节直接写 B、B 的响应字节直接写 A（透明）。
//!
//! 用法：cargo run --bin x11_relay -- [listen_display] [upstream_display]
//!   缺省 listen=91 upstream=0（KWin Xwayland）。
//! 验证：DISPLAY=:91 xmessage 'hello' -> 窗口应出现在 KWin 桌面（KWin 当 WM）。
//!
//! 注意：握手 MITM 之外纯字节转发；X11 路的注入/录制/capture MITM 能力在本
//! 原型下不保留（结论见 DESIGN.md / TODO.md）。

use std::io::{Read, Write};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

/// bind abstract socket（@/tmp/.X11-unix/X<display>），libc 直接 bind + listen。
fn bind_abstract(display: &str) -> std::io::Result<UnixListener> {
    // SAFETY: libc socket/bind/listen；失败路径 close fd。
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let name = format!("/tmp/.X11-unix/X{display}");
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // abstract namespace：sun_path[0] = 0，名字从 sun_path[1] 开始（无结尾 \0）。
    for (i, &b) in name.as_bytes().iter().enumerate() {
        addr.sun_path[i + 1] = b as libc::c_char;
    }
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sa_family_t>() + 1 + name.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "addr len overflow"))?;
    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            len,
        )
    };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    if unsafe { libc::listen(fd, 8) } < 0 {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    // SAFETY: fd 有效（bind+listen 成功），所有权转移给 UnixListener。
    Ok(unsafe { UnixListener::from_raw_fd(fd) })
}

/// connect abstract socket（@/tmp/.X11-unix/X<display>），libc 直接 connect。
fn connect_abstract(display: &str) -> std::io::Result<UnixStream> {
    // SAFETY: libc socket/connect；失败路径 close fd。
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let name = format!("/tmp/.X11-unix/X{display}");
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in name.as_bytes().iter().enumerate() {
        addr.sun_path[i + 1] = b as libc::c_char;
    }
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sa_family_t>() + 1 + name.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "addr len overflow"))?;
    let ret = unsafe {
        libc::connect(
            fd,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            len,
        )
    };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    // SAFETY: fd 有效（connect 成功），所有权转移给 UnixStream。
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

/// hex 字符串 -> 字节（偶数长度 hex，非法返回 None）。
fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// 从 XAUTHORITY 文件解析指定 display 的 MIT-MAGIC-COOKIE-1 cookie。
///
/// Xauthority 格式（大端）：family(CARD16) + address-length(CARD16)+address +
/// display-number(CARD32) + name-length(CARD16)+name + data-length(CARD32)+data。
/// family 256 = FamilyLocal（unix socket 主机名）。
fn read_cookie(xauth_path: &str, display: u32) -> Option<Vec<u8>> {
    let data = std::fs::read(xauth_path).ok()?;
    let mut i = 0usize;
    while i + 12 <= data.len() {
        let family = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        i += 2;
        let addr_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        i += 2 + addr_len;
        if i + 4 > data.len() {
            break;
        }
        let disp = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        i += 4;
        let name_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        i += 2 + name_len;
        if i + 4 > data.len() {
            break;
        }
        let data_len =
            u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if i + data_len > data.len() {
            break;
        }
        let d = &data[i..i + data_len];
        i += data_len;
        if disp == display && family == 256 {
            return Some(d.to_vec());
        }
    }
    None
}

/// 构造 relay -> KWin Xwayland 的 Xconnect 请求（little-endian，带 cookie）。
fn build_xconnect(cookie: &[u8]) -> Vec<u8> {
    let auth_name = b"MIT-MAGIC-COOKIE-1\0";
    let mut out = Vec::with_capacity(64);
    out.push(b'l'); // byte-order: little-endian
    out.push(0); // pad
    out.push(11); // protocol-major-version
    out.push(0); // protocol-minor-version
    // name-length / data-length（单位 4 bytes）：空 host name / 空 data。
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    // authorization-protocol-name-length / data-length（单位 4 bytes，向上取整）。
    out.extend_from_slice(&(((auth_name.len() + 3) / 4) as u16).to_le_bytes());
    out.extend_from_slice(&(((cookie.len() + 3) / 4) as u16).to_le_bytes());
    // 头 12 字节已 4-byte 对齐；name/data 空；auth-name 起于 offset 12。
    out.extend_from_slice(auth_name);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(cookie);
    out
}

/// 消费程序发来的 Xconnect 请求（按程序字节序解析长度，读掉丢弃不转发）。
fn consume_xconnect(r: &mut impl Read) -> std::io::Result<()> {
    let mut head = [0u8; 12];
    r.read_exact(&mut head)?;
    let little = head[0] == b'l';
    let rd16 = |a: usize, b: usize| -> u16 {
        if little {
            u16::from_le_bytes([head[a], head[b]])
        } else {
            u16::from_be_bytes([head[a], head[b]])
        }
    };
    let align4 = |x: usize| (x + 3) / 4 * 4;
    let rest = align4(rd16(4, 5) as usize * 4)
        + align4(rd16(6, 7) as usize * 4)
        + align4(rd16(8, 9) as usize * 4)
        + align4(rd16(10, 11) as usize * 4);
    let mut buf = vec![0u8; rest];
    r.read_exact(&mut buf)?;
    Ok(())
}

/// 读 KWin Xwayland 的 ConnectionSetup 响应（little-endian），整块写回程序侧。
fn relay_setup(r: &mut impl Read, w: &mut impl Write) -> std::io::Result<()> {
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    // X11 响应头：byte0 = type（0 = Reply，ConnectionSetup 是 Reply），byte1 = success。
    if head[0] != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected ConnectionSetup reply (type 0), got {}", head[0]),
        ));
    }
    if head[1] != 1 {
        // 失败响应：读完整 body 打印拒绝详情（major-opcode/minor-code/reason）。
        let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize * 4;
        let mut body = vec![0u8; length.saturating_sub(8)];
        let _ = r.read_exact(&mut body);
        eprintln!(
            "x11_relay: upstream refused: head={:02x?} body={:02x?}",
            &head[..],
            &body[..body.len().min(48)]
        );
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "upstream Xwayland refused connection (auth failed?)",
        ));
    }
    let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize * 4;
    w.write_all(&head)?;
    if length > 8 {
        let mut body = vec![0u8; length - 8];
        r.read_exact(&mut body)?;
        w.write_all(&body)?;
    }
    w.flush()?;
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let listen = args.next().unwrap_or_else(|| "91".to_string());
    let upstream = args.next().unwrap_or_else(|| "0".to_string());
    let cookie_hex = args.next();

    // cookie：优先命令行 hex 参数（原型验证用，XAUTHORITY 格式非标准解析困难）；
    // 缺省读 XAUTHORITY（缺省 ~/.Xauthority）解析 upstream display 的 cookie。
    let xauth = std::env::var("XAUTHORITY")
        .unwrap_or_else(|_| format!("{}/.Xauthority", std::env::var("HOME").unwrap_or_default()));
    let up_num: u32 = upstream.parse().unwrap_or(0);
    let cookie = match cookie_hex {
        Some(hex) => match hex_decode(&hex) {
            Some(c) => c,
            None => {
                eprintln!("x11_relay: bad cookie hex: {hex}");
                std::process::exit(1);
            }
        },
        None => read_cookie(&xauth, up_num).unwrap_or_default(),
    };
    if cookie.is_empty() {
        eprintln!("x11_relay: warning: no cookie for display {up_num} in {xauth} (auth may fail)");
    }

    let listener = bind_abstract(&listen)
        .unwrap_or_else(|e| panic!("bind abstract @/tmp/.X11-unix/X{listen}: {e}"));
    eprintln!(
        "x11_relay: listening abstract @/tmp/.X11-unix/X{listen} -> upstream @/tmp/.X11-unix/X{upstream} (cookie {} bytes)",
        cookie.len()
    );

    for stream in listener.incoming() {
        let Ok(app_stream) = stream else { continue };
        let cookie = cookie.clone();
        let upstream = upstream.clone();
        thread::spawn(move || {
            if let Err(e) = relay_one(app_stream, &upstream, &cookie) {
                eprintln!("x11_relay: relay error: {e}");
            }
        });
    }
}

/// 单连接 relay：消费程序 Xconnect -> 连上游发带 cookie Xconnect -> 转
/// ConnectionSetup 回程序 -> 双向字节透明代理。
fn relay_one(app_stream: UnixStream, upstream: &str, cookie: &[u8]) -> std::io::Result<()> {
    // 1. 消费程序的 Xconnect（不转发）。
    let mut app_read = app_stream.try_clone().expect("try_clone app");
    consume_xconnect(&mut app_read)?;

    // 2. 连上游 Xwayland，发 relay 自己的 Xconnect（带 cookie）。
    let mut up_stream = connect_abstract(upstream)?;
    let mut up_read = up_stream.try_clone().expect("try_clone upstream");
    let mut up_write = up_stream;
    up_write.write_all(&build_xconnect(cookie))?;
    up_write.flush()?;

    // 3. 读上游 ConnectionSetup 响应，转回程序侧。
    let mut app_write = app_read.try_clone().expect("try_clone app write");
    relay_setup(&mut up_read, &mut app_write)?;
    eprintln!("x11_relay: handshake done, relaying bytes");

    // 4. 双向字节透明代理。
    let mut up_w2 = up_write.try_clone().expect("try_clone up write");
    let mut app_r2 = app_write.try_clone().expect("try_clone app read");
    thread::spawn(move || {
        let mut buf = [0u8; 65536];
        loop {
            match app_r2.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if up_w2.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        eprintln!("x11_relay: app->upstream closed");
    });
    thread::spawn(move || {
        let mut buf = [0u8; 65536];
        loop {
            match up_read.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if app_write.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        eprintln!("x11_relay: upstream->app closed");
    });
    Ok(())
}