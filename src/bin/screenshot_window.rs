// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! screenshot_window：独立截图工具，用 KWin ScreenShot2 CaptureWindow 截指定窗口。
//!
//! 用途：automate 正在运行（不能重启）时，独立截图 PvZ 窗口（指定窗口 UUID），
//! 不依赖聚焦窗口（CaptureActiveWindow 截的是聚焦窗口，可能不是目标窗口）。
//!
//! 用法：screenshot_window <窗口UUID> <输出路径.ppm>
//! 例：screenshot_window '0_{0cb6366e-...}' /me/test/pvz.ppm

use std::os::fd::{FromRawFd, OwnedFd as StdOwnedFd};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedFd, OwnedValue};

/// KWin ScreenShot2 D-Bus 接口常量（与 src/control/screenshot_dbus.rs 的
/// SCREENSHOT2_DEST / SCREENSHOT2_PATH / SCREENSHOT2_IFACE / METHOD_WINDOW
/// 一致；screenshot_dbus 为私有模块（无 pub），bin 无法引用，故本地定义）。
const SCREENSHOT2_DEST: &str = "org.kde.KWin.ScreenShot2";
const SCREENSHOT2_PATH: &str = "/org/kde/KWin/ScreenShot2";
const SCREENSHOT2_IFACE: &str = "org.kde.KWin.ScreenShot2";
const METHOD_WINDOW: &str = "CaptureWindow";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: screenshot_window <窗口UUID> <输出路径.ppm>");
        std::process::exit(1);
    }
    let window_uuid = &args[0];
    let out_path = &args[1];

    match capture_window(window_uuid) {
        Ok((rgb, w, h)) => {
            // 保存 PPM（P6 格式）。
            if let Err(e) = save_ppm(out_path, &rgb, w, h) {
                eprintln!("save ppm failed: {e}");
                std::process::exit(1);
            }
            println!("saved: {out_path} ({w}x{h}, rgb={})", rgb.len());
        }
        Err(e) => {
            eprintln!("capture failed: {e}");
            std::process::exit(1);
        }
    }
}

/// CaptureWindow 截指定窗口，返回 (RGB 像素, width, height)。
fn capture_window(window_uuid: &str) -> Result<(Vec<u8>, u32, u32), String> {
    let conn = Connection::session().map_err(|e| e.to_string())?;
    let proxy = Proxy::new(
        &conn,
        SCREENSHOT2_DEST,
        SCREENSHOT2_PATH,
        SCREENSHOT2_IFACE,
    )
    .map_err(|e| e.to_string())?;

    // pipe：读端留给自己读像素，写端交给 KWin 写像素。
    let mut fds = [0 as libc::c_int; 2];
    let res = unsafe { libc::pipe2(fds.as_mut_ptr(), 0) };
    if res != 0 {
        return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
    }
    let read_fd = unsafe { StdOwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { StdOwnedFd::from_raw_fd(fds[1]) };

    // CaptureWindow(sa{sv}h)：(窗口 UUID, options 空字典, pipe 写端 FD)。
    let options: std::collections::HashMap<&str, zbus::zvariant::Value> =
        std::collections::HashMap::new();
    let fd_arg = OwnedFd::from(write_fd);
    let reply: std::collections::HashMap<String, OwnedValue> = proxy
        .call(METHOD_WINDOW, &(window_uuid, options, fd_arg))
        .map_err(|e| format!("CaptureWindow call failed: {e}"))?;

    // 元数据解析（width/height）。
    let width = meta_u32(&reply, &["width", "Width"]).unwrap_or(0);
    let height = meta_u32(&reply, &["height", "Height"]).unwrap_or(0);

    // 读像素：写到 EOF（KWin 写完像素关闭写端）。
    let mut file = std::fs::File::from(read_fd);
    use std::io::Read;
    let mut pixels = Vec::new();
    file.read_to_end(&mut pixels)
        .map_err(|e| format!("read pixels failed: {e}"))?;

    eprintln!(
        "debug: meta width={width} height={height} pixels_len={} first_16={:02x?}",
        pixels.len(),
        &pixels[..pixels.len().min(16)]
    );

    // BGRA → RGB。
    let mut rgb = Vec::with_capacity(pixels.len() / 4 * 3);
    for chunk in pixels.chunks_exact(4) {
        rgb.push(chunk[2]); // R
        rgb.push(chunk[1]); // G
        rgb.push(chunk[0]); // B
    }
    Ok((rgb, width, height))
}

fn meta_u32(meta: &std::collections::HashMap<String, OwnedValue>, keys: &[&str]) -> Option<u32> {
    for key in keys {
        if let Some(v) = meta.get(*key) {
            // downcast_ref 返回 Result<T>（T 为 Copy 时是值，不是引用；
            // 同 screenshot_dbus.rs 的 meta_u32 注释）。
            if let Ok(n) = v.downcast_ref::<u32>() {
                return Some(n);
            }
            if let Ok(n) = v.downcast_ref::<i32>() {
                return Some(n as u32);
            }
        }
    }
    None
}

fn save_ppm(path: &str, rgb: &[u8], w: u32, h: u32) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{} {}\n255\n", w, h)?;
    f.write_all(rgb)?;
    Ok(())
}
