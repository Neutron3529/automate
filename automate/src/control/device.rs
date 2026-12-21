// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 控制平面设备层：把 clicker 的 Device 语义移植到 proxy 架构的输入注入。
//!
//! 与 clicker 的差异（设计决策）：
//! - clicker 走 uinput 相对移动 + 坐标 scale=200（设备速度 -1.00 的历史包袱）；
//!   automate 直接给应用注入绝对指针事件，坐标 = surface-local（DESIGN.md 6），无 scale。
//! - clicker 的 clicker_flag 读 CapsLock LED sysfs（紧急停止信号），语义原样保留。
//! - Phase 5（migrate-control）注入后端重连：消费端从「smithay seat handle（仅主线程）」
//!   改为「ControlledApp 注入 API」。proxy 句柄线程安全（AppConn 内部 Arc + Mutex/channel），
//!   注入不再受「仅主线程」约束；但保留 InjectionQueue + pipe wake 维持 clicker DSL
//!   的「控制线程 push → 消费线程 drain」执行模型（见 control/mod.rs 的消费线程）。

use std::{
    collections::VecDeque,
    fs::{File, read_dir},
    os::unix::fs::FileExt,
    os::unix::io::AsFd,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use libc::c_int;

use crate::proxy::types::{TapSink, TappedEvent};

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;

/// AutoDevice 默认事件间隔（ms；clicker 同款默认值，set_interval 可改）。
const DEFAULT_INTERVAL_MS: i32 = 100;
/// CapsLock LED sysfs 快路径（常见设备编号 input7 直开；节点名含内核枚举的
/// 设备编号，内核枚举顺序变化即失效——fallback 见 [open_capslock] 的
/// read_dir 动态扫描）。
const CAPSLOCK_LED_FAST_PATH: &str = "/sys/class/leds/input7::capslock/brightness";

/// 一条待主线程注入的输入事件。
#[derive(Debug, Clone, Copy)]
pub enum Injection {
    Motion { loc: (f64, f64) },
    Button { btn: u32, pressed: bool },
    Key { code: u32, pressed: bool },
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
        // 调试日志（主人 2026-12-15 键盘注入 bug 定位）：检查 write 返回值。
        let written = unsafe {
            libc::write(
                self.wake_write,
                b.as_ptr() as *const _,
                1,
            )
        };
        if written < 0 {
            let e = std::io::Error::last_os_error();
            tracing::warn!("push: write wake_write fd={} FAILED: {e}", self.wake_write);
        } else {
            tracing::debug!("push: write wake_write fd={} ok ({written} byte)", self.wake_write);
        }
    }

    /// 排空 pipe 读端（Level 模式下 calloop 会反复唤醒直到不可读）。
    pub fn drain_wake(&self) {
        let mut buf = [0u8; crate::consts::DRAIN_WAKE_BUF_SIZE];
        loop {
            let n =
                unsafe { libc::read(self.wake_read, buf.as_mut_ptr() as *mut _, buf.len()) };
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

/// clicker Device 的 automate 版：注入队列 + 位置跟踪 + CapsLock 紧急停止
/// + 指令处理子线程句柄（rec 架构重构阶段 2：批量指令回放 / 录制保存）。
pub struct AutoDevice {
    pub queue: Arc<InjectionQueue>,
    /// 当前指针位置（消费线程注入时更新；控制线程读它做 click 默认坐标）。
    loc: Arc<Mutex<(f64, f64)>>,
    /// 录制器（rec 指令控制；Phase 5 起用 recording.rs 结构化 Recorder）。
    pub rec: Arc<Mutex<crate::recording::Recorder>>,
    /// 回放/执行的紧急停止标志（stop 指令置位）。
    pub stop: Arc<AtomicBool>,
    /// 注入目标（Phase 5：ControlledApp 注入 API；rec arm/replay 直接操作它，
    /// clicker DSL 的 click/move/key 经 InjectionQueue 由消费线程 drain 后注入）。
    pub app: crate::seat::ControlledApp,
    /// 指令处理子线程句柄（阶段 2：play 命令批量回放 / rec stop 录制保存，
    /// 见 super::batch）。
    pub worker: super::batch::BatchWorkerHandle,
    /// 全局回放停止标志（stop 指令置位；worker 事件之间 + sleep 分片检查，
    /// 无限循环保护）。
    pub play_stop: Arc<AtomicBool>,
    pub interval: i32,
    pub half_interval: Duration,
    capslock: Option<File>,
    prev_loc: (f64, f64),
    /// 窗口记录表（kwin feature，主人裁定 2026-12-14）：记录每一个打开的窗口
    /// （app_id + 窗口 UUID + 时间戳），确认窗口关闭后删记录。Arc<Mutex> 跨
    /// control plane TCP 线程共享（run_capture / run_windows 可变访问）。
    #[cfg(feature = "kwin")]
    pub windows: Arc<Mutex<super::window_tracker::WindowTracker>>,
}

impl AutoDevice {
    pub fn new(
        queue: Arc<InjectionQueue>,
        loc: Arc<Mutex<(f64, f64)>>,
        rec: Arc<Mutex<crate::recording::Recorder>>,
        stop: Arc<AtomicBool>,
        app: crate::seat::ControlledApp,
        worker: super::batch::BatchWorkerHandle,
        play_stop: Arc<AtomicBool>,
        #[cfg(feature = "kwin")] windows: Arc<Mutex<super::window_tracker::WindowTracker>>,
    ) -> Self {
        Self {
            queue,
            loc,
            rec,
            stop,
            app,
            worker,
            play_stop,
            interval: DEFAULT_INTERVAL_MS,
            // 半间隔 = 间隔 / 2（与 [AutoDevice::set_interval] 同款派生语义）。
            half_interval: Duration::from_millis(DEFAULT_INTERVAL_MS as u64 / 2),
            capslock: open_capslock(),
            prev_loc: (0.0, 0.0),
            #[cfg(feature = "kwin")]
            windows,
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
        // 坐标外发共享内存（主人裁定 2026-12-21；未初始化时 no-op）。
        super::mouse_shm::write_mouse_loc(x, y);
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
        // press 持续 half_interval，release 持续 half_interval（给游戏处理时间）。
        // 主人反馈 PvZ/wine 输入太快没响应：press/release 各留 half_interval 时长，
        // 保证游戏检测到 press 和 release 事件（type 连续多键时尤其需要）。
        self.queue.push(Injection::Key { code, pressed: true });
        std::thread::sleep(self.half_interval);
        self.queue.push(Injection::Key { code, pressed: false });
        std::thread::sleep(self.half_interval);
    }

    /// 临时 press/release（temp-key-inject feature，主人裁定 2026-12-15）：
    /// 单独发送 press 或 release 事件（不绑定 press+release 序列，无 sleep），
    /// 用于 Alt stuck 排查（验证 wine 侧 release 能否清空 Alt 标记）。
    #[cfg(feature = "temp-key-inject")]
    pub fn click_key_press(&mut self, code: u32) {
        self.queue.push(Injection::Key { code, pressed: true });
    }

    #[cfg(feature = "temp-key-inject")]
    pub fn click_key_release(&mut self, code: u32) {
        self.queue.push(Injection::Key { code, pressed: false });
    }
}

/// 打开 CapsLock LED sysfs 节点（clicker Device::new 同款扫描逻辑）。
fn open_capslock() -> Option<File> {
    if let Ok(f) = File::open(CAPSLOCK_LED_FAST_PATH) {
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

/// LocTrackerTap：tap sink 跟踪指针位置，更新 loc + 写共享内存
/// （主人裁定 2026-12-15 / 2026-12-21）。
///
/// proxy 转发 KWin 的 wl_pointer.motion 时回调 on_input，更新 loc 为真实指针
/// 位置（surface-local，与 AutoDevice::move_abs 注入坐标同语义）+ 顺手写
/// 共享内存 /automate-mouse-<pid>（坐标外发走共享内存，l/location 命令已
/// 删除；修复历史：之前 loc 只在 move_abs 注入时更新，真实移动鼠标不更新，
/// loc 恒为初始 (0,0)）。
///
/// 与 AutoDevice::move_abs 共存：两者共享同一 Arc<Mutex<(f64, f64)>>，最后
/// 事件生效（真实移动 / 注入更新都写同一值）。on_input 回调必须轻量（tap
/// 约定：不阻塞转发线程，见 proxy/types.rs）——只锁 + 写 2 个 f64 + seqlock
/// 写共享内存（2 条原子 store，开销可忽略）。
pub struct LocTrackerTap {
    /// 共享 AutoDevice 的 loc（同一 Arc：tap 真实更新 + move_abs 注入更新）。
    pub loc: Arc<Mutex<(f64, f64)>>,
}

impl TapSink for LocTrackerTap {
    fn on_input(&self, ev: &TappedEvent) {
        // 轻量回调：更新 loc + 写共享内存坐标（锁竞争短，转发线程不阻塞）。
        if let TappedEvent::Motion { x, y } = ev {
            *self.loc.lock().unwrap() = (*x, *y);
            // 坐标外发共享内存（主人裁定 2026-12-21；未初始化时 no-op）。
            super::mouse_shm::write_mouse_loc(*x, *y);
        }
    }

    /// 去重标识（2026-12-21 修复短连接 tap 累积）：固定 key，control plane
    /// handle_client 每连接注册时 [AppConn::set_tap] 用同 key 替换旧实例，
    /// 避免 taps Vec 随连接次数累积（所有实例写同一共享 loc，替换无损）。
    fn tap_key(&self) -> &'static str {
        "loc-tracker"
    }
}
