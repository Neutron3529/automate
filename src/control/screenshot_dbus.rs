// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! ScreenShot2 D-Bus 截图（kwin/screenshot-dbus feature，主人裁定 2026-12-14）。
//!
//! 暂时用 org.kde.KWin.ScreenShot2 的 D-Bus 接口截图（KWin 提供的编程接口）：
//! zbus blocking 封装同步调用 CaptureActiveScreen / CaptureActiveWindow，像素
//! 经 pipe FD 传输（BGRA 原始像素），元数据（width/height/stride）经 D-Bus 返回。
//!
//! **线程约定**（主人裁定）：截图 D-Bus 调用必须在自动化子线程调用，防止阻塞
//! 主线程 calloop 事件循环。本模块的接口是同步阻塞的，调用方负责放到子线程。
//!
//! **私有化约定**（主人裁定）：除了必须暴露的截图接口（`capture_active_screen` /
//! `capture_active_window`，供 control 层调用），内部函数一律不加 pub 标记，
//! 方便日后扩展（换 wayland 截图协议等）时重构不破坏外部。
//!
//! ScreenShot2 接口（KWin 5.27+）：
//! - 服务名 org.kde.KWin.ScreenShot2 / 路径 /org/kde/KWin/ScreenShot2 /
//!   接口 org.kde.KWin.ScreenShot2
//! - CaptureActiveScreen(a{sv}h → a{sv})：捕获活动屏幕
//! - CaptureActiveWindow(a{sv}h → a{sv})：捕获活动窗口
//! - 输入：options 字典（空）+ pipe 写端 FD（h，unix fd）
//! - 输出：元数据字典（width/height/stride 等）
//! - 像素：KWin 写入 pipe（BGRA），以 pipe EOF 作为帧结束信号（D-Bus 回复可能
//!   早于像素写完，不能以 D-Bus 返回为帧结束）。

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const SCREENSHOT2_DEST: &str = "org.kde.KWin.ScreenShot2";
const SCREENSHOT2_PATH: &str = "/org/kde/KWin/ScreenShot2";
const SCREENSHOT2_IFACE: &str = "org.kde.KWin.ScreenShot2";

/// 备用方法名（capture_active_screen 用，日后再用）。
#[allow(dead_code)]
const METHOD_ACTIVE_SCREEN: &str = "CaptureActiveScreen";
/// 备用方法名（capture_active_window 用，日后扩展）。
#[allow(dead_code)]
const METHOD_ACTIVE_WINDOW: &str = "CaptureActiveWindow";
/// 指定窗口截图方法名（capture_window 用，不需要聚焦，日后再用）。
#[allow(dead_code)]
const METHOD_WINDOW: &str = "CaptureWindow";

/// 截图结果：BGRA 像素 + 元数据（width/height/stride）。
struct ScreenshotFrame {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    /// stride 暂未消费（PPM 保存用 width*3），保留供日后 stride padding 处理。
    #[allow(dead_code)]
    stride: u32,
}

/// 捕获活动屏幕（备用截图接口，日后再用；run_capture 当前用 capture_active_window）。
///
/// 返回 (RGB 像素, width, height)。同步阻塞：调用方负责放到自动化子线程
/// （防止阻塞主线程 calloop）。
#[allow(dead_code)]
pub(crate) fn capture_active_screen() -> Result<(Vec<u8>, u32, u32), String> {
    let frame = capture(METHOD_ACTIVE_SCREEN).map_err(|e| e.to_string())?;
    Ok((bgra_to_rgb(&frame), frame.width, frame.height))
}

/// 捕获活动窗口（必须暴露的截图接口，供 control 层子线程调用）。
///
/// 返回 (RGB 像素, width, height)。同步阻塞：调用方负责放到自动化子线程。
/// 备用接口（run_capture 当前只用 capture_active_screen），日后扩展用。
#[allow(dead_code)]
pub(crate) fn capture_active_window() -> Result<(Vec<u8>, u32, u32), String> {
    let frame = capture(METHOD_ACTIVE_WINDOW).map_err(|e| e.to_string())?;
    Ok((bgra_to_rgb(&frame), frame.width, frame.height))
}

/// 捕获指定窗口（CaptureWindow，sa{sv}h：窗口 UUID/名字 + options + pipe FD）。
///
/// **不需要窗口聚焦**（KWin 缩略图同款能力）：按窗口标识截指定窗口。
/// 返回 (RGB 像素, width, height)。同步阻塞：调用方负责放到自动化子线程。
/// name 参数：KWin 窗口标识（UUID 或名字，具体格式待确认）。
/// 备用接口（日后再用；es2gears 窗口 UUID 每次变，获取方式待解）。
///
/// UUID 格式：KRunner 窗口 UUID 带 `0_` 前缀（KRunner 内部 ID 格式），KWin
/// ScreenShot2 CaptureWindow 需要不带前缀的窗口 UUID（实测 0_{...} 报
/// InvalidWindow，{...} 成功）；统一在这里去掉前缀（capture / capture_select
/// 两条路径都受益；window_tracker 记录保持 KRunner 原始格式不变）。
pub(crate) fn capture_window(name: &str) -> Result<(Vec<u8>, u32, u32), String> {
    let name = name.strip_prefix("0_").unwrap_or(name);
    let frame = capture_with_window(name).map_err(|e| e.to_string())?;
    Ok((bgra_to_rgb(&frame), frame.width, frame.height))
}

/// 通用截图：连接会话总线 → ScreenShot2 代理 → 调 capture 方法（pipe FD）→
/// 读像素 + 解析元数据。内部函数（私有，不加 pub）。
fn capture(method: &str) -> Result<ScreenshotFrame, zbus::Error> {
    let conn = Connection::session()?;
    let proxy = Proxy::new(&conn, SCREENSHOT2_DEST, SCREENSHOT2_PATH, SCREENSHOT2_IFACE)?;

    // pipe：读端留给自己读像素，写端交给 KWin 写像素。
    let (read_fd, write_fd) = make_pipe()?;

    // 调用 CaptureActiveScreen / CaptureActiveWindow（a{sv}h → a{sv}）。
    // body：(options 空字典, pipe 写端 FD)。zvariant::OwnedFd 从 std OwnedFd 转换。
    let options: HashMap<&str, Value> = HashMap::new();
    let fd_arg = zbus::zvariant::OwnedFd::from(write_fd);
    let reply: HashMap<String, OwnedValue> = proxy.call(method, &(options, fd_arg))?;

    // 元数据解析（width/height/stride；键名以 KWin 实际返回为准，做容错）。
    let width = meta_u32(&reply, &["width", "Width"]).unwrap_or(0);
    let height = meta_u32(&reply, &["height", "Height"]).unwrap_or(0);
    let stride = meta_u32(&reply, &["stride", "Stride", "bytes_per_line"])
        .unwrap_or(width.saturating_mul(4));

    // 读像素：写端 fd 已转移给 KWin（call 内部 send），从读端读到 EOF
    // （KWin 写完像素关闭写端 → 读端 EOF = 帧结束信号）。
    let pixels = read_until_eof(read_fd)?;

    // 调试日志（任务 3 排查 2026-12-14：截图全黑定位）。
    let nonzero = pixels.iter().take(10000).filter(|&&b| b != 0).count();
    eprintln!(
        "automate screenshot_dbus debug: method={method} meta width={width} height={height} stride={stride} pixels_len={} nonzero_first_10k={nonzero} first_16_bytes={:02x?}",
        pixels.len(),
        &pixels[..pixels.len().min(16)]
    );

    Ok(ScreenshotFrame { pixels, width, height, stride })
}

/// 指定窗口截图（CaptureWindow，sa{sv}h）：body = (窗口标识, options, pipe FD)。
/// 内部函数（私有，不加 pub）。name 为 KWin 窗口标识（UUID 或名字）。
/// 备用（日后再用；es2gears 窗口 UUID 每次变，获取方式待解）。
#[allow(dead_code)]
fn capture_with_window(name: &str) -> Result<ScreenshotFrame, zbus::Error> {
    let conn = Connection::session()?;
    let proxy = Proxy::new(&conn, SCREENSHOT2_DEST, SCREENSHOT2_PATH, SCREENSHOT2_IFACE)?;

    let (read_fd, write_fd) = make_pipe()?;
    let options: HashMap<&str, Value> = HashMap::new();
    let fd_arg = zbus::zvariant::OwnedFd::from(write_fd);
    // CaptureWindow 签名 sa{sv}h：(窗口标识字符串, options 字典, pipe FD)。
    let reply: HashMap<String, OwnedValue> =
        proxy.call(METHOD_WINDOW, &(name, options, fd_arg))?;

    let width = meta_u32(&reply, &["width", "Width"]).unwrap_or(0);
    let height = meta_u32(&reply, &["height", "Height"]).unwrap_or(0);
    let stride = meta_u32(&reply, &["stride", "Stride", "bytes_per_line"])
        .unwrap_or(width.saturating_mul(4));

    let pixels = read_until_eof(read_fd)?;

    let nonzero = pixels.iter().take(10000).filter(|&&b| b != 0).count();
    eprintln!(
        "automate screenshot_dbus debug: method=CaptureWindow name={name} meta width={width} height={height} stride={stride} pixels_len={} nonzero_first_10k={nonzero} first_16_bytes={:02x?}",
        pixels.len(),
        &pixels[..pixels.len().min(16)]
    );

    Ok(ScreenshotFrame { pixels, width, height, stride })
}

/// 创建 pipe，返回 (读端 OwnedFd, 写端 OwnedFd)。内部函数（私有）。
///
/// 读端用阻塞模式：read_to_end 阻塞等待 EOF（KWin 写完像素关闭写端）。
/// 非阻塞 pipe 会让 read_to_end 立即返回 EAGAIN（os error 11），读不到完整帧。
fn make_pipe() -> Result<(OwnedFd, OwnedFd), zbus::Error> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 写入 fds；flags=0（阻塞模式），读端阻塞等待 EOF。
    let res = unsafe { libc::pipe2(fds.as_mut_ptr(), 0) };
    if res != 0 {
        return Err(zbus::Error::InputOutput(Arc::new(
            std::io::Error::last_os_error(),
        )));
    }
    // SAFETY: pipe2 成功，fds 是有效 fd，接管所有权。
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

/// 从读端读到 EOF（KWin 写完像素关闭写端）。内部函数（私有）。
fn read_until_eof(read_fd: OwnedFd) -> Result<Vec<u8>, zbus::Error> {
    // std::fs::File::from(OwnedFd) 是 safe 的（所有权转移，无需 unsafe）。
    let mut file = std::fs::File::from(read_fd);
    let mut buf = Vec::new();
    // 读到 EOF（KWin 关闭写端）为止；read_to_end 一次性读完整帧。
    file.read_to_end(&mut buf)
        .map_err(|e| zbus::Error::InputOutput(Arc::new(e)))?;
    Ok(buf)
}

/// 元数据字典取 u32（键名容错：试多个候选键 + 多种整数类型兜底）。
/// 内部函数（私有）。
fn meta_u32(meta: &HashMap<String, OwnedValue>, keys: &[&str]) -> Option<u32> {
    for key in keys {
        if let Some(v) = meta.get(*key) {
            // downcast_ref 返回 Result<T>（T 为 Copy 时是值，不是引用）。
            if let Ok(n) = v.downcast_ref::<u32>() {
                return Some(n);
            }
            if let Ok(n) = v.downcast_ref::<i32>() {
                return Some(n as u32);
            }
            if let Ok(n) = v.downcast_ref::<u64>() {
                return Some(n as u32);
            }
        }
    }
    None
}

/// BGRA → RGB 转换（去掉 alpha 通道，KWin 截图是 BGRA 字节序）。
/// 内部函数（私有）。
fn bgra_to_rgb(frame: &ScreenshotFrame) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(frame.pixels.len() / 4 * 3);
    for chunk in frame.pixels.chunks_exact(4) {
        // BGRA：byte[0]=B, byte[1]=G, byte[2]=R, byte[3]=A → RGB：R, G, B
        rgb.push(chunk[2]); // R
        rgb.push(chunk[1]); // G
        rgb.push(chunk[0]); // B
    }
    rgb
}
