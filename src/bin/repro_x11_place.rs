//! repro_x11_place.rs —— 临时诊断 bin：复现 bridge Xwayland 上 X11 客户窗口
//! 不放置/不最大化问题（主人反馈 PvZ 只显示左上角一块 ~740x745，其余黑）。
//!
//! 流程：起 ProxySeat + X11Bridge（rootful -geometry/-dpi，同 x11_bridge_smoke
//! 阶段 1-3），启动 xmessage（DISPLAY=:N），保持运行 REPRO_WAIT 秒（默认 20），
//! 期间外部用查询脚本查窗口几何 + spectacle 截图；结束后清理退出。
//!
//! 用法：
//!   cargo run --bin repro_x11_place
//!   REPRO_WAIT=30 cargo run --bin repro_x11_place   # 等待时长

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use automate::consts;
use automate::proxy::{probe_upstream_output, ProxySeat, SeatConfig, X11Bridge};

fn main() {
    println!("== repro_x11_place: bridge Xwayland X11 客户窗口放置复现 ==");
    println!("upstream WAYLAND_DISPLAY={}", std::env::var("WAYLAND_DISPLAY").unwrap_or_default());

    let seat = match ProxySeat::start(SeatConfig::default()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FAIL: ProxySeat::start: {e}");
            std::process::exit(1);
        }
    };
    println!("[seat] socket_name={} socket_path={}", seat.socket_name(), seat.socket_path().display());

    // bridge -geometry/-dpi 探测（同 seat.rs / x11_bridge_smoke）。
    // 实验开关：AUTOMATE_REPRO_GEOM=AxB / AUTOMATE_REPRO_DPI=N 覆盖探测值
    //（诊断不同参数下 KWin surface 行为用；默认走探测值）。
    let upstream_socket = seat.upstream_socket_path();
    let (geom, dpi) = match probe_upstream_output(&upstream_socket) {
        Ok(info) => ((info.phys_width, info.phys_height), info.dpi),
        Err(e) => {
            eprintln!("WARN: probe upstream failed, fallback 640x480@96: {e}");
            ((640, 480), 96)
        }
    };
    let (geom, dpi) = if let Ok(g) = std::env::var("AUTOMATE_REPRO_GEOM") {
        let mut parts = g.split('x');
        let (Some(w), Some(h)) = (parts.next(), parts.next()) else {
            eprintln!("FAIL: AUTOMATE_REPRO_GEOM 格式应为 WxH: {g}");
            std::process::exit(1);
        };
        let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>()) else {
            eprintln!("FAIL: AUTOMATE_REPRO_GEOM 解析失败: {g}");
            std::process::exit(1);
        };
        println!("[repro] geometry 覆盖: {w}x{h}（探测值 {}x{}）", geom.0, geom.1);
        ((w, h), dpi)
    } else {
        (geom, dpi)
    };
    let dpi = std::env::var("AUTOMATE_REPRO_DPI")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(dpi);
    println!("[bridge] geom={}x{} dpi={}", geom.0, geom.1, dpi);

    let mut bridge = match X11Bridge::spawn(&seat, Path::new(consts::X11_SOCKET_DIR), geom, dpi) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("FAIL: X11Bridge::spawn: {e}");
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[bridge] display={} socket={} pid={}", bridge.display(), bridge.socket_path().display(), bridge.pid());

    // 启动 X11 测试 app（默认 glxgears：无字体依赖、可 -geometry 指定窗口尺寸，
    // 模拟 PvZ 等应用请求固定尺寸的行为；REPRO_APP=xmessage 可切回 xmessage）。
    let app = std::env::var("REPRO_APP").unwrap_or_else(|_| "glxgears".to_string());
    let app_bin = if app == "xmessage" {
        "/usr/bin/xmessage"
    } else {
        "/usr/bin/glxgears"
    };
    let mut cmd = Command::new(app_bin);
    if app == "xmessage" {
        cmd.arg("-default").arg("okay").arg("repro-xmessage");
    } else {
        // REPRO_GEOM 可覆盖 glxgears 窗口尺寸（默认 800x600，模拟应用请求固定尺寸）。
        let geom = std::env::var("REPRO_GEOM").unwrap_or_else(|_| "800x600".to_string());
        cmd.arg("-geometry").arg(geom);
    }
    let mut xmessage: Child = match cmd
        .env("DISPLAY", bridge.display())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XAUTHORITY")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL: {app} spawn: {e}");
            bridge.kill();
            seat.shutdown();
            std::process::exit(1);
        }
    };
    println!("[{app}] pid={} DISPLAY={}", xmessage.id(), bridge.display());

    let wait: Duration = std::env::var("REPRO_WAIT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(20));
    println!("[repro] 保持运行 {wait:?}（期间外部查询几何/截图）");
    std::thread::sleep(wait);

    match xmessage.try_wait() {
        Ok(Some(st)) => println!("[{app}] 已退出: {st}"),
        Ok(None) => println!("[{app}] 仍在运行（窗口存在）"),
        Err(e) => println!("[{app}] try_wait err: {e}"),
    }
    let _ = xmessage.kill();
    let _ = xmessage.wait();
    bridge.kill();
    seat.shutdown();
    println!("== repro_x11_place 结束 ==");
}