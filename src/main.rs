//! automate：应用级 MITM Wayland proxy 编排（proxy 架构，见 DESIGN.md）。
//!
//! main.rs 是 bin 入口：CLI 解析 + AutomateSeat 编排 + 控制平面 + stdio 日志。
//!
//! Phase 5（migrate-control）架构转向：从 smithay 嵌套 compositor 编排切到 proxy
//! 编排（DESIGN.md 7.1 启动时序）：
//!   AutomateSeat::new（双路全开：proxy seat + bridge）
//!     → seat.launch（bwrap 沙箱 spawn + transport 观测 + 绑定 ControlledApp）
//!     → 控制平面 ready（TCP listen + 端口落盘）+ 注入消费线程
//!     → 主循环等子进程退出（launcher signal.stop()）→ 退出回收。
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
    sync::{Arc, Mutex},
};

use smithay::reexports::calloop::EventLoop;
use tracing::info;
use tracing_subscriber::EnvFilter;

use automate::{
    control,
    control::device::InjectionQueue,
    proxy::SeatConfig as ProxySeatConfig,
    recording::Recorder,
    seat::{AutomateSeat, LaunchCmd, LaunchOpts, SeatConfig},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,automate=info"));
    // 调试开关：AUTOMATE_LOG_FILE=<path> 把日志落到文件（Steam 启动场景下
    // stderr 被 Steam 吞掉，主人/人家都要能读日志）。
    let log_file = std::env::var("AUTOMATE_LOG_FILE").ok().and_then(|p| {
        match std::fs::OpenOptions::new().create(true).append(true).open(&p) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("AUTOMATE_LOG_FILE open failed: {e}");
                None
            }
        }
    });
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

    info!("automate build: {}", env!("AUTOMATE_BUILD_TIME"));
    if let Some("--help" | "-h") = std::env::args().nth(1).as_deref() {
        println!("usage: automate [--record <path>] [--] <command> [args...]\n");
        println!("启动 proxy seat（双路全开 MITM）并在 bwrap 沙箱中运行 <command>。");
        println!("  --record <path>  从启动起录制人手输入（等价 rec arm，JSON 落盘）");
        println!("环境变量 RUST_LOG 可调节日志（默认 warn,automate=info）。");
        println!("AUTOMATE_GAMING_ENV=1 opt-in 注入 gaming A 类环境变量（默认 plain env）。");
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

    // AutomateSeat::new（双路全开：proxy seat + bridge；bridge 失败降级仅 Wayland 路）。
    // gaming_env：AUTOMATE_GAMING_ENV=1 opt-in（默认 plain env，主人实测 gaming 套
    // 会让 PvZ 起不来/没声音）。
    let gaming_env = std::env::var_os("AUTOMATE_GAMING_ENV").is_some();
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
        LaunchOpts { record_path, gaming_env },
    )?;

    // 录制器：launch 时 record_path 存在已建好 + arm + attach；否则建空 Recorder
    // （rec arm 指令运行时再 attach）。
    let recorder = app
        .recorder()
        .unwrap_or_else(|| Arc::new(Mutex::new(Recorder::new())));

    // 控制平面 ready（TCP listen + 端口落盘）+ 注入消费线程（DESIGN.md 7.1 / 7.3）。
    let queue = Arc::new(InjectionQueue::new());
    let loc = Arc::new(Mutex::new((0.0, 0.0)));
    let port = control::spawn_server(queue.clone(), loc.clone(), recorder, app.clone())?;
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

    // 退出时回收（DESIGN.md 7.1）：kill 应用进程树（launcher 退出回收线程已 kill，
    // 重复 ESRCH 忽略）+ seat.shutdown（关 proxy 连接 / listener / bridge / socket）。
    app.stop();
    seat.shutdown();
    info!("automate exited");

    Ok(())
}
