// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! wire.rs —— wayland 消息编解码 + SCM_RIGHTS fd 收发（自实现，主人裁定
//! 2026-12-11：防供应链攻击 + 少依赖，替代 wayland-backend 的 rs/wire 层）。
//!
//! # wire 格式（wayland 协议标准，参考 wayland C 库 / wayland-backend rs/wire.rs）
//!
//! 一条消息 = 8 字节头 + args：
//! - 头 byte 0..4：sender_id / object_id（u32，native endian）
//! - 头 byte 4..8：`(length << 16) | opcode`（opcode 低 16 位，length 高 16 位）
//! - **length = 整条消息字节数（含 8 字节头），不含 fd 占位**
//! - args：int/uint/fixed/object/new_id 各 4 字节；string/array = 4 字节长度 +
//!   数据（4 字节对齐）；**fd 不占 wire 字节**，纯粹经 SCM_RIGHTS 按顺序传递。
//!
//! 解析 args 需要「signature」（该消息各 arg 的类型列表），由调用方从
//! interface.rs 的接口定义表查出后传入。

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use super::interface::ArgType;

/// 编码后单条消息总长度上限（usize，含 8 字节头）。注：wire 头 length 字段
/// 实为 16 位（`(length << 16) | opcode`），此上限只拦截编码总长溢出 u32
/// ——语义存疑但保持既有值不变（行为不变原则）。
const MAX_ENCODED_TOTAL: usize = 0xffff_ffff;

/// recvmsg 控制消息（SCM_RIGHTS）缓冲区大小（字节）。
const SCM_RIGHTS_CMSG_BUF_SIZE: usize = 256;

/// 解析 / 编码错误。
#[derive(Debug)]
pub enum WireError {
    /// 缓冲数据不足（需要更多字节）。
    MissingData,
    /// 消息畸形（length 非法 / opcode 越界等）。
    Malformed,
    /// 消息引用 fd 但 SCM_RIGHTS 队列空。
    MissingFd,
    /// 编码缓冲太小。
    BufferTooSmall,
    /// fd dup 失败。
    DupFd(io::Error),
}

impl std::error::Error for WireError {}
impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::MissingData => write!(f, "not enough data to parse message"),
            WireError::Malformed => write!(f, "malformed message"),
            WireError::MissingFd => write!(f, "message references fd but SCM_RIGHTS queue is empty"),
            WireError::BufferTooSmall => write!(f, "buffer too small to encode message"),
            WireError::DupFd(e) => write!(f, "fd dup failed: {e}"),
        }
    }
}

/// wire 参数（替代 wayland_backend::protocol::Argument；对象 id 用 u32 protocol_id）。
///
/// 不实现 Clone：Fd(OwnedFd) 独占所有权（clone 需 dup，有副作用）；转发用 move。
/// 手动 impl Clone 只覆盖无副作用变体（Int/Uint/Fixed/Str/Array），供转发
/// 重写 object/new_id 之外的参数复用；Object/NewId/Fd 变体 clone 是 debug 断言。
#[derive(Debug)]
pub enum Argument {
    Int(i32),
    Uint(u32),
    Fixed(i32),
    Str(Option<CString>),
    Array(Rc<[u8]>),
    /// object 参数：对端对象的 protocol_id。
    Object(u32),
    /// new_id 参数：新对象的 protocol_id（0 = null）。
    NewId(u32),
    /// fd 参数：经 SCM_RIGHTS 传递（不占 wire 字节）。
    Fd(OwnedFd),
}

impl Clone for Argument {
    fn clone(&self) -> Self {
        match self {
            Argument::Int(v) => Argument::Int(*v),
            Argument::Uint(v) => Argument::Uint(*v),
            Argument::Fixed(v) => Argument::Fixed(*v),
            Argument::Str(s) => Argument::Str(s.clone()),
            Argument::Array(a) => Argument::Array(a.clone()),
            // Object/NewId 由调用方重映射（不直接 clone），Fd 独占所有权。
            Argument::Object(_) | Argument::NewId(_) | Argument::Fd(_) => {
                unreachable!("Argument::clone called on Object/NewId/Fd variant")
            }
        }
    }
}

impl Argument {
    /// 是否为 object / new_id（转发时要做 protocol_id 映射）。
    #[allow(dead_code)]
    pub fn is_object(&self) -> bool {
        matches!(self, Argument::Object(_) | Argument::NewId(_))
    }
    /// 取 object / new_id 的 protocol_id。
    #[allow(dead_code)]
    pub fn object_id(&self) -> Option<u32> {
        match self {
            Argument::Object(id) | Argument::NewId(id) => Some(*id),
            _ => None,
        }
    }
}

/// 一条 wayland 消息。sender_id / object / new_id 均为 wire protocol_id（u32）。
#[derive(Debug)]
pub struct Message {
    pub sender_id: u32,
    pub opcode: u16,
    pub args: Vec<Argument>,
}

impl Message {
    pub fn new(sender_id: u32, opcode: u16, args: Vec<Argument>) -> Self {
        Self { sender_id, opcode, args }
    }
}

fn next_multiple_of_4(n: usize) -> usize {
    n.div_ceil(4) * 4
}

/// 从字节缓冲解析一条消息（按 signature = 各 arg 类型）。返回 (消息, 剩余字节)。
///
/// `fds` 是本次 recvmsg 收到的 SCM_RIGHTS fd 队列（按顺序消费）。
pub fn parse_message<'a>(
    raw: &'a [u8],
    signature: &[ArgType],
    fds: &mut VecDeque<OwnedFd>,
) -> Result<(Message, &'a [u8]), WireError> {
    if raw.len() < 8 {
        return Err(WireError::MissingData);
    }
    let sender_id = u32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let word2 = u32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let opcode = (word2 & 0x0000_ffff) as u16;
    let length = (word2 >> 16) as usize;

    // length = 整条消息字节数（含 8 字节头）；至少 8，且不超过缓冲。
    if length < 8 {
        return Err(WireError::Malformed);
    }
    if length > raw.len() {
        return Err(WireError::MissingData);
    }
    let fd_count = signature.iter().filter(|a| matches!(a, ArgType::Fd)).count();
    if fd_count > fds.len() {
        return Err(WireError::MissingFd);
    }

    let (msg_bytes, rest) = raw.split_at(length);
    let payload = &msg_bytes[8..];

    let mut args: Vec<Argument> = Vec::with_capacity(signature.len());
    let mut payload = payload;
    for argtype in signature {
        match argtype {
            ArgType::Fd => {
                // fd 不占 wire 字节，从 SCM_RIGHTS 队列按顺序取。
                match fds.pop_front() {
                    Some(fd) => args.push(Argument::Fd(fd)),
                    None => return Err(WireError::MissingFd),
                }
            }
            ArgType::Str | ArgType::Array => {
                if payload.len() < 4 {
                    return Err(WireError::MissingData);
                }
                let array_len =
                    u32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                let padded = next_multiple_of_4(array_len);
                if payload.len() < 4 + padded {
                    return Err(WireError::MissingData);
                }
                let data = &payload[4..4 + array_len];
                payload = &payload[4 + padded..];
                if matches!(argtype, ArgType::Str) {
                    if array_len == 0 {
                        args.push(Argument::Str(None));
                    } else {
                        // wayland string 以 NUL 结尾。
                        let cstr = CStr::from_bytes_with_nul(data)
                            .map_err(|_| WireError::Malformed)?;
                        args.push(Argument::Str(Some(cstr.to_owned())));
                    }
                } else {
                    args.push(Argument::Array(Rc::from(data)));
                }
            }
            _ => {
                // int/uint/fixed/object/new_id：各 4 字节。
                if payload.len() < 4 {
                    return Err(WireError::MissingData);
                }
                let v = u32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
                payload = &payload[4..];
                args.push(match argtype {
                    ArgType::Int => Argument::Int(v as i32),
                    ArgType::Uint => Argument::Uint(v),
                    ArgType::Fixed => Argument::Fixed(v as i32),
                    ArgType::Object(_) => Argument::Object(v),
                    ArgType::NewId(_) => Argument::NewId(v),
                    _ => unreachable!(),
                });
            }
        }
    }

    Ok((Message { sender_id, opcode, args }, rest))
}

/// 把消息编码进字节缓冲（追加），fd 收集到 `fds`（发送时经 SCM_RIGHTS）。
///
/// 返回写入的字节数。buffer 需预留足够空间（建议先按 args 估算上限）。
pub fn write_message(
    msg: &Message,
    buf: &mut Vec<u8>,
    fds: &mut Vec<OwnedFd>,
) -> Result<usize, WireError> {
    let header_start = buf.len();
    // 先占 8 字节头，编码完 args 再回头填头。
    buf.extend_from_slice(&[0u8; 8]);

    for arg in &msg.args {
        match arg {
            Argument::Int(v) => buf.extend_from_slice(&v.to_ne_bytes()),
            Argument::Uint(v) => buf.extend_from_slice(&v.to_ne_bytes()),
            Argument::Fixed(v) => buf.extend_from_slice(&v.to_ne_bytes()),
            Argument::Object(v) | Argument::NewId(v) => buf.extend_from_slice(&v.to_ne_bytes()),
            Argument::Str(s) => {
                let bytes: &[u8] = match s {
                    Some(c) => c.as_bytes_with_nul(),
                    None => &[],
                };
                buf.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
                buf.extend_from_slice(bytes);
                // 4 字节对齐 padding。
                let pad = next_multiple_of_4(bytes.len()) - bytes.len();
                buf.extend_from_slice(&vec![0u8; pad]);
            }
            Argument::Array(a) => {
                buf.extend_from_slice(&(a.len() as u32).to_ne_bytes());
                buf.extend_from_slice(a);
                let pad = next_multiple_of_4(a.len()) - a.len();
                buf.extend_from_slice(&vec![0u8; pad]);
            }
            Argument::Fd(fd) => {
                // fd 不占 wire 字节：dup 一份送 SCM_RIGHTS（按参数顺序）。
                let dup = unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }
                    .try_clone_to_owned()
                    .map_err(WireError::DupFd)?;
                fds.push(dup);
            }
        }
    }

    let total = buf.len() - header_start;
    if total > MAX_ENCODED_TOTAL {
        return Err(WireError::BufferTooSmall);
    }
    // 回头填头：sender_id + (length << 16 | opcode)。
    let length = total as u32;
    let word2 = (length << 16) | u32::from(msg.opcode);
    buf[header_start..header_start + 4].copy_from_slice(&msg.sender_id.to_ne_bytes());
    buf[header_start + 4..header_start + 8].copy_from_slice(&word2.to_ne_bytes());
    Ok(total)
}

// ---------------------------------------------------------------------------
// socket 读写（SCM_RIGHTS）
// ---------------------------------------------------------------------------

/// 从 unix socket fd 接收一条消息的原始字节 + SCM_RIGHTS fd。
///
/// 返回 (读到的字节数, 收到的 fd 队列)。调用方拿字节去 parse_message。
/// 用 recvmsg + 控制消息缓冲传递 fd。
pub fn recv_raw(fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut fds: Vec<OwnedFd> = Vec::new();
    let n = unsafe { recv_with_fds(fd, buf, &mut fds)? };
    Ok((n, fds))
}

unsafe fn recv_with_fds(
    fd: RawFd,
    buf: &mut [u8],
    out_fds: &mut Vec<OwnedFd>,
) -> io::Result<usize> {
    use libc::{cmsghdr, iovec, msghdr, SCM_RIGHTS};
    // SAFETY: edition 2024 下 unsafe fn 内裸操作需显式 unsafe 块。msghdr/iov/
    // cmsgbuf 是本函数栈上构造的合法 C 结构；recvmsg 的 fd 参数由调用方保证
    // 有效；控制消息解析按 libc SCM_RIGHTS 约定（cmsg 链格式正确）。
    unsafe {
        let mut cmsgbuf = [0u8; SCM_RIGHTS_CMSG_BUF_SIZE];
        let mut iov = iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        let mut msg: msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsgbuf.as_mut_ptr().cast();
        msg.msg_controllen = cmsgbuf.len() as _;

        let n = libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // 解析控制消息里的 SCM_RIGHTS fd。
        let mut cmsg: *const cmsghdr = msg.msg_control as *const cmsghdr;
        let remaining = msg.msg_controllen as isize;
        let mut offset = 0isize;
        while offset < remaining {
            let hdr = &*cmsg;
            if hdr.cmsg_level == libc::SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS {
                let data_len = hdr.cmsg_len as isize - memlen_offset() as isize;
                let count = data_len / std::mem::size_of::<RawFd>() as isize;
                let fd_ptr = (cmsg as *const u8).add(memlen_offset()) as *const RawFd;
                for i in 0..count {
                    let raw = *fd_ptr.add(i as usize);
                    if raw >= 0 {
                        out_fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            // 下一个 cmsg（按对齐步进）。
            let step = (hdr.cmsg_len as isize + 7) & !7;
            offset += step;
            cmsg = (cmsg as *const u8).add(step as usize) as *const cmsghdr;
        }
        Ok(n as usize)
    }
}

#[cfg(target_os = "linux")]
fn memlen_offset() -> usize {
    // cmsghdr 后接数据；Linux 上 cmsghdr 本身 16 字节（无 padding 偏移问题）。
    std::mem::size_of::<libc::cmsghdr>()
}
#[cfg(not(target_os = "linux"))]
fn memlen_offset() -> usize {
    std::mem::size_of::<libc::cmsghdr>()
}

/// 经 unix socket fd 发送原始字节 + SCM_RIGHTS fd。
pub fn send_raw(fd: RawFd, buf: &[u8], fds: &[OwnedFd]) -> io::Result<()> {
    unsafe { send_with_fds(fd, buf, fds) }
}

unsafe fn send_with_fds(fd: RawFd, buf: &[u8], fds: &[OwnedFd]) -> io::Result<()> {
    use libc::{cmsghdr, iovec, msghdr, SCM_RIGHTS};
    // SAFETY: edition 2024 下 unsafe fn 内裸操作需显式 unsafe 块。cmsgbuf/iov/
    // msghdr 是本函数构造的合法 C 结构；sendmsg 的 fd 参数由调用方保证有效；
    // cmsg 链按 SCM_RIGHTS 约定构造（hdr 长度与 fd 数匹配）。
    unsafe {
        let n_fds = fds.len();
        let cmsg_len = std::mem::size_of::<cmsghdr>() + n_fds * std::mem::size_of::<RawFd>();
        let mut cmsgbuf = vec![0u8; cmsg_len];
        if n_fds > 0 {
            let hdr = cmsgbuf.as_mut_ptr().cast::<cmsghdr>();
            (*hdr).cmsg_level = libc::SOL_SOCKET;
            (*hdr).cmsg_type = SCM_RIGHTS;
            (*hdr).cmsg_len = cmsg_len as _;
            let data = cmsgbuf.as_mut_ptr().add(std::mem::size_of::<cmsghdr>()) as *mut RawFd;
            for (i, fd) in fds.iter().enumerate() {
                *data.add(i) = fd.as_raw_fd();
            }
        }
        let mut iov = iovec { iov_base: buf.as_ptr().cast_mut().cast(), iov_len: buf.len() };
        let mut msg: msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if n_fds > 0 {
            msg.msg_control = cmsgbuf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_len as _;
        }
        // 短写处理：sendmsg 可能只发送部分字节（对端接收缓冲紧张 / SCM_RIGHTS
        // 边界 / 非阻塞 socket），循环重发剩余字节。fd 控制消息只在第一次
        // 发送（SCM_RIGHTS 的 fd 不能重复送达），后续重发不带控制消息。
        // 不处理短写会让消息体丢失、对端收到 length 不符的畸形消息
        // （实测 es2gears 的 wl_callback.done 只剩 8 字节头、serial 丢失，
        // libwayland 静默丢弃 → frame done 丢失 → 渲染卡死）。
        let mut sent = 0usize;
        let mut first = true;
        while sent < buf.len() {
            let n = libc::sendmsg(fd, &mut msg, libc::MSG_NOSIGNAL);
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "sendmsg wrote 0 bytes"));
            }
            sent += n as usize;
            if first {
                first = false;
                msg.msg_control = std::ptr::null_mut();
                msg.msg_controllen = 0;
            }
            iov.iov_base = ((iov.iov_base as usize) + n as usize) as *mut core::ffi::c_void;
            iov.iov_len = buf.len() - sent;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_basic_args() {
        let msg = Message {
            sender_id: 42,
            opcode: 7,
            args: vec![
                Argument::Uint(3),
                Argument::Fixed(-89),
                Argument::Str(Some(CStr::from_bytes_with_nul(b"hi\0").unwrap().to_owned())),
                Argument::Array(Rc::from([1u8, 2, 3, 4, 5].as_slice())),
                Argument::Object(88),
                Argument::NewId(56),
                Argument::Int(-25),
            ],
        };
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        write_message(&msg, &mut buf, &mut fds).unwrap();
        assert!(fds.is_empty());

        let sig = [
            ArgType::Uint,
            ArgType::Fixed,
            ArgType::Str,
            ArgType::Array,
            ArgType::Object(""),
            ArgType::NewId(""),
            ArgType::Int,
        ];
        let mut fdq = VecDeque::new();
        let (parsed, rest) = parse_message(&buf, &sig, &mut fdq).unwrap();
        assert!(rest.is_empty());
        assert_eq!(parsed.sender_id, 42);
        assert_eq!(parsed.opcode, 7);
        assert!(matches!(parsed.args[0], Argument::Uint(3)));
        assert!(matches!(parsed.args[1], Argument::Fixed(-89)));
        assert!(matches!(parsed.args[4], Argument::Object(88)));
        assert!(matches!(parsed.args[5], Argument::NewId(56)));
        assert!(matches!(parsed.args[6], Argument::Int(-25)));
    }

    #[test]
    fn fd_does_not_consume_wire_bytes() {
        // fd 参数：wire 上不占字节，length 不含它；fd 经队列传递。
        let tmp = std::fs::File::open("/dev/null").unwrap();
        let msg = Message {
            sender_id: 1,
            opcode: 0,
            args: vec![Argument::Uint(9), Argument::Fd(tmp.into()), Argument::Uint(4)],
        };
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        write_message(&msg, &mut buf, &mut fds).unwrap();
        assert_eq!(fds.len(), 1);
        // length 只算 uint+uint = 8 字节头 + 8 字节 args = 16（fd 不占）。
        let word2 = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
        assert_eq!(word2 >> 16, 16);

        let sig = [ArgType::Uint, ArgType::Fd, ArgType::Uint];
        let mut fdq = VecDeque::from(fds);
        let (parsed, _) = parse_message(&buf, &sig, &mut fdq).unwrap();
        assert!(matches!(parsed.args[0], Argument::Uint(9)));
        assert!(matches!(parsed.args[1], Argument::Fd(_)));
        assert!(matches!(parsed.args[2], Argument::Uint(4)));
    }
}
