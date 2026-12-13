//! 控制平面设备层：把 clicker 的 Device 语义移植到嵌套 compositor 的输入注入。
//!
//! 与 clicker 的差异（设计决策）：
//! - clicker 走 uinput 相对移动 + 坐标 scale=200（设备速度 -1.00 的历史包袱）；
//!   automate 直接给 seat 注入绝对指针事件，坐标 = 嵌套空间逻辑像素，无 scale。
//! - clicker 的 clicker_flag 读 CapsLock LED sysfs（紧急停止信号），语义原样保留。
//! - 注入是跨线程的：控制线程 push 进队列 + pipe 唤醒，主线程（calloop）drain
//!   后调 seat handle 注入（smithay 状态不是 Send，只能在主线程碰）。

use std::{
    collections::VecDeque,
    fs::{File, read_dir},
    os::unix::fs::FileExt,
    os::unix::io::AsFd,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use libc::c_int;

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;

/// 一条待主线程注入的输入事件。
#[derive(Debug, Clone)]
pub enum Injection {
    Motion { loc: (f64, f64) },
    Button { btn: u32, pressed: bool },
    Key { code: u32, pressed: bool },
    /// 重置修饰键状态（modsreset 调试命令入队，主线程执行 reset_modifiers_on_unfocus）。
    ResetModifiers,
    /// 截图请求：主线程渲染一帧 + readback + 写 PNG，结果经 reply 回控制线程。
    Screenshot {
        path: std::path::PathBuf,
        reply: std::sync::mpsc::Sender<String>,
    },
}

/// pipe 读端包装：给 calloop Generic source 用（AsFd）。
/// 不实现 Drop：fd 由进程退出回收，避免与控制线程共享的 fd 被重复关闭。
pub struct WakeFd(pub c_int);

impl AsFd for WakeFd {
    fn as_fd(&self) -> std::os::unix::io::BorrowedFd<'_> {
        unsafe { std::os::unix::io::BorrowedFd::borrow_raw(self.0) }
    }
}

/// 注入队列：控制线程 push，主线程 take_all。pipe 写端做唤醒 fd。
pub struct InjectionQueue {
    q: Mutex<VecDeque<Injection>>,
    /// 读端 fd（主线程 calloop source 用）。
    pub wake_read: c_int,
    /// 写端 fd（控制线程唤醒用）。
    wake_write: c_int,
}

impl InjectionQueue {
    /// 建非阻塞 pipe：读端给 calloop，写端给控制线程。
    pub fn new() -> Self {
        let mut fds = [0 as c_int; 2];
        let res = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) };
        assert!(res == 0, "pipe2 failed: {}", std::io::Error::last_os_error());
        Self {
            q: Mutex::new(VecDeque::new()),
            wake_read: fds[0],
            wake_write: fds[1],
        }
    }

    pub fn push(&self, inj: Injection) {
        self.q.lock().unwrap().push_back(inj);
        // 写一个字节唤醒主线程；pipe 满（已有唤醒未消费）时写失败无所谓。
        let b = [1u8];
        unsafe {
            libc::write(
                self.wake_write,
                b.as_ptr() as *const _,
                1,
            );
        };
    }

    /// 排空 pipe 读端（Level 模式下 calloop 会反复唤醒直到不可读）。
    pub fn drain_wake(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.wake_read, buf.as_mut_ptr() as *mut _, 64) };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn take_all(&self) -> Vec<Injection> {
        let mut q = self.q.lock().unwrap();
        q.drain(..).collect()
    }
}

/// clicker Device 的 automate 版：注入队列 + 位置跟踪 + CapsLock 紧急停止。
pub struct AutoDevice {
    pub queue: Arc<InjectionQueue>,
    /// 当前指针位置（主线程真实移动/注入时更新；控制线程读它做 click 默认坐标）。
    loc: Arc<Mutex<(f64, f64)>>,
    /// M3：录制器（rec 指令控制）。
    pub rec: Arc<Mutex<crate::record::Recorder>>,
    /// M3：回放/执行的紧急停止标志（stop 指令置位）。
    pub stop: Arc<AtomicBool>,
    pub interval: i32,
    pub half_interval: Duration,
    capslock: Option<File>,
    prev_loc: (f64, f64),
}

impl AutoDevice {
    pub fn new(
        queue: Arc<InjectionQueue>,
        loc: Arc<Mutex<(f64, f64)>>,
        rec: Arc<Mutex<crate::record::Recorder>>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            queue,
            loc,
            rec,
            stop,
            interval: 50,
            half_interval: Duration::from_millis(25),
            capslock: open_capslock(),
            prev_loc: (0.0, 0.0),
        }
    }

    pub fn set_interval(&mut self, interval: i32) {
        self.interval = interval;
        self.half_interval = Duration::from_millis(interval as u64 / 2);
    }

    pub fn loc(&self) -> (f64, f64) {
        *self.loc.lock().unwrap()
    }

    /// CapsLock LED 状态 = clicker 的紧急停止信号（原样移植）。
    pub fn clicker_flag(&self) -> bool {
        let Some(f) = self.capslock.as_ref() else {
            return false;
        };
        let mut x = [b'0'];
        match f.read_exact_at(&mut x, 0) {
            Ok(()) => x[0] != b'0',
            Err(_) => false,
        }
    }

    /// clicker 的 reset_flag 清 stdin；automate 控制平面不走 stdin，no-op。
    pub fn reset_flag(&self) {
        let _ = self.prev_loc;
    }

    pub fn move_abs(&mut self, x: f64, y: f64) {
        self.queue.push(Injection::Motion { loc: (x, y) });
        *self.loc.lock().unwrap() = (x, y);
        self.prev_loc = (x, y);
        std::thread::sleep(self.half_interval);
    }

    pub fn click(&mut self, x: f64, y: f64) {
        self.move_abs(x, y);
        self.device_click(BTN_LEFT);
    }

    pub fn click_right(&mut self, x: f64, y: f64) {
        self.move_abs(x, y);
        self.device_click(BTN_RIGHT);
    }

    fn device_click(&mut self, btn: u32) {
        self.queue.push(Injection::Button { btn, pressed: true });
        std::thread::sleep(self.half_interval);
        self.queue.push(Injection::Button { btn, pressed: false });
    }

    pub fn click_key(&mut self, code: u32) {
        self.queue.push(Injection::Key { code, pressed: true });
        std::thread::sleep(self.half_interval);
        self.queue.push(Injection::Key { code, pressed: false });
    }

    /// 入队修饰键重置请求（modsreset 调试命令）。
    pub fn reset_modifiers(&mut self) {
        self.queue.push(Injection::ResetModifiers);
    }
}

/// 打开 CapsLock LED sysfs 节点（clicker Device::new 同款扫描逻辑）。
fn open_capslock() -> Option<File> {
    if let Ok(f) = File::open("/sys/class/leds/input7::capslock/brightness") {
        return Some(f);
    }
    for devices in read_dir("/sys/class/leds").ok()? {
        if let Ok(dir) = devices {
            let path = dir.path();
            if path.display().to_string().contains("capslock") {
                if let Ok(f) = File::open(path.join("brightness")) {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// 时长解析（clicker sleep/interval/label 同款语法）：
/// "Nms" / "N" -> 毫秒；"Ns" -> 秒浮点；"Nm" -> 分浮点；解析失败给默认值。
pub fn parse_dur(s: &str, default: Duration) -> Duration {
    if let Some(dur) = s
        .split_once("ms")
        .map(|x| x.0)
        .or(Some(s))
        .map(|x| x.parse::<u64>().ok())
        .flatten()
    {
        return Duration::from_millis(dur);
    }
    if let Some(dur) = s
        .split_once("s")
        .map(|x| x.0.parse::<f64>().ok())
        .flatten()
    {
        return Duration::from_secs_f64(dur);
    }
    if let Some(dur) = s
        .split_once("m")
        .map(|x| x.0.parse::<f64>().ok())
        .flatten()
    {
        return Duration::from_secs_f64(dur * 60.);
    }
    default
}
