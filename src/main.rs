//! automate：嵌套 Wayland compositor + 目标程序启动器。
//!
//! M0（当前）：smithay winit 嵌套窗口渲染 xdg-shell 客户端画面，键鼠事件路由进客户端；
//! 目标程序以子进程方式启动（WAYLAND_DISPLAY 指向本 compositor 的 socket）。
//! M2 会加入 bwrap 隔离 launcher 与 TCP 控制平面；M4 加入 XWayland。

mod grabs;
mod focus;
mod handlers;
mod input;
mod state;
mod winit;
mod control;
mod launcher;
mod record;

use std::ffi::OsString;

use state::AutomateState;
use tracing::info;
use tracing_subscriber::EnvFilter;

use smithay::reexports::{
    calloop::{
        timer::{TimeoutAction, Timer},
        EventLoop,
    },
    wayland_server::{Display, DisplayHandle},
};

pub use state::AutomateState as State;

/// calloop 全局数据：compositor 状态 + display 句柄。
/// calloop 数据类型 = compositor 状态本身（anvil 同款：handler/delegate 的 D
/// 就是事件循环数据类型，CalloopData wrapper 会让 smithay 的 trait bound 对不上）。
pub type CalloopData = AutomateState;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,automate=info,smithay=info"));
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
        println!("usage: automate [--] <command> [args...]\n\n启动嵌套 compositor 并在其中运行 <command>。");
        println!("环境变量 RUST_LOG 可调节日志（默认 warn,automate=info,smithay=info）。");
        return Ok(());
    }

    let mut event_loop: EventLoop<CalloopData> = EventLoop::try_new()?;

    let display: Display<AutomateState> = Display::new()?;
    let display_handle = display.handle();
    // 目标程序命令行；--record <path> 从启动起录制人手输入（M3）。
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut record_path: Option<OsString> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == OsString::from("--record") {
            record_path = args.get(i + 1).cloned();
            args.remove(i + 1);
            args.remove(i);
        } else {
            i += 1;
        }
    }
    if args.first().map(|a| a == "--").unwrap_or(false) {
        args.remove(0);
    }

    let mut state = AutomateState::new(&mut event_loop, display);
    if let Some(p) = &record_path {
        state
            .recorder
            .lock()
            .unwrap()
            .enable(std::path::Path::new(p))?;
        info!("recording human input to {:?}", p);
    }
    let recorder_arc = state.recorder.clone();

    // M4 XWayland：启动 X server（Ready 后拉起 X11Wm）。失败只警告，
    // Wayland 嵌套功能不受影响。
    if let Err(e) = state.start_xwayland() {
        tracing::error!("xwayland spawn failed: {e}");
        // 兜底：xwayland 起不来就立即 spawn（无 DISPLAY 路由，wayland 客户端
        // 仍走我们的 socket）。
        let pid = launcher::spawn_target(&args, state.loop_signal.clone(), &state.socket_name, None)?;
        state.child_pid = Some(pid);
    }

    let mut data = state;

    // 嵌套窗口延迟创建：bootstrap 轮询发现内容后初始化 winit（出生尺寸贴合内容），
    // 避免大空白区域挡住鼠标；WAYLAND_DISPLAY 已在 AutomateState::new 里设置。
    {
        let handle = event_loop.handle();
        event_loop.handle().insert_source(
            Timer::from_duration(std::time::Duration::from_millis(100)),
            move |_, _, mut data| {
                // 窗口未创建期间没有 render_frame 兜底 flush，这里定时补发。
                let _ = data.display_handle.flush_clients();
                // 等客户端真正 commit 出内容（geometry 有尺寸）再建窗，
                // 否则出生尺寸会拿到 0x0 被钳到 100x100，之后 KWin 下改不动。
                let has_content = winit::content_bbox(&data)
                    .map(|(x0, y0, x1, y1)| x1 > x0 && y1 > y0)
                    .unwrap_or(false);
                if !data.winit_initialized && has_content
                {
                    if let Err(e) = winit::init_winit(&handle, &mut data) {
                        tracing::error!("winit nested window init failed: {e}");
                        data.winit_initialized = true;
                    }
                }
                TimeoutAction::ToDuration(std::time::Duration::from_millis(100))
            },
        )?;
    }

    if args.is_empty() {
        eprintln!("Fatal: 没有提供目标程序。用法: automate [--] <command> [args...]");
        return Ok(());
    }

    // M2 控制平面：TCP 服务（clicker DSL）+ 端口落盘 + 注入 pipe 接入事件循环。
    let port = control::spawn_server(
        data.inj_queue.clone(),
        data.loc_tracker.clone(),
        recorder_arc,
    )?;
    control::write_port_files(port)?;
    info!("control plane listening on 127.0.0.1:{port}");
    let handle = event_loop.handle();
    control::attach_injection_source(&handle, &data.inj_queue)?;

    // M2：bwrap 沙箱 launcher（subreaper + gaming 同款参数 + 自动化环境变量）。
    // 子进程退出由后台线程 drain 孤儿后停事件循环。
    // 目标 spawn 推迟到 xwayland Ready（DISPLAY 编号要那时才定）；失败兜底见下。
    data.pending_target = Some(args.clone());

    event_loop.run(None, &mut data, |_| {
        // compositor 运行中
    })?;

    // 退出时回收游戏进程树（主人反馈：关窗口后游戏本体不退出）：
    // bwrap 以独立进程组启动，kill(-pid) 即整组 SIGKILL。
    if let Some(pid) = data.child_pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }

    Ok(())
}
