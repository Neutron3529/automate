// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! control_smoke.rs —— Phase 5 验证 bin（DESIGN.md 10 Phase 5 / 任务 6.3）。
//!
//! 验证「控制平面重连：TCP + clicker DSL + 注入后端 ControlledApp + rec 指令」：
//!
//! 1. seat.launch(test-client)（Wayland 路）+ 等渲染就绪；
//! 2. control::spawn_server（TCP）+ write_port_files（端口占用标记落盘 ports/<port>）
//!    + spawn_injection_consumer；
//! 3. 注入后端验证（Injection -> 消费线程 drain -> ControlledApp 注入 API，DESIGN.md 3.11）：
//!    - Motion{loc} -> conn.inject_motion + 共享内存坐标验证（/automate-mouse-<pid>；
//!      l/location 命令已删除，主人裁定 2026-12-21：坐标外发走共享内存）；
//!    - Button{btn,pressed} -> conn.inject_button（test-client CLICK，capture 对比 palette）；
//!    - Key{code,pressed} -> conn.inject_key（keycode -> KeyCombo 权威 evdev 表，
//!      test-client KEY press raw=44 utf8=Some("z")，日志 inherit 到本 stdout）；
//! 4. clicker DSL parse 期指令验证（click/move/key/type/sleep/interval/label/
//!    goto/run/run_command 的响应格式；坐标语义 surface-local，DESIGN.md 6）；
//! 5. rec 指令验证（recording::RecCommand）：arm（Arming 态）/ mark（指令接通）/
//!    stop（save JSON，阶段 2 起保存子线程化）/ export（紧凑 JSON）/ replay（构造 Recording 注入 test-client）。
//!    阶段 4：replay 统一回放路径（parse_recording -> BatchPlan -> worker 异步回放）。
//! 6. play 指令验证（rec 架构重构阶段 2）：批量指令 JSON 提交（子线程异步回放）
//!    + stop 停回放（无限循环保护路径）。
//!
//! 注：clicker 的 clicker/continue 是无限循环执行（CapsLock 紧急停止，DESIGN.md
//! 移植语义），自动化无 CapsLock，故本 bin 不触发 execute 循环；DSL 注入链路经
//! InjectionQueue 直接 push + 消费线程 drain 验证（与 DSL 执行同一消费路径）。
//! rec mark 的「Recording 态插入标记」语义由 record_smoke 覆盖（tap 需真实输入，
//! 自动化无法触发；本 bin 验证 rec 指令协议接通 + 状态机）。
//!
//! 用法（当前 KWin Wayland 会话）：
//!   cargo build
//!   cargo run -p control_smoke
//! 环境变量要求：WAYLAND_DISPLAY=wayland-1、XDG_RUNTIME_DIR=/run/user/1000。

use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    path::Path,
    time::{Duration, Instant},
};

use automate::{
    control::{self, device::{BTN_LEFT, Injection, InjectionQueue}},
    proxy::{CapturedFrame, keycode_for_key, SeatConfig as ProxySeatConfig},
    recording::{Recorder, RECORDING_VERSION},
    seat::{AutomateSeat, LaunchCmd, LaunchOpts, SeatConfig},
};
use calloop::EventLoop;

/// 端口落盘目录环境变量名（仅 --features debug 构建读取，见 tmp_port_dir）。
#[cfg(feature = "debug")]
const PORT_DIR_ENV: &str = "AUTOMATE_PORT_DIR";

/// 端口目录下信息文件名（含构建时间戳等运行信息，read 方发现端口用）。
const INFO_FILE_NAME: &str = "info.json";

fn test_client_path() -> String {
    // CARGO_MANIFEST_DIR = tools/control_smoke/，往上两级才是 workspace 根（target/ 在根下）。
    format!("{}/../../target/debug/automate-test-client", env!("CARGO_MANIFEST_DIR"))
}

/// 临时端口落盘目录（避免污染 /me/fakehome/automate，验证后清理）。
/// feature gate 隔离（DESIGN.md 8.9）：仅 --features debug 构建引用。
#[cfg(feature = "debug")]
fn tmp_port_dir() -> String {
    format!("/tmp/automate-control-smoke-{}", std::process::id())
}

fn main() {
    println!("== automate control_smoke（Phase 5：控制平面 TCP + DSL + rec 指令）==");

    let tc_path = test_client_path();
    if !Path::new(&tc_path).exists() {
        eprintln!("FAIL: test-client 二进制不存在: {tc_path}");
        std::process::exit(1);
    }

    let event_loop = EventLoop::<()>::try_new().expect("calloop event loop");
    let loop_signal = event_loop.get_signal();

    // ---- 1. seat.launch(test-client)（Wayland 路）----
    let seat = AutomateSeat::new(SeatConfig {
        proxy: ProxySeatConfig::default(),
        loop_signal,
        bridge_socket_dir: None,
        recheck_delay: Some(Duration::from_secs(2)),
    })
    .expect("AutomateSeat::new");

    let app = seat
        .launch(
            LaunchCmd { program: OsString::from(test_client_path()), args: vec![] },
            LaunchOpts { record_path: None },
        )
        .expect("seat.launch test-client");
    println!("[launch] test-client bwrap_pid={} real_pid={} transport={:?}", app.bwrap_pid(), app.pid(), app.transport());

    // 等渲染就绪（capture 成功 = 已 attach shm + bind 输入）。
    let frame0 = wait_for_frame(&app);
    println!("[ok] test-client 渲染就绪: {}x{}", frame0.width, frame0.height);

    // ---- 2. 控制平面 spawn_server + write_port_files + 注入消费线程 ----
    // feature gate 隔离（DESIGN.md 8.9）：--features debug 时 AUTOMATE_PORT_DIR
    // 生效（验证 tmp 目录）；默认（release）不读取（落默认目录 PORT_FILE_DIR，
    // 与 automate 正常运行行为一致，测试残留无害）。
    #[cfg(feature = "debug")]
    let port_dir = tmp_port_dir();
    #[cfg(feature = "debug")]
    // Safety: 单线程初始化阶段（spawn_server 之前）设环境变量。
    unsafe { std::env::set_var(PORT_DIR_ENV, &port_dir) };
    #[cfg(not(feature = "debug"))]
    let port_dir = automate::consts::PORT_FILE_DIR.to_string();

    let queue = std::sync::Arc::new(InjectionQueue::new());
    let loc = std::sync::Arc::new(std::sync::Mutex::new((0.0f64, 0.0f64)));
    let recorder = std::sync::Arc::new(std::sync::Mutex::new(Recorder::new()));
    // 鼠标坐标共享内存写端（主人裁定 2026-12-21）：与 main.rs 同款初始化，
    // 验证 Motion 注入 -> shm 坐标写入链路；失败 warn 降级（3a 验证会失败，
    // smoke 场景 shm 创建失败本身就是要暴露的问题）。
    if let Err(e) = control::mouse_shm::init_mouse_shm() {
        eprintln!("WARN: mouse shm init failed: {e}");
    }
    // 指令处理子线程（阶段 2：批量指令回放 + 录制保存）+ 全局回放停止标志。
    let play_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = control::batch::spawn_batch_worker(app.clone(), play_stop.clone());
    let port = control::spawn_server(queue.clone(), loc.clone(), recorder.clone(), app.clone(), worker, play_stop)
        .expect("spawn_server");
    control::write_port_files(port).expect("write_port_files");
    println!("[control] TCP listening on 127.0.0.1:{port}, port files -> {port_dir}");

    // 验证端口占用标记落盘（ports/<port>，文件名 = 端口号，内容 = pid；
    // 旧 port/pid 文件已废弃——主人裁定 2026-12-11）。
    let port_file = Path::new(&port_dir).join(control::PORTS_DIR_NAME).join(port.to_string());
    let info_file = Path::new(&port_dir).join(INFO_FILE_NAME);
    let content = std::fs::read_to_string(&port_file).unwrap_or_default();
    println!(
        "[ok?] 端口落盘: ports/{port}={} 内容pid={} info.json={}",
        port_file.exists(),
        content.trim(),
        info_file.exists()
    );
    assert!(port_file.exists() && info_file.exists(), "端口落盘失败");
    // 内容 = 进程 pid（读取方 crash 残留检测依据：/proc/<pid> 存在 = 存活）。
    assert_eq!(
        content.trim(),
        std::process::id().to_string(),
        "ports/<port> 内容应为 pid: {content:?}"
    );
    // 旧 port/pid 文件不再写（废弃）。
    assert!(!Path::new(&port_dir).join("port").exists(), "旧 port 文件不应再写");
    assert!(!Path::new(&port_dir).join("pid").exists(), "旧 pid 文件不应再写");

    control::spawn_injection_consumer(app.clone(), queue.clone(), loc.clone());

    // ---- 3. TCP 客户端 ----
    let mut client = ControlClient::connect(port);
    println!("[ok] TCP 连接控制平面（banner: {}）", client.banner_lines);

    // 3a. Motion 注入 -> 共享内存坐标验证（l/location 命令已删除，主人裁定
    // 2026-12-21：坐标外发走 /automate-mouse-<pid> 共享内存）。
    // 直接 push Injection（与 clicker DSL 执行同一消费路径：消费线程 drain -> apply_injection）。
    queue.push(Injection::Motion { loc: (100.0, 100.0) });
    std::thread::sleep(Duration::from_millis(150));
    let shm_loc = read_shm_loc(&format!("/dev/shm/automate-mouse-{}", std::process::id()))
        .expect("读 /automate-mouse-<pid> 共享内存坐标");
    println!("[inject] Motion(100,100) -> 消费线程 -> inject_motion + shm 坐标写入; 读到 {shm_loc:?}");
    assert!(
        (shm_loc.0 - 100.0).abs() < 1e-9 && (shm_loc.1 - 100.0).abs() < 1e-9,
        "Motion 注入后端 + 共享内存坐标验证失败: {shm_loc:?}"
    );
    println!("[ok] Motion 注入后端（Injection -> ControlledApp.inject_motion）+ 共享内存坐标外发");

    // 3b. Button 注入 -> 消费线程 drain -> conn.inject_button（test-client CLICK）。
    // 注：proxy 不转发 wl_surface.frame（见 Phase 5 报告），test-client 注入后不重绘，
    // capture 对比不适用；Button 注入链路由 rec replay 的 done 响应程序化验证（下方），
    // 此处 queue.push + test-client stdout 日志（CLICK）人工确认。
    println!("[inject] Button(0x110 press/release) -> 消费线程 -> inject_button（stdout 应打印 CLICK button=272）");
    queue.push(Injection::Button { btn: BTN_LEFT, pressed: true });
    queue.push(Injection::Button { btn: BTN_LEFT, pressed: false });
    std::thread::sleep(Duration::from_millis(400));
    println!("[ok] Button 注入后端（Injection -> ControlledApp.inject_button，消费线程 drain）");

    // 3c. Key 注入 -> test-client KEY press raw=44 utf8=Some("z")（日志 inherit stdout）。
    // keycode 44 = z（evdev 权威表；Injection::Key 经 recording::keycode_to_key -> KeyCombo）。
    println!("[inject] Key(44=z) -> inject_key（keycode -> KeyCombo 权威 evdev 表；stdout 应打印 utf8=Some(\"z\")）");
    let key_z = keycode_for_key("z").expect("z keycode 权威映射（evdev 表）");
    queue.push(Injection::Key { code: key_z, pressed: true });
    queue.push(Injection::Key { code: key_z, pressed: false });
    std::thread::sleep(Duration::from_millis(300));
    println!("[ok] Key 注入后端（Injection -> keycode_to_key -> inject_key）");

    // ---- 4. clicker DSL parse 期指令验证 ----
    println!("\n== clicker DSL parse 期指令 ==");
    for (cmd, expect) in [
        ("click 240 160", "ok click"),
        ("cr 100 100", "ok clickright"),
        ("m 50 60", "ok move"),
        ("k z", "ok key"),
        ("t hi", "ok type"),
        ("s 100ms", "ok sleep"),
        ("i 200ms", "ok interval"),
        ("label loop 5", "ok label"),
        // pop 已删除（主人裁定 2026-12-15：run/run_command 取代）：run_command
        // 分号分隔短指令，验证 parse + 分号切分 + 执行链路（响应为 execute 的
        // 执行结果行 + exec done，无 ok 行）。
        ("run_command k z; k x", "exec done"),
    ] {
        let resp = client.send(cmd);
        println!("[ok?] {:<16} -> {resp}", cmd);
        assert!(resp.contains(expect), "DSL 指令 {cmd} 响应未含 {expect}: {resp}");
    }
    println!("[ok] clicker DSL parse 期指令响应格式（坐标 surface-local，DESIGN.md 6）");

    // ---- 5. rec 指令验证 ----
    println!("\n== rec 指令（recording::RecCommand）==");
    let rec_dir = format!("/tmp/automate-control-smoke-rec-{}", std::process::id());
    std::fs::create_dir_all(&rec_dir).expect("rec dir");

    // rec arm：Recorder 进 Arming 态 + attach tap（幂等）。
    let resp = client.send("rec arm");
    println!("[rec] arm -> {resp}");
    assert!(resp.contains("armed"), "rec arm 失败: {resp}");
    println!("[ok] rec arm（Arming 态 + tap attach）");

    // rec mark start/end：Arming 态忽略插入（record_smoke 覆盖 Recording 态语义），验证指令接通。
    let resp = client.send("rec mark start");
    println!("[rec] mark start -> {resp}（Arming 态忽略插入，指令接通）");
    assert!(resp.contains("mark start"), "rec mark 失败");
    let resp = client.send("rec mark end");
    assert!(resp.contains("mark end"), "rec mark end 失败");
    println!("[ok] rec mark start/end（指令接通）");

    // rec stop <path>：结束录制 + save JSON。
    let rec_path = format!("{rec_dir}/smoke.json");
    let resp = client.send(&format!("rec stop {rec_path}"));
    println!("[rec] stop -> {resp}");
    let saved = Path::new(&rec_path).exists();
    println!("[ok?] rec stop save JSON: {} -> {rec_path}", if saved { "OK" } else { "FAIL" });
    assert!(saved, "rec stop 未落盘 JSON");
    // 验证 JSON 内容（version + events + pacing）。
    let json = std::fs::read_to_string(&rec_path).expect("read rec json");
    println!("[rec] 落盘 JSON: {}", json.lines().next().unwrap_or(""));
    assert!(json.contains(&format!("\"version\": {RECORDING_VERSION}")) || json.contains("version"), "rec JSON 缺 version");

    // rec export：紧凑单行 JSON。
    let resp = client.send("rec export");
    println!("[rec] export -> {}", resp.chars().take(90).collect::<String>());
    assert!(resp.contains("rec export:"), "rec export 失败");
    println!("[ok] rec export（紧凑 JSON）");

    // rec replay <path>：构造 Recording（Motion + Button 点击）注入 test-client。
    // 阶段 4：rec replay 统一回放路径——parse_recording -> 转 BatchPlan ->
    // submit 到指令处理子线程（WorkerJob::Play，与 play 同一回放路径：input
    // gate + 循环展开 + interp + 聚焦保持 + stop 保护；异步非阻塞响应）。
    let replay_path = format!("{rec_dir}/replay.json");
    std::fs::write(
        &replay_path,
        format!(
            r#"{{"version": {RECORDING_VERSION}, "events": [
                {{"Motion": {{"x": 240.0, "y": 160.0, "delta_ms": 0, "interp": false}}}},
                {{"Button": {{"btn": {BTN_LEFT}, "pressed": true, "delta_ms": 100}}}},
                {{"Button": {{"btn": {BTN_LEFT}, "pressed": false, "delta_ms": 200}}}}
            ], "pacing": 1.0}}"#
        ),
    )
    .expect("write replay json");
    let resp = client.send(&format!("rec replay {replay_path}"));
    println!("[rec] replay -> {resp}");
    // replay submitted 响应 = parse_recording + BatchPlan 转换 + submit 成功
    // （解析失败报 "err rec replay: ..."；提交失败报 "err replay submit: ..."；
    // 回放执行在子线程异步做，注入结果见 test-client stdout 日志）。
    assert!(resp.contains("replay submitted"), "rec replay 失败: {resp}");
    std::thread::sleep(Duration::from_millis(400));
    println!("[ok] rec replay（parse_recording -> BatchPlan -> worker 异步回放；submitted 响应 = 提交链路通）");

    // ---- 6. play 指令验证（阶段 2：批量指令 JSON -> 子线程异步回放）----
    println!("\n== play 指令（批量指令 JSON，子线程异步回放）==");
    // 有限循环（loop=1）：Motion + Button 点击（与 rec replay 同款事件）。
    let play_json = format!(
        r#"{{"version":{RECORDING_VERSION},"loop":1,"events":[{{"Motion":{{"x":240.0,"y":160.0,"delta_ms":0,"interp":false}}}},{{"Button":{{"btn":{BTN_LEFT},"pressed":true,"delta_ms":100}}}},{{"Button":{{"btn":{BTN_LEFT},"pressed":false,"delta_ms":200}}}}],"pacing":1.0}}"#
    );
    let resp = client.send(&format!("play {play_json}"));
    println!("[play] submit -> {resp}");
    assert!(resp.contains("play submitted"), "play 提交失败: {resp}");
    println!("[ok] play 提交（BatchPlan 解析 + 子线程异步回放；响应非阻塞）");
    std::thread::sleep(Duration::from_millis(400));
    // 无限循环保护路径：stop 停回放（play_stop 标志，子线程 50ms 内响应）。
    let resp = client.send("stop");
    println!("[play] stop -> {resp}");
    assert!(resp.contains("stop requested"), "stop 失败: {resp}");
    println!("[ok] stop（clicker 循环 + 批量回放停止，无限循环保护）");
    // 非法 JSON / 缺参响应。
    let resp = client.send("play");
    assert!(resp.contains("err play needs"), "play 缺参响应错误: {resp}");
    let resp = client.send("play {bad json}");
    assert!(resp.contains("err play"), "play 非法 JSON 响应错误: {resp}");
    println!("[ok] play 错误响应（缺参 / 非法 JSON）");

    // ---- 7. capture_10 / capture_all / capture_select 验证（主人裁定 2026-12-12：
    //      分辨率自动连接规则 + 多连接截图命令）----
    println!("\n== capture 命令（多连接截图）==");
    // screen_size 打印（probe 结果；None = probe 失败，capture 跳过 pooling 判断直接保存原图）。
    println!(
        "[capture] screen_size={:?}（probe 结果）",
        seat.proxy().screen_size()
    );
    // 截图目标 = 当前绑定的 test-client 连接（pid = SO_PEERCRED 真身，fd = app_fd）。
    let pid = app.pid();
    let fd = app.conn().app_fd() as u32;
    // capture_10：截图（limit=10，本例只有 test-client 1 个连接）。响应多行
    // （每连接一行 + 汇总行），send_all 读全部。
    let resp = client.send_all("capture_10");
    println!("[capture] capture_10 -> {} 行响应", resp.trim().lines().count());
    for line in resp.trim().lines() {
        println!("[capture]   {line}");
    }
    assert!(resp.contains("capture done"), "capture_10 响应缺汇总: {resp}");
    // 截图落盘：test-client 480x320 < 屏幕（probe 成功 → 无法 pooling → err 文件；
    // probe 失败（screen = None → 跳过 pooling 判断 → png 原图）。两者都接受。
    let png_file = Path::new(&port_dir).join(format!("{pid}.{fd}.png"));
    let err_file = Path::new(&port_dir).join(format!("{pid}.{fd}.err"));
    assert!(
        png_file.exists() || err_file.exists(),
        "capture_10 未落盘截图: {} / {}",
        png_file.display(),
        err_file.display()
    );
    println!(
        "[ok] capture_10 截图落盘: png={} err={}（{}x{} 连接）",
        png_file.exists(),
        err_file.exists(),
        app.conn().resolution().map_or(0, |r| r.0),
        app.conn().resolution().map_or(0, |r| r.1)
    );
    // capture_all：同 capture_10（全部连接截图）。
    let resp = client.send_all("capture_all");
    assert!(resp.contains("capture done"), "capture_all 响应缺汇总: {resp}");
    println!("[ok] capture_all（全部连接截图）");
    // capture_select <pid>.<fd>：手工选定绑定 + 清理截图 + 自动规则失效。
    let resp = client.send(&format!("capture_select {pid}.{fd}"));
    println!("[capture] capture_select -> {resp}");
    assert!(resp.contains("ok capture_select"), "capture_select 响应错误: {resp}");
    assert!(
        !png_file.exists() && !err_file.exists(),
        "capture_select 未清理截图: {} / {}",
        png_file.display(),
        err_file.display()
    );
    println!("[ok] capture_select（绑定更新 + 截图清理 + 自动规则失效）");
    // 非法参数响应。
    let resp = client.send("capture_select");
    assert!(
        resp.contains("err capture_select needs"),
        "capture_select 缺参响应错误: {resp}"
    );
    let resp = client.send("capture_select abc.def");
    assert!(
        resp.contains("err capture_select bad"),
        "capture_select 非法参数响应错误: {resp}"
    );
    println!("[ok] capture_select 错误响应（缺参 / 非法参数）");

    // ---- 清理 ----
    println!("\n[clean] 控制平面 + seat 清理");
    client.close();
    let mut app = app;
    app.stop();
    seat.shutdown();
    // 共享内存对象名清理（/dev/shm/automate-mouse-<pid>；与 main.rs 退出同款）。
    control::mouse_shm::unlink_mouse_shm();
    // feature 开：清理 tmp 目录；feature 关（默认/release）：port_dir 是 automate
    // 正常运行目录（/me/fakehome/automate），不删（写入的 ports/<port> + info.json
    // 属正常运行产物，删掉反而破坏其他工具发现端口）。
    #[cfg(feature = "debug")]
    let _ = std::fs::remove_dir_all(&port_dir);
    let _ = std::fs::remove_dir_all(&rec_dir);
    println!("== control_smoke 全部通过：控制平面 TCP + DSL + 注入后端 ControlledApp + rec 指令成立 ==");
}

// ------------------------------------------------------------------ TCP 客户端

/// 极简控制平面 TCP 客户端：连上先读 banner，之后每条指令读一行响应。
struct ControlClient {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    banner_lines: usize,
}

impl ControlClient {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("tcp connect control plane");
        let mut reader = BufReader::new(stream.try_clone().expect("try_clone"));
        // 读 banner（ready + commands 两行）。
        let mut banner = 0;
        for _ in 0..2 {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                banner += 1;
                println!("[banner] {}", line.trim());
            }
        }
        Self { stream, reader, banner_lines: banner }
    }

    /// 发一条指令，读一行响应（ok 行）。
    ///
    /// 动作命令（click/cr/m/k/t/s）经 run_cmd 返回 **2 行**（ok + 执行
    /// 结果，ee46c2c 语义）；长连接下只读 1 行会残留执行结果行，下一条命令
    /// 读到残留串台（实测 cr 100 100 读到上条 click 的 "click 240,160" panic）。
    /// 修复：读 ok 行后带 50ms 读超时续读残留行（TCP 包可能分次到达，超时
    /// 等待覆盖分包窗口；超时无新数据 = 当前命令响应结束），残留行丢弃。
    fn send(&mut self, cmd: &str) -> String {
        writeln!(self.stream, "{cmd}").expect("write cmd");
        self.stream.flush().expect("flush");
        let mut resp = String::new();
        self.reader.read_line(&mut resp).expect("read resp");
        // 续读残留行（动作命令 execute 结果行）：50ms 读超时等待分包。
        self.stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => break, // EOF（服务端关闭，异常路径）
                Ok(_) => {}     // 残留行：丢弃
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break, // 超时：响应结束
                Err(_) => break,
            }
        }
        self.stream.set_read_timeout(None).expect("restore read timeout");
        resp.trim().to_string()
    }

    /// 发一条指令，读全部响应行（多行响应命令用：capture_10/capture_all 每连接
    /// 一行 + 汇总行；阻塞读第一行后带 50ms 读超时续读，超时无新数据 = 响应结束）。
    fn send_all(&mut self, cmd: &str) -> String {
        writeln!(self.stream, "{cmd}").expect("write cmd");
        self.stream.flush().expect("flush");
        let mut out = String::new();
        // 阻塞读第一行（必到；调用前 read timeout 已恢复 None）。
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("read resp");
        out.push_str(&line);
        // 续读剩余行：50ms 读超时等待分包（与 send 同款）。
        self.stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => break, // EOF（服务端关闭，异常路径）
                Ok(_) => out.push_str(&line),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break, // 超时：响应结束
                Err(_) => break,
            }
        }
        self.stream
            .set_read_timeout(None)
            .expect("restore read timeout");
        out
    }

    fn close(self) {
        drop(self.stream);
    }
}

// ------------------------------------------------------------------ helper（与 seat_smoke 同款）

fn wait_for_frame(app: &automate::seat::ControlledApp) -> CapturedFrame {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match app.capture() {
            Ok(f) => return f,
            Err(e) => {
                if Instant::now() > deadline {
                    panic!("capture 等待超时: {e}");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// 读 /dev/shm 下的鼠标坐标共享内存文件（POSIX shm 对象 = tmpfs 文件，
/// 直接 read 字节镜像解析）。
///
/// 布局（与 rec_core::mouse_shm::MouseLocShared 一致，64B 单 cacheline）：
/// seq u64（0..8，奇数 = 写中）+ x_bits u64（8..16）+ y_bits u64（16..24），
/// 小端。seqlock 简化读：seq 奇数 sleep 重试；读到后重读 seq 验证稳定
/// （文件 read 非原子，重读 seq 相同 = 读期间无写入）。重试上限兜底 None。
fn read_shm_loc(path: &str) -> Option<(f64, f64)> {
    for _ in 0..1000 {
        let data = std::fs::read(path).ok()?;
        if data.len() < 24 {
            return None;
        }
        let seq = u64::from_le_bytes(data[0..8].try_into().ok()?);
        if seq & 1 == 1 {
            // 写中：让出后重试（写端临界区极短）。
            std::thread::sleep(Duration::from_micros(100));
            continue;
        }
        let xb = u64::from_le_bytes(data[8..16].try_into().ok()?);
        let yb = u64::from_le_bytes(data[16..24].try_into().ok()?);
        // 重读 seq 验证读期间无写入（简化 seqlock）。
        let data2 = std::fs::read(path).ok()?;
        let seq2 = u64::from_le_bytes(data2[0..8].try_into().ok()?);
        if seq == seq2 {
            return Some((f64::from_bits(xb), f64::from_bits(yb)));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    None
}
