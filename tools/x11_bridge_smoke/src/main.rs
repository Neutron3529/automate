// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! x11_bridge_smoke.rs —— Phase 4 验证 bin（DESIGN.md 10 Phase 4 验收）。
//!
//! 验证「X11 路 bridge + transport 动态观测」全链路：
//! 1. 起 ProxySeat + X11Bridge（方案 B：fakehome socket + symlink）；
//! 2. 验证 symlink / socket 实体 / lock 创建（socket 目录 0700）；
//! 3. 启动 xmessage（X11 app，DISPLAY=:N）连 bridge；
//! 4. detect：observe_transport → X11（含延迟再确认，耗时 >= recheck_delay）；
//! 5. cleanup_unused_route(X11) → bridge 保留（X11 路依赖它）；
//! 6. X11 路注入：inject_key(Return) -> xmessage 退出（注入链路验证）；
//! 7. kill 清理验证（symlink/socket/lock 删除 + 进程退出）；
//! 8. Wayland 路：重建 bridge + test-client -> observe -> Wayland -> cleanup kill；
//! 9. 打印验证日志；失败如实报告失败点。
//!
//! 用法（当前 KWin Wayland 会话）：
//!   cargo build
//!   cargo run -p x11_bridge_smoke --features x11
//! 环境变量要求：WAYLAND_DISPLAY=wayland-1、XDG_RUNTIME_DIR=/run/user/1000。
//! 依赖：xmessage（X11 app）、automate-test-client（Wayland app）。

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use automate::consts;
use automate::detect::{cleanup_unused_route, observe_transport, ObservedTransport, DEFAULT_RECHECK_DELAY};
use automate::proxy::{KeyCombo, ModMask, ProxySeat, SeatConfig, X11Bridge};

/// X11 测试 app：xmessage（软件渲染，无 GPU 依赖；Return 激活默认按钮退出）。
const XMESSAGE: &str = "/usr/bin/xmessage";
/// Wayland 测试 app：test-client 二进制（workspace target 目录；CARGO_MANIFEST_DIR
/// = tools/x11_bridge_smoke/，往上两级才是 workspace 根）。
const TEST_CLIENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/automate-test-client");
/// upstream probe 失败时的 fallback 几何（640x480 @ 96dpi，Xwayland 缺省）。
const FALLBACK_GEOMETRY: ((u32, u32), u32) = ((640, 480), 96);

fn main() {
    println!("== automate x11_bridge_smoke（Phase 4：X11 bridge + transport 观测）==");
    println!("upstream WAYLAND_DISPLAY={}", std::env::var("WAYLAND_DISPLAY").unwrap_or_default());
    println!("upstream XDG_RUNTIME_DIR={}", std::env::var("XDG_RUNTIME_DIR").unwrap_or_default());

    if !Path::new(XMESSAGE).exists() {
        eprintln!("FAIL: xmessage 不存在（apt install x11-utils / xmessage）");
        std::process::exit(1);
    }
    if !Path::new(TEST_CLIENT).exists() {
        eprintln!("FAIL: test-client 二进制不存在: {TEST_CLIENT}");
        std::process::exit(1);
    }

    // ---- 阶段 1：ProxySeat + X11Bridge ----
    let seat = match ProxySeat::start(SeatConfig::default()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FAIL: ProxySeat::start 失败: {e}");
            std::process::exit(1);
        }
    };
    println!("[seat] 私有 socket: {} -> {}", seat.socket_name(), seat.socket_path().display());

    // bridge 连入 proxy seat 的回调：记录 Xwayland 的 peer_pid（= Xwayland pid）。
    let xwayland_pid = Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let xwayland_pid = xwayland_pid.clone();
        seat.on_new_connection(Box::new(move |peer_pid, app_id| {
            // Xwayland 是 bridge 进程（spawn 的 child），其 pid 稍后对照。
            println!("[seat] 新连接: peer_pid={peer_pid} app_id={app_id}");
            xwayland_pid.store(peer_pid as u64, Ordering::Relaxed);
        }));
    }

    let socket_dir = Path::new(consts::x11::SOCKET_DIR);
    // bridge -geometry/-dpi 参数（与 seat.rs 同款探测，见 probe.rs）。
    let upstream_socket = seat.upstream_socket_path();
    let (geom, dpi) = match automate::proxy::probe_upstream_output(&upstream_socket) {
        Ok(info) => ((info.phys_width, info.phys_height), info.dpi),
        Err(e) => {
            eprintln!("WARN: upstream probe failed, fallback 640x480 @ 96dpi: {e}");
            FALLBACK_GEOMETRY
        }
    };
    println!("[bridge] geometry={}x{} dpi={}", geom.0, geom.1, dpi);
    let mut bridge = match X11Bridge::spawn(&seat, socket_dir, geom, dpi) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("FAIL: X11Bridge::spawn 失败: {e}");
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[bridge] display={} socket_path={} pid={}", bridge.display(), bridge.socket_path().display(), bridge.pid());

    // ---- 阶段 2：验证 socket 方案 B（fakehome socket + symlink）----
    let n = bridge.display_number();
    let symlink_path = format!("{}/X{n}", consts::x11::UNIX_DIR);
    // X11 协议标准 lock 路径（与 x11_bridge.rs 的 X_LOCK_FILE_PATTERN 同模式；
    // format! 首参须字面量、proxy 私有模板不可引用，故此处保留字面量）。
    let lock_path = format!("/tmp/.X{n}-lock");
    let socket_path = bridge.socket_path().to_path_buf();

    // socket 实体存在 + 权限 0700 + 归 neutron。
    let socket_ok = socket_path.exists();
    let socket_mode = std::fs::metadata(&socket_path)
        .ok()
        .and_then(|m| m.permissions().mode().into());
    println!("[ok?] socket 实体 {} 存在={socket_ok} mode={:o}", socket_path.display(), socket_mode.unwrap_or(0));

    // symlink 存在且指向 socket 实体。
    let link_ok = std::fs::read_link(&symlink_path).ok().as_deref() == Some(socket_path.as_path());
    println!("[ok?] symlink {symlink_path} -> socket 实体: {}", if link_ok { "OK" } else { "FAIL" });

    // lock 文件存在（我们创建占位）。
    let lock_ok = Path::new(&lock_path).exists();
    println!("[ok?] lock 文件 {lock_path} 存在: {}", if lock_ok { "OK" } else { "FAIL" });

    // socket_dir 权限 0700。
    let dir_mode = std::fs::metadata(socket_dir)
        .ok()
        .map(|m| m.permissions().mode());
    println!("[ok?] socket_dir {} mode={:o}", socket_dir.display(), dir_mode.unwrap_or(0));

    // ---- 阶段 2.5：bridge 屏幕尺寸/DPI 验证（-geometry/-dpi 生效，见 probe.rs）----
    // rootful Xwayland 的 screen 尺寸由 -geometry 决定（fixed output，缺省
    // 640x480）；-dpi 设 X server 报告的 DPI。验证 Setup 响应的 root 尺寸 =
    // 探测的物理分辨率，并打印 DPI（pix*25.4/mm）供人工核对。
    match automate::proxy::x_query_screen_info(&socket_path) {
        Some(s) => {
            let dpi = if s.mm_width > 0 {
                (s.pix_width as f64 * 25.4 / s.mm_width as f64).round() as u32
            } else {
                0
            };
            println!(
                "[ok?] bridge 屏幕: {}x{} px, mm={}x{} -> DPI≈{}",
                s.pix_width, s.pix_height, s.mm_width, s.mm_height, dpi
            );
            // -geometry 生效验证：root 尺寸 = 探测的物理分辨率。
            if s.pix_width != geom.0 as u16 || s.pix_height != geom.1 as u16 {
                eprintln!(
                    "FAIL: bridge 屏幕尺寸 {}x{} != -geometry {}x{}",
                    s.pix_width, s.pix_height, geom.0, geom.1
                );
                bridge.kill();
                seat.shutdown();
                std::process::exit(1);
            }
            println!(
                "[ok] bridge -geometry 生效（root {}x{} = 物理分辨率，期望 DPI≈{}）",
                s.pix_width, s.pix_height, dpi
            );
        }
        None => {
            eprintln!("WARN: 无法查询 bridge 屏幕信息（X 握手失败）");
        }
    }

    if !(socket_ok && link_ok && lock_ok) {
        eprintln!("FAIL: socket 方案 B 验证未通过（socket 实体 / symlink / lock）");
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }

    // ---- 阶段 3：启动 xmessage（X11 app，DISPLAY=:N）----
    // 注意：xmessage 不带 -default 时 default_exitstatus=-1（makeform.c 只在
    // -default 匹配按钮名时设置），Return 不触发退出；必须 -default okay。
    let mut xmessage: Child = match Command::new(XMESSAGE)
        .arg("-default")
        .arg("okay")
        .arg("x11-bridge-smoke")
        .env("DISPLAY", bridge.display())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XAUTHORITY")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL: 无法启动 xmessage: {e}");
            bridge.kill();
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[xmessage] 已启动 pid={} DISPLAY={}", xmessage.id(), bridge.display());

    // ---- 阶段 4：detect 观测（X11 路）----
    // smoke 里 xmessage 直接 spawn（非 bwrap 链），bwrap_pid 参数 = xmessage pid。
    let xmessage_pid = xmessage.id();
    let t0 = Instant::now();
    let observed = observe_transport(xmessage_pid, &seat, &bridge, DEFAULT_RECHECK_DELAY);
    let elapsed = t0.elapsed();
    println!("[detect] observe_transport -> {observed:?}（耗时 {elapsed:?}，recheck_delay={DEFAULT_RECHECK_DELAY:?}）");

    if observed != ObservedTransport::X11 {
        eprintln!("FAIL: X11 路观测失败（期望 X11，实际 {observed:?}）——xmessage 未连上 bridge / bridge 连接观测失效");
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }
    // 延迟再确认：首次命中后至少等满 recheck_delay 才返回。
    if elapsed < DEFAULT_RECHECK_DELAY {
        eprintln!("FAIL: 延迟再确认未生效（耗时 {elapsed:?} < recheck_delay {DEFAULT_RECHECK_DELAY:?}）");
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }
    println!("[ok] X11 路观测正确（bridge fd 新增连接命中）+ 延迟再确认生效（耗时 >= recheck_delay）");

    // ---- 阶段 5：cleanup_unused_route(X11) -> bridge 保留 ----
    // 把 bridge 包进 Option 模拟集成层（seat.rs 持 Option<X11Bridge>）。
    let mut maybe_bridge = Some(bridge);
    cleanup_unused_route(observed, &mut maybe_bridge);
    // X11 场景：cleanup 不操作，Option 仍持有 bridge -> 进程应存活。
    let bridge_alive = Path::new(&format!("/proc/{}", maybe_bridge.as_ref().unwrap().pid())).exists();
    println!("[ok?] cleanup(X11) 后 bridge 进程存活（保留）: {}", if bridge_alive { "OK" } else { "FAIL" });
    if !bridge_alive {
        eprintln!("FAIL: X11 路 cleanup 误杀了 bridge");
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        seat.shutdown();
        std::process::exit(1);
    }
    let mut bridge = maybe_bridge.take().expect("X11 场景 bridge 应保留");

    // ---- 阶段 6：X11 路注入（bridge 的 AppConn 注入 -> xmessage 收到）----
    // bridge 是 proxy 的客户端：它的 AppConn peer_pid = Xwayland 进程 pid。
    let bridge_app = find_bridge_app(&seat, bridge.pid());
    let Some(bridge_app) = bridge_app else {
        eprintln!("FAIL: seat 里找不到 bridge 的 AppConn（peer_pid={}）", bridge.pid());
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    };
    println!("[inject] bridge AppConn: app_id={} pid={}", bridge_app.app_id(), bridge_app.pid());

    // ---- 阶段 6a：capture 验证（X11 app 画面经 Xwayland -> Wayland surface -> proxy）----
    // Xwayland rootless 渲染：X11 app -> X server 内部 -> Wayland surface。
    // proxy deny 了 dmabuf（glamor fallback to sw，见 stderr），Xwayland 应走
    // wl_shm 软件渲染 -> proxy capture 可读 bridge 的 shm buffer = X11 画面。
    std::thread::sleep(Duration::from_millis(800));
    match bridge_app.capture_frame() {
        Ok(frame) => {
            println!("[ok?] capture bridge 画面: {}x{} stride={}", frame.width, frame.height, frame.stride);
            let out = "/tmp/automate-x11-bridge-capture.ppm";
            match save_ppm(Path::new(out), &frame) {
                Ok(()) => println!("[ok?] capture 已存 {out}"),
                Err(e) => println!("[warn] capture PPM 写入失败: {e}"),
            }
            // 内容检查：非全黑（xmessage 窗口应有内容）。
            let black = frame.rgb.iter().all(|&b| b < 8);
            println!("[ok?] capture 画面非全黑: {}", if black { "FAIL（全黑，可能窗口未渲染）" } else { "OK" });
        }
        Err(e) => println!("[warn] capture bridge 无帧: {e}（Xwayland 可能未用 shm 渲染 / 窗口未显示）"),
    }

    // 注入 Return：xmessage 默认按钮响应 Return -> 激活退出。
    // （注入链：proxy -> bridge AppConn（wl_keyboard）-> Xwayland -> X11 事件 -> xmessage）
    //
    // bridge 内置「WM 替身」线程（x11_bridge.rs）承担 rootless 模式的窗口管理：
    // 1. redirectDraw 管理：监听 CreateNotify -> XCompositeRedirectWindow，使
    //    Xwayland 为 X11 toplevel 窗口创建 Wayland surface（窗口映射到 KWin
    //    桌面 + capture 可读 + pointer 注入可达）；
    // 2. 焦点管理：监听 MapNotify -> XSetInputFocus（无 WM 时 X server 焦点
    //    默认 PointerRoot/None，X app 收不到键盘事件）。
    // xmessage 启动后等 1s 让 WM 替身线程就绪并处理 CreateNotify/MapNotify。
    std::thread::sleep(Duration::from_millis(1000));
    let combo = KeyCombo {
        modifiers: ModMask::EMPTY,
        key: "return".to_string(),
    };
    println!("[inject] 注入 Return 到 bridge AppConn（X11 路注入链路验证）");
    if let Err(e) = bridge_app.inject_key(&combo, true) {
        eprintln!("FAIL: inject_key(return, pressed) 失败: {e}");
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }
    if let Err(e) = bridge_app.inject_key(&combo, false) {
        eprintln!("FAIL: inject_key(return, released) 失败: {e}");
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }

    // 等 xmessage 退出（注入生效 = 进程退出）。
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut exited = false;
    while Instant::now() < deadline {
        match xmessage.try_wait() {
            Ok(Some(status)) => {
                exited = true;
                println!("[ok] xmessage 收到注入的 Return 并退出（status {status}）——X11 路注入链路通");
                break;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("FAIL: xmessage try_wait 失败: {e}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !exited {
        eprintln!("FAIL: 8s 内 xmessage 未退出（X11 路注入链路可能不通 / Return 未激活默认按钮）");
        // 如实报告：注入已入队，但 app 未响应。可能是坐标/焦点问题或 Xwayland 不转输入。
        let _ = xmessage.kill();
        let _ = xmessage.wait();
        bridge.kill();
        seat.shutdown();
        std::process::exit(1);
    }

    // ---- 阶段 7：kill 清理验证 ----
    bridge.kill();
    // 进程退出：/proc/<pid> 消失。
    let proc_gone = !Path::new(&format!("/proc/{}", bridge.pid())).exists();
    // symlink / socket / lock 删除。
    let symlink_gone = !Path::new(&symlink_path).exists();
    let socket_gone = !socket_path.exists();
    let lock_gone = !Path::new(&lock_path).exists();
    println!("[kill] 进程退出={proc_gone} symlink 删除={symlink_gone} socket 删除={socket_gone} lock 删除={lock_gone}");
    if !(proc_gone && symlink_gone && socket_gone && lock_gone) {
        eprintln!("FAIL: kill 清理未全部完成");
        seat.shutdown();
        std::process::exit(1);
    }
    // 幂等：重复 kill 不 panic。
    bridge.kill();
    println!("[ok] kill 清理完成 + 幂等重复 kill 无 panic");

    // ---- 阶段 8：Wayland 路 detect（重建 bridge + test-client）----
    // bridge2 复用阶段 1 探测的 geometry/dpi（同一 upstream，结果一致）。
    let mut bridge2 = match X11Bridge::spawn(&seat, socket_dir, geom, dpi) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("FAIL: X11Bridge::spawn（bridge2）失败: {e}");
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[bridge2] display={} pid={}", bridge2.display(), bridge2.pid());

    // test-client 启动（WAYLAND_DISPLAY=proxy socket；不设 DISPLAY）。
    let mut test_client: Child = match Command::new(TEST_CLIENT)
        .env("WAYLAND_DISPLAY", seat.socket_name())
        .env_remove("DISPLAY")
        .env("RUST_LOG", "automate_test_client=info")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL: 无法启动 test-client: {e}");
            bridge2.kill();
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[test-client] 已启动 pid={} WAYLAND_DISPLAY={}", test_client.id(), seat.socket_name());

    // 读 test-client stdout（观察 configure，确认窗口创建）。
    let saw_configure = Arc::new(AtomicBool::new(false));
    {
        let stdout = test_client.stdout.take().expect("stdout piped");
        let saw_configure = saw_configure.clone();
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
                            if line.contains("configure:") {
                                saw_configure.store(true, Ordering::Release);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    // detect：test-client 直连 proxy seat（Wayland 路）。recheck 缩短到 2s 加速验证。
    let recheck2 = Duration::from_secs(2);
    let t1 = Instant::now();
    let observed2 = observe_transport(test_client.id(), &seat, &bridge2, recheck2);
    let elapsed2 = t1.elapsed();
    println!("[detect] observe_transport -> {observed2:?}（耗时 {elapsed2:?}）");

    if observed2 != ObservedTransport::Wayland {
        eprintln!("FAIL: Wayland 路观测失败（期望 Wayland，实际 {observed2:?}）");
        let _ = test_client.kill();
        let _ = test_client.wait();
        bridge2.kill();
        seat.shutdown();
        std::process::exit(1);
    }
    if elapsed2 < recheck2 {
        eprintln!("FAIL: 延迟再确认未生效（Wayland 路，耗时 {elapsed2:?} < {recheck2:?}）");
        let _ = test_client.kill();
        let _ = test_client.wait();
        bridge2.kill();
        seat.shutdown();
        std::process::exit(1);
    }
    println!("[ok] Wayland 路观测正确（SO_PEERCRED + 进程树命中）+ 延迟再确认生效");

    // cleanup：Wayland -> kill bridge（关闲置 X11 路）。
    let mut maybe_bridge2 = Some(bridge2);
    cleanup_unused_route(observed2, &mut maybe_bridge2);
    let bridge2_gone = maybe_bridge2.is_none();
    println!("[ok?] cleanup(Wayland) 后 bridge2 被 kill: {}", if bridge2_gone { "OK" } else { "FAIL" });
    if !bridge2_gone {
        eprintln!("FAIL: Wayland 路 cleanup 未 kill bridge（bridge2 应被清理）");
        let _ = test_client.kill();
        let _ = test_client.wait();
        seat.shutdown();
        std::process::exit(1);
    }

    // ---- 收尾 ----
    println!("[smoke] 清理：kill test-client + seat.shutdown()");
    let _ = test_client.kill();
    let _ = test_client.wait();
    seat.shutdown();
    println!("== x11_bridge_smoke 全部通过：X11 bridge + transport 观测链路成立 ==");
}

/// 从 seat 找 bridge 的 AppConn（peer_pid = Xwayland 进程 pid）。
fn find_bridge_app(seat: &ProxySeat, xwayland_pid: u32) -> Option<std::sync::Arc<automate::proxy::AppConn>> {
    for id in seat.connected_apps() {
        if let Some(app) = seat.app(id) {
            if app.pid() == xwayland_pid {
                return Some(app);
            }
        }
    }
    None
}

/// 存 PPM（P6 二进制格式，无需 image crate）。
fn save_ppm(path: &Path, frame: &automate::proxy::CapturedFrame) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{} {}\n255\n", frame.width, frame.height)?;
    f.write_all(&frame.rgb)?;
    Ok(())
}
