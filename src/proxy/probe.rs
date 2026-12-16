// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! probe.rs —— upstream 输出探测（bridge Xwayland `-geometry`/`-dpi` 参数来源）。
//!
//! 为什么需要探测（根因，2026-12-10 分辨率排查结论）：
//! - bridge Xwayland 是 rootful 模式，Xwayland 源码（24.1.15 xwl_screen_init）
//!   中 rootful 恒 `use_fixed_size = 1`，screen 尺寸 = `-geometry` 指定值，
//!   缺省 640x480；fixed output 模式下 `apply_output_change` **不会**用
//!   wl_output/zxdg_output 事件更新 screen 尺寸（只 RRTellChanged）。
//! - `-fullscreen` 只是设 fullscreen 标志：Xwayland 用 viewport 把
//!   640x480 的 root window surface 缩放到 output 逻辑尺寸显示，但 X server
//!   报告的 screen 尺寸保持 640x480 → X11 应用（wine/PvZ）看到 640x480 屏幕，
//!   分辨率过低（游戏黑屏/异常的直接诱因之一）。
//! - 修复（主人裁定）：bridge 只 `-geometry <物理分辨率>` + `-dpi <本机 DPI>`，
//!   不用 `-fullscreen`（viewport 缩放会让画面模糊）。
//!
//! 探测内容：连 upstream compositor socket，收 wl_output.mode（物理分辨率，
//! `-geometry` 用；geometry 事件给的是位置+物理毫米尺寸，不是像素分辨率）+
//! zxdg_output_v1.logical_size（逻辑分辨率，算本机 DPI 用）。
//! DPI = round(96 * 物理宽 / 逻辑宽)（X11 基准 96 DPI，125% 缩放 → 120 DPI）。
//!
//! 自写实现（主人裁定 2026-12-11）：探测连接用自写 wire 层（wire.rs）直连
//! upstream socket，不再依赖 wayland-client / wayland-protocols。消息编解码、
//! 接口定义表（interface.rs）与转发器共用。
//!
//! # 版本裁剪（wire opcode 语义）
//!
//! 生成表（interface.rs）的 opcode 是 xml 声明顺序（全表序号）；wire 上 server
//! 按 bind 版本发送事件——只发 `since <= version` 的事件，序号按版本内顺序从
//! 0 重排。如 zxdg_output_v1 全表：logical_position=0 / logical_size=1 /
//! done=2 / name=3(since=2) / description=4(since=2)；bind v1 时 name/
//! description 不发，0/1/2 序号不变（该接口高 since 事件在末尾）；若某接口
//! 高 since 事件在前，低版本 wire 序号整体前移——`versioned_event` 统一处理。
//!
//! 复用边界：本模块只依赖自写 wire 层 + interface 表 + types（DESIGN.md 2），
//! 不引用 automate 专属类型；upstream socket 路径由调用方传入。

use std::collections::VecDeque;
use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use super::interface::{self, ArgType, InterfaceDef, MemberDef};
use super::types::{ProxyError, Result};
use super::wire::{self, Argument, Message};

/// 编码消息缓冲初始容量（一条消息通常远小于 64 字节，不够再增长）。
const ENCODE_BUF_INIT_CAPACITY: usize = 64;

/// 接收缓冲区大小（单次 recv_raw 读入的字节数）。
const RECV_BUF_SIZE: usize = 8192;

/// 阶段 A 等待 wl_output / zxdg_output_manager_v1 globals 的超时（秒）。
const PHASE_A_TIMEOUT_SECS: u64 = 2;

/// 阶段 C 收输出事件（mode / logical_size / done）的兜底超时（毫秒）。
const PHASE_C_TIMEOUT_MS: u64 = 500;

/// 事件轮询间隔（毫秒，阶段 A / C 共用）。
const POLL_INTERVAL_MS: u64 = 5;

/// wayland 标准协议接口名（probe 探测/绑定用；错误消息文本另行书写）。
const IFACE_WL_OUTPUT: &str = "wl_output";
const IFACE_ZXDG_OUTPUT_MANAGER_V1: &str = "zxdg_output_manager_v1";
const IFACE_ZXDG_OUTPUT_V1: &str = "zxdg_output_v1";

/// 探测结果：物理分辨率 + 本机 DPI（bridge Xwayland `-geometry`/`-dpi` 参数）。
#[derive(Debug, Clone, Copy)]
pub struct ProbeInfo {
    /// 物理分辨率宽（wl_output.mode，如 2560）。
    pub phys_width: u32,
    /// 物理分辨率高（wl_output.mode，如 1600）。
    pub phys_height: u32,
    /// 本机 DPI = round(96 * 物理宽 / 逻辑宽)（125% 缩放 → 120）。
    pub dpi: u32,
}

/// 探测状态（事件解析收集）。
struct ProbeState {
    /// wl_output.mode 的物理尺寸 (宽, 高)。
    phys: Option<(i32, i32)>,
    /// zxdg_output_v1.logical_size 的逻辑尺寸 (宽, 高)。
    logical: Option<(i32, i32)>,
    /// zxdg_output done（一轮反馈完成）。
    done: bool,
}

/// 探测用对象 id 分配（probe 是 KWin 的 client：id 由 probe 自己分配，
/// 避开 display 约定 id 1）。
struct ProbeIds {
    display: u32,
    registry: u32,
    output: u32,
    zxdg_mgr: u32,
    zxdg_output: u32,
}

impl ProbeIds {
    fn new() -> Self {
        Self {
            display: 1, // 新连接 display id 约定 = 1
            registry: 2,
            output: 3,
            zxdg_mgr: 4,
            zxdg_output: 5,
        }
    }
}

/// 按对象版本裁剪事件表：返回「wire opcode = 该版本内 since <= version 的
/// 事件序号」对应的事件定义。生成表 opcode 是 xml 全表序号，server 按 bind
/// 版本发送（序号版本内重排），解析必须按实际版本对齐。
fn versioned_event(iface: &InterfaceDef, wire_opcode: u32, version: u32) -> Option<&'static MemberDef> {
    let mut idx = 0;
    for ev in iface.events {
        if ev.since <= version {
            if idx == wire_opcode {
                return Some(ev);
            }
            idx += 1;
        }
    }
    None
}

/// 编码并写一条消息到 upstream socket（无 fd，probe 请求不带 fd）。
fn write_msg(fd: RawFd, msg: &Message) -> Result<()> {
    let mut buf = Vec::with_capacity(ENCODE_BUF_INIT_CAPACITY);
    let mut fds = Vec::new();
    wire::write_message(msg, &mut buf, &mut fds)
        .map_err(|e| ProxyError::Other(format!("probe encode: {e}")))?;
    wire::send_raw(fd, &buf, &fds).map_err(|e| ProxyError::Socket(format!("probe send: {e}")))?;
    Ok(())
}

/// 消息头解析（sender_id / opcode / length），length = 整条消息字节数。
fn header_of(buf: &[u8]) -> Result<(u32, u16, usize)> {
    if buf.len() < 8 {
        return Err(ProxyError::Other("probe: short read".into()));
    }
    let sender = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let word2 = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Ok((sender, (word2 & 0xffff) as u16, (word2 >> 16) as usize))
}

/// 探测 upstream compositor 的输出尺寸 + 本机 DPI。
///
/// 流程（自写 wire 层，wl-proxy 式最小客户端）：连 upstream socket →
/// get_registry → 收 wl_output / zxdg_output_manager_v1 global → bind 两者 →
/// get_xdg_output → 收 wl_output.mode + zxdg_output_v1.logical_size/done（500ms
/// 兜底轮询）。失败返回 Err，调用方决定 fallback（如 640x480/96）或降级。
pub fn probe_upstream_output(socket: &Path) -> Result<ProbeInfo> {
    let stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|e| ProxyError::Socket(format!("probe upstream connect: {e}")))?;
    stream.set_nonblocking(true).map_err(|e| {
        ProxyError::Socket(format!("probe upstream set_nonblocking: {e}"))
    })?;
    // stream 本体由本函数持有：raw fd 存活到探测结束。
    let fd = stream.as_raw_fd();

    let ids = ProbeIds::new();
    let mut state = ProbeState { phys: None, logical: None, done: false };
    let mut buf = [0u8; RECV_BUF_SIZE];
    let mut read_buf: Vec<u8> = Vec::new();

    // ---- 阶段 A：get_registry + 收 wl_output / zxdg_output_manager_v1 globals ----
    let reg_msg = Message::new(ids.display, 1, vec![Argument::NewId(ids.registry)]);
    write_msg(fd, &reg_msg)?;
    let deadline = Instant::now() + Duration::from_secs(PHASE_A_TIMEOUT_SECS);
    let mut wl_output_global: Option<(u32, u32)> = None; // (global name, advertised version)
    let mut zxdg_mgr_global: Option<(u32, u32)> = None;
    while Instant::now() < deadline {
        match wire::recv_raw(fd, &mut buf) {
            Ok((n, fds)) => {
                read_buf.extend_from_slice(&buf[..n]);
                let mut fdq: VecDeque<OwnedFd> = fds.into();
                while read_buf.len() >= 8 {
                    let (sender, opcode, length) = header_of(&read_buf)?;
                    if length > read_buf.len() {
                        break; // 数据不足，等更多
                    }
                    if sender != ids.registry {
                        // 阶段 A 只关心 registry 事件，其余按 length 跳过。
                        read_buf = read_buf[length..].to_vec();
                        continue;
                    }
                    // wl_registry.global(name, iface, ver)：v1 起表固定。
                    let signature: Vec<ArgType> = match opcode {
                        0 => vec![ArgType::Uint, ArgType::Str, ArgType::Uint],
                        _ => vec![ArgType::Uint], // global_remove
                    };
                    let (msg, rest) = wire::parse_message(&read_buf, &signature, &mut fdq)
                        .map_err(|e| ProxyError::Other(format!("probe parse: {e}")))?;
                    read_buf = rest.to_vec();
                    if opcode == 0 {
                        if let (
                            Some(Argument::Uint(name)),
                            Some(Argument::Str(Some(iface))),
                            Some(Argument::Uint(ver)),
                        ) = (msg.args.first(), msg.args.get(1), msg.args.get(2))
                        {
                            let iface_name = iface.to_string_lossy();
                            if iface_name == IFACE_WL_OUTPUT {
                                wl_output_global = Some((*name, *ver));
                            } else if iface_name == IFACE_ZXDG_OUTPUT_MANAGER_V1 {
                                zxdg_mgr_global = Some((*name, *ver));
                            }
                        }
                    }
                }
                if wl_output_global.is_some() && zxdg_mgr_global.is_some() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                return Err(ProxyError::Socket(format!("probe upstream recv: {e}")));
            }
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }

    let (out_name, out_ver) = wl_output_global
        .ok_or_else(|| ProxyError::Other("probe: no wl_output global from compositor".into()))?;
    let (mgr_name, mgr_ver) = zxdg_mgr_global.ok_or_else(|| {
        ProxyError::Other("probe: no zxdg_output_manager_v1 global from compositor".into())
    })?;

    // ---- 阶段 B：bind wl_output + zxdg_output_manager_v1 + get_xdg_output ----
    let iface_out = interface::by_name(IFACE_WL_OUTPUT)
        .ok_or_else(|| ProxyError::Other("probe: no wl_output interface def".into()))?;
    let iface_mgr = interface::by_name(IFACE_ZXDG_OUTPUT_MANAGER_V1)
        .ok_or_else(|| ProxyError::Other("probe: no zxdg_output_manager_v1 interface def".into()))?;
    let iface_zxdg = interface::by_name(IFACE_ZXDG_OUTPUT_V1)
        .ok_or_else(|| ProxyError::Other("probe: no zxdg_output_v1 interface def".into()))?;
    // 版本协商：wl_output v4 起有 description（mode 从 v1 就有）；
    // zxdg_output_manager_v1 v3 起有 description（logical_size/done 从 v1）。
    let out_ver = out_ver.min(iface_out.version).min(super::consts::WL_OUTPUT_MAX_VERSION);
    let mgr_ver = mgr_ver.min(iface_mgr.version).min(super::consts::ZXDG_OUTPUT_MGR_MAX_VERSION);
    let zxdg_ver = mgr_ver; // zxdg_output_v1 版本 = manager 版本（v1..=3）

    let iface_c = CString::new(IFACE_WL_OUTPUT).unwrap();
    write_msg(
        fd,
        &Message::new(
            ids.registry,
            0, // wl_registry.bind
            vec![
                Argument::Uint(out_name),
                Argument::Str(Some(iface_c)),
                Argument::Uint(out_ver),
                Argument::NewId(ids.output),
            ],
        ),
    )?;
    let iface_c = CString::new(IFACE_ZXDG_OUTPUT_MANAGER_V1).unwrap();
    write_msg(
        fd,
        &Message::new(
            ids.registry,
            0,
            vec![
                Argument::Uint(mgr_name),
                Argument::Str(Some(iface_c)),
                Argument::Uint(mgr_ver),
                Argument::NewId(ids.zxdg_mgr),
            ],
        ),
    )?;
    // zxdg_output_manager_v1.get_xdg_output(id, output)：v1 起。参数顺序按
    // xml 声明（生成表 args = [NewId(zxdg_output_v1), Object(wl_output)]）：
    // **new_id 在前、object 在后**——自写 wire 层重写（4e3e33b）时曾按
    // get_output 习惯发 [Object, NewId]（顺序反了），KWin 报
    // "invalid arguments for zxdg_output_manager_v1#N.get_xdg_output"，
    // zxdg_output 不创建 → 收不到 logical_size → probe 一直失败。
    // 另注意 opcode = 1（destroy=0 / get_xdg_output=1，同样曾误写 0）。
    write_msg(
        fd,
        &Message::new(
            ids.zxdg_mgr,
            1, // get_xdg_output
            vec![
                Argument::NewId(ids.zxdg_output),
                Argument::Object(ids.output),
            ],
        ),
    )?;

    // ---- 阶段 C：收事件直到 done + phys + logical（500ms 兜底轮询）----
    let deadline = Instant::now() + Duration::from_millis(PHASE_C_TIMEOUT_MS);
    while Instant::now() < deadline {
        match wire::recv_raw(fd, &mut buf) {
            Ok((n, fds)) => {
                read_buf.extend_from_slice(&buf[..n]);
                let mut fdq: VecDeque<OwnedFd> = fds.into();
                while read_buf.len() >= 8 {
                    let (sender, opcode, length) = header_of(&read_buf)?;
                    if length > read_buf.len() {
                        break; // 数据不足，等更多
                    }
                    // 事件定义按对象实际 bind 版本裁剪（wire opcode = 版本内序号）。
                    let ev_def = if sender == ids.output {
                        versioned_event(iface_out, opcode as u32, out_ver)
                    } else if sender == ids.zxdg_output {
                        versioned_event(iface_zxdg, opcode as u32, zxdg_ver)
                    } else {
                        None
                    };
                    let Some(ev_def) = ev_def else {
                        // 非探测对象的事件（或 unknown）：按 length 跳过。
                        read_buf = read_buf[length..].to_vec();
                        continue;
                    };
                    let signature: Vec<ArgType> = ev_def.args.to_vec();
                    let (msg, rest) = wire::parse_message(&read_buf, &signature, &mut fdq)
                        .map_err(|e| ProxyError::Other(format!("probe parse: {e}")))?;
                    read_buf = rest.to_vec();
                    match (sender, ev_def.name) {
                        // wl_output.mode：当前显示模式的宽/高（物理分辨率，
                        // -geometry 参数用）。geometry 事件给的是位置 + 物理
                        // 毫米尺寸，不是像素分辨率；分辨率在 mode 事件。
                        (s, "mode") if s == ids.output => {
                            if let (
                                Some(Argument::Uint(_flags)),
                                Some(Argument::Int(w)),
                                Some(Argument::Int(h)),
                                _,
                            ) = (msg.args.first(), msg.args.get(1), msg.args.get(2), msg.args.get(3))
                            {
                                state.phys = Some((*w, *h));
                            }
                        }
                        // zxdg_output_v1.logical_size：逻辑分辨率（DPI 计算用）。
                        (s, "logical_size") if s == ids.zxdg_output => {
                            if let (Some(Argument::Int(x)), Some(Argument::Int(y))) =
                                (msg.args.first(), msg.args.get(1))
                            {
                                state.logical = Some((*x, *y));
                            }
                        }
                        // zxdg_output_v1.done：一轮反馈完成。
                        (s, "done") if s == ids.zxdg_output => {
                            state.done = true;
                        }
                        _ => {}
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                return Err(ProxyError::Socket(format!("probe upstream recv: {e}")));
            }
        }
        if state.done && state.phys.is_some() && state.logical.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }

    let (phys_w, phys_h) = state
        .phys
        .ok_or_else(|| ProxyError::Other("probe: no wl_output mode event".into()))?;
    let (log_w, _log_h) = state
        .logical
        .ok_or_else(|| ProxyError::Other("probe: no zxdg_output logical_size event".into()))?;
    if phys_w <= 0 || phys_h <= 0 || log_w <= 0 {
        return Err(ProxyError::Other(format!(
            "probe: invalid output size phys={phys_w}x{phys_h} logical={log_w}"
        )));
    }
    // DPI = 96 * 物理宽 / 逻辑宽（X11 基准 96 DPI；本机 125% 缩放 → 120）。
    let dpi = (96.0 * f64::from(phys_w) / f64::from(log_w)).round() as u32;
    Ok(ProbeInfo {
        phys_width: phys_w as u32,
        phys_height: phys_h as u32,
        dpi,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 版本裁剪语义回归：zxdg_output_v1 全表 logical_position(0)/
    /// logical_size(1)/done(2)/name(3, since=2)/description(4, since=2)。
    /// v1 时 name/description 不发（wire 不可达），0/1/2 序号不变。
    #[test]
    fn versioned_event_renumbers_by_version() {
        let iface = interface::by_name("zxdg_output_v1").expect("zxdg_output_v1");
        // v3：全表序号（name/description since=2 可达）。
        assert_eq!(versioned_event(iface, 1, 3).map(|e| e.name), Some("logical_size"));
        assert_eq!(versioned_event(iface, 2, 3).map(|e| e.name), Some("done"));
        assert_eq!(versioned_event(iface, 3, 3).map(|e| e.name), Some("name"));
        // v1：name/description（since=2）不可达，0/1/2 恒定（since 均为 1）。
        assert_eq!(versioned_event(iface, 0, 1).map(|e| e.name), Some("logical_position"));
        assert_eq!(versioned_event(iface, 1, 1).map(|e| e.name), Some("logical_size"));
        assert_eq!(versioned_event(iface, 2, 1).map(|e| e.name), Some("done"));
        assert!(versioned_event(iface, 3, 1).is_none());
    }

    #[test]
    fn dpi_calculation_matches_host_scale() {
        // 本机 2560x1600 @ 125% 缩放：逻辑 2048x1280 → DPI = 96*2560/2048 = 120。
        let phys_w = 2560i32;
        let log_w = 2048i32;
        let dpi = (96.0 * f64::from(phys_w) / f64::from(log_w)).round() as u32;
        assert_eq!(dpi, 120);

        // 100% 缩放：逻辑 = 物理 → DPI = 96。
        let dpi = (96.0f64 * 1920.0 / 1920.0).round() as u32;
        assert_eq!(dpi, 96);

        // 150% 缩放：2560/1707（round）≈ 96*1.5 = 144。
        let dpi = (96.0f64 * 2560.0 / (2560.0f64 / 1.5)).round() as u32;
        assert_eq!(dpi, 144);
    }
}
