//! M2 控制平面：TCP 服务 + clicker DSL 移植。
//!
//! 协议：127.0.0.1 行文本。每行一条 clicker 指令（语法与 clicker 一致，见
//! commands/ 目录）；响应按行写回 socket。端口写进 /me/fakehome/automate/port。
//!
//! 指令集（clicker 原样）：
//!   click [x y] / cr|clickright [x y] / m|move [x y]   坐标缺省 = 当前指针位置
//!   k|key <name> / t|type <text>                        键名/字符 -> evdev 码
//!   s|sleep <dur> / i|interval <dur>                    dur: Nms|N|Ns|Nm
//!   l|location                                          回当前指针位置
//!   label <name> <data> / g|goto <name> <flag>          控制流（Timer/Counter）
//!   p|pop [n] / c|continue / C|CLICKER|clicker          指令表操作/执行
//!
//! 执行模型与 clicker 一致：clicker/continue 触发 execute 循环；CapsLock 变化
//! 即停止（clicker_flag）；goto 跳指令表下标。
//!
//! 注入路径：控制线程 AutoDevice push Injection -> pipe 唤醒主线程 ->
//! apply_injections 调 seat handle（smithay 状态非 Send，注入只能主线程做）。

pub mod device;

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};

use device::{AutoDevice, Injection, InjectionQueue, WakeFd, parse_dur};
use smithay::backend::allocator::Fourcc;
use smithay::reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction};
use tracing::warn;

use crate::{AutomateState, CalloopData};
use crate::record::{parse_recording, ReplayEvent, DEFAULT_REC_PATH, Recorder};

pub const PORT_FILE_DIR: &str = "/me/fakehome/automate";

/// 起 TCP 控制平面；返回绑定端口。每连接一个线程、独立指令表会话。
pub fn spawn_server(
    queue: Arc<InjectionQueue>,
    loc: Arc<Mutex<(f64, f64)>>,
    recorder: Arc<Mutex<Recorder>>,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let queue = queue.clone();
            let loc = loc.clone();
            let recorder = recorder.clone();
            std::thread::spawn(move || {
                if let Err(e) = handle_client(stream, queue, loc, recorder) {
                    warn!("control client error: {e}");
                }
            });
        }
    });
    Ok(port)
}

/// 端口/pid/wayland socket 信息落盘，供外部自动化客户端发现。
pub fn port_dir() -> PathBuf {
    std::env::var_os("AUTOMATE_PORT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(PORT_FILE_DIR))
}

pub fn write_port_files(port: u16) -> std::io::Result<()> {
    let dir = port_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("port").display().to_string(), format!("{port}\n"))?;
    std::fs::write(dir.join("pid").display().to_string(), format!("{}\n", std::process::id()))?;
    std::fs::write(
        dir.join("info.json").display().to_string(),
        format!(
            "{{\"port\": {port}, \"pid\": {}, \"build_time\": \"{}\", \"wayland_display\": \"{}\"}}\n",
            std::process::id(),
            env!("AUTOMATE_BUILD_TIME"),
            std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
        ),
    )?;
    Ok(())
}

fn handle_client(
    stream: TcpStream,
    queue: Arc<InjectionQueue>,
    loc: Arc<Mutex<(f64, f64)>>,
    recorder: Arc<Mutex<Recorder>>,
) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(&stream);
    writeln!(writer, "automate control plane ready")?;
    writeln!(
        writer,
        "commands: click [x y] | cr [x y] | m [x y] | k <name> | t <text> | s <dur> | i <dur> | l | label <n> <data> | g <n> <flag> | p [n] | c | C | rec [on|off|path] | replay <path> [speed] | stop"
    )?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut device = AutoDevice::new(queue, loc, recorder, stop);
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
        for r in responses {
            writeln!(writer, "{r}")?;
        }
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
    Label { name: String, data: LabelData },
    Goto { name: String, flag: bool },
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
    Comment,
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
                Ok((x, y)) => {
                    self.main.push(Command::Click(x, y));
                    vec![format!("ok click {x},{y}")]
                }
                Err(e) => vec![format!("err {e}")],
            },
            "cr" | "clickright" => match xy() {
                Ok((x, y)) => {
                    self.main.push(Command::ClickRight(x, y));
                    vec![format!("ok clickright {x},{y}")]
                }
                Err(e) => vec![format!("err {e}")],
            },
            "m" | "move" => match xy() {
                Ok((x, y)) => {
                    self.main.push(Command::Move(x, y));
                    vec![format!("ok move {x},{y}")]
                }
                Err(e) => vec![format!("err {e}")],
            },
            "k" | "key" => match rest.first() {
                Some(name) => match parse_key(name) {
                    Some(code) => {
                        self.main.push(Command::Key(code));
                        vec![format!("ok key {name} ({code})")]
                    }
                    None => vec![format!("err unknown key name: {name}")],
                },
                None => vec!["err key needs <name>".into()],
            },
            "t" | "type" => {
                let text = rest.join(" ");
                let codes: Vec<u32> = text.chars().filter_map(|c| parse_key(&c.to_string())).collect();
                let n = codes.len();
                self.main.push(Command::Type(codes));
                vec![format!("ok type {n} chars")]
            }
            "s" | "sleep" => {
                let dur = parse_dur(rest.first().copied().unwrap_or(""), Duration::from_millis(device.interval as u64));
                self.main.push(Command::Sleep(dur));
                vec![format!("ok sleep {dur:?}")]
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
            // M3：人工操作录制/回放。
            "rec" => {
                let mut r = device.rec.lock().unwrap();
                let target = match rest.first().copied() {
                    None => None,
                    Some("off") => {
                        r.disable();
                        return vec!["rec off".to_string()];
                    }
                    Some("on") => Some(
                        rest.get(1)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from(DEFAULT_REC_PATH)),
                    ),
                    Some(p) => Some(PathBuf::from(p)),
                };
                match target {
                    None => {
                        // 无参：切换。
                        if r.enabled() {
                            r.disable();
                            vec!["rec off".to_string()]
                        } else {
                            let p = r.path().to_path_buf();
                            match r.enable(&p) {
                                Ok(()) => vec![format!("rec on: {}", p.display())],
                                Err(e) => vec![format!("err rec: {e}")],
                            }
                        }
                    }
                    Some(p) => match r.enable(&p) {
                        Ok(()) => vec![format!("rec on: {}", p.display())],
                        Err(e) => vec![format!("err rec: {e}")],
                    },
                }
            }
            "stop" => {
                device.stop.store(true, Ordering::SeqCst);
                vec!["stop requested".to_string()]
            }
            "modsreset" => {
                // 调试入口：手动触发修饰键重置（正常路径是窗口 unfocus 时
                // WinitEvent::Focus(false) 自动触发 reset_modifiers_on_unfocus）。
                device.reset_modifiers();
                vec!["modsreset requested".to_string()]
            }
            // 嵌套合成器截图：控制线程把请求塞进注入队列，主线程渲染一帧后
            // readback + 写 PNG，结果经 reply channel 同步回控制线程。
            "screenshot" | "capture" => match rest.first() {
                None => vec!["err screenshot needs <path>".to_string()],
                Some(p) => {
                    let path = PathBuf::from(p);
                    let (tx, rx) = std::sync::mpsc::channel();
                    device
                        .queue
                        .push(Injection::Screenshot { path, reply: tx });
                    match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                        Ok(msg) => vec![msg],
                        Err(_) => vec!["err screenshot timeout (renderer not ready?)".to_string()],
                    }
                }
            },
            "replay" => match rest.first() {
                None => vec!["err replay needs <path> [speed]".to_string()],
                Some(p) => {
                    let speed = rest
                        .get(1)
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(1.0)
                        .max(0.01);
                    device.stop.store(false, Ordering::SeqCst);
                    match parse_recording(Path::new(p)) {
                        Err(e) => vec![format!("err replay: {e}")],
                        Ok(events) => {
                            let n = events.len();
                            let base = Instant::now();
                            for ev in &events {
                                if device.stop.load(Ordering::SeqCst) {
                                    break;
                                }
                                let target = Duration::from_millis(
                                    (ev.t() as f64 / speed) as u64,
                                );
                                let now = base.elapsed();
                                if target > now {
                                    std::thread::sleep(target - now);
                                }
                                match ev {
                                    ReplayEvent::Motion { x, y, .. } => device.queue.push(
                                        Injection::Motion { loc: (*x, *y) },
                                    ),
                                    ReplayEvent::Button { btn, pressed, .. } => device.queue.push(
                                        Injection::Button { btn: *btn, pressed: *pressed },
                                    ),
                                    ReplayEvent::Key { code, pressed, .. } => device.queue.push(
                                        Injection::Key { code: *code, pressed: *pressed },
                                    ),
                                }
                            }
                            vec![format!("replay done: {n} events")]
                        }
                    }
                }
            },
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
        while device.clicker_flag() == self.states.clicker_flag
            && !device.stop.load(Ordering::SeqCst)
        {
            let cmd = if self.main.len() > self.states.curr {
                let c = self.main[self.states.curr].clone();
                self.states.curr += 1;
                c
            } else {
                self.states.curr = 1;
                if self.main.is_empty() {
                    break;
                }
                self.main[0].clone()
            };
            out.append(&mut cmd.execute(device, &mut self.states));
        }
        device.reset_flag();
        out.push(format!("exec done (curr={})", self.states.curr));
        out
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
                    }
                }
                vec![format!("slept {dur:?}")]
            }
            Command::Key(code) => {
                device.click_key(*code);
                vec![format!("key {code}")]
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
            Command::Label { name, data } => write!(f, "label {name} {data:?}"),
            Command::Goto { name, .. } => write!(f, "goto {name}"),
        }
    }
}

/// 键名 -> evdev 码（clicker 同款 kwin-mouse-loc::device::parse；0 = 未知键名）。
fn parse_key(name: &str) -> Option<u32> {
    let code = kwin_mouse_loc::device::parse(name);
    if code == 0 {
        None
    } else {
        Some(code)
    }
}

// ---------------------------------------------------------------- 主线程注入

/// 注入目标：pointer 位置下的 (座位焦点目标, 位置)。焦点目标含 xwayland
/// X11 窗口（wine/proton 客户端），见 src/focus.rs。找不到时（bevy
/// NO_RENDER 等无 buffer 提交的窗口 bbox 为 0，element_under 落空）fallback
/// 到唯一窗口（位置用注入坐标）；多窗口时不 fallback（避免误路由）。
fn inject_target(
    state: &AutomateState,
    loc: (f64, f64),
) -> Option<(
    crate::focus::AutomateFocus,
    smithay::utils::Point<f64, smithay::utils::Logical>,
)> {
    let r = state.focus_under(smithay::utils::Point::from(loc));
    if let Some(r) = r {
        return Some(r);
    }
    // fallback：过滤 wine 的垃圾窗口（fake window / wgpu Device Class / 空
    // title / 极小尺寸），只留主窗口；过滤后唯一才 fallback（避免误路由）。
    let mut windows = state.space.elements().filter_map(|w| {
        if let Some(xs) = w.x11_surface() {
            let title = xs.title();
            let geo = xs.geometry();
            let junk = title.is_empty()
                || title.contains("fake window")
                || title.contains("wgpu")
                || geo.size.w < 200
                || geo.size.h < 150;
            if junk {
                return None;
            }
            Some(crate::focus::AutomateFocus::X11(xs.clone()))
        } else {
            w.toplevel()
                .map(|t| crate::focus::AutomateFocus::Wayland(t.wl_surface().clone()))
        }
    });
    let first = windows.next()?;
    if windows.next().is_none() {
        Some((first, smithay::utils::Point::from(loc)))
    } else {
        None
    }
}

/// 主线程（calloop 回调）drain 注入队列并调 seat handle 注入。
pub fn apply_injections(state: &mut AutomateState) {
    state.inj_queue.drain_wake();
    let items = state.inj_queue.take_all();
    if items.is_empty() {
        return;
    }
    let time = u32::try_from(
        std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_millis(),
    )
    .unwrap_or(0);

    for item in items {
        match item {
            Injection::Motion { loc } => {
                let pos = smithay::utils::Point::from(loc);
                let under = inject_target(state, loc);
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.motion(
                        state,
                        under,
                        &smithay::input::pointer::MotionEvent {
                            location: pos,
                            serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                            time,
                        },
                    );
                    pointer.frame(state);
                }
                *state.loc_tracker.lock().unwrap() = loc;
            }
            Injection::Button { btn, pressed } => {
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.button(
                        state,
                        &smithay::input::pointer::ButtonEvent {
                            button: btn,
                            state: if pressed {
                                smithay::backend::input::ButtonState::Pressed
                            } else {
                                smithay::backend::input::ButtonState::Released
                            },
                            serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                            time,
                        },
                    );
                }
            }
            Injection::Key { code, pressed } => {
                if let Some(keyboard) = state.seat.get_keyboard() {
                    // 注入键盘也要焦点：人手路径有 click-to-focus，注入路径按指针
                    // 当前位置补设 keyboard focus，否则 input 被 smithay 丢弃。
                    if pressed {
                        let loc = *state.loc_tracker.lock().unwrap();
                        let under = inject_target(state, loc);
                        if let Some((surface, _)) = under {
                            keyboard.set_focus(
                                state,
                                Some(surface),
                                smithay::utils::SERIAL_COUNTER.next_serial(),
                            );
                        }
                    }
                    // 域转换：Injection 的 code 是 evdev 码（parse_key / 录制统一），
                    // smithay 的 Keycode 是 xkbcommon xkb keycode（= evdev + 8，
                    // X11 evdev keymap 约定；smithay 发 wl_keyboard.key 时再 -8 还原
                    // evdev，见 smithay wayland/seat/keyboard.rs）。
                    keyboard.input::<(), _>(
                        state,
                        smithay::backend::input::Keycode::new(code + 8),
                        if pressed {
                            smithay::backend::input::KeyState::Pressed
                        } else {
                            smithay::backend::input::KeyState::Released
                        },
                        smithay::utils::SERIAL_COUNTER.next_serial(),
                        time,
                        |_, _, _| smithay::input::keyboard::FilterResult::Forward,
                    );
                }
            }
            Injection::ResetModifiers => {
                // modsreset 调试命令：执行修饰键重置（与 unfocus 自动重置同路径）。
                state.reset_modifiers_on_unfocus();
            }
            Injection::Screenshot { path, reply } => {
                // 渲染器未就绪（winit 未初始化 / 无 output）直接回错；
                // 就绪则置 dirty + 请求重绘，render_frame 渲染后 readback。
                if state.backend.is_none() || state.output.is_none() {
                    let _ = reply.send("err screenshot: renderer not ready".to_string());
                } else {
                    state.dirty = true;
                    state.pending_screenshots.push((path, reply));
                    if let Some(backend) = state.backend.as_ref() {
                        backend.window().request_redraw();
                    }
                }
            }
        }
    }
    let _ = state.display_handle.flush_clients();
}

/// 截图 readback + 写 PNG：render_frame 渲染完一帧后调用（submit 前，
/// BACK buffer 内容有效）。GlesRenderer::copy_framebuffer 读回 RGBA 字节流
/// （Fourcc::Abgr8888 → GL RGBA 读格式），行序底→顶，写 PNG 前翻转。
pub fn take_screenshots(
    requests: &mut Vec<(std::path::PathBuf, std::sync::mpsc::Sender<String>)>,
    renderer: &mut smithay::backend::renderer::gles::GlesRenderer,
    framebuffer: &smithay::backend::renderer::gles::GlesTarget<'_>,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
) {
    use smithay::backend::renderer::ExportMem;

    if requests.is_empty() {
        return;
    }
    // 取走并清空：否则请求滞留队列，每帧重复 readback + truncate 重写 PNG。
    let requests = std::mem::take(requests);
    let region: smithay::utils::Rectangle<i32, smithay::utils::Buffer> =
        smithay::utils::Rectangle::from_loc_and_size(
            smithay::utils::Point::from((0, 0)),
            smithay::utils::Size::from((size.w, size.h)),
        );
    let pixels: Result<Vec<u8>, String> = match renderer.copy_framebuffer(framebuffer, region, Fourcc::Abgr8888) {
        Ok(mapping) => match renderer.map_texture(&mapping) {
            Ok(pixels) => {
                // mapping 的 Drop 负责清理 PBO；这里只要像素切片。
                let pixels: Vec<u8> = pixels.to_vec();
                drop(mapping);
                Ok(pixels)
            }
            Err(e) => {
                drop(mapping);
                Err(format!("err readback: {e:?}"))
            }
        },
        Err(e) => Err(format!("err copy_framebuffer: {e:?}")),
    };
    for (path, reply) in requests {
        let msg = match &pixels {
            Ok(pixels) => write_screenshot_png(&path, pixels, size.w as u32, size.h as u32),
            Err(e) => e.clone(),
        };
        let _ = reply.send(msg);
    }
}

/// 把 RGBA 字节流（行序底→顶）翻转行序后写 PNG。
fn write_screenshot_png(path: &Path, pixels: &[u8], w: u32, h: u32) -> String {
    let row_bytes = (w as usize) * 4;
    let mut flipped = Vec::with_capacity(pixels.len());
    for row in (0..h as usize).rev() {
        let start = row * row_bytes;
        if start + row_bytes > pixels.len() {
            return format!("err screenshot: pixel buffer too small ({})", path.display());
        }
        flipped.extend_from_slice(&pixels[start..start + row_bytes]);
    }
    let file = match std::fs::File::create(path) {
        Ok(f) => f,
        Err(e) => return format!("err screenshot: create {}: {e}", path.display()),
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = match encoder.write_header() {
        Ok(w) => w,
        Err(e) => return format!("err screenshot: png header: {e}"),
    };
    if let Err(e) = writer.write_image_data(&flipped) {
        return format!("err screenshot: png write: {e}");
    }
    if let Err(e) = writer.finish() {
        return format!("err screenshot: png finish: {e}");
    }
    format!("ok screenshot saved to {} ({}x{})", path.display(), w, h)
}

/// 把注入 pipe 接进 calloop（Level 模式：排空为止）。
pub fn attach_injection_source(
    handle: &LoopHandle<CalloopData>,
    queue: &InjectionQueue,
) -> Result<(), Box<dyn std::error::Error>> {
    handle.insert_source(
        Generic::new(WakeFd(queue.wake_read), Interest::READ, Mode::Level),
        |_, _, mut data| -> std::io::Result<PostAction> {
            apply_injections(&mut data);
            Ok(PostAction::Continue)
        },
    )?;
    Ok(())
}
