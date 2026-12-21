// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! automate：应用级 MITM Wayland proxy 编排（proxy 架构，见 DESIGN.md）。
//!
//! main.rs 是 bin 入口：CLI 解析 + AutomateSeat 编排 + 控制平面 + stdio 日志。
//!
//! Phase 5（migrate-control）架构转向：从 smithay 嵌套 compositor 编排切到 proxy
//! 编排（DESIGN.md 7.1 启动时序）：
//!   AutomateSeat::new（双路全开：proxy seat + bridge）
//!     → seat.launch（bwrap 沙箱 spawn + transport 观测 + 绑定 ControlledApp）
//!     → 控制平面 ready（TCP listen + 端口占用标记落盘 ports/<port>）+ 注入消费线程
//!     → 主循环等子进程退出（launcher signal.stop()）→ 退出回收（清理端口标记 + shutdown）。
//!
//! smithay 嵌套 compositor 模块（state/winit/handlers/grabs/input）与旧 record.rs
//! （M/B-K 录制）已移除；录制由 recording.rs 结构化接管（rec 指令 / --record）。
//! smithay 分支保留作回退保险（git branch smithay）。
//!
//! calloop 仅作为主循环骨架保留（launcher 子进程退出回收后 LoopSignal 停循环），
//! 不再承载 smithay compositor 事件编排。

use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        atomic::AtomicBool,
        Arc, Mutex,
    },
    time::Duration,
};

use calloop::EventLoop;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use automate::{
    control,
    control::device::InjectionQueue,
    debug,
    proxy::SeatConfig as ProxySeatConfig,
    recording::Recorder,
    seat::{AutomateSeat, LaunchCmd, LaunchOpts, SeatConfig},
};

/// RUST_LOG 未设置时的默认日志级别（warn,automate=info）。
const DEFAULT_LOG_FILTER: &str = "warn,automate=info";

/// 信号轮询线程的轮询间隔（信号 flag 轻查询，50ms 足够跟手）。
const SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    // 调试开关：AUTOMATE_LOG_FILE=<path> 把日志落到文件（Steam 启动场景下
    // stderr 被 Steam 吞掉，主人/人家都要能读日志）。feature gate 隔离：
    // --features debug 时生效，默认（release）恒 None 走 stderr（debug.rs）。
    let log_file = debug::open_log_file();
    if let Some(file) = log_file {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(move || file.try_clone().expect("log file try_clone"))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }

    // 构建时间戳：feature 关（默认/release）打印 "unknown"（debug::BUILD_TIME）。
    info!("automate build: {}", debug::BUILD_TIME);
    if let Some("--help" | "-h") = std::env::args().nth(1).as_deref() {
        println!("usage: automate [--record <path>] [--] <command> [args...]\n");
        println!("启动 proxy seat（双路全开 MITM）并在 bwrap 沙箱中运行 <command>。");
        println!("  --record <path>  从启动起录制人手输入（等价 rec arm，JSON 落盘）");
        println!("环境变量 RUST_LOG 可调节日志（默认 warn,automate=info）。");
        println!("gaming A 类环境变量默认注入（env_if_unset，用户直接设 env 可覆盖）。");
        return Ok(());
    }

    // 目标程序命令行；--record <path> 从启动起录制人手输入（recording.rs 结构化）。
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut record_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == OsString::from("--record") {
            record_path = args.get(i + 1).cloned().map(PathBuf::from);
            args.remove(i + 1);
            args.remove(i);
        } else {
            i += 1;
        }
    }
    if args.first().map(|a| a == "--").unwrap_or(false) {
        args.remove(0);
    }
    if args.is_empty() {
        eprintln!("Fatal: 没有提供目标程序。用法: automate [--record <path>] [--] <command> [args...]");
        return Ok(());
    }
    let program = args.remove(0);

    // calloop 主循环骨架：launcher 子进程退出回收后 LoopSignal::stop() 停它
    // （proxy 架构无 smithay compositor 事件编排，主循环只等退出信号）。
    let mut event_loop: EventLoop<()> = EventLoop::try_new()?;
    let loop_signal = event_loop.get_signal();

    // 信号处理（主人裁定 2026-12-14）：SIGTERM/SIGINT 收到时 stop 主循环，走
    // 正常退出回收（app.stop() kill(-pgid) 子进程 + seat.shutdown()）。修复：
    // kill automate 时默认信号行为直接 terminate，主循环被中断没执行 app.stop()，
    // 子进程 bwrap/es2gears 是独立进程组（父进程退出不影响）导致残留。
    // 用 signal_hook flag::register（libc 信号常量，不加 nix 依赖）+ 独立线程
    // 轮询标志位，收到信号时 loop_signal.stop() 唤醒主循环。
    let term_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGTERM, std::sync::Arc::clone(&term_flag))
        .expect("failed to register SIGTERM handler");
    signal_hook::flag::register(libc::SIGINT, std::sync::Arc::clone(&term_flag))
        .expect("failed to register SIGINT handler");
    {
        let flag = std::sync::Arc::clone(&term_flag);
        let ls = loop_signal.clone();
        std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(SIGNAL_POLL_INTERVAL);
            }
            info!("received signal, stopping main loop for cleanup");
            // stop() 只设 stop 标志，不唤醒 epoll_wait；必须 wakeup() 发 dummy
            // event 唤醒主循环，否则主线程卡在 do_epoll_wait 不返回（实测根因）。
            ls.stop();
            ls.wakeup();
        });
    }

    // AutomateSeat::new（双路全开：proxy seat + bridge；bridge 失败降级仅 Wayland 路）。
    // gaming env 默认注入（env_if_unset 语义：用户直接设 env 可覆盖默认值）。
    // 旧注释「gaming 套会让 PvZ 起不来」实为旧版 automate proxy BUG（主人澄清），开关已删。
    let seat = AutomateSeat::new(SeatConfig {
        proxy: ProxySeatConfig::default(),
        loop_signal,
        bridge_socket_dir: None,
        recheck_delay: None,
    })?;

    // seat.launch（DESIGN.md 7.1 六步编排：env 注入 + bwrap spawn + transport 观测
    // + 绑定 ControlledApp；record_path 存在则 launch 即开始录制，等价 rec arm）。
    let mut app = seat.launch(
        LaunchCmd {
            program,
            args,
        },
        LaunchOpts { record_path },
    )?;

    // 录制器：launch 时 record_path 存在已建好 + arm + attach；否则建空 Recorder
    // （rec arm 指令运行时再 attach）。
    let recorder = app
        .recorder()
        .unwrap_or_else(|| Arc::new(Mutex::new(Recorder::new())));

    // 指令处理子线程（rec 架构重构阶段 2：批量指令回放 + 录制保存，异步不阻塞
    // 转发线程；play_stop 为全局回放停止标志，stop 命令置位 = 无限循环保护）。
    let play_stop = Arc::new(AtomicBool::new(false));
    let worker = control::batch::spawn_batch_worker(app.clone(), play_stop.clone());

    // 聚焦 rec 命令接线（rec 架构重构阶段 4：多 app 支持）：转发线程识别
    // focus/unfocus 聚焦事件 -> WorkerFocusRecorder -> batch worker（回放期间
    // 保持窗口聚焦，不放入录制 json）。经 seat.set_focus_recorder 接线到
    // ProxySeat：launch 已存在 app + 后续新连接（目标程序自建连接不经 launch
    // 也接线）全部覆盖，多 app 共享同一 rec 命令通道（见 src/proxy/mod.rs /
    // src/seat.rs / src/control/batch.rs）。
    seat.set_focus_recorder(worker.focus_recorder());

    // 控制平面 ready（TCP listen + 端口占用标记落盘）+ 注入消费线程（DESIGN.md 7.1 / 7.3）。
    // 端口占用标记：PORT_DIR/ports/<port>（文件名 = 端口号，内容 = pid；读取方
    // 据此发现端口 + 做 crash 残留检测，见 control::write_port_files）。
    let queue = Arc::new(InjectionQueue::new());
    let loc = Arc::new(Mutex::new((0.0, 0.0)));
    // 鼠标坐标共享内存写端（主人裁定 2026-12-21）：创建 /automate-mouse-<pid>
    // （rustix::shm 流程：open -> ftruncate -> mmap）；失败 warn 降级
    // （write_mouse_loc no-op，不阻塞 automate 主功能）。
    if let Err(e) = control::mouse_shm::init_mouse_shm() {
        warn!("mouse shm init failed（坐标共享内存外发不可用）: {e}");
    }
    let port = control::spawn_server(queue.clone(), loc.clone(), recorder, app.clone(), worker, play_stop)?;
    control::write_port_files(port)?;
    info!("control plane listening on 127.0.0.1:{port}");
    control::spawn_injection_consumer(app.clone(), queue, loc);

    info!(
        "automate ready: app pid={} transport={:?} bwrap_pid={}",
        app.pid(),
        app.transport(),
        app.bwrap_pid()
    );

    // 主循环：阻塞等 launcher 子进程退出回收后 signal.stop()（无事件源，epoll_wait
    // 挂起；LoopSignal 经 internal fd 唤醒）。
    event_loop.run(None, &mut (), |_| {})?;

    // 退出时回收（DESIGN.md 7.1）：清理端口占用标记（ports/<port>，幂等）+ kill
    // 应用进程树（launcher 退出回收线程已 kill，重复 ESRCH 忽略）+ seat.shutdown
    // （关 proxy 连接 / listener / bridge / socket）。
    control::remove_port_files(port);
    // 共享内存对象名清理（/dev/shm/automate-mouse-<pid>；mmap 映射随进程
    // 退出回收，unlink 只删名字，见 control/mouse_shm.rs）。
    control::mouse_shm::unlink_mouse_shm();
    app.stop();
    seat.shutdown();
    info!("automate exited");

    Ok(())
}
