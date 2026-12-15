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
//!   l|location                                          回当前指针位置
//!   label <name> <data> / g|goto <name> <flag>          控制流（Timer/Counter）
//!                                                       见下「指令重复语义」
//!   p|pop [n] / c|continue / C|CLICKER|clicker          指令表操作/执行
//!   rec <arm|mark start|mark end|stop [path]|replay <path> [speed]|export>
//!                                                       结构化录制（recording.rs）
//!   play <json>                                         批量指令回放（阶段 2，
//!                                                       子线程异步执行，见 batch.rs）
//!   stop                                                停止 clicker 循环 + 批量回放
//!
//! 执行模型与 clicker 一致：clicker/continue 触发 execute 循环；CapsLock 变化
//! 即停止（clicker_flag）；goto 跳指令表下标。
//!
//! ## 指令重复语义（主人裁定 2026-12-14）
//!
//! **所有指令默认不重复**：execute 循环表跑完（curr >= main.len()）即停止，
//! 不再「表跑完从头再来」。需要重复的指令手工加 goto：
//!
//! - **无限循环**：用 Timer 模拟（不引入独立的「无条件 goto」语义）。
//!   ```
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
//!   - CapsLock 变化（clicker_flag，clicker 原设计）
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
use device::{AutoDevice, Injection, InjectionQueue, parse_dur};
use tracing::{info, warn};

use crate::{
    debug,
    proxy::{AppConn, KeyCombo, ModMask, focus::FocusFilterPolicy},
    recording::{self, BatchPlan, LoopCount, Recorder, RecCommand, Recording},
    seat::ControlledApp,
};

/// 端口/信息落盘根目录（ports/<port> 端口占用标记 + info.json 运行时信息）。
pub const PORT_FILE_DIR: &str = "/me/fakehome/automate";
/// rec stop 无参 + launch 未指定 record_path 时的默认落盘路径（结构化 JSON）。
pub const DEFAULT_REC_PATH: &str = "/me/fakehome/automate/recording.json";
/// 端口占用标记文件夹名：PORT_DIR/ports/ 下以端口号命名的文件（如 ports/41419）。
/// 文件存在 = 该端口正被 automate 占用；内容 = automate 进程 pid（读取方据此做
/// crash 残留检测：/proc/<pid> 存在 = 存活，不存在 = crash 残留可跳过）。
/// 旧版「port 单文件写端口号」已废弃（主人裁定 2026-12-11）。
pub const PORTS_DIR_NAME: &str = "ports";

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
        dir.join("info.json").display().to_string(),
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
    let _ = std::fs::remove_file(dir.join("port"));
    let _ = std::fs::remove_file(dir.join("pid"));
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
        "commands: click [x y] | cr [x y] | m [x y] | k <name> | t <text> | s <dur> | i <dur> | l | label <n> <data> | g <n> <flag> | p [n] | c | C | rec arm|mark start|mark end|stop [path]|replay <path> [speed]|export | play <json> | focus on|off [surface]|filter <default|none|all|focus|unfocus>|show | capture [path] | capture_10 [path] | capture_all [path] | capture_select <pid>.<fd> | stop"
    )?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut device = AutoDevice::new(queue, loc, recorder, stop, app, worker, play_stop, windows);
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
    clicker_flag: bool,
}

#[derive(Default)]
struct Session {
    main: Vec<Command>,
    states: States,
}

impl Session {
    /// push 命令到队列 + **立即执行该命令**（GUI 单条交互语义）。
    ///
    /// rec-gui 短连接模式每条命令独立 TCP 连接、Session 每连接新建，命令只
    /// push 入队不执行的话连接一关 Session 就 drop、命令入队即丢（实测 type
    /// 命令游戏没反应）。动作命令（click/key/type/sleep 等）push 后立即执行
    /// 单条；c/C 仍执行整个队列（clicker 循环语义保留）。
    fn push_and_run(&mut self, device: &mut AutoDevice, cmd: Command, ok: String) -> Vec<String> {
        self.main.push(cmd);
        let idx = self.main.len() - 1;
        let mut out = vec![ok];
        out.append(&mut self.main[idx].execute(device, &mut self.states));
        out
    }

    /// 解析一行并执行；返回响应行。clicker/continue/pop/interval/location
    /// 的副作用与 clicker 一样发生在 parse 期。
    fn run_line(&mut self, device: &mut AutoDevice, line: &str) -> Vec<String> {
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
            "" | "click" => match xy() {
                Ok((x, y)) => self.push_and_run(device, Command::Click(x, y), format!("ok click {x},{y}")),
                Err(e) => vec![format!("err {e}")],
            },
            "cr" | "clickright" => match xy() {
                Ok((x, y)) => self.push_and_run(device, Command::ClickRight(x, y), format!("ok clickright {x},{y}")),
                Err(e) => vec![format!("err {e}")],
            },
            "m" | "move" => match xy() {
                Ok((x, y)) => self.push_and_run(device, Command::Move(x, y), format!("ok move {x},{y}")),
                Err(e) => vec![format!("err {e}")],
            },
            "k" | "key" => match rest.first() {
                Some(name) => match parse_key(name) {
                    Some(code) => {
                        self.push_and_run(device, Command::Key(code), format!("ok key {name} ({code})"))
                    }
                    None => vec![format!("err unknown key name: {name}")],
                },
                None => vec!["err key needs <name>".into()],
            },
            // 临时 press/release（temp-key-inject feature，主人裁定 2026-12-15）：
            // 单独发送 press 或 release 事件，用于 Alt stuck 排查。
            #[cfg(feature = "temp-key-inject")]
            "press" => match rest.first() {
                Some(name) => match parse_key(name) {
                    Some(code) => {
                        self.push_and_run(device, Command::PressKey(code), format!("ok press {name} ({code})"))
                    }
                    None => vec![format!("err unknown key name: {name}")],
                },
                None => vec!["err press needs <name>".into()],
            },
            #[cfg(feature = "temp-key-inject")]
            "release" => match rest.first() {
                Some(name) => match parse_key(name) {
                    Some(code) => {
                        self.push_and_run(device, Command::ReleaseKey(code), format!("ok release {name} ({code})"))
                    }
                    None => vec![format!("err unknown key name: {name}")],
                },
                None => vec!["err release needs <name>".into()],
            },
            "t" | "type" => {
                let text = rest.join(" ");
                let codes: Vec<u32> = text.chars().filter_map(|c| parse_key(&c.to_string())).collect();
                let n = codes.len();
                self.push_and_run(device, Command::Type(codes), format!("ok type {n} chars"))
            }
            "s" | "sleep" => {
                let dur = parse_dur(rest.first().copied().unwrap_or(""), Duration::from_millis(device.interval as u64));
                self.push_and_run(device, Command::Sleep(dur), format!("ok sleep {dur:?}"))
            }
            "i" | "interval" => {
                let dur = parse_dur(rest.first().copied().unwrap_or(""), Duration::from_millis(device.interval as u64));
                device.set_interval(dur.as_millis() as i32);
                vec![format!("ok interval {dur:?}")]
            }
            "l" | "location" => {
                let (x, y) = device.loc();
                vec![format!("loc: ({x}, {y})")]
            }
            "label" => match (rest.first(), rest.get(1)) {
                (Some(name), Some(data)) => {
                    self.main.push(Command::Label {
                        name: (*name).to_string(),
                        data: LabelData::from_str(data),
                    });
                    vec![format!("ok label {name}")]
                }
                (Some(name), None) => {
                    self.main.push(Command::Label {
                        name: (*name).to_string(),
                        data: LabelData::Counter(0),
                    });
                    vec![format!("ok label {name}")]
                }
                _ => vec!["err label needs <name> [data]".into()],
            },
            "g" | "goto" => match (rest.first(), rest.get(1)) {
                (Some(name), Some(flag)) => {
                    self.main.push(Command::Goto {
                        name: (*name).to_string(),
                        flag: flag.parse().unwrap_or(false),
                    });
                    vec![format!("ok goto {name}")]
                }
                _ => vec!["err goto needs <name> <flag>".into()],
            },
            "p" | "pop" => {
                let count = rest.first().and_then(|c| c.parse::<usize>().ok()).unwrap_or(1);
                let mut popped = Vec::new();
                for _ in 0..count {
                    match self.main.pop() {
                        Some(c) => popped.push(format!("{c:?}")),
                        None => break,
                    }
                }
                vec![format!("popped {}: {}", popped.len(), popped.join(" | "))]
            }
            "c" | "continue" => self.execute(device, false),
            "C" | "CLICKER" | "clicker" => self.execute(device, true),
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
            // 多连接截图（主人裁定 2026-12-12：分辨率自动连接规则 + 截图命令）。
            // capture_10：截分辨率最大的 10 个连接；capture_all：截全部连接；
            // capture_select：手工选定绑定连接（自动规则失效 + 清理旧截图）。
            "capture_10" => run_capture_multi(device, &rest, 10),
            "capture_all" => run_capture_multi(device, &rest, usize::MAX),
            "capture_select" => run_capture_select(device, &rest),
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
            other => vec![format!("err unknown command: {other}")],
        }
    }

    /// clicker Instructions::execute 同款循环：CapsLock 变化即停；
    /// 表跑完从头再来（clicker 的 curr=1 + get(0) 语义）。
    fn execute(&mut self, device: &mut AutoDevice, reset_labels: bool) -> Vec<String> {
        let mut out = vec![];
        if reset_labels {
            self.states.curr = 0;
            self.states.labels.clear();
        }
        self.states.clicker_flag = device.clicker_flag();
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
        while device.clicker_flag() == self.states.clicker_flag
            && !device.stop.load(Ordering::SeqCst)
            && !device.play_stop.load(Ordering::SeqCst)
        {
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
        // 主人裁定 2026-12-14：所有中断（CapsLock 变化 / 表跑完「执行完成」/
        // stop 中断 / play_stop 中断）都走到这里，统一恢复键盘鼠标响应
        // （input gate 打开，正常转发真实输入）。
        device.app.set_input_gate(true);
        device.reset_flag();
        out.push(format!("exec done (curr={})", self.states.curr));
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
                .unwrap_or_else(|| PathBuf::from(DEFAULT_REC_PATH));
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
/// `{"version":1,"loop":N,"events":[...],"pacing":1.0}`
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

/// capture 命令：截图（ControlledApp::capture → conn.capture_frame，读回
/// wl_shm/dmabuf 帧解码为 RGB，保存 PPM）。主人「直接使用 capture 功能截图」
/// ——不经外部工具（spectacle 等），走 automate 自身的帧捕获。
/// path 缺省 /me/fakehome/automate/capture.ppm；需要 PNG 可用 ImageMagick
/// convert 转（PPM 无需编码库，capture 模块不依赖 image crate）。
fn run_capture(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    let path = rest
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/me/fakehome/automate/capture.ppm"));
    // kwin/screenshot-dbus feature（主人裁定 2026-12-14）：用 org.kde.KWin.
    // ScreenShot2 D-Bus 接口截图（KWin 提供的编程接口，不受 NVIDIA tiled
    // dmabuf 限制）。D-Bus 调用放到子线程，防止阻塞主线程 calloop。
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
        let handle = std::thread::spawn(|| screenshot_dbus::capture_active_window());
        return match handle.join() {
            Ok(Ok((rgb, w, h))) => {
                let frame = crate::proxy::types::CapturedFrame {
                    width: w,
                    height: h,
                    rgb,
                    stride: w.saturating_mul(3),
                };
                match save_ppm(&path, &frame) {
                    Ok(()) => vec![format!(
                        "capture saved (kwin ScreenShot2 dbus): {} ({}x{}, rgb={})",
                        path.display(),
                        w,
                        h,
                        frame.rgb.len()
                    )],
                    Err(e) => vec![format!("err capture save: {e}")],
                }
            }
            Ok(Err(e)) => vec![format!("err capture: {e}")],
            Err(_) => vec!["err capture: screenshot thread panicked".to_string()],
        };
    }
    // 默认（关 screenshot-dbus feature）：dmabuf/shm 读回（NVIDIA tiled 会报错）。
    #[cfg(not(feature = "screenshot-dbus"))]
    {
        match device.app.capture() {
            Ok(frame) => match save_ppm(&path, &frame) {
                Ok(()) => vec![format!(
                    "capture saved: {} ({}x{}, rgb={})",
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
                for uuid in uuids.iter().take(20) {
                    out.push(format!("  {uuid}"));
                }
                out
            }
        }
        Ok(Err(e)) => vec![format!("err windows: {e}")],
        Err(_) => vec!["err windows: query thread panicked".to_string()],
    }
}

/// capture_10 / capture_all：多连接截图（主人裁定 2026-12-12）。
///
/// 遍历 connected_apps()，读各连接分辨率（AppConn::resolution），按 area
/// 降序排序取前 limit 个（capture_10 = 10，capture_all = usize::MAX 全取），
/// 逐个 capture_frame 读回帧 → pooling 决策（见 [crate::control::capture]
/// 文档）→ 保存 `$pid.$fd.png`（运行文件夹，path 缺省 [port_dir]）；截图
/// <= 屏幕（无压缩意义）直接保存原图 png（主人 2026-12-12 修正：旧行为写
/// err 不生成 png，验收/日常需要看小截图内容）。
///
/// 错误处理：连接关闭 / 读不到帧（NoShmFrame / dmabuf 等）跳过该连接并
/// 记录响应行（不中断其他连接）；保存失败同样跳过记录。
fn run_capture_multi(device: &mut AutoDevice, rest: &[&str], limit: usize) -> Vec<String> {
    let dir = rest
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(port_dir);
    let proxy = device.app.proxy();
    // 收集连接 + 分辨率（area 排序依据；resolution None = 未渲染，视为 0 排最后）。
    let mut entries: Vec<(i64, Arc<AppConn>)> = Vec::new();
    for id in proxy.connected_apps() {
        if let Some(conn) = proxy.app(id) {
            entries.push((capture::resolution_area(conn.resolution()), conn));
        }
    }
    let selected = capture::select_top_connections(entries, limit);
    let screen = proxy.screen_size();
    let mut out = Vec::new();
    let mut saved = 0usize;
    let mut skipped = 0usize;
    for conn in &selected {
        let pid = conn.pid();
        let fd = conn.app_fd() as u32;
        let png_path = dir.join(format!("{pid}.{fd}.png"));
        match conn.capture_frame() {
            Err(e) => {
                // 连接关闭 / 无帧（NoShmFrame / dmabuf 布局不可读等）：跳过记录。
                out.push(format!("skip {pid}.{fd}: {e}"));
                skipped += 1;
            }
            Ok(frame) => {
                // pooling 决策（capture.rs pooling_block_size 文档）：
                // - screen 可用 + 截图 > 屏幕：average pooling 压缩后存 png；
                // - screen 可用 + 截图 <= 屏幕（块 <= 1）：无法 pooling，存 err；
                // - screen 不可用（probe 失败）：跳过 pooling 判断，直接存原图。
                let block = capture::pooling_block_size(&frame, screen);
                match (screen.is_some(), block) {
                    (true, Some((bw, bh))) => {
                        let pooled = capture::average_pool(&frame, bw, bh);
                        match capture::save_png(&png_path, &pooled) {
                            Ok(()) => {
                                out.push(format!(
                                    "ok capture saved: {} ({}x{} -> {}x{})",
                                    png_path.display(),
                                    frame.width,
                                    frame.height,
                                    pooled.width,
                                    pooled.height
                                ));
                                saved += 1;
                            }
                            Err(e) => {
                                out.push(format!("skip {pid}.{fd}: save failed: {e}"));
                                skipped += 1;
                            }
                        }
                    }
                    (true, None) => {
                        // 截图 <= 屏幕（块大小 <= 1，无压缩意义）：直接保存原图
                        // png。旧行为（写 err 不生成 png）是 8.16 裁定，但验收/
                        // 日常使用都需要看小截图内容确认窗口（主人 2026-12-12
                        // 「仔细确认 capture 逻辑」），改为存原图。
                        match capture::save_png(&png_path, &frame) {
                            Ok(()) => {
                                out.push(format!(
                                    "ok capture saved: {} ({}x{}, no pooling)",
                                    png_path.display(),
                                    frame.width,
                                    frame.height
                                ));
                                saved += 1;
                            }
                            Err(e) => {
                                out.push(format!("skip {pid}.{fd}: save failed: {e}"));
                                skipped += 1;
                            }
                        }
                    }
                    (false, _) => {
                        // screen 不可用（probe 失败）：跳过 pooling 判断，直接保存原图。
                        match capture::save_png(&png_path, &frame) {
                            Ok(()) => {
                                out.push(format!(
                                    "ok capture saved: {} ({}x{})",
                                    png_path.display(),
                                    frame.width,
                                    frame.height
                                ));
                                saved += 1;
                            }
                            Err(e) => {
                                out.push(format!("skip {pid}.{fd}: save failed: {e}"));
                                skipped += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    out.push(format!(
        "capture done: {saved} saved, {skipped} skipped (limit={limit})"
    ));
    out
}

/// capture_select <pid>.<fd>：设置绑定的连接为 `<pid>.<fd>`，删除运行文件夹
/// 的 `$pid.*.png` + `$pid.*.err`（清理截图），设置失效标志（手工选定，
/// 分辨率自动规则失效）。
///
/// `<pid>.<fd>` 中的 pid = AppConn::pid()（SO_PEERCRED 对端真实 pid），
/// fd = AppConn::app_fd()（proxy 进程 accept 的 app stream 原始 fd）——
/// 外部用户从截图文件名 `$pid.$fd.png` 反查连接。
fn run_capture_select(device: &mut AutoDevice, rest: &[&str]) -> Vec<String> {
    let Some(arg) = rest.first() else {
        return vec!["err capture_select needs <pid>.<fd>".to_string()];
    };
    let Some((pid_s, fd_s)) = arg.split_once('.') else {
        return vec![format!("err capture_select bad arg: {arg} (need <pid>.<fd>)")];
    };
    let (Ok(pid), Ok(fd)) = (pid_s.parse::<u32>(), fd_s.parse::<u32>()) else {
        return vec![format!("err capture_select bad pid/fd: {arg}")];
    };
    let proxy = device.app.proxy();
    for id in proxy.connected_apps() {
        let Some(conn) = proxy.app(id) else { continue };
        if conn.pid() == pid && conn.app_fd() as u32 == fd {
            // 找到连接：更新绑定 + 手工选定失效（自动规则不再跑）+ 清理旧截图。
            device.app.set_conn(conn.clone());
            device.app.disable_auto_rule();
            let dir = port_dir();
            if let Err(e) = capture::cleanup_captures(&dir, pid) {
                return vec![format!("err capture_select cleanup: {e}")];
            }
            return vec![format!(
                "ok capture_select {pid}.{fd} bound (app_id={id}, auto rule disabled, screenshots cleaned)"
            )];
        }
    }
    vec![format!("err capture_select: no connection with pid={pid} fd={fd}")]
}

/// CapturedFrame 保存为 PPM（P6 二进制格式，rgb 直接写；PPM 无需编码库，
/// 需要 PNG 可用 ImageMagick convert 转）。
fn save_ppm(
    path: &std::path::Path,
    frame: &crate::proxy::types::CapturedFrame,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{} {}\n255\n", frame.width, frame.height)?;
    f.write_all(&frame.rgb)?;
    Ok(())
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
                // clicker SLP_CHK_DUR 语义：长睡眠分片睡，期间 CapsLock 变化即中断。
                // 修复（TODO 2.1）：分片同时检查全局 play_stop（stop 命令经其他
                // 连接置位），长睡眠期间也能被 stop 中断（最多 1 秒延迟）。
                const SLP_CHK_DUR: Duration = Duration::from_secs(1);
                if *dur < SLP_CHK_DUR {
                    std::thread::sleep(*dur);
                } else {
                    let target = Instant::now() + *dur;
                    while let Some(rem) = target.checked_duration_since(Instant::now()) {
                        std::thread::sleep(SLP_CHK_DUR.min(rem));
                        if device.clicker_flag() != states.clicker_flag {
                            break;
                        }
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
                let mut n = 0;
                for code in codes.iter().copied() {
                    if device.clicker_flag() == states.clicker_flag {
                        device.click_key(code);
                        n += 1;
                    }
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
        .name("automate-inject".into())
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
                crate::recording::RecordEvent::Motion { x: 1.0, y: 2.0, ts_ms: 0, interp: false },
                crate::recording::RecordEvent::Button { btn: 0x110, pressed: true, ts_ms: 100 },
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
        let json = r#"{"version":1,"events":[{"Motion":{"x":1.0,"y":2.0,"ts_ms":0,"interp":false}}],"pacing":1.0}"#;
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
}
