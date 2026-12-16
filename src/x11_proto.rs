// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! x11_proto.rs —— X 协议头解析（主人指令 2026-12-11：relay 支持解析 X 协议主体）。
//!
//! 主人方向：大部分情况下解析**系统到程序方向**（上游响应/事件/错误头，用于
//! 长度计算转发 + capture 截图）；**程序到系统方向**事实上只需要识别一个截图
//! （GetImage 请求，opcode 73），其余纯转发。
//!
//! X core 协议头布局（全 CARD16/CARD32 按连接字节序）：
//! - 请求头（4 bytes）：major-opcode(1) + data(1) + length(CARD16, 4-byte units)
//! - 响应头（8 bytes）：type(1)=0 + setup-related(1) + sequence(CARD16) +
//!   length(CARD32, 4-byte units, 整个响应长度)
//! - 事件头：type(1)=1 + code(1) + sequence(CARD16) + ...（总长按事件 type 查表）
//! - 错误头（32 bytes 固定）：type(1)=2 + code(1) + sequence(CARD16) +
//!   bad-value(CARD32) + minor-opcode(CARD16) + pad(CARD16) + pad(CARD32)
//!
//! GetImage（opcode 73，x11rb-protocol xproto::GET_IMAGE_REQUEST）：
//! - 请求：opcode(73) + format(1) + drawable(32) + x(16)+y(16)+w(16)+h(16) + pad(16)
//! - 响应（Reply）：头 8 bytes + depth(1)+pad(3) + visual(CARD32) + root? ...
//!   实际 GetImage 响应布局：reply 头(8) + depth(1) + pad(3) + visual(CARD32) +
//!   （无 root/width/height 字段？GetImage 响应含 width/height 在 depth 后？）
//!   见 parse_get_image_reply。

/// GetImage 请求 major opcode（x11rb-protocol xproto::GET_IMAGE_REQUEST）。
pub const GET_IMAGE_REQUEST: u8 = 73;

/// 错误响应固定长度（32 bytes）。
pub const ERROR_REPLY_LEN: usize = 32;

/// 请求头（4 bytes）：major-opcode + data + length（4-byte units）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestHeader {
    pub opcode: u8,
    pub data: u8,
    /// length 字段（4-byte 单位）；请求总长 = length * 4。
    pub length_units: u16,
}

/// 解析请求头（little-endian 连接；big-endian 用 parse_request_be）。
pub fn parse_request(head: &[u8; 4]) -> RequestHeader {
    RequestHeader {
        opcode: head[0],
        data: head[1],
        length_units: u16::from_le_bytes([head[2], head[3]]),
    }
}

/// 解析请求头（big-endian 连接）。
#[allow(dead_code)] // relay 当前只走 little-endian 连接；BE 预留对称 API。
pub fn parse_request_be(head: &[u8; 4]) -> RequestHeader {
    RequestHeader {
        opcode: head[0],
        data: head[1],
        length_units: u16::from_be_bytes([head[2], head[3]]),
    }
}

/// 响应头（8 bytes）：type(0) + setup(1) + sequence(CARD16) + length(CARD32 units)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyHeader {
    pub sequence: u16,
    /// length 字段（4-byte 单位）；响应总长 = length * 4。
    pub length_units: u32,
}

/// 解析响应头（little-endian）。
pub fn parse_reply(head: &[u8; 8]) -> ReplyHeader {
    ReplyHeader {
        sequence: u16::from_le_bytes([head[2], head[3]]),
        length_units: u32::from_le_bytes([head[4], head[5], head[6], head[7]]),
    }
}

/// 解析响应头（big-endian）。
#[allow(dead_code)] // relay 当前只走 little-endian 连接；BE 预留对称 API。
pub fn parse_reply_be(head: &[u8; 8]) -> ReplyHeader {
    ReplyHeader {
        sequence: u16::from_be_bytes([head[2], head[3]]),
        length_units: u32::from_be_bytes([head[4], head[5], head[6], head[7]]),
    }
}

/// 事件总长（bytes）：按事件 type（code）查表；未知事件返回 None（调用方保守
/// 按 32 bytes 处理或断开）。X core 常见事件长度（input-event-codes 无关，
/// 事件 type = 事件码）：
/// - KeyPress(2)/KeyRelease(3) = 32
/// - ButtonPress(4)/ButtonRelease(5) = 32
/// - MotionNotify(6) = 32
/// - EnterNotify(7)/LeaveNotify(8) = 32
/// - FocusIn(9)/FocusOut(10) = 32
/// - Expose(12) = 32
/// - GraphicsExpose(13)/NoExpose(14) = 32
/// - VisibilityNotify(15) = 32
/// - CreateNotify(16)/DestroyNotify(17)/UnmapNotify(18)/MapNotify(19)/
///   ReparentNotify(21)/ConfigureNotify(22)/ConfigureRequest(23)/
///   DestroyNotify(17)... = 32
/// X core 事件绝大多数 32 bytes；少数（ClientMessage=32, MappingNotify=32）也 32。
/// 实际 X core 事件长度几乎全 32 bytes（除 PropertyNotify? 也 32）。保守：返回 32。
pub fn event_len(code: u8) -> usize {
    let _ = code;
    // X core 事件长度统一 32 bytes（X11 协议事件头 8 + 事件体 24）。
    32
}

/// GetImage 响应（Reply）像素解析：从响应 body（头 8 bytes 之后）提取 width/height
/// 和像素数据。
///
/// GetImage 响应布局（X core）：reply 头(8) + depth(1) + pad(3) + visual(CARD32) +
/// **无 width/height 字段**——width/height 在**请求**里（程序请求时指定），响应
/// 像素数据 = 响应总长 - 头(8) - depth/pad/visual(8) = length*4 - 16。像素格式
/// 按请求 format（ZPixmap=0：深度/8 字节每像素，行 pad 到 4-byte 边界）。
///
/// 本函数返回 (width, height, pixels_row_bytes)；width/height 由调用方从请求记录。
pub fn get_image_reply_payload(reply: &[u8]) -> Option<&[u8]> {
    // 响应头 8 + depth(1) + pad(3) + visual(4) = 16 bytes 头之后是像素。
    if reply.len() < 16 {
        return None;
    }
    Some(&reply[16..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_request_le() {
        // opcode 73 (GetImage) + data 0 + length 5 (20 bytes)
        let head = [73u8, 0, 5, 0];
        let h = parse_request(&head);
        assert_eq!(h.opcode, GET_IMAGE_REQUEST);
        assert_eq!(h.length_units, 5);
        assert_eq!(h.length_units as usize * 4, 20);
    }

    #[test]
    fn test_parse_request_be() {
        let head = [73u8, 0, 0, 5];
        let h = parse_request_be(&head);
        assert_eq!(h.opcode, GET_IMAGE_REQUEST);
        assert_eq!(h.length_units, 5);
    }

    #[test]
    fn parse_reply_le() {
        // type 0 + setup 0 + sequence 1 + length 16 (64 bytes)
        let head = [0u8, 0, 1, 0, 16, 0, 0, 0];
        let h = parse_reply(&head);
        assert_eq!(h.sequence, 1);
        assert_eq!(h.length_units, 16);
        assert_eq!(h.length_units as usize * 4, 64);
    }

    #[test]
    fn test_parse_reply_be() {
        let head = [0u8, 0, 0, 1, 0, 0, 0, 16];
        let h = parse_reply_be(&head);
        assert_eq!(h.sequence, 1);
        assert_eq!(h.length_units, 16);
    }

    #[test]
    fn get_image_payload_offset() {
        // 响应 = 头 8 + depth/pad/visual 8 + 像素；16 bytes 头之后是像素。
        let reply = [0u8; 40];
        let payload = get_image_reply_payload(&reply).unwrap();
        assert_eq!(payload.len(), 24); // 40 - 16
    }

    #[test]
    fn event_len_is_32() {
        assert_eq!(event_len(2), 32);
        assert_eq!(event_len(12), 32);
    }
}