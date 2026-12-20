// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! proxy_smoke.rs —— Phase 2 止损验证 bin（DESIGN.md 10 Phase 2 验收）。
//!
//! 验证「MITM 代理机制在 KWin 上是否成立」：
//! 1. 启动 ProxySeat（私有 socket，动态 socket 名，upstream = 当前 KWin）；
//! 2. 启动 test-client（WAYLAND_DISPLAY=<proxy socket>，继承其他 env）；
//! 3. 等 test-client 连入 proxy（on_new_connection 触发，拿 SO_PEERCRED pid）；
//! 4. 验证转发：test-client 的 xdg surface 映射到真实 KWin（收到 configure
//!    = 窗口在 KWin 桌面创建成功）；
//! 5. 注入一次 click（inject_click 到窗口中心）→ test-client 收到（其内部
//!    逻辑点击变色，stdout 打印 CLICK 日志）；
//! 6. （可选）capture 帧（wl_shm 读像素，存 PPM）；
//! 7. 打印验证日志；失败如实报告失败点。
//!
//! 用法（当前 KWin Wayland 会话）：
//!   cargo build -p test-client
//!   cargo run -p proxy_smoke
//! 环境变量要求：WAYLAND_DISPLAY=wayland-1、XDG_RUNTIME_DIR=/run/user/1000。

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use automate::proxy::{AppConn, CapturedFrame, KeyCombo, ModMask, ProxySeat, SeatConfig, Transport};

/// test-client 二进制路径（workspace target 目录）。
fn test_client_path() -> String {
    // CARGO_MANIFEST_DIR = tools/proxy_smoke/，往上两级才是 workspace 根（target/ 在根下）。
    format!(
        "{}/../../target/debug/automate-test-client",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// test-client 点击按钮码（Linux input 码 BTN_LEFT）。
const BTN_LEFT: u32 = 0x110;

fn main() {
    println!("== automate proxy_smoke（Phase 2 止损验证）==");
    println!("upstream WAYLAND_DISPLAY={}", std::env::var("WAYLAND_DISPLAY").unwrap_or_default());
    println!("upstream XDG_RUNTIME_DIR={}", std::env::var("XDG_RUNTIME_DIR").unwrap_or_default());

    let path = test_client_path();
    if !Path::new(&path).exists() {
        eprintln!("FAIL: test-client 二进制不存在: {path}（先 cargo build -p test-client）");
        std::process::exit(1);
    }

    // 1. 启动 ProxySeat（私有 socket，动态名）。
    let seat = match ProxySeat::start(SeatConfig::default()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FAIL: ProxySeat::start 失败: {e}");
            std::process::exit(1);
        }
    };
    println!("[seat] 私有 socket: {} -> {}", seat.socket_name(), seat.socket_path().display());

    // 2. 连接回调：记录 peer_pid + app_id（验证 SO_PEERCRED）。
    let connected = Arc::new(AtomicBool::new(false));
    let connected_pid = Arc::new(AtomicU64::new(0));
    {
        let connected = connected.clone();
        let connected_pid = connected_pid.clone();
        seat.on_new_connection(Box::new(move |peer_pid, app_id| {
            println!("[seat] 新连接: peer_pid={peer_pid} app_id={app_id}");
            connected_pid.store(peer_pid as u64, Ordering::Relaxed);
            connected.store(true, Ordering::Release);
        }));
    }

    // 3. 启动 test-client（WAYLAND_DISPLAY 指向 proxy socket，继承其他 env）。
    let mut child: Child = match Command::new(&path)
        .env("WAYLAND_DISPLAY", seat.socket_name())
        .env("RUST_LOG", "automate_test_client=info")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL: 无法启动 test-client: {e}");
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[smoke] test-client 已启动 pid={}", child.id());

    // 后台线程读 test-client stdout，转发打印 + 关键字标记。
    let saw_configure = Arc::new(AtomicBool::new(false));
    let saw_click = Arc::new(AtomicBool::new(false));
    let saw_key_press = Arc::new(AtomicBool::new(false));
    let saw_key_z = Arc::new(AtomicBool::new(false));
    let configure_size = Arc::new(Mutex::new(None::<(u32, u32)>));
    {
        let stdout = child.stdout.take().expect("stdout piped");
        let saw_configure = saw_configure.clone();
        let saw_click = saw_click.clone();
        let saw_key_press = saw_key_press.clone();
        let saw_key_z = saw_key_z.clone();
        let configure_size = configure_size.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = String::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        while let Some(pos) = buf.find('\n') {
                            let line: String = buf[..pos].trim().to_string();
                            buf.drain(..=pos);
                            if line.is_empty() {
                                continue;
                            }
                            println!("[test-client] {line}");
                            if line.contains("configure:") {
                                // 解析尺寸（"configure: 480x320"）。
                                if let Some((w, h)) = parse_size(&line) {
                                    *configure_size.lock().unwrap() = Some((w, h));
                                }
                                saw_configure.store(true, Ordering::Release);
                            }
                            if line.contains("CLICK button=") {
                                saw_click.store(true, Ordering::Release);
                            }
                            if line.contains("KEY press raw=") {
                                saw_key_press.store(true, Ordering::Release);
                            }
                            // z 键回归验证：utf8=Some("z") 证明字符正确
                            // （z 的 evdev=44；线性映射 bug 会算成 55=KPASTERISK，
                            // 那时 utf8 会是 "*"）。
                            if line.contains("utf8=Some(\"z\")") {
                                saw_key_z.store(true, Ordering::Release);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let rest = buf.trim().to_string();
            if !rest.is_empty() {
                println!("[test-client] {rest}");
            }
        });
    }

    // 4. 等 test-client 连入 proxy（on_new_connection 触发）。
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if connected.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() > deadline {
            eprintln!("FAIL: test-client 10s 内未连入 proxy seat");
            let _ = child.kill();
            let _ = child.wait(); // 回收子进程，避免 zombie 残留
            seat.shutdown();
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("[ok] test-client 已连入 proxy seat（SO_PEERCRED pid={}", connected_pid.load(Ordering::Relaxed));
    println!("[ok] connected_apps={:?}", seat.connected_apps());

    // 拿 AppConn 句柄（最新连接）。
    let app = seat_app(&seat);
    let Some(app) = app else {
        eprintln!("FAIL: seat 里没有已连接的 AppConn");
        let _ = child.kill();
        let _ = child.wait(); // 回收子进程，避免 zombie 残留
        seat.shutdown();
        std::process::exit(1);
    };
    println!("[ok] AppConn: app_id={} pid={} transport={:?}", app.app_id(), app.pid(), app.transport());
    assert_eq!(app.transport(), Transport::NativeWayland);

    // 5. 等 KWin 回应 configure（窗口在 KWin 桌面创建成功）。
    let deadline = Instant::now() + Duration::from_secs(15);
    while !saw_configure.load(Ordering::Acquire) {
        if Instant::now() > deadline {
            eprintln!("FAIL: 15s 内未收到 xdg configure（KWin 未创建窗口 / 转发链路断）");
            let _ = child.kill();
            let _ = child.wait(); // 回收子进程，避免 zombie 残留
            seat.shutdown();
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let size = configure_size.lock().unwrap();
    let (w, h) = size.unwrap_or((480, 320));
    drop(size);
    println!("[ok] KWin 已回应 configure（窗口出现在 KWin 桌面），尺寸 {w}x{h}");

    // 6. 注入一次 click（surface-local 中心点）。
    let cx = (w / 2) as f64;
    let cy = (h / 2) as f64;
    println!("[smoke] 注入 click: ({cx}, {cy}) button={BTN_LEFT:#x} count=1");
    match app.inject_click(cx, cy, BTN_LEFT, 1) {
        Ok(()) => println!("[ok] inject_click 已入队"),
        Err(e) => {
            eprintln!("FAIL: inject_click 失败: {e}");
            let _ = child.kill();
            let _ = child.wait(); // 回收子进程，避免 zombie 残留
            seat.shutdown();
            std::process::exit(1);
        }
    }

    // 等 test-client 收到点击（stdout 出现 CLICK 日志）。
    let deadline = Instant::now() + Duration::from_secs(10);
    while !saw_click.load(Ordering::Acquire) {
        if Instant::now() > deadline {
            eprintln!("FAIL: 10s 内 test-client 未收到注入的 click（注入链路断 / app 未 bind 输入）");
            let _ = child.kill();
            let _ = child.wait(); // 回收子进程，避免 zombie 残留
            seat.shutdown();
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("[ok] test-client 收到注入的 click（点击变色逻辑已触发）");

    // 6.5 注入按键验证（Phase 3 注入完善 + Phase 2 bug 回归）：
    // z 键是非连续字母（evdev 44；旧线性映射 30+(ch-'a') 会算成 55=KPASTERISK，
    // 录 z 回放打 *）。test-client 收到后打印 "KEY press raw=44 utf8=Some("z")"，
    // utf8=Some("z") 直接证明注入字符正确。
    let combo = KeyCombo {
        modifiers: ModMask::EMPTY,
        key: "z".to_string(),
    };
    println!("[smoke] 注入按键: key=z（evdev 44，非连续字母映射回归）");
    if let Err(e) = app.inject_key(&combo, true) {
        eprintln!("FAIL: inject_key(z, pressed) 失败: {e}");
        let _ = child.kill();
        let _ = child.wait();
        seat.shutdown();
        std::process::exit(1);
    }
    if let Err(e) = app.inject_key(&combo, false) {
        eprintln!("FAIL: inject_key(z, released) 失败: {e}");
        let _ = child.kill();
        let _ = child.wait();
        seat.shutdown();
        std::process::exit(1);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_key_z.load(Ordering::Acquire) {
        if Instant::now() > deadline {
            eprintln!("FAIL: 5s 内 test-client 未收到正确的 z 键注入（utf8=Some(\"z\") 未出现）");
            let _ = child.kill();
            let _ = child.wait();
            seat.shutdown();
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("[ok] test-client 收到正确的 z 键注入（非连续字母映射回归通过）");

    // 7. （可选）capture 帧：等渲染后抓一帧，存 PPM。
    std::thread::sleep(Duration::from_millis(500));
    match app.capture_frame() {
        Ok(frame) => {
            println!("[ok] capture 帧: {}x{} stride={}", frame.width, frame.height, frame.stride);
            let out = "/tmp/automate-smoke-capture.ppm";
            match save_ppm(Path::new(out), &frame) {
                Ok(()) => println!("[ok] capture 已存 {out}"),
                Err(e) => println!("[warn] capture PPM 写入失败: {e}"),
            }
        }
        Err(e) => println!("[warn] capture 无帧（app 可能未用 shm 渲染）: {e}"),
    }

    // 8. 清理 + 总结。
    println!("[smoke] 清理：kill test-client + seat.shutdown()");
    let _ = child.kill();
    let _ = child.wait();
    seat.shutdown();
    println!("== proxy_smoke 全部通过：MITM 代理机制在 KWin 上成立 ==");
}

/// 从 seat 拿最新连接的 AppConn 句柄。
fn seat_app(seat: &ProxySeat) -> Option<Arc<AppConn>> {
    // ProxySeat::app 是 DESIGN.md 3.1 connected_apps 的补充扩展（按 id 取句柄，
    // 集成层 seat.rs 同样需要）。
    seat.app(seat.connected_apps().last().copied()?)
}

/// 解析 "configure: 480x320" 中的尺寸。
fn parse_size(line: &str) -> Option<(u32, u32)> {
    let after = line.split("configure:").nth(1)?.trim();
    let (w, h) = after.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// 存 PPM（P6 二进制格式，无需 image crate）。
fn save_ppm(path: &Path, frame: &CapturedFrame) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{} {}\n255\n", frame.width, frame.height)?;
    f.write_all(&frame.rgb)?;
    Ok(())
}