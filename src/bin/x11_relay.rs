// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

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
use std::sync::{Arc, Mutex};
use std::thread;

// x11_proto 是模块（src/x11_proto.rs，移出 src/bin/ 避免 Cargo 自动发现当 bin）。
#[path = "../x11_proto.rs"]
mod x11_proto;
use x11_proto::{event_len, get_image_reply_payload, parse_reply, parse_request, GET_IMAGE_REQUEST};

use automate::consts::x11::{CAPTURE_OUTPUT_DIR, UNIX_DIR};

/// listen backlog（抽象 socket 监听队列上限）。
const LISTEN_BACKLOG: libc::c_int = 8;
/// X11 MIT-MAGIC-COOKIE-1 认证名（含结尾 \0，X 协议 auth-name 格式）。
const MIT_MAGIC_COOKIE_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1\0";
/// 缺省 listen display 号（无命令行参数时）。
const DEFAULT_LISTEN_DISPLAY: &str = "91";
/// 缺省 upstream display 号（KWin Xwayland，无命令行参数时）。
const DEFAULT_UPSTREAM_DISPLAY: &str = "0";
/// Xauthority 文件名（HOME 下的 .Xauthority）。
const XAUTHORITY_FILE_NAME: &str = ".Xauthority";

/// capture 状态（GetImage 请求记录 + 像素收集）。
struct CaptureState {
    width: u16,
    height: u16,
    depth: u8,
    pixels: Vec<u8>,
    done: bool,
}

/// bind abstract socket（@/tmp/.X11-unix/X<display>），libc 直接 bind + listen。
fn bind_abstract(display: &str) -> std::io::Result<UnixListener> {
    // SAFETY: libc socket/bind/listen；失败路径 close fd。
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let name = format!("{}/X{display}", UNIX_DIR);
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
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } < 0 {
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
    let name = format!("{}/X{display}", UNIX_DIR);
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
///
/// 根因链（2026-12-11 源码研究 os/connection.c + os/auth.c + 三轮实验）：
/// 1. Xtrans/Xserver 解析 Xconnect 前缀用 xConnClientPrefix = byteOrder(1) +
///    pad(1) + majorVersion(CARD16) + minorVersion(CARD16) + nbytesAuthProto(CARD16) +
///    nbytesAuthString(CARD16) = **10 bytes**，不含 name-length/data-length 字段；
/// 2. nbytesAuthProto / nbytesAuthString 单位是 **bytes**（不是 4-byte units）：
///    os/auth.c protocols 表 name_length = 18（"MIT-MAGIC-COOKIE-1" 不含 \0）；
///    auth-name 18 bytes 后 offset 10+18=28 恰 4-byte 对齐（验证 bytes 单位）；
/// 3. auth-name **不含结尾 \0**（含 \0 则 19 bytes 破坏对齐 + name_length 19≠18）。
fn build_xconnect(cookie: &[u8]) -> Vec<u8> {
    // server 语义（实验推理）：读 auth-name = nbytesAuthProto*4 bytes、auth-data =
    // nbytesAuthString*4 bytes；CheckAuthorization name_length = nbytesAuthProto 原值
    // （os/auth.c protocols[0].name_length = 18）。故 units 设 18/16，字段填
    // name+\0+pad 到 72 / cookie+pad 到 64。
    let auth_name = MIT_MAGIC_COOKIE_NAME;
    let mut out = Vec::with_capacity(160);
    out.push(b'l'); // byte-order: little-endian
    out.push(0); // pad
    out.extend_from_slice(&11u16.to_le_bytes()); // majorVersion CARD16
    out.extend_from_slice(&0u16.to_le_bytes()); // minorVersion CARD16
    out.extend_from_slice(&18u16.to_le_bytes()); // nbytesAuthProto = 18 (units)
    out.extend_from_slice(&16u16.to_le_bytes()); // nbytesAuthString = 16 (units)
    // auth-name 字段 = 18*4 = 72 bytes（name+\0 + pad）。
    out.extend_from_slice(auth_name);
    while out.len() < 10 + 72 {
        out.push(0);
    }
    // auth-data 字段 = 16*4 = 64 bytes（cookie + pad）。
    out.extend_from_slice(cookie);
    while out.len() < 10 + 72 + 64 {
        out.push(0);
    }
    out
}

/// 消费程序发来的 Xconnect 请求（10 bytes 前缀 xConnClientPrefix，读掉丢弃不转发）。
fn consume_xconnect(r: &mut impl Read) -> std::io::Result<()> {
    let mut head = [0u8; 10];
    r.read_exact(&mut head)?;
    let little = head[0] == b'l';
    let rd16 = |a: usize, b: usize| -> u16 {
        if little {
            u16::from_le_bytes([head[a], head[b]])
        } else {
            u16::from_be_bytes([head[a], head[b]])
        }
    };
    // 调试：打印程序 Xconnect 前缀字段（10 bytes：major/minor CARD16 + auth 字段）。
    eprintln!(
        "x11_relay: app Xconnect prefix: byte_order={} major={} minor={} auth_proto_len={} auth_data_len={}",
        head[0] as char, rd16(2, 3), rd16(4, 5), rd16(6, 7), rd16(8, 9),
    );
    // rest = auth-name（auth_proto_len units*4）+ auth-data（auth_data_len units*4）。
    let rest = rd16(6, 7) as usize * 4 + rd16(8, 9) as usize * 4;
    let mut buf = vec![0u8; rest];
    r.read_exact(&mut buf)?;
    if !buf.is_empty() {
        eprintln!("x11_relay: app Xconnect auth rest ({} bytes): {:02x?}", buf.len(), &buf[..buf.len().min(48)]);
    }
    Ok(())
}

/// 读 KWin Xwayland 的 ConnectionSetup 响应（little-endian），整块写回程序侧。
fn relay_setup(r: &mut impl Read, w: &mut impl Write) -> std::io::Result<()> {
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    // 调试：打印上游响应头 + length 解析。
    let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize * 4;
    eprintln!(
        "x11_relay: upstream reply head: {:02x?} length_units={} total={} bytes",
        &head[..], length / 4, length
    );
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
    let listen = args.next().unwrap_or_else(|| DEFAULT_LISTEN_DISPLAY.to_string());
    let upstream = args.next().unwrap_or_else(|| DEFAULT_UPSTREAM_DISPLAY.to_string());
    let cookie_hex = args.next();

    // cookie：优先命令行 hex 参数（原型验证用，XAUTHORITY 格式非标准解析困难）；
    // 缺省读 XAUTHORITY（缺省 ~/.Xauthority）解析 upstream display 的 cookie。
    let xauth = std::env::var("XAUTHORITY")
        .unwrap_or_else(|_| format!("{}/{}", std::env::var("HOME").unwrap_or_default(), XAUTHORITY_FILE_NAME));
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
    let up_stream = connect_abstract(upstream)?;
    let mut up_read = up_stream.try_clone().expect("try_clone upstream");
    let mut up_write = up_stream;
    up_write.write_all(&build_xconnect(cookie))?;
    up_write.flush()?;

    // 3. 读上游 ConnectionSetup 响应，转回程序侧。
    let mut app_write = app_read.try_clone().expect("try_clone app write");
    relay_setup(&mut up_read, &mut app_write)?;
    eprintln!("x11_relay: handshake done, relaying bytes");

    // 4. 双向代理（X 协议感知：按协议头长度计算转发整块；识别 GetImage capture）。
    let mut up_w2 = up_write.try_clone().expect("try_clone up write");
    let mut app_r2 = app_write.try_clone().expect("try_clone app read");
    let capture: Arc<Mutex<Option<CaptureState>>> = Arc::new(Mutex::new(None));
    let cap_up = capture.clone();
    let cap_app = capture.clone();

    // 程序 -> 上游：解析请求头算长度转发整块；识别 GetImage（opcode 73）记录 capture。
    thread::spawn(move || {
        let mut head = [0u8; 4];
        loop {
            if app_r2.read_exact(&mut head).is_err() {
                break;
            }
            let h = parse_request(&head);
            let total = h.length_units as usize * 4;
            if total < 4 {
                break;
            }
            let mut body = vec![0u8; total - 4];
            if app_r2.read_exact(&mut body).is_err() {
                break;
            }
            if up_w2.write_all(&head).is_err() || up_w2.write_all(&body).is_err() {
                break;
            }
            if h.opcode == GET_IMAGE_REQUEST && body.len() >= 40 {
                // GetImage 请求布局：head(4)+drawable(32)+x(2)+y(2)+w(2)+h(2)+pad(16)
                let w = u16::from_le_bytes([body[36], body[37]]);
                let ht = u16::from_le_bytes([body[38], body[39]]);
                *cap_up.lock().unwrap() = Some(CaptureState {
                    width: w,
                    height: ht,
                    depth: 0,
                    pixels: Vec::new(),
                    done: false,
                });
                eprintln!("x11_relay: GetImage request {w}x{ht}, capture armed");
            }
        }
        eprintln!("x11_relay: app->upstream closed");
    });
    // 上游 -> 程序：解析 type 算长度转发整块；capture armed 时解析 GetImage 响应像素。
    thread::spawn(move || {
        let mut type_byte = [0u8; 1];
        loop {
            if up_read.read_exact(&mut type_byte).is_err() {
                break;
            }
            let t = type_byte[0];
            let body_len = match t {
                0 => {
                    // Reply：头 8 bytes（type+setup+sequence+length），length*4 = 总长。
                    let mut rest = [0u8; 7];
                    if up_read.read_exact(&mut rest).is_err() {
                        break;
                    }
                    let head = [t, rest[0], rest[1], rest[2], rest[3], rest[4], rest[5], rest[6]];
                    let rh = parse_reply(&head);
                    let total = rh.length_units as usize * 4;
                    total.saturating_sub(8)
                }
                1 => event_len(t).saturating_sub(1), // Event：总长 32
                2 => x11_proto::ERROR_REPLY_LEN - 1, // Error：总长 32
                _ => break,                          // 未知 type：保守断开
            };
            let mut body = vec![0u8; body_len];
            if body_len > 0 && up_read.read_exact(&mut body).is_err() {
                break;
            }
            if app_write.write_all(&type_byte).is_err() || app_write.write_all(&body).is_err() {
                break;
            }
            // capture：armed 且未 done 时，把 Reply 的像素段收集（depth 32 假设）。
            if t == 0 {
                let mut cap = cap_app.lock().unwrap();
                if let Some(c) = cap.as_mut() {
                    if !c.done {
                        // GetImage 响应 = 头 8 + depth(1)+pad(3)+visual(4) + 像素。
                        let full = [&type_byte[..], &body[..]].concat();
                        if let Some(payload) = get_image_reply_payload(&full) {
                            c.depth = full[8]; // depth 字段在头 8 之后第 1 字节
                            c.pixels.extend_from_slice(payload);
                            if c.pixels.len() as u64 >= c.width as u64 * c.height as u64 * 4 {
                                c.done = true;
                                save_capture_ppm(c);
                            }
                        }
                    }
                }
            }
        }
        eprintln!("x11_relay: upstream->app closed");
    });
    Ok(())
}

/// capture 像素存 PPM（depth 32 RGBA -> RGB；非 32 存 raw + 警告）。
fn save_capture_ppm(cap: &CaptureState) {
    let path = format!("{}/x11_relay_capture_{}x{}.ppm", CAPTURE_OUTPUT_DIR, cap.width, cap.height);
    if cap.depth != 32 {
        eprintln!(
            "x11_relay: capture depth={} (expect 32), raw pixels {} bytes -> {} (no ppm)",
            cap.depth,
            cap.pixels.len(),
            path.replace(".ppm", ".raw")
        );
        let raw_path = path.replace(".ppm", ".raw");
        let _ = std::fs::write(&raw_path, &cap.pixels);
        return;
    }
    // depth 32 RGBA -> PPM RGB（每 4 字节取 R,G,B）。
    let ppm = format!("P6\n{} {}\n255\n", cap.width, cap.height);
    let mut out = ppm.into_bytes();
    for px in cap.pixels.chunks_exact(4) {
        out.extend_from_slice(&px[0..3]);
    }
    match std::fs::write(&path, &out) {
        Ok(()) => eprintln!("x11_relay: capture saved -> {path} ({}x{})", cap.width, cap.height),
        Err(e) => eprintln!("x11_relay: capture save failed: {e}"),
    }
}
