// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 控制平面：TCP 服务 + clicker DSL + 结构化录制（rec 指令）。
//!
//! 协议：127.0.0.1 行文本。每行一条 clicker 指令（语法与 clicker 一致，见
//! commands/ 目录）；响应按行写回 socket。端口占用标记写进
//! /me/fakehome/automate/ports/<port>（ports 文件夹，文件名 = 端口号，内容 = pid）。
//!
//! 指令集（clicker 原样）：
//!   click [x y] / cr|clickright [x y] / m|move [x y]   坐标缺省 = 当前指针位置
//!   k|key <name> / t|type <text>                        键名/字符 -> evdev 码
//!   s|sleep <dur> / i|interval <dur>                    dur: Nms|N|Ns|Nm
//!   label <name> <data> / g|goto <name> <flag>          控制流（Timer/Counter）
//!                                                       见下「指令重复语义」
//!   run <path> / run_command <dsl>                      文件/短指令执行（主人裁定
//!                                                       2026-12-15：c/c/pop 已删除）
//!   rec <arm|mark start|mark end|stop [path]|replay <path> [speed]|export>
//!                                                       结构化录制（recording.rs）
//!   play <json>                                         批量指令回放（阶段 2，
//!                                                       子线程异步执行，见 batch.rs）
//!   stop                                                停止 clicker 循环 + 批量回放
//!
//! 鼠标坐标外发（主人裁定 2026-12-21）：l/location 命令已删除，坐标经共享内存
//! /automate-mouse-<pid> 外发（mouse_shm.rs 写端，rustix::shm 流程；读端
//! rec-gui / 外部客户端 mmap 读取，对象名发现复用 ports/<port> 的 pid）。
//!
//! 执行模型：run/run_command 触发 execute 循环；stop/play_stop 中断；
//! goto 跳指令表下标。clicker_flag（CapsLock）检查已删除（主人裁定
//! 2026-12-15 方案 A）。
//!
//! ## 指令重复语义（主人裁定 2026-12-14）
//!
//! **所有指令默认不重复**：execute 循环表跑完（curr >= main.len()）即停止，
//! 不再「表跑完从头再来」。需要重复的指令手工加 goto：
//!
//! - **无限循环**：用 Timer 模拟（不引入独立的「无条件 goto」语义）。
//!   ```text
//!   label start 31536000s   # 1 年 = 365 天秒数（Timer，一年内 goto 一直跳）
//!   click 100 200
//!   key space
//!   goto start 0            # 跳回 start，一年内无限循环
//!   ```
//! - **限制循环次数**：`label start 10`（Counter 10）+ `goto start 0`，循环 10 次。
//! - **限制循环时间**：`label start 5s`（Timer 5 秒）+ `goto start 0`，循环 5 秒。
//! - **goto 语义**（clicker 原样）：Timer 到期前跳 / Counter 先减再判 >=0 跳 /
//!   Comment 不跳；goto 跳回 label 的指令表下标，execute 循环从该下标继续。
//! - **循环功能暂不入 gui**（rec-gui）：日后调整 gui 时再把「循环」加到 gui 里。
//!
//! ## 执行中断与键盘鼠标屏蔽（主人裁定 2026-12-14）
//!
//! - **开始执行屏蔽键盘鼠标**：execute 开始时 `set_input_gate(false)`（只放行
//!   inject_* 注入事件），避免真人同时动鼠标干扰自动化指令。
//! - **所有中断统一恢复键盘鼠标**：execute 结束时 `set_input_gate(true)`（正常
//!   转发真实输入）。所有中断路径都走到这里：
//!   - 表跑完「执行完成」（curr >= main.len()，默认不重复）
//!   - stop 中断（device.stop）
//!   - play_stop 中断（device.play_stop，批量回放全局停止）
//! - **日后可加的中断**：「执行完成」中断已实现（表跑完停止）；「收到中断指令」
//!   中断已有 stop / play_stop。
//!
//! Phase 5（migrate-control）注入后端重连（DESIGN.md 3.11 / 7.3）：
//! - 消费端从「smithay seat handle（仅主线程）」改为「ControlledApp 注入 API」。
//!   proxy 句柄线程安全，注入不再受「仅主线程」约束；保留 InjectionQueue + pipe
//!   wake 维持 DSL「控制线程 push → 消费线程 drain」执行模型。
//! - Injection 映射：Motion{loc} → conn.inject_motion；Button{btn,pressed} →
//!   conn.inject_button（坐标用 loc_tracker 当前位置）；Key{code,pressed} →
//!   conn.inject_key（keycode -> KeyCombo，复用 recording.rs 权威 evdev 表）。
//! - rec 指令接 recording::RecCommand（arm/mark/stop/replay/export），取代旧
//!   M/B-K 录制（record.rs，main.rs 切 proxy 后不再使用）。
//! - 坐标语义：surface-local（DESIGN.md 6），clicker DSL 的 (x, y) 直接注入。
//!
//! rec 架构重构阶段 2（指令处理子线程 + 批量指令 JSON，见 batch.rs）：
//! - `play <json>`：批量指令（BatchPlan：version/loop/events/pacing）解析后交
//!   指令处理子线程（automate-play）异步执行——循环展开/按时间序调度/模拟命令
//!   注入都在子线程，TCP client 线程立即返回响应；
//! - `stop`：除停 clicker 循环外，还置全局 play_stop 停批量回放（无限循环保护）；
//! - `rec stop`：保存逻辑子线程化（events 快照 -> 子线程 json 序列化 + 落盘，
//!   控制平面经 reply channel 等结果，响应语义不变）。

//! rec 架构重构阶段 3（主线程过滤 + 聚焦命令，见 batch.rs / proxy/focus.rs）：
//! - `focus on [surface]` / `focus off [surface]`：主动激活/失活窗口（合成
//!   pointer+keyboard enter/leave，经 conn.inject_focus 入队转发线程执行）；
//! - `focus filter <default|none|all|focus|unfocus>`：修改 focus/unfocus 过滤
//!   策略（默认 unfocus 过滤、focus 不过滤）；
//! - `focus show`：查询当前过滤策略 + 聚焦状态；
//! - 转发线程（proxy）接线 FocusFilter（聚焦过滤）+ FocusRecorder（聚焦
//!   rec 命令 -> batch worker，不放入录制 json）；回放期间 worker 保持
//!   窗口聚焦（unfocus 恢复聚焦，游戏后台不暂停）。

//! rec 架构重构阶段 4（rec replay 搬进 worker + 多 app focus_recorder 接线）：
//! - `rec replay <path> [speed]`：**统一回放路径**——parse_recording -> 转
//!   BatchPlan（loop=1 单轮；speed 映射 pacing 间隔倍率）-> submit 到指令处理
//!   子线程（[batch::BatchWorkerHandle::submit_play]，与 play 同一
//!   WorkerJob::Play 路径）：循环展开/按时间序调度/input gate/回放期间聚焦
//!   保持（④.5）/stop 保护全复用；TCP client 线程只解析 + 提交，非阻塞
//!   立即响应（异步语义，与 play 统一——旧同步路径 replay 阻塞 TCP 线程
//!   回放，回放期间窗口失活无法干预聚焦，阶段 3 遗留问题）；
//! - 多 app focus_recorder 接线：ProxySeat 对每条连接接线 WorkerFocusRecorder
//!   （launch 已存在 app + 后续新连接，见 proxy/mod.rs / seat.rs），不再只
//!   接线 launch 返回的单个 app。

pub mod device;
pub mod batch;
/// 鼠标坐标共享内存写端（主人裁定 2026-12-21）：rustix::shm 流程创建
/// /automate-mouse-<pid>，loc 更新点顺手写坐标（seqlock 协议在
/// rec_core::mouse_shm；l/location 命令已删除，坐标外发走共享内存）。
pub mod mouse_shm;
/// capture_10 / capture_all / capture_select 辅助逻辑（分辨率排序 +
/// average pooling + PNG 编码 + 截图清理，见 capture.rs）。
pub mod capture;
/// ScreenShot2 D-Bus 截图（kwin/screenshot-dbus feature，主人裁定 2026-12-14）。
/// 私有模块（主人裁定：除必须暴露的截图接口外不加 pub），feature gate 隔离。
#[cfg(feature = "screenshot-dbus")]
mod screenshot_dbus;
/// 窗口记录 + KRunner Match 查询（kwin feature，主人裁定 2026-12-14）。
/// 用 app_id 自动获取 proxied app 的窗口 UUID + 记录打开的窗口 + 确认关闭删记录。
#[cfg(feature = "kwin")]
mod window_tracker;

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use batch::BatchWorkerHandle;
use device::{AutoDevice, Injection, InjectionQueue, LocTrackerTap, parse_dur};
use tracing::{info, warn};

use crate::{
    consts::{PORT_FILE_DIR, default_capture_path, default_rec_path},
    debug,
    proxy::{KeyCombo, ModMask, focus::FocusFilterPolicy},
    recording::{self, BatchPlan, LoopCount, Recorder, RecCommand, Recording},
    seat::ControlledApp,
};

/// 端口占用标记文件夹名：PORT_DIR/ports/ 下以端口号命名的文件（如 ports/41419）。
/// 文件存在 = 该端口正被 automate 占用；内容 = automate 进程 pid（读取方据此做
/// crash 残留检测：/proc/<pid> 存在 = 存活，不存在 = crash 残留可跳过）。
/// 旧版「port 单文件写端口号」已废弃（主人裁定 2026-12-11）。
pub const PORTS_DIR_NAME: &str = "ports";
/// 运行时信息文件名（与 ports/ 同级的 info.json，记录 port/pid/build_time/wayland_display）。
const INFO_JSON_FILE_NAME: &str = "info.json";
/// 旧版废弃的 port 单文件名（已迁移到 ports/<port>；仅 remove_port_files 清理残留用）。
const LEGACY_PORT_FILE_NAME: &str = "port";
/// 旧版废弃的 pid 单文件名（已迁移到 ports/<port> 内容；仅清理残留用）。
const LEGACY_PID_FILE_NAME: &str = "pid";
/// windows 查询响应最多列出的窗口 UUID 数。
const WINDOWS_QUERY_DISPLAY_LIMIT: usize = 20;
/// 注入消费线程名（spawn 注入循环的线程标识）。
const INJECT_THREAD_NAME: &str = "automate-inject";

/// 起 TCP 控制平面；返回绑定端口。每连接一个线程、独立指令表会话。
///
/// app：注入目标（ControlledApp；clicker DSL 注入 + rec arm/replay 直接操作）。
/// worker/play_stop：指令处理子线程句柄 + 全局回放停止标志（阶段 2，见 batch.rs；
/// 所有连接共享同一份——play/stop/rec stop 经它交子线程）。
pub fn spawn_server(
    queue: Arc<InjectionQueue>,
    loc: Arc<Mutex<(f64, f64)>>,
    recorder: Arc<Mutex<Recorder>>,
    app: ControlledApp,
    worker: BatchWorkerHandle,
    play_stop: Arc<AtomicBool>,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    // 窗口记录表（kwin feature，主人裁定 2026-12-14）：全局一个，所有 control
    // plane TCP 连接共享（Arc<Mutex>）。根因修复：之前 WindowTracker 在
    // handle_client 里每连接一个，不跨连接保持状态，每次 capture 命令都记录
    // 全部窗口（记录表每次为空）。全局共享后增量逻辑生效（第二次 capture
    // 对比记录表，只记录新窗口 / 删关闭的窗口）。
    #[cfg(feature = "kwin")]
    let windows: Arc<Mutex<window_tracker::WindowTracker>> =
        Arc::new(Mutex::new(window_tracker::WindowTracker::new()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let queue = queue.clone();
            let loc = loc.clone();
            let recorder = recorder.clone();
            let app = app.clone();
            let worker = worker.clone();
            let play_stop = play_stop.clone();
            #[cfg(feature = "kwin")]
            let windows = windows.clone();
            std::thread::spawn(move || {
                if let Err(e) = handle_client(stream, queue, loc, recorder, app, worker, play_stop, windows) {
                    warn!("control client error: {e}");
                }
            });
        }
    });
    Ok(port)
}

/// 端口/信息落盘根目录：AUTOMATE_PORT_DIR 覆盖（feature gate 隔离：--features
/// debug 时生效；默认/release 落 PORT_FILE_DIR，见 debug.rs）。
pub fn port_dir() -> PathBuf {
    debug::port_dir().unwrap_or_else(|| PathBuf::from(PORT_FILE_DIR))
}

/// 端口占用标记 + 运行时信息落盘，供外部自动化客户端发现（ports 文件夹存储，
/// 主人裁定 2026-12-11：端口号存储不应写进 port 单文件）。
///
/// 存储布局（PORT_DIR 下）：
/// - `ports/<port>`：端口占用标记。文件名 = 端口号（文件存在 = 该端口正被
///   automate 占用），内容 = automate 进程 pid——读取方（rec-gui /
///   replay-3529.sh 等）读文件名得端口号，读内容 pid 做 crash 残留检测
///   （/proc/<pid> 存在 = 存活；不存在 = 残留，跳过）。
/// - `info.json`：运行时信息（port/pid/build_time/wayland_display），非端口
///   发现核心（保留：外部工具可参考 build_time/wayland_display）。
///
/// 旧版 port/pid 文件已废弃：ports/<port> 内容 = pid 覆盖 pid 文件功能，
/// info.json 也含 pid 字段；remove_port_files 对称清理时顺带删掉残留的旧
/// port/pid 文件（保持目录干净）。
///
/// AUTOMATE_PORT_DIR 覆盖目录（feature gate 隔离：--features debug 时生效；
/// 默认/release 落 PORT_FILE_DIR，见 debug.rs）。
pub fn write_port_files(port: u16) -> std::io::Result<()> {
    write_port_files_in(&port_dir(), port)
}

/// write_port_files 的目录参数化实现（供单元测试注入临时目录；公开入口
/// [write_port_files] 用 [port_dir] 默认目录）。
fn write_port_files_in(dir: &std::path::Path, port: u16) -> std::io::Result<()> {
    let ports_dir = dir.join(PORTS_DIR_NAME);
    std::fs::create_dir_all(&ports_dir)?;
    // 端口占用标记：ports/<port>（文件名 = 端口号），内容 = pid（crash 残留检测）。
    std::fs::write(ports_dir.join(port.to_string()).display().to_string(), format!("{}\n", std::process::id()))?;
    // info.json：运行时信息（port/pid/build_time/wayland_display；非端口发现核心）。
    std::fs::write(
        dir.join(INFO_JSON_FILE_NAME).display().to_string(),
        format!(
            "{{\"port\": {port}, \"pid\": {}, \"build_time\": \"{}\", \"wayland_display\": \"{}\"}}\n",
            std::process::id(),
            debug::BUILD_TIME,
            std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
        ),
    )?;
    Ok(())
}

/// 对称清理：删除本进程的端口占用标记（ports/<port>）+ 残留的旧 port/pid 文件。
///
/// 幂等：文件不存在不报错（删除失败一律忽略——清理失败不应阻塞退出）。
/// automate 正常退出时 ports/<port> 必须删掉；crash 残留由读取方 pid 存活
/// 检测兜底（/proc/<pid> 不存在 = 残留，跳过）。
///
/// info.json 不删（运行时信息，非端口占用标记）；ports/ 文件夹保留（下次
/// 启动还会用，空文件夹无副作用）。
pub fn remove_port_files(port: u16) {
    remove_port_files_in(&port_dir(), port)
}

/// remove_port_files 的目录参数化实现（供单元测试；公开入口用 [port_dir]）。
fn remove_port_files_in(dir: &std::path::Path, port: u16) {
    // ports/<port>：本进程的端口占用标记（存在才删）。
    let _ = std::fs::remove_file(dir.join(PORTS_DIR_NAME).join(port.to_string()));
    // 旧版残留清理：port/pid 文件（已废弃的旧存储，存在才删——避免旧 port
    // 文件内容（端口号）误导仍按旧格式读取的外部程序）。
    let _ = std::fs::remove_file(dir.join(LEGACY_PORT_FILE_NAME));
    let _ = std::fs::remove_file(dir.join(LEGACY_PID_FILE_NAME));
}

fn handle_client(
    stream: TcpStream,
    queue: Arc<InjectionQueue>,
    loc: Arc<Mutex<(f64, f64)>>,
    recorder: Arc<Mutex<Recorder>>,
    app: ControlledApp,
    worker: BatchWorkerHandle,
    play_stop: Arc<AtomicBool>,
    #[cfg(feature = "kwin")] windows: Arc<Mutex<window_tracker::WindowTracker>>,
) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let reader = BufReader::new(&stream);
    writeln!(writer, "automate control plane ready")?;
    writeln!(
        writer,
        "commands: click [x y] | cr [x y] | m [x y] | k <name> | press <name> | release <name> | t <text> | s <dur> | i <dur> | l | label <n> <data> | g <n> <flag> | run <path> | run_command <dsl> | rec arm|mark start|mark end|stop [path]|replay <path> [speed]|export | play <json> | focus on|off [surface]|filter <default|none|all|focus|unfocus>|show | capture [path] | capture_select <uuid> [path] | capture_with_pointing <x> <y> [color] | stop"
    )?;
    let stop = Arc::new(AtomicBool::new(false));
    // LocTrackerTap（主人裁定 2026-12-15）：注册 tap sink 跟踪真实指针位置
    // （proxy 转发 KWin 的 wl_pointer.motion 时回调更新 loc；坐标外发走共享
    // 内存 mouse_shm，l/location 命令已删除）。loc 在 AutoDevice::new 被 move，
    // 先 clone 一份共享给
    // LocTrackerTap（同一 Arc：tap 真实更新 + move_abs 注入更新共存）。
    let loc_for_tap = loc.clone();
    let mut device = AutoDevice::new(queue, loc, recorder, stop, app, worker, play_stop, windows);
    device.app.conn().set_tap(Box::new(LocTrackerTap { loc: loc_for_tap }));
    let mut session = Session::default();
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let responses = session.run_line(&mut device, &line);
        // 多行响应合并单次 write（行边界不变，减少 TCP 分包窗口——客户端
        // 读行协议不变；动作命令 push_and_run 的 ok + 执行结果 2 行尤其需要，
        // 避免客户端续读残留行时的分包竞争，见 control_smoke send 注释）。
        let mut buf = String::new();
        for r in &responses {
            buf.push_str(r);
            buf.push('\n');
        }
        writer.write_all(buf.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

// ---------------------------------------------------------------- 指令表与会话

/// 可执行指令（clicker 的 Command 子集：parse 期副作用指令不入表）。
#[derive(Clone)]
enum Command {
    Click(f64, f64),
    ClickRight(f64, f64),
    Move(f64, f64),
    Sleep(Duration),
    Key(u32),
    Type(Vec<u32>),
    /// 临时 press/release（temp-key-inject feature，主人裁定 2026-12-15）：
    /// 单独发送 press 或 release 事件，用于 Alt stuck 排查。
    #[cfg(feature = "temp-key-inject")]
    PressKey(u32),
    #[cfg(feature = "temp-key-inject")]
    ReleaseKey(u32),
    Label { name: String, data: LabelData },
    /// `flag` 是 clicker goto 命令的标志参数（DSL 语义保留；当前执行逻辑
    /// 暂不消费，Timer/Counter 跳转不依赖它）。
    Goto { name: String, #[allow(dead_code)] flag: bool },
}

#[derive(Debug, Default, Clone)]
enum LabelData {
    #[default]
    Comment,
    Counter(i32),
    Timer(Duration),
}

impl LabelData {
    /// clicker LabelData::from_str 同款语法。
    fn from_str(s: &str) -> Self {
        if let Some(dur) = s
            .split_once("ms")
            .map(|x| x.0)
            .map(|x| x.parse::<u64>().ok())
            .flatten()
        {
            return Self::Timer(Duration::from_millis(dur));
        }
        if let Some(dur) = s
            .split_once("s")
            .map(|x| x.0.parse::<f64>().ok())
            .flatten()
        {
            return Self::Timer(Duration::from_secs_f64(dur));
        }
        if let Some(dur) = s
            .split_once("m")
            .map(|x| x.0.parse::<f64>().ok())
            .flatten()
        {
            return Self::Timer(Duration::from_secs_f64(dur * 60.));
        }
        if let Ok(x) = s.parse() {
            return Self::Counter(x);
        }
        Self::Comment
    }
}

#[derive(Debug)]
enum LabelVar {
    Counter(usize, i32),
    Timer(usize, Instant),
}

#[derive(Default)]
struct States {
    curr: usize,
    labels: HashMap<String, LabelVar>,
}

/// parse 一行 DSL → Command（不含执行，供 run_line / run / run_command 复用）。
/// 主人裁定 2026-12-15：抽取 parse 函数，run/run_command 复用。
///
/// 只管「动作命令 → Command」；i|interval 这类副作用命令
/// （不产生 Command，直接执行副作用）不入本函数，保留在 run_line 里。
fn parse_line_to_command(line: &str, device: &AutoDevice) -> Result<Command, String> {
    let mut tokens = line.split_whitespace();
    let head = tokens.next().unwrap_or("");
    let rest: Vec<&str> = tokens.collect();
    let xy = || -> Result<(f64, f64), String> {
        match (rest.first(), rest.get(1)) {
            (Some(x), Some(y)) => Ok((
                x.parse::<f64>().map_err(|e| format!("bad coord {x}: {e}"))?,
                y.parse::<f64>().map_err(|e| format!("bad coord {y}: {e}"))?,
            )),
            _ => {
                let (x, y) = device.loc();
                Ok((x, y))
            }
        }
    };
    match head {
        "" | "click" => {
            let (x, y) = xy()?;
            Ok(Command::Click(x, y))
        }
        "cr" | "clickright" => {
            let (x, y) = xy()?;
            Ok(Command::ClickRight(x, y))
        }
        "m" | "move" => {
            let (x, y) = xy()?;
            Ok(Command::Move(x, y))
        }
        "k" | "key" => match rest.first() {
            Some(name) => match parse_key(name) {
                Some(code) => Ok(Command::Key(code)),
                None => Err(format!("unknown key name: {name}")),
            },
            None => Err("key needs <name>".into()),
        },
        // 临时 press/release（temp-key-inject feature，主人裁定 2026-12-15）：
        // 单独发送 press 或 release 事件，用于 Alt stuck 排查。
        #[cfg(feature = "temp-key-inject")]
        "press" => match rest.first() {
            Some(name) => match parse_key(name) {
                Some(code) => Ok(Command::PressKey(code)),
                None => Err(format!("unknown key name: {name}")),
            },
            None => Err("press needs <name>".into()),
        },
        #[cfg(feature = "temp-key-inject")]
        "release" => match rest.first() {
            Some(name) => match parse_key(name) {
                Some(code) => Ok(Command::ReleaseKey(code)),
                None => Err(format!("unknown key name: {name}")),
            },
            None => Err("release needs <name>".into()),
        },
        "t" | "type" => {
            let text = rest.join(" ");
            let codes: Vec<u32> = text.chars().filter_map(|c| parse_key(&c.to_string())).collect();
            Ok(Command::Type(codes))
        }
        "s" | "sleep" => {
            let dur =
                parse_dur(rest.first().copied().unwrap_or(""), Duration::from_millis(device.interval as u64));
            Ok(Command::Sleep(dur))
        }
        "label" => match (rest.first(), rest.get(1)) {
            (Some(name), Some(data)) => Ok(Command::Label {
                name: (*name).to_string(),
                data: LabelData::from_str(data),
            }),
            (Some(name), None) => Ok(Command::Label {
                name: (*name).to_string(),
                data: LabelData::Counter(0),
            }),
            _ => Err("label needs <name> [data]".into()),
        },
        "g" | "goto" => match (rest.first(), rest.get(1)) {
            (Some(name), Some(flag)) => Ok(Command::Goto {
                name: (*name).to_string(),
                flag: flag.parse().unwrap_or(false),
            }),
            _ => Err("goto needs <name> <flag>".into()),
        },
        _ => Err(format!("unknown command: {head}")),
    }
}

/// 动作命令的 ok 响应消息（run_line 用；key 类命令 parse 后只剩 code，
/// 原始键名不保留）。
fn ok_msg(cmd: &Command) -> String {
    match cmd {
        Command::Click(x, y) => format!("ok click {x},{y}"),
        Command::ClickRight(x, y) => format!("ok clickright {x},{y}"),
        Command::Move(x, y) => format!("ok move {x},{y}"),
        Command::Sleep(d) => format!("ok sleep {d:?}"),
        Command::Key(k) => format!("ok key {k}"),
        Command::Type(c) => format!("ok type {} chars", c.len()),
        #[cfg(feature = "temp-key-inject")]
        Command::PressKey(k) => format!("ok press {k}"),
        #[cfg(feature = "temp-key-inject")]
        Command::ReleaseKey(k) => format!("ok release {k}"),
        Command::Label { name, .. } => format!("ok label {name}"),
        Command::Goto { name, .. } => format!("ok goto {name}"),
    }
}

#[derive(Default)]
struct Session {
    main: Vec<Command>,
    states: States,
}

impl Session {
    /// 解析一行并执行；返回响应行。
    ///
    /// 动作命令（click/cr/m/k/press/release/t/s/label/goto）统一走
    /// [parse_line_to_command] 解析（主人裁定 2026-12-15：抽取 parse 函数，
    /// run/run_command 复用）→ 直接执行单条；i|interval 是
    /// 副作用命令（不产生 Command），保留在这里直接执行副作用。
    ///
    /// 设计决策（主人裁定「动作指令通过 run 直接运行（抛弃之前的 push 语义）」）：
    /// run_line 是 TCP 行协议的逐行处理，每条命令独立，动作命令直接执行、不
    /// push 入 main；main 仅作为 run/run_command 命令组的缓冲（push 一批 ->
    /// execute 一批 -> 清空）。
    fn run_line(&mut self, device: &mut AutoDevice, line: &str) -> Vec<String> {
        let mut tokens = line.split_whitespace();
        let head = tokens.next().unwrap_or("");
        let rest: Vec<&str> = tokens.collect();
        match head {
            "i" | "interval" => {
                let dur = parse_dur(rest.first().copied().unwrap_or(""), Duration::from_millis(device.interval as u64));
                device.set_interval(dur.as_millis() as i32);
                vec![format!("ok interval {dur:?}")]
            }
            // run <文件路径>：读取文件执行（主人裁定 2026-12-15：文件以 \n
            // 隔开各指令，# 开头行为注释，trim 每行）。
            "run" => match rest.first() {
                Some(path) => self.run_file(device, path),
                None => vec!["err run needs <path>".into()],
            },
            // run_command <dsl指令>：分号分隔短指令（主人裁定 2026-12-15）。
            // run_line 用 split_whitespace 分词，分号会黏在前一个 token 上，
            // join(" ") 还原完整 dsl 再交 run_command_cmd 按分号切分。
            "run_command" => self.run_command_cmd(device, &rest.join(" ")),
            // 结构化录制（recording.rs RecCommand；DESIGN.md 3.11 / 7.4 / 7.5）。
            "rec" => run_rec(device, &rest),
            // 批量指令回放（rec 架构重构阶段 2：子线程异步执行，见 batch.rs）。
            "play" => run_play(device, &rest),
            // 聚焦控制 + 过滤策略（rec 架构重构阶段 3，见 proxy/focus.rs）。
            "focus" => run_focus(device, &rest),
            // 截图（capture 功能：ControlledApp::capture → conn.capture_frame，
            // 读回 wl_shm/dmabuf 帧解码为 RGB，保存 PPM；主人「直接使用 capture
            // 功能截图」——不经外部工具，走 automate 自身的帧捕获）。
            "capture" => run_capture(device, &rest),
            // capture_select：按 KWin 窗口 UUID 截图（CaptureWindow，不必激活窗口，
            // 主人裁定 2026-12-15）。capture_10 / capture_all 已删除（主人裁定
            // 2026-12-15：截图统一走 capture 自动锁定 uuid + capture_select 手工绑定）。
            "capture_select" => run_capture_select(device, &rest),
            // capture_with_pointing：截图 + 以 (x, y) 为中心画准星（主人裁定
            // 2026-12-15：允许模型检查某个点击坐标是否的确是自己希望的坐标）。
            "capture_with_pointing" => run_capture_with_pointing(device, &rest),
            // 窗口查询（kwin feature，主人裁定 2026-12-14）：用 KRunner Match
            // 查询窗口列表（UUID + caption + app_id），测试 app_id 自动获取窗口。
            #[cfg(feature = "kwin")]
            "windows" => run_windows(device, &rest),
            "stop" => {
                device.stop.store(true, Ordering::SeqCst);
                // 无限循环保护：同时停批量指令回放（子线程 50ms 内响应，见 batch.rs）。
                device.worker.request_stop();
                vec!["stop requested".to_string()]
            }
            // 动作命令（click/cr/m/k/press/release/t/s/label/goto）：统一走
            // parse_line_to_command 解析 -> 直接执行单条（不 push，见 run_line
            // 注释的设计决策）。未知命令同样由 parse 兜底（err unknown command）。
            _ => match parse_line_to_command(line, device) {
                Ok(cmd) => self.run_cmd(device, cmd),
                Err(e) => vec![format!("err {e}")],
            },
        }
    }

    /// 直接执行单条命令（不 push 入 main；主人裁定 2026-12-15：动作指令
    /// 通过 run 直接运行，抛弃之前的 push 语义——TCP 逐行协议每条命令独立）。
    fn run_cmd(&mut self, device: &mut AutoDevice, cmd: Command) -> Vec<String> {
        let mut out = vec![ok_msg(&cmd)];
        out.append(&mut cmd.execute(device, &mut self.states));
        out
    }

    /// run <文件路径>：读取文件执行（主人裁定 2026-12-15）。
    /// - 文件以 \n 隔开各指令
    /// - 每个指令前可能包含若干空白字符（trim）
    /// - 第一个非空白字符为 # 开头的行为注释（跳过）
    /// - 流程：stop 清除旧命令 -> parse 每行 -> push 到 main -> execute -> 清空 main
    fn run_file(&mut self, device: &mut AutoDevice, path: &str) -> Vec<String> {
        // 1. stop 清除旧命令（同 stop 命令：置位 device.stop + 停批量回放；
        //    execute 开头会清掉这两个标志再执行新命令）+ 清空 main 缓冲区。
        device.stop.store(true, Ordering::SeqCst);
        device.worker.request_stop();
        self.main.clear();
        self.states.curr = 0;
        self.states.labels.clear();
        // 2. 读取文件内容。
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => return vec![format!("err run: read {path}: {e}")],
        };
        // 3. 逐行处理：trim -> 跳过空行 -> 跳过 # 注释 -> parse -> push 到 main。
        let mut out = vec![];
        for raw in content.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            match parse_line_to_command(trimmed, device) {
                Ok(cmd) => self.main.push(cmd),
                Err(e) => out.push(format!("err run: {e}")),
            }
        }
        // 4. execute 执行整个 main（内部跑完清空 main，见 execute）。
        out.append(&mut self.execute(device));
        out
    }

    /// run_command <dsl指令>：执行短指令（主人裁定 2026-12-15）。
    /// - 短指令以分号分隔（可以多条）
    /// - 例：run_command click 100 100; k 3; label start; goto start
    /// - 过滤空行（如果最后一句以分号结尾，会多出来一个空行）
    /// - 流程：stop 清除旧命令 -> parse 每条 -> push 到 main -> execute -> 清空 main
    fn run_command_cmd(&mut self, device: &mut AutoDevice, dsl: &str) -> Vec<String> {
        // 1. stop 清除旧命令（同 run_file）。
        device.stop.store(true, Ordering::SeqCst);
        device.worker.request_stop();
        self.main.clear();
        self.states.curr = 0;
        self.states.labels.clear();
        // 2. 分号分隔多条短指令，逐条 trim + 过滤空行 + parse -> push 到 main。
        let mut out = vec![];
        for part in dsl.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            match parse_line_to_command(trimmed, device) {
                Ok(cmd) => self.main.push(cmd),
                Err(e) => out.push(format!("err run_command: {e}")),
            }
        }
        // 3. execute 执行整个 main（内部跑完清空 main，见 execute）。
        out.append(&mut self.execute(device));
        out
    }

    /// clicker Instructions::execute 同款循环（主人裁定 2026-12-15 改造）：
    /// - 表跑完（curr >= main.len()）即停（goto+label 模拟循环保留）
    /// - 指令结束（正常完成 / stop / play_stop 中断）统一清空 main + 重置
    ///   states（curr/labels）——main 是 run/run_command 命令组的临时缓冲，
    ///   跑完即清不残留
    /// - clicker_flag（CapsLock）检查已删除（主人裁定方案 A）：中断条件
    ///   只剩 stop / play_stop；sleep 分片与 type 循环里的 clicker_flag
    ///   检查同步删除（见 Command::execute）
    fn execute(&mut self, device: &mut AutoDevice) -> Vec<String> {
        let mut out = vec![];
        // stop 指令也能中断 clicker 循环（clicker 原设计只认 CapsLock）。
        device.stop.store(false, Ordering::SeqCst);
        // 修复（TODO 2.1「C 命令卡死 handle_client」）：进入循环前清全局
        // play_stop（新执行不受之前 stop 影响；submit_play 同款语义），循环
        // 条件增加全局 play_stop 检查。根因：handle_client 的 for line 循环
        // 卡在 execute 里时读不了本连接的 stop 命令，局部 device.stop 无法
        // 被置位 = 死循环；stop 命令经 worker.request_stop() 置位的是全局
        // play_stop（所有连接共享），其他连接发 stop 即可中断卡住的循环。
        device.play_stop.store(false, Ordering::SeqCst);
        // 主人裁定 2026-12-14：开始执行指令时屏蔽键盘鼠标操作（input gate 关闭，
        // 只放行 inject_* 注入事件），避免真人同时动鼠标干扰自动化指令。
        device.app.set_input_gate(false);
        // 主人裁定 2026-12-15（方案 A）：clicker_flag（CapsLock）检查已删除，
        // 循环中断条件只剩 stop / play_stop。
        while !device.stop.load(Ordering::SeqCst) && !device.play_stop.load(Ordering::SeqCst) {
            // 主人裁定 2026-12-14：所有指令默认不重复（表跑完停止），重复靠
            // goto+label。goto 跳回 label 下标后 curr < main.len()，循环继续执行
            // （label→goto 之间的段重复）；表跑完（curr >= main.len()）停止。
            // 无限循环用 Timer 模拟：`label start 31536000s`（1 年 = 365 天秒数）
            // + 末行 `goto start`，一年内 goto 一直跳回 start。
            if self.states.curr >= self.main.len() {
                break;
            }
            let cmd = self.main[self.states.curr].clone();
            self.states.curr += 1;
            out.append(&mut cmd.execute(device, &mut self.states));
        }
        // 主人裁定 2026-12-14：所有中断（表跑完「执行完成」/ stop 中断 /
        // play_stop 中断）都走到这里，统一恢复键盘鼠标响应（input gate 打开，
        // 正常转发真实输入）。
        device.app.set_input_gate(true);
        device.reset_flag();
        out.push(format!("exec done (curr={})", self.states.curr));
        // 主人裁定 2026-12-15：指令结束清空 Vec<Command>（正常完成 + stop/
        // play_stop 中断都清空；run/run_command 的命令组缓冲不残留）。
        self.main.clear();
        self.states.curr = 0;
        self.states.labels.clear();
        out
    }
}

/// rec 指令（结构化录制；DESIGN.md 3.11，接 recording::RecCommand）。
///
/// 阶段 4：`replay` 子指令统一回放路径——parse_recording -> 转 BatchPlan
/// （loop=1 单轮 + speed 缩放 pacing）-> submit 到指令处理子线程
/// （[batch::BatchWorkerHandle::submit_play]），复用 play 的调度/聚焦保持/
/// stop 保护（见 [parse_rec_replay_args] / [rec_to_batch_plan]）。
///
/// 子指令：arm / mark start / mark end / stop [path] / replay <path> [speed] / export。
fn run_rec(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    match rest.first().copied() {
        // 待录：Recorder 进 Arming 态（纯 Motion 不记录，第一个 Button/Key 才录）
        // + 把 Recorder 接到 app 的 tap（attach 幂等，重复调用忽略）。
        Some("arm") => {
            device.rec.lock().unwrap().apply(RecCommand::Arm);
            device.app.attach_recorder(device.rec.clone());
            vec!["rec armed (tap attached; first click/key starts recording)".to_string()]
        }
        // 手动打起点/终点标记（Recording 态插入，回放忽略，编辑用）。
        Some("mark") => match rest.get(1).copied() {
            Some("start") => {
                device.rec.lock().unwrap().apply(RecCommand::MarkStart);
                vec!["rec mark start".to_string()]
            }
            Some("end") => {
                device.rec.lock().unwrap().apply(RecCommand::MarkEnd);
                vec!["rec mark end".to_string()]
            }
            _ => vec!["err rec mark needs start|end".to_string()],
        },
        // 结束录制 + 落盘 JSON（path 缺省：launch 的 record_path > DEFAULT_REC_PATH）。
        // 保存子线程化（rec 架构重构阶段 2）：events 快照 -> 指令处理子线程做
        // json 序列化 + 落盘（batch::BatchWorkerHandle::submit_save，reply channel
        // 等结果）；控制平面 TCP 线程不做文件 IO，响应语义与旧同步保存一致。
        Some("stop") => {
            device.rec.lock().unwrap().apply(RecCommand::Stop);
            let path = rest
                .get(1)
                .map(PathBuf::from)
                .or_else(|| device.app.record_path())
                .unwrap_or_else(|| PathBuf::from(default_rec_path()));
            let events = device.rec.lock().unwrap().events().to_vec();
            match device.worker.submit_save(events, path.clone()) {
                Ok(()) => vec![format!("rec stopped, saved to {}", path.display())],
                Err(e) => vec![format!("err rec save: {e}")],
            }
        }
        // 回放（rec 架构重构阶段 4：统一回放路径）：parse_recording -> 转
        // BatchPlan（loop=1 单轮；speed 映射 pacing 间隔倍率）-> submit 到
        // 指令处理子线程（WorkerJob::Play）。循环展开/按时间序调度/input
        // gate/**回放期间聚焦保持（④.5）**/stop 保护全复用 play 路径；TCP
        // client 线程只解析 + 提交，非阻塞立即响应（异步语义，与 play 统一）。
        // 旧路径（recording::replay 同步回放，TCP 线程阻塞按时间序注入）保留
        // 于 rec-core（record_smoke 等独立验证用），控制平面不再调用——同步
        // 回放无法做聚焦保持（回放期间窗口失活无法干预，阶段 3 遗留问题）。
        // speed 可选（>1 加速：pacing /= speed；解析失败回退 1.0）。
        Some("replay") => match parse_rec_replay_args(rest) {
            Err(e) => vec![e],
            Ok(args) => match recording::parse_recording(&args.path) {
                Err(e) => vec![format!("err rec replay: {e}")],
                Ok(mut rec) => {
                    let n = rec.events.len();
                    // 转 BatchPlan（speed 缩放 pacing）后提交 worker：
                    // submit_play 内部清 play_stop（stop 只停旧 job，不影响
                    // 新提交回放）；device.stop（clicker 循环标志）不在此重置
                    // ——与 play 命令语义一致（回放与 clicker 循环解耦）。
                    let plan = rec_to_batch_plan(&mut rec, args.speed);
                    let pacing = plan.pacing;
                    match device.worker.submit_play(plan) {
                        Ok(()) => vec![format!(
                            "replay submitted: {n} events, pacing={pacing} (async; stop to cancel)"
                        )],
                        Err(e) => vec![format!("err replay submit: {e}")],
                    }
                }
            },
        },
        // 结构化导出（单行紧凑 JSON；主人裁定④留接口供日后图形界面）。
        Some("export") => {
            let json = device.rec.lock().unwrap().export_json_compact();
            vec![format!("rec export: {json}")]
        }
        Some(other) => vec![format!("err unknown rec subcommand: {other}")],
        None => vec![
            "err rec needs <arm|mark start|mark end|stop [path]|replay <path> [speed]|export>"
                .to_string(),
        ],
    }
}

// ---------------------------------------------------------------- rec replay 参数解析 + 转换（阶段 4，纯逻辑供单元测试）

/// rec replay 参数（[parse_rec_replay_args] 输出；run_rec 执行用）。
#[derive(Debug, Clone, PartialEq)]
struct RecReplayArgs {
    /// 录制文件路径（recording json）。
    path: PathBuf,
    /// 回放速度倍率（>1 加速；pacing /= speed，见 [rec_to_batch_plan]）。
    speed: f32,
}

/// rec replay 参数解析（纯逻辑，供单元测试；错误消息 = 用户可见响应行）。
///
/// 语法：`rec replay <path> [speed]`（rest 含子命令 "replay" 本身，
/// [parse_focus_command] 同款约定）：
/// - 缺路径 -> 报错（path 必选）；
/// - speed 缺省/解析失败 -> 1.0（不报错，与旧实现一致：坏参数回退默认而非拒绝）；
/// - speed 下限 0.01（防 0/负数除零——pacing /= speed）。
fn parse_rec_replay_args(rest: &[&str]) -> Result<RecReplayArgs, String> {
    match rest.get(1).copied() {
        None => Err("err rec replay needs <path> [speed]".to_string()),
        Some(p) => {
            let speed = rest
                .get(2)
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(1.0)
                .max(0.01);
            Ok(RecReplayArgs {
                path: PathBuf::from(p),
                speed,
            })
        }
    }
}

/// Recording -> BatchPlan 转换（rec replay 统一回放路径的核心，纯逻辑供单元测试）。
///
/// - loop = 1（[LoopCount::times(1)]）：rec replay 单轮回放（录一次放一次；
///   批量循环由 play 命令的 loop 字段表达，rec replay 不承担）；
/// - pacing 按 speed 缩放：`rec.pacing /= speed`（speed>1 加速 -> 间隔倍率
///   变小 -> 回放变快，与旧同步路径语义一致）；
/// - events 原样（[BatchPlan::from_recording] 克隆；循环展开/ScaleGap/Motion
///   interp 由 worker 的 [crate::recording::expand] 在子线程做，与 play 一致）。
fn rec_to_batch_plan(rec: &mut Recording, speed: f32) -> BatchPlan {
    rec.pacing /= speed;
    BatchPlan::from_recording(rec, LoopCount::times(1))
}

/// play 指令：批量指令 JSON（BatchPlan）-> 指令处理子线程异步回放（阶段 2）。
///
/// 语法：`play <json>`，json 为单行紧凑 BatchPlan：
/// `{"version":2,"loop":N,"events":[...],"pacing":1.0}`
/// （loop：循环次数，0 = 无限循环，缺省 1 次；events：rec-gui 展开 sleep/goto 后
/// 的事件流；pacing：间隔倍率，缺省 1.0。格式定义见 rec_core::batch）。
///
/// 控制平面只做**解析 + 提交**（非阻塞，立即返回响应）；循环展开 / 按时间序
/// 调度 / 模拟命令注入全在子线程（automate-play）做——子线程 CPU 吃满或 sleep
/// 都不阻塞 TCP client 线程与转发线程。`stop` 命令停回放（无限循环保护）。
fn run_play(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    // JSON 单行协议：rest.join(" ") 还原被 split_whitespace 分词的原文
    // （JSON 内部空格恢复；换行不支持——TCP 行协议限制，rec-gui 发紧凑单行）。
    let json = rest.join(" ");
    if json.trim().is_empty() {
        return vec!["err play needs <json>".to_string()];
    }
    match crate::recording::parse_batch_plan(&json) {
        Err(e) => vec![format!("err play: {e}")],
        Ok(plan) => {
            let n = plan.events.len();
            let pacing = plan.pacing;
            let loop_desc = match plan.r#loop.get() {
                Some(k) => format!("{k}x"),
                None => "infinite".to_string(),
            };
            match device.worker.submit_play(plan) {
                Ok(()) => vec![format!(
                    "play submitted: {n} events, loop={loop_desc}, pacing={pacing} (async; stop to cancel)"
                )],
                Err(e) => vec![format!("err play submit: {e}")],
            }
        }
    }
}

/// focus 命令动作（[`parse_focus_command`] 输出；run_focus 执行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusSpec {
    /// 激活窗口（surface 缺省 = proxy 选最佳）。
    On(Option<u32>),
    /// 失活窗口（surface 缺省 = 当前聚焦）。
    Off(Option<u32>),
    /// 修改过滤策略。
    Filter(FocusFilterPolicy),
    /// 查询状态。
    Show,
}

/// focus 命令解析（纯逻辑，供单元测试；错误消息 = 用户可见响应行）。
///
/// 子命令语法：`on [surface]` / `off [surface]` / `filter <policy>` /
/// `show`（surface = app 面 surface id，缺省由 proxy 选）。
fn parse_focus_command(rest: &[&str]) -> Result<FocusSpec, String> {
    match rest.first().copied() {
        Some("on") => Ok(FocusSpec::On(parse_focus_surface(rest.get(1))?)),
        Some("off") => Ok(FocusSpec::Off(parse_focus_surface(rest.get(1))?)),
        Some("filter") => match rest.get(1).copied() {
            Some(name) => FocusFilterPolicy::parse(name)
                .map(FocusSpec::Filter)
                .ok_or_else(|| {
                    format!("err unknown focus filter policy: {name} (default|none|all|focus|unfocus)")
                }),
            None => Err("err focus filter needs <default|none|all|focus|unfocus>".into()),
        },
        Some("show") => Ok(FocusSpec::Show),
        Some(other) => Err(format!("err unknown focus subcommand: {other}")),
        None => Err(
            "err focus needs <on [surface]|off [surface]|filter <default|none|all|focus|unfocus>|show>"
                .into(),
        ),
    }
}

/// focus 指令（rec 架构重构阶段 3：聚焦控制 + 过滤策略）。
///
/// 子指令：
/// - `on [surface]`：激活窗口（合成 pointer+keyboard enter；surface 缺省 =
///   proxy 选当前最佳 surface，commit_count 最多的）。主动激活窗口用
///   （主人需求：允许修改 focus/unfocus 状态，避免某些游戏在后台不运行）。
/// - `off [surface]`：失活窗口（合成 pointer+keyboard leave；surface 缺省 =
///   当前聚焦 surface，无聚焦回退最佳）。
/// - `filter <policy>`：修改 focus/unfocus 过滤策略（default|none|all|focus|
///   unfocus，见 [`FocusFilterPolicy::parse`]；默认 default = unfocus 过滤、
///   focus 不过滤）。
/// - `show`：查询当前过滤策略 + 聚焦状态。
///
/// on/off 经 conn.inject_focus 入队 Action::Focus（非阻塞），转发线程 drain
/// 后即时合成 enter/leave（input.rs 的 execute_action Focus 分支）。
fn run_focus(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    match parse_focus_command(rest) {
        Err(e) => vec![e],
        Ok(FocusSpec::On(surface)) => match device.app.conn().inject_focus(surface, true) {
            Ok(()) => vec![format!("ok focus on{}", format_focus_surface(surface, "best"))],
            Err(e) => vec![format!("err focus on: {e}")],
        },
        Ok(FocusSpec::Off(surface)) => match device.app.conn().inject_focus(surface, false) {
            Ok(()) => vec![format!("ok focus off{}", format_focus_surface(surface, "current"))],
            Err(e) => vec![format!("err focus off: {e}")],
        },
        Ok(FocusSpec::Filter(policy)) => {
            device.app.conn().set_focus_filter_policy(policy);
            vec![format!("ok focus filter {}", policy.name())]
        }
        Ok(FocusSpec::Show) => {
            let conn = device.app.conn();
            vec![format!(
                "focus filter={} focused_surface={:?} app_surface={:?}",
                conn.focus_filter_policy().name(),
                conn.focused_surface(),
                conn.focused_app_surface()
            )]
        }
    }
}

/// capture 命令：截图（kwin ScreenShot2 D-Bus 截图为主；关 feature 回退
/// app 帧捕获），保存 PNG（png crate 编码，主人裁定 2026-12-15：ppm 格式
/// 可能导致图形尺寸过大）。主人「直接使用 capture 功能截图」——不经外部
/// 工具（spectacle 等），走 automate 自身的帧捕获。
/// path 缺省 /me/fakehome/automate/capture.png。
fn run_capture(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    let path = rest
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_capture_path()));
    match capture_frame_locked(device) {
        Ok((frame, source)) => match capture::save_png(&path, &frame) {
            Ok(()) => vec![format!(
                "ok capture ({source}): {} ({}x{}, rgb={})",
                path.display(),
                frame.width,
                frame.height,
                frame.rgb.len()
            )],
            Err(e) => vec![format!("err capture save: {e}")],
        },
        Err(e) => vec![format!("err capture: {e}")],
    }
}

/// capture 截图核心（主人裁定 2026-12-15 抽取，run_capture /
/// run_capture_with_pointing 共用）：自动锁定 uuid（xdg_app_id → window_tracker）
/// 后 CaptureWindow 截图（不必激活窗口）；无 uuid 锁定报错（提示 capture_select
/// 手工绑定）；关 kwin feature 回退 capture_active_window（截当前活跃窗口）；
/// 关 screenshot-dbus feature 走 app 帧捕获（dmabuf/shm，NVIDIA tiled 会报错）。
/// D-Bus 调用放到子线程，防止阻塞主线程 calloop。
/// 返回 (CapturedFrame, 来源描述)；Err = 截图失败 / 无 uuid 锁定。
fn capture_frame_locked(
    device: &mut AutoDevice,
) -> std::result::Result<(crate::proxy::types::CapturedFrame, String), String> {
    #[cfg(feature = "screenshot-dbus")]
    {
        // 窗口记录（kwin feature，主人裁定 2026-12-14）：截图时同步窗口记录表
        // （删关闭的窗口 + 记录新打开的窗口）。KRunner Match 查询放到子线程
        // 防止阻塞主线程。
        #[cfg(feature = "kwin")]
        {
            let windows = device.windows.clone();
            let handle = std::thread::spawn(move || {
                let mut tracker = windows.lock().unwrap();
                tracker.sync_windows()
            });
            if let Ok((removed, added)) = handle.join() {
                if !removed.is_empty() {
                    info!("capture: windows closed, removed {} record(s)", removed.len());
                }
                if !added.is_empty() {
                    info!("capture: new windows recorded: {} window(s)", added.len());
                }
            }
        }
        // 自动锁定 uuid（主人裁定 2026-12-15）：window_tracker 查窗口 UUID，
        // 对自动锁定的 uuid 用 CaptureWindow 截图（不必激活窗口）。
        // 锁定输入 = xdg_app_id 优先，缺失时用 set_title 旁路记录的窗口标题
        // 兜底（bevy 不发 set_app_id——winit 只在 window.name 设置时才发；
        // bevy caption = set_title 值 "bevy-input-client"，KRunner 的 caption
        // 字段同款，caption 匹配输入）。
        // 两级匹配（主人裁定 2026-12-15：bevy caption == xdg_app_id 场景）：
        // ① 先按 app_id 查（xdg_app_id == WM_CLASS 的情况）；② 查不到再按
        // caption 匹配（bevy：WM_CLASS = "wayland" 与 xdg_app_id 不匹配，
        // caption 相同）。
        #[cfg(feature = "kwin")]
        let locked_uuid = {
            let xdg_app_id = device.app.conn().xdg_app_id();
            let window_title = device.app.conn().window_title();
            let windows = device.windows.clone();
            let id = xdg_app_id.or(window_title);
            id.and_then(|id| {
                let tracker = windows.lock().unwrap();
                let uuids = tracker.uuids_for_app(&id);
                if !uuids.is_empty() {
                    return uuids.into_iter().next();
                }
                // app_id 查不到（xdg_app_id 与 WM_CLASS 不匹配），用 caption 匹配。
                tracker.uuids_for_caption(&id).into_iter().next()
            })
        };
        // 有锁定 uuid → capture_window(uuid) 截图；无 uuid → 报错提示。
        #[cfg(feature = "kwin")]
        let uuid_opt = Some(locked_uuid);
        #[cfg(not(feature = "kwin"))]
        let uuid_opt: Option<Option<String>> = None;
        match uuid_opt {
            Some(Some(uuid)) => {
                // clone 一份给 closure（move），format! 用原来的 uuid。
                let uuid_for_thread = uuid.clone();
                let handle = std::thread::spawn(move || screenshot_dbus::capture_window(&uuid_for_thread));
                match handle.join() {
                    Ok(Ok((rgb, w, h))) => {
                        let frame = crate::proxy::types::CapturedFrame {
                            width: w,
                            height: h,
                            rgb,
                            stride: w.saturating_mul(capture::BYTES_PER_PIXEL as u32),
                        };
                        Ok((frame, format!("kwin ScreenShot2 dbus, uuid={uuid}")))
                    }
                    Ok(Err(e)) => Err(format!("capture: {e}")),
                    Err(_) => Err("capture: screenshot thread panicked".to_string()),
                }
            }
            Some(None) => Err(
                "no window uuid locked (app has no recorded window; \
                 use capture_select <uuid> to bind manually)"
                    .to_string(),
            ),
            None => {
                // 关 kwin feature：回退 capture_active_window（截当前活跃窗口）。
                let handle = std::thread::spawn(|| screenshot_dbus::capture_active_window());
                match handle.join() {
                    Ok(Ok((rgb, w, h))) => {
                        let frame = crate::proxy::types::CapturedFrame {
                            width: w,
                            height: h,
                            rgb,
                            stride: w.saturating_mul(capture::BYTES_PER_PIXEL as u32),
                        };
                        Ok((frame, "kwin ScreenShot2 dbus (active window)".to_string()))
                    }
                    Ok(Err(e)) => Err(format!("capture: {e}")),
                    Err(_) => Err("capture: screenshot thread panicked".to_string()),
                }
            }
        }
    }
    // 默认（关 screenshot-dbus feature）：dmabuf/shm 读回（NVIDIA tiled 会报错）。
    #[cfg(not(feature = "screenshot-dbus"))]
    {
        match device.app.capture() {
            Ok(frame) => Ok((frame, "app frame capture".to_string())),
            Err(e) => Err(format!("capture: {e}")),
        }
    }
}

/// capture_with_pointing <x> <y> [color]：截图 + 以 (x, y) 为中心画准星
/// （主人裁定 2026-12-15）。目的：允许模型检查某个点击坐标是否的确是自己
/// 希望的坐标。
///
/// - x, y：准星中心坐标（surface-local 像素，与 move_abs / TappedEvent::Motion
///   同语义）；
/// - color：准星颜色（0xRRGGBBAA，低 8 位 alpha），缺省 0xFF000080（红，半透明）；
///   支持 0xABCDEF80 或不带 0x 的十六进制（二者都按十六进制理解，见
///   [`parse_color`]）；
/// - 输出路径固定 /me/fakehome/automate/capture.png（与 capture 同默认路径）。
///
/// 截图逻辑复用 capture（自动锁定 uuid + CaptureWindow，不必激活窗口）。
/// 准星 = 十字线（水平线 + 垂直线），颜色 alpha blending 混合到 RGB 像素
/// （out = src * alpha + dst * (1 - alpha)），保存 PNG。
fn run_capture_with_pointing(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    let (Some(xs), Some(ys)) = (rest.first(), rest.get(1)) else {
        return vec!["err capture_with_pointing needs <x> <y> [color]".to_string()];
    };
    let (Ok(x), Ok(y)) = (xs.parse::<f64>(), ys.parse::<f64>()) else {
        return vec!["err capture_with_pointing: x y must be numbers".to_string()];
    };
    let color = match rest.get(2) {
        Some(c) => match parse_color(c) {
            Some(c) => c,
            None => return vec![format!("err capture_with_pointing: bad color {c}")],
        },
        None => DEFAULT_POINTING_COLOR,
    };
    let path = PathBuf::from(default_capture_path());
    match capture_frame_locked(device) {
        Ok((mut frame, source)) => {
            draw_crosshair(
                &mut frame.rgb,
                frame.width as usize,
                frame.height as usize,
                x,
                y,
                color,
                CROSSHAIR_RADIUS,
                CROSSHAIR_WIDTH,
            );
            match capture::save_png(&path, &frame) {
                Ok(()) => vec![format!(
                    "ok capture_with_pointing ({source}): {} ({}x{}, rgb={}, pointing={x},{y})",
                    path.display(),
                    frame.width,
                    frame.height,
                    frame.rgb.len()
                )],
                Err(e) => vec![format!("err capture_with_pointing save: {e}")],
            }
        }
        Err(e) => vec![format!("err capture_with_pointing: {e}")],
    }
}

/// capture_with_pointing 默认准星颜色：RGBA 0xFF000080（红，alpha=0x80 半透明）。
const DEFAULT_POINTING_COLOR: u32 = 0xFF000080;
/// 准星半径（十字线半长，像素）：水平/垂直线从中心向两侧各延伸该值。
const CROSSHAIR_RADIUS: i64 = 20;
/// 准星线宽（像素）：十字线从中心行向下延伸该值。
const CROSSHAIR_WIDTH: i64 = 2;

/// 解析准星颜色（主人裁定 2026-12-15）：
/// - **六位颜色**（RRGGBB）：解析成 RGB，alpha 默认为 0x80（0xRRGGBB80）
/// - **八位颜色**（RRGGBBAA）：使用 RGBA（低 8 位 alpha）
/// 支持 0x 前缀或不带 0x 的十六进制（二者都按十六进制理解）。
/// 其他长度报错（bad color）。
fn parse_color(s: &str) -> Option<u32> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    match s.len() {
        // 六位颜色（RRGGBB）：解析成 RGB，alpha 默认为 0x80（RRGGBB80）。
        6 => {
            let rgb = u32::from_str_radix(s, 16).ok()?;
            Some((rgb << 8) | 0x80)
        }
        // 八位颜色（RRGGBBAA）：使用 RGBA（低 8 位 alpha）。
        8 => u32::from_str_radix(s, 16).ok(),
        // 其他长度报错。
        _ => None,
    }
}

/// 准星绘制：以 (cx, cy) 为中心画十字线（水平线 + 垂直线），颜色 alpha
/// blending 混合到 RGB 像素（out = src * alpha + dst * (1 - alpha)）。
///
/// 颜色布局 0xRRGGBBAA（低 8 位 alpha，主人裁定 2026-12-15：「color 默认
/// 0xFF000080（RGBA，alpha=0x80）」「颜色输入支持 0xABCDEF80」——最后两位
/// 是 alpha）。
///
/// - cx, cy：准星中心（f64 surface-local 像素坐标，round 取整定位）；
/// - color：0xRRGGBBAA（低 8 位 alpha）；
/// - size：十字线半径（每方向半长，像素）；
/// - line_width：线宽（像素，从中心行向下延伸）。
/// 超出截图范围的像素跳过（越界安全）。中心像素被水平线 + 垂直线各混合一次
/// （十字线交叉处颜色叠加加深，视觉更醒目）。
fn draw_crosshair(
    rgb: &mut Vec<u8>,
    width: usize,
    height: usize,
    cx: f64,
    cy: f64,
    color: u32,
    size: i64,
    line_width: i64,
) {
    let alpha = (color & 0xFF) as f64 / 255.0;
    let sr = ((color >> 24) & 0xFF) as f64;
    let sg = ((color >> 16) & 0xFF) as f64;
    let sb = ((color >> 8) & 0xFF) as f64;
    let cx = cx.round() as i64;
    let cy = cy.round() as i64;
    // 线宽：从中心行向下延伸 line_width 行（line_width=2 -> {0, 1} = 中心行 + 下一行）。
    let w_end = line_width - 1;
    // 水平线：x 从 cx - size 到 cx + size，y 向下加宽。
    for dx in -size..=size {
        let px = cx + dx;
        if px < 0 || px >= width as i64 {
            continue;
        }
        for dy in 0..=w_end {
            let py = cy + dy;
            if py >= 0 && py < height as i64 {
                blend_pixel(rgb, width, px as usize, py as usize, sr, sg, sb, alpha);
            }
        }
    }
    // 垂直线：y 从 cy - size 到 cy + size，x 向下加宽。
    for dy in -size..=size {
        let py = cy + dy;
        if py < 0 || py >= height as i64 {
            continue;
        }
        for dx in 0..=w_end {
            let px = cx + dx;
            if px >= 0 && px < width as i64 {
                blend_pixel(rgb, width, px as usize, py as usize, sr, sg, sb, alpha);
            }
        }
    }
}

/// alpha blending 混合单像素：out = src * alpha + dst * (1 - alpha)。
/// 调用方保证 px/py 在截图范围内（越界判断在 [`draw_crosshair`]）。
fn blend_pixel(
    rgb: &mut Vec<u8>,
    width: usize,
    px: usize,
    py: usize,
    sr: f64,
    sg: f64,
    sb: f64,
    alpha: f64,
) {
    let idx = (py * width + px) * capture::BYTES_PER_PIXEL;
    for (i, s) in [sr, sg, sb].iter().enumerate() {
        let dst = rgb[idx + i] as f64;
        rgb[idx + i] = (s * alpha + dst * (1.0 - alpha)).round() as u8;
    }
}

/// windows 命令（kwin feature，主人裁定 2026-12-14）：用 KRunner Match 查询窗口列表。
///
/// 测试 app_id 自动获取窗口：查询当前所有窗口的 UUID + caption + app_id。
/// KRunner Match 查询是 D-Bus 同步调用，放到子线程防止阻塞主线程 calloop。
#[cfg(feature = "kwin")]
fn run_windows(device: &mut AutoDevice, _rest: &[&str]) -> Vec<String> {
    let _ = device;
    let handle = std::thread::spawn(|| window_tracker::query_all_window_uuids());
    match handle.join() {
        Ok(Ok(uuids)) => {
            if uuids.is_empty() {
                vec!["windows: (no windows found)".to_string()]
            } else {
                let mut out = vec![format!("windows: {} found", uuids.len())];
                for uuid in uuids.iter().take(WINDOWS_QUERY_DISPLAY_LIMIT) {
                    out.push(format!("  {uuid}"));
                }
                out
            }
        }
        Ok(Err(e)) => vec![format!("err windows: {e}")],
        Err(_) => vec!["err windows: query thread panicked".to_string()],
    }
}

/// capture_select <uuid> [path]：按 KWin 窗口 UUID 截图（CaptureWindow，
/// **不必激活窗口**）。参数从 `<pid>.<fd>` 改成 `<uuid>`（主人裁定 2026-12-15）。
///
/// 用 org.kde.KWin.ScreenShot2 的 CaptureWindow(handle=QUuid) 接口按窗口
/// UUID 截图（KWin 缩略图同款能力，不受窗口激活状态影响）。锁定出错
/// （截图失败）时日志报错；run_capture（capture 命令）自动锁定 uuid 后
/// 复用本函数的截图逻辑。
///
/// path 缺省 /me/fakehome/automate/capture.png。
fn run_capture_select(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    // capture_select 按 UUID 截图，不需要 device（不绑定连接）；保留参数
    // 为了接口一致（run_capture 复用截图逻辑时传 device）。
    let _ = &device;
    let Some(uuid) = rest.first() else {
        return vec!["err capture_select needs <uuid>".to_string()];
    };
    let path = rest
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_capture_path()));
    // screenshot-dbus feature：用 CaptureWindow 按 UUID 截图。
    #[cfg(feature = "screenshot-dbus")]
    {
        let uuid_owned = uuid.to_string();
        // D-Bus 调用放到子线程，防止阻塞主线程（同 run_capture 约定）。
        let handle = std::thread::spawn(move || screenshot_dbus::capture_window(&uuid_owned));
        return match handle.join() {
            Ok(Ok((rgb, w, h))) => {
                let frame = crate::proxy::types::CapturedFrame {
                    width: w,
                    height: h,
                    rgb,
                    stride: w.saturating_mul(capture::BYTES_PER_PIXEL as u32),
                };
                match capture::save_png(&path, &frame) {
                    Ok(()) => vec![format!(
                        "ok capture_select {uuid} saved: {} ({}x{}, rgb={})",
                        path.display(),
                        w,
                        h,
                        frame.rgb.len()
                    )],
                    Err(e) => vec![format!("err capture_select save: {e}")],
                }
            }
            Ok(Err(e)) => vec![format!("err capture_select: {e}")],
            Err(_) => vec!["err capture_select: screenshot thread panicked".to_string()],
        };
    }
    // 默认（关 screenshot-dbus feature）：报错提示。
    #[cfg(not(feature = "screenshot-dbus"))]
    {
        let _ = (device, path);
        vec!["err capture_select needs screenshot-dbus feature".to_string()]
    }
}

/// 解析 focus on/off 的 surface 参数：缺省 None（proxy 选最佳/当前聚焦）；
/// 非数字报错（TCP 行协议，surface 是 app 面 surface id）。
fn parse_focus_surface(arg: Option<&&str>) -> Result<Option<u32>, String> {
    match arg {
        None => Ok(None),
        Some(s) => s
            .parse::<u32>()
            .map(Some)
            .map_err(|e| format!("bad surface {s}: {e}")),
    }
}

/// 聚焦目标描述（响应行用）：显式 surface 或「proxy 选」的缺省说明。
fn format_focus_surface(surface: Option<u32>, fallback: &str) -> String {
    match surface {
        Some(s) => format!(" surface={s}"),
        None => format!(" (proxy picks {fallback} surface)"),
    }
}

impl Command {
    fn execute(&self, device: &mut AutoDevice, states: &mut States) -> Vec<String> {
        match self {
            Command::Click(x, y) => {
                device.click(*x, *y);
                vec![format!("click {x},{y}")]
            }
            Command::ClickRight(x, y) => {
                device.click_right(*x, *y);
                vec![format!("clickright {x},{y}")]
            }
            Command::Move(x, y) => {
                device.move_abs(*x, *y);
                vec![format!("move {x},{y}")]
            }
            Command::Sleep(dur) => {
                // clicker SLP_CHK_DUR 语义：长睡眠分片睡，期间可被 stop 中断。
                // 修复（TODO 2.1）：分片同时检查全局 play_stop（stop 命令经其他
                // 连接置位），长睡眠期间也能被 stop 中断（最多 1 秒延迟）。
                // 主人裁定 2026-12-15（方案 A）：clicker_flag（CapsLock）检查
                // 已删除，只保留 play_stop 检查。
                const SLP_CHK_DUR: Duration = Duration::from_secs(1);
                if *dur < SLP_CHK_DUR {
                    std::thread::sleep(*dur);
                } else {
                    let target = Instant::now() + *dur;
                    while let Some(rem) = target.checked_duration_since(Instant::now()) {
                        std::thread::sleep(SLP_CHK_DUR.min(rem));
                        if device.play_stop.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                }
                vec![format!("slept {dur:?}")]
            }
            Command::Key(code) => {
                device.click_key(*code);
                vec![format!("key {code}")]
            }
            // 临时 press/release（temp-key-inject feature，主人裁定 2026-12-15）：
            // 单独发送 press 或 release 事件，用于 Alt stuck 排查。
            #[cfg(feature = "temp-key-inject")]
            Command::PressKey(code) => {
                device.click_key_press(*code);
                vec![format!("press {code}")]
            }
            #[cfg(feature = "temp-key-inject")]
            Command::ReleaseKey(code) => {
                device.click_key_release(*code);
                vec![format!("release {code}")]
            }
            Command::Type(codes) => {
                // 主人裁定 2026-12-15（方案 A）：clicker_flag（CapsLock）检查
                // 已删除，逐键循环不再检查中断标志。
                let mut n = 0;
                for code in codes.iter().copied() {
                    device.click_key(code);
                    n += 1;
                }
                vec![format!("typed {n} chars")]
            }
            Command::Label { name, data } => {
                match data {
                    LabelData::Timer(dur) => {
                        states.labels.insert(name.clone(), LabelVar::Timer(states.curr, Instant::now() + *dur));
                    }
                    LabelData::Counter(cnt) => {
                        states.labels.insert(name.clone(), LabelVar::Counter(states.curr, *cnt));
                    }
                    LabelData::Comment => {}
                }
                vec![format!("label {name}")]
            }
            Command::Goto { name, flag: _ } => {
                // clicker 语义：Timer 到期前跳；Counter 先减再判 >=0 跳。
                let mut jump = None;
                match states.labels.get(name.as_str()) {
                    Some(LabelVar::Timer(ins, target)) => {
                        if Instant::now() <= *target {
                            jump = Some(*ins);
                        }
                    }
                    Some(LabelVar::Counter(ins, cnt)) => {
                        if *cnt - 1 >= 0 {
                            jump = Some(*ins);
                        }
                    }
                    _ => (),
                }
                if let Some(LabelVar::Counter(_, c)) = states.labels.get_mut(name.as_str()) {
                    *c -= 1;
                }
                if let Some(ins) = jump {
                    states.curr = ins;
                }
                vec![format!("goto {name}")]
            }
        }
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Click(x, y) => write!(f, "click {x},{y}"),
            Command::ClickRight(x, y) => write!(f, "cr {x},{y}"),
            Command::Move(x, y) => write!(f, "move {x},{y}"),
            Command::Sleep(d) => write!(f, "sleep {d:?}"),
            Command::Key(k) => write!(f, "key {k}"),
            Command::Type(c) => write!(f, "type {:?} chars", c.len()),
            // 临时 press/release（temp-key-inject feature）。
            #[cfg(feature = "temp-key-inject")]
            Command::PressKey(k) => write!(f, "press {k}"),
            #[cfg(feature = "temp-key-inject")]
            Command::ReleaseKey(k) => write!(f, "release {k}"),
            Command::Label { name, data } => write!(f, "label {name} {data:?}"),
            Command::Goto { name, .. } => write!(f, "goto {name}"),
        }
    }
}

/// 键名 -> evdev 码（复用 proxy::input::keycode_for_key 权威映射；None = 未知键名）。
/// 原 kwin-mouse-loc::device::parse 已移除（M2 遗留鼠标控制器 crate，有鼠标控制副作用）。
fn parse_key(name: &str) -> Option<u32> {
    crate::proxy::keycode_for_key(name)
}

// ---------------------------------------------------------------- 注入消费线程

/// spawn 注入消费线程（DESIGN.md 7.3）：poll pipe 等 wake → drain 队列 →
/// ControlledApp 注入 API。
///
/// Phase 5 替代旧「calloop 主线程 apply_injections」（smithay seat handle 仅主线程）：
/// proxy 句柄线程安全，注入可在任意线程做；保留 InjectionQueue + pipe wake 维持
/// clicker DSL 的「控制线程 push → 消费线程 drain」执行模型（事件串行，避免交错）。
pub fn spawn_injection_consumer(
    app: ControlledApp,
    queue: Arc<InjectionQueue>,
    loc: Arc<Mutex<(f64, f64)>>,
) {
    std::thread::Builder::new()
        .name(INJECT_THREAD_NAME.into())
        .spawn(move || {
            info!("injection consumer started");
            loop {
                // 阻塞等 pipe 可读（push 写 1 字节唤醒；EINTR 重试）。
                wait_wake(queue.wake_read);
                // 调试日志（主人 2026-12-15 键盘注入 bug 定位）：poll 返回后记录。
                tracing::debug!("inject consumer: wait_wake returned, draining");
                queue.drain_wake();
                let items = queue.take_all();
                // 调试日志：take_all 的 items 数量。
                tracing::debug!("inject consumer: take_all {} item(s)", items.len());
                for item in items {
                    apply_injection(&app, item, &loc);
                }
            }
        })
        .expect("could not start injection consumer thread");
}

/// poll 阻塞等 fd 可读（pipe 非阻塞，read 不能阻塞等；用 poll 等唤醒）。
fn wait_wake(fd: libc::c_int) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: pfd 指向合法栈结构；fd 是 InjectionQueue 的 pipe 读端（进程生命周期内有效）。
        let ret = unsafe { libc::poll(&mut pfd, 1, -1) };
        if ret >= 0 {
            return;
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        // 其他错误（fd 关闭等）：退出消费线程（seat shutdown 后无意义）。
        warn!("injection consumer poll failed: {e}");
        return;
    }
}

/// 单条注入：Injection -> ControlledApp 注入 API（DESIGN.md 3.11 映射）。
///
/// 注入失败（app 未 bind 输入对象 / 连接断开）只 warn 不 panic（DESIGN.md 5：
/// 调用方可重试或放弃；控制平面不因单次注入失败崩溃）。
/// 注入成功（enqueue 成功 = 连接活着 = 绑定有效）后置 auto_rule_disabled：
/// 分辨率自动连接规则失效（主人裁定 2026-12-12）。
fn apply_injection(app: &ControlledApp, item: Injection, loc: &Arc<Mutex<(f64, f64)>>) {
    match item {
        Injection::Motion { loc: (x, y) } => {
            match app.conn().inject_motion(x, y) {
                Ok(()) => app.mark_binding_confirmed(),
                Err(e) => warn!("inject_motion failed: {e}"),
            }
            *loc.lock().unwrap() = (x, y);
            // 坐标外发共享内存（主人裁定 2026-12-21）：loc 更新点顺手写
            // /automate-mouse-<pid>（seqlock；未初始化时 no-op）。
            mouse_shm::write_mouse_loc(x, y);
        }
        Injection::Button { btn, pressed } => {
            // Button 事件需要坐标：用 loc_tracker 当前指针位置（Motion 时更新；
            // click 指令先 move_abs 再 click，坐标已就位）。
            let (x, y) = *loc.lock().unwrap();
            match app.conn().inject_button(x, y, btn, pressed) {
                Ok(()) => app.mark_binding_confirmed(),
                Err(e) => warn!("inject_button failed: {e}"),
            }
        }
        Injection::Key { code, pressed } => {
            // keycode -> KeyCombo：复用 recording.rs 权威 evdev 表（KEYCODE_TO_KEY），
            // 别用 30+(ch-'a') 线性算（非连续字母 bug，Phase 3 已修）。
            let key = recording::keycode_to_key(code);
            let combo = KeyCombo {
                modifiers: ModMask::EMPTY,
                key,
            };
            match app.conn().inject_key(&combo, pressed) {
                Ok(()) => app.mark_binding_confirmed(),
                Err(e) => warn!("inject_key failed: {e}"),
            }
        }
    }
}

// ---------------------------------------------------------------- 单元测试（focus 命令解析，阶段 3）

#[cfg(test)]
mod tests {
    use super::*;

    /// parse_focus_surface：缺省 None；合法数字 Some；非数字/负数报错。
    #[test]
    fn parse_focus_surface_arg() {
        assert_eq!(parse_focus_surface(None), Ok(None));
        assert_eq!(parse_focus_surface(Some(&"100")), Ok(Some(100)));
        assert!(parse_focus_surface(Some(&"abc")).is_err());
        assert!(parse_focus_surface(Some(&"-1")).is_err()); // 负数拒绝
        assert!(parse_focus_surface(Some(&"")).is_err()); // 空串拒绝
    }

    /// parse_focus_command：子命令分发 + 参数解析（on/off surface、filter
    /// 策略、show、错误路径）。
    #[test]
    fn parse_focus_command_dispatch() {
        // on/off：缺省 surface = None；带 surface = Some。
        assert_eq!(parse_focus_command(&["on"]), Ok(FocusSpec::On(None)));
        assert_eq!(parse_focus_command(&["on", "100"]), Ok(FocusSpec::On(Some(100))));
        assert_eq!(parse_focus_command(&["off"]), Ok(FocusSpec::Off(None)));
        assert_eq!(parse_focus_command(&["off", "5"]), Ok(FocusSpec::Off(Some(5))));
        // filter：五种策略名。
        assert_eq!(
            parse_focus_command(&["filter", "default"]),
            Ok(FocusSpec::Filter(FocusFilterPolicy::Default))
        );
        assert_eq!(
            parse_focus_command(&["filter", "none"]),
            Ok(FocusSpec::Filter(FocusFilterPolicy::Pass))
        );
        assert_eq!(
            parse_focus_command(&["filter", "all"]),
            Ok(FocusSpec::Filter(FocusFilterPolicy::Block))
        );
        assert_eq!(
            parse_focus_command(&["filter", "focus"]),
            Ok(FocusSpec::Filter(FocusFilterPolicy::FocusOnly))
        );
        assert_eq!(
            parse_focus_command(&["filter", "unfocus"]),
            Ok(FocusSpec::Filter(FocusFilterPolicy::UnfocusOnly))
        );
        // show。
        assert_eq!(parse_focus_command(&["show"]), Ok(FocusSpec::Show));
        // 错误路径：缺策略 / 未知策略 / 缺子命令 / 未知子命令 / 非法 surface。
        assert!(parse_focus_command(&["filter"]).is_err());
        assert!(parse_focus_command(&["filter", "xx"]).is_err());
        assert!(parse_focus_command(&[]).is_err());
        assert!(parse_focus_command(&["xx"]).is_err());
        assert!(parse_focus_command(&["on", "abc"]).is_err());
    }

    /// 错误消息可读性：未知策略/子命令的 err 消息含提示。
    #[test]
    fn parse_focus_command_error_messages() {
        let err = parse_focus_command(&["filter", "xx"]).unwrap_err();
        assert!(err.contains("unknown focus filter policy"));
        let err = parse_focus_command(&["xx"]).unwrap_err();
        assert!(err.contains("unknown focus subcommand"));
        let err = parse_focus_command(&[]).unwrap_err();
        assert!(err.contains("focus needs"));
    }

    // ------------------------------------------------------------------
    // 阶段 4：rec replay 参数解析 + Recording -> BatchPlan 转换
    // ------------------------------------------------------------------

    /// parse_rec_replay_args：路径必选；speed 缺省 1.0、可解析、下限 0.01、
    /// 坏值回退 1.0（与旧实现一致：坏 speed 不报错回退默认）。
    #[test]
    fn parse_rec_replay_args_path_and_speed() {
        // 缺路径报错。
        let err = parse_rec_replay_args(&["replay"]).unwrap_err();
        assert!(err.contains("rec replay needs"));
        // 缺 speed：回退 1.0。
        let a = parse_rec_replay_args(&["replay", "rec.json"]).unwrap();
        assert_eq!(a.path, PathBuf::from("rec.json"));
        assert!((a.speed - 1.0).abs() < f32::EPSILON);
        // speed 解析。
        let a = parse_rec_replay_args(&["replay", "rec.json", "2.5"]).unwrap();
        assert!((a.speed - 2.5).abs() < f32::EPSILON);
        // speed 下限：0 / 负数 -> 0.01（防 pacing /= speed 除零）。
        let a = parse_rec_replay_args(&["replay", "rec.json", "0"]).unwrap();
        assert!((a.speed - 0.01).abs() < f32::EPSILON);
        let a = parse_rec_replay_args(&["replay", "rec.json", "-3"]).unwrap();
        assert!((a.speed - 0.01).abs() < f32::EPSILON);
        // speed 坏值（非数字）：回退 1.0。
        let a = parse_rec_replay_args(&["replay", "rec.json", "xx"]).unwrap();
        assert!((a.speed - 1.0).abs() < f32::EPSILON);
    }

    /// rec_to_batch_plan：loop=1 单轮；pacing 按 speed 缩放（speed>1 加速 =
    /// 间隔倍率变小）；events 原样克隆（原 rec 未被消费）。
    #[test]
    fn rec_to_batch_plan_conversion() {
        let mut rec = Recording {
            version: crate::recording::RECORDING_VERSION,
            events: vec![
                crate::recording::RecordEvent::Motion { x: 1.0, y: 2.0, delta_ms: 0, interp: false },
                crate::recording::RecordEvent::Button { btn: device::BTN_LEFT, pressed: true, delta_ms: 100, pos: Some([1.0, 2.0]) },
            ],
            pacing: 2.0,
        };
        // speed=1：pacing 不变。
        let plan = rec_to_batch_plan(&mut rec, 1.0);
        assert_eq!(plan.r#loop.get(), Some(1));
        assert!((plan.pacing - 2.0).abs() < f32::EPSILON);
        assert_eq!(plan.events.len(), 2);
        // speed=2：pacing /= 2（加速，间隔倍率减半）。
        let plan = rec_to_batch_plan(&mut rec, 2.0);
        assert!((plan.pacing - 1.0).abs() < f32::EPSILON);
        // speed=4：pacing 再 /= 4。
        let plan = rec_to_batch_plan(&mut rec, 4.0);
        assert!((plan.pacing - 0.25).abs() < f32::EPSILON);
        // events 克隆（plan 与原 rec 独立）。
        assert_eq!(plan.events, rec.events);
    }

    /// rec replay JSON round-trip：Recording JSON -> parse（serde 等价路径）->
    /// rec_to_batch_plan（loop=1 + pacing 缩放）。
    #[test]
    fn rec_replay_json_to_plan() {
        let json = r#"{"version":2,"events":[{"Motion":{"x":1.0,"y":2.0,"delta_ms":0,"interp":false}}],"pacing":1.0}"#;
        let mut rec: Recording = serde_json::from_str(json).unwrap();
        let plan = rec_to_batch_plan(&mut rec, 2.0);
        assert_eq!(plan.r#loop.get(), Some(1));
        assert!((plan.pacing - 0.5).abs() < f32::EPSILON);
        assert_eq!(plan.events.len(), 1);
    }

    // ------------------------------------------------------------------
    // 端口落盘（ports 文件夹存储，主人裁定 2026-12-11：port 单文件 -> ports/<port>）
    // ------------------------------------------------------------------

    /// 独立临时目录（测试并行跑，按 tag 区分避免互踩）。
    fn tmp_port_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("automate-port-test-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// write_port_files_in：ports/<port> 文件存在 + 内容 = pid；info.json 存在；
    /// 旧 port/pid 文件不再写（废弃）。
    #[test]
    fn write_port_files_creates_ports_folder() {
        let dir = tmp_port_dir("write");
        write_port_files_in(&dir, 41419).unwrap();
        // ports/<port>：文件名 = 端口号，内容 = 当前进程 pid（crash 残留检测依据）。
        let port_file = dir.join(PORTS_DIR_NAME).join("41419");
        assert!(port_file.exists());
        let content = std::fs::read_to_string(&port_file).unwrap();
        assert_eq!(content.trim(), std::process::id().to_string());
        // info.json：运行时信息（含 port/pid/build_time/wayland_display）。
        assert!(dir.join("info.json").exists());
        // 旧 port/pid 文件不再写（废弃：ports/<port> 内容 = pid 覆盖 pid 文件功能）。
        assert!(!dir.join("port").exists());
        assert!(!dir.join("pid").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// remove_port_files_in：删 ports/<port>（幂等，重复删不报错）；顺带删旧
    /// port/pid 残留；info.json 保留；目录不存在也不报错。
    #[test]
    fn remove_port_files_is_idempotent() {
        let dir = tmp_port_dir("remove");
        // 模拟残留：旧 port/pid 文件 + 新 ports/<port>。
        std::fs::write(dir.join("port"), "41419\n").unwrap();
        std::fs::write(dir.join("pid"), "123\n").unwrap();
        write_port_files_in(&dir, 41419).unwrap();
        remove_port_files_in(&dir, 41419);
        assert!(!dir.join(PORTS_DIR_NAME).join("41419").exists());
        assert!(!dir.join("port").exists());
        assert!(!dir.join("pid").exists());
        assert!(dir.join("info.json").exists()); // info.json 保留（非端口占用标记）
        // 幂等：重复删不报错（文件已不存在，remove_file NotFound 忽略）。
        remove_port_files_in(&dir, 41419);
        // 端口文件路径不存在也幂等（不 panic 不报错）。
        remove_port_files_in(&dir, 9999);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 多端口：两个端口文件并存；删一个只删一个（未来多 control plane 设计）。
    #[test]
    fn remove_port_files_supports_multiple_ports() {
        let dir = tmp_port_dir("multi");
        write_port_files_in(&dir, 41419).unwrap();
        write_port_files_in(&dir, 44135).unwrap();
        assert!(dir.join(PORTS_DIR_NAME).join("41419").exists());
        assert!(dir.join(PORTS_DIR_NAME).join("44135").exists());
        // 删 41419：只删 41419，44135 保留。
        remove_port_files_in(&dir, 41419);
        assert!(!dir.join(PORTS_DIR_NAME).join("41419").exists());
        assert!(dir.join(PORTS_DIR_NAME).join("44135").exists());
        remove_port_files_in(&dir, 44135);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------------------------
    // capture_with_pointing：颜色解析 + 准星绘制（主人裁定 2026-12-15）
    // ------------------------------------------------------------------

    /// parse_color（主人裁定 2026-12-15）：
    /// - 八位颜色（RRGGBBAA）：使用 RGBA（低 8 位 alpha）
    /// - 六位颜色（RRGGBB）：解析成 RGB，alpha 默认为 0x80（RRGGBB80）
    /// - 0x 前缀 / 不带 0x 的十六进制（二者都按十六进制理解）
    /// - 非法值 / 空串 / 仅前缀 / 其他长度返回 None
    #[test]
    fn parse_color_hex_with_and_without_prefix() {
        // 八位颜色（RRGGBBAA）：使用 RGBA。
        assert_eq!(parse_color("0xFF000080"), Some(0xFF000080));
        assert_eq!(parse_color("FF000080"), Some(0xFF000080));
        // 六位颜色（RRGGBB）：解析成 RGB，alpha 默认为 0x80（RRGGBB80）。
        assert_eq!(parse_color("0x123456"), Some(0x12345680));
        assert_eq!(parse_color("123456"), Some(0x12345680));
        assert_eq!(parse_color("0xff0000"), Some(0xff000080));
        // 非法值 / 空串 / 仅前缀 / 其他长度返回 None。
        assert_eq!(parse_color("xyz"), None);
        assert_eq!(parse_color(""), None);
        assert_eq!(parse_color("0x"), None);
        assert_eq!(parse_color("1234"), None);  // 四位（其他长度）
        assert_eq!(parse_color("1234567"), None);  // 七位（其他长度）
    }

    /// draw_crosshair：十字线 alpha blending（红 0xFF000080，alpha=0x80，
    /// 混合到全黑帧 out = round(255 * 128/255) = 128）；线宽 1 只画中心
    /// 行/列；中心像素被水平线 + 垂直线各混合一次（128 + round(128 * 0.498)
    /// = 192）；越界安全（中心在角落不 panic）。
    #[test]
    fn draw_crosshair_blends_and_clips() {
        // 21x21 全黑帧。
        let (w, h) = (21usize, 21usize);
        let mut rgb = vec![0u8; w * h * 3];
        // 中心 (10, 10)，半径 2，线宽 1。
        draw_crosshair(&mut rgb, w, h, 10.0, 10.0, 0xFF000080, 2, 1);
        // alpha = 0x80/255；out = round(255 * 128/255) = 128。
        let expect = (255.0_f64 * 128.0 / 255.0).round() as u8;
        // 水平线：x ∈ [8, 12]，y = 10；垂直线：y ∈ [8, 12]，x = 10。
        // 中心 (10, 10) 被两条线各混合一次，单独断言（192）。
        for x in 8..=12usize {
            if x == 10 {
                continue;
            }
            let idx = (10 * w + x) * 3;
            assert_eq!(rgb[idx], expect); // R
            assert_eq!(rgb[idx + 1], 0); // G
            assert_eq!(rgb[idx + 2], 0); // B
        }
        for y in 8..=12usize {
            if y == 10 {
                continue;
            }
            let idx = (y * w + 10) * 3;
            assert_eq!(rgb[idx], expect);
        }
        // 中心像素：水平线 + 垂直线各混合一次 -> 128 + round(128 * (1 - 128/255)) = 192。
        let center = (255.0_f64 * 128.0 / 255.0 + 128.0 * (1.0 - 128.0 / 255.0)).round() as u8;
        let idx = (10 * w + 10) * 3;
        assert_eq!(rgb[idx], center);
        // 非十字线像素不受影响。
        let idx = (12 * w + 12) * 3;
        assert_eq!(rgb[idx], 0);
        // 越界安全：中心在角落，准星超出范围不 panic，中心像素仍混合（两次 = 192）。
        let mut rgb2 = vec![0u8; 4 * 4 * 3];
        draw_crosshair(&mut rgb2, 4, 4, 0.0, 0.0, 0xFF000080, 2, 1);
        let idx = (0 * 4 + 0) * 3;
        assert_eq!(rgb2[idx], center);
    }

    /// draw_crosshair 线宽 2：从中心行向下延伸（y ∈ {5, 6}；垂直线 x ∈ {5, 6}）。
    #[test]
    fn draw_crosshair_line_width_2() {
        let (w, h) = (11usize, 11usize);
        let mut rgb = vec![0u8; w * h * 3];
        // 蓝色 0x0000FFFF（0xRRGGBBAA：B=0xFF，alpha=0xFF=255，混合到全黑帧 B = 255）。
        draw_crosshair(&mut rgb, w, h, 5.0, 5.0, 0x0000FFFF, 2, 2);
        let expect = (255.0_f64 * 255.0 / 255.0).round() as u8;
        // 水平线：y ∈ {5, 6}，x ∈ [3, 7]。
        for y in [5usize, 6usize] {
            for x in 3..=7usize {
                let idx = (y * w + x) * 3;
                assert_eq!(rgb[idx + 2], expect); // B
            }
        }
        // 垂直线：x ∈ {5, 6}，y ∈ [3, 7]。
        for x in [5usize, 6usize] {
            for y in 3..=7usize {
                let idx = (y * w + x) * 3;
                assert_eq!(rgb[idx + 2], expect);
            }
        }
        // 非十字线像素不受影响（y=7 行只有垂直线覆盖 x ∈ {5,6}）。
        let idx = (7 * w + 1) * 3;
        assert_eq!(rgb[idx + 2], 0);
    }

    /// capture_with_pointing 完整路径：构造 frame -> draw_crosshair（准星）->
    /// capture::save_png -> png crate 解码验证准星像素（alpha blending 结果
    /// 真的写进了 png）。
    #[test]
    fn capture_with_pointing_full_path() {
        // 40x40 全黑帧。
        let (w, h) = (40u32, 40u32);
        let mut frame = crate::proxy::types::CapturedFrame {
            width: w,
            height: h,
            rgb: vec![0u8; w as usize * h as usize * 3],
            stride: w * 3,
        };
        // 准星：中心 (20, 20)，红色 0xFF000080（0xRRGGBBAA，alpha=0x80）。
        draw_crosshair(&mut frame.rgb, w as usize, h as usize, 20.0, 20.0, 0xFF000080, 10, 2);
        // 保存 png。
        let dir = std::env::temp_dir().join(format!("automate-cwp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pointing.png");
        capture::save_png(&path, &frame).unwrap();
        // png crate 解码验证：尺寸 + 准星中心像素。
        let file = std::fs::File::open(&path).unwrap();
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().expect("png output buffer")];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (w, h));
        // 中心 (20, 20) 被水平线 + 垂直线各混合一次：
        // 128 + round(128 * (1 - 128/255)) = 192（红通道）。
        let expect = (255.0_f64 * 128.0 / 255.0 + 128.0 * (1.0 - 128.0 / 255.0)).round() as u8;
        let idx = (20 * w as usize + 20) * 3;
        assert_eq!(buf[idx], expect);
        std::fs::remove_dir_all(&dir).ok();
    }
}
