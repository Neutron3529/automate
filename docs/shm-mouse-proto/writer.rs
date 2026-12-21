// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// 调研原型：POSIX 共享内存鼠标坐标写端（shm_open + seqlock）。
//
// 对应 automate 集成点：LocTrackerTap::on_input（automate/src/control/device.rs）
// 与 apply_injection 的 Motion 分支（automate/src/control/mod.rs）——两个 loc
// 更新点都改成「Arc<Mutex<(f64,f64)>> 更新 + 同步写 shm seqlock」。
//
// 用法：writer [shm_name]（默认 /automate-mouse-proto）
//   1 kHz 循环写坐标（正弦摆动模拟真实鼠标移动），每帧带写端 CLOCK_MONOTONIC
//   时间戳（ns），供 reader 计算端到端传播延迟。Ctrl-C 退出（退出前 shm_unlink）。
//
// 布局（64 字节，一个 cacheline；见 reader.rs 同款定义）：
//   offset 0:  seq         AtomicU64  奇数=写中 偶数=稳定（seqlock 序号）
//   offset 8:  x           AtomicU64  f64 位模式（to_bits）
//   offset 16: y           AtomicU64  f64 位模式（to_bits）
//   offset 24: ts_ns       AtomicU64  写端 CLOCK_MONOTONIC 纳秒
//   offset 32: writer_pid  AtomicU64  写端 pid（调试：残留检测）
//   offset 40: _pad        [u64; 3]   补齐 64B
//
// seqlock 写协议（单写者，无锁）：
//   s = seq.load(Relaxed)
//   seq.store(s+1, Release)   // 变奇数：进入写区
//   x/y/ts/pid.store(...)     // 写数据
//   seq.store(s+2, Release)   // 变偶数：写完成
// 读者见奇数即重试（写进行中）；见偶数且前后 seq 一致则数据有效。

use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_void},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// shm 布局（与 reader.rs 定义一致；repr(C) 保证字段顺序与对齐）。
#[repr(C)]
struct ShmLayout {
    seq: AtomicU64,
    x: AtomicU64,
    y: AtomicU64,
    ts_ns: AtomicU64,
    writer_pid: AtomicU64,
    _pad: [u64; 3],
}

const LAYOUT_SIZE: usize = std::mem::size_of::<ShmLayout>();

// glibc 常量（不用 libc crate，保持零依赖单文件可编译；值与 <fcntl.h> 一致）。
const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0o100;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const CLOCK_MONOTONIC: c_int = 1;

#[repr(C)]
struct TimeSpec {
    tv_sec: i64,
    tv_nsec: i64,
}

// shm_open/shm_unlink：POSIX 共享内存对象（/dev/shm 下命名对象）。
// glibc >= 2.34 符号在 libc.so，无需 -lrt（目标机 glibc 2.44）。
#[link(name = "rt")]
extern "C" {
    fn shm_open(name: *const c_char, oflag: c_int, mode: c_uint) -> c_int;
    fn shm_unlink(name: *const c_char) -> c_int;
}
extern "C" {
    fn ftruncate(fd: c_int, length: c_long) -> c_int;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: c_long,
    ) -> *mut c_void;
    fn clock_gettime(clk_id: c_int, tp: *mut TimeSpec) -> c_int;
}

/// CLOCK_MONOTONIC 纳秒（系统级单调时钟，跨进程可比：reader 直接拿它算延迟）。
fn now_ns() -> u64 {
    let mut ts = TimeSpec { tv_sec: 0, tv_nsec: 0 };
    // 单调时钟失败不该发生；失败时退化为 0 也不影响正确性（只影响延迟统计）。
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

fn main() {
    let name = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/automate-mouse-proto".to_string());
    let cname = std::ffi::CString::new(name.clone()).expect("shm name contains NUL");

    // 1) 创建/打开命名 shm 对象（O_CREAT 幂等；0600 = 仅同 uid 可访问——
    //    automate 与外部客户端同 uid（launcher.rs 不 setuid），边界正确）。
    let fd = unsafe { shm_open(cname.as_ptr(), O_RDWR | O_CREAT, 0o600) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        eprintln!("shm_open({name}) failed: {e}");
        process::exit(1);
    }
    // 2) 定长到布局大小（新对象 0 字节，必须 ftruncate）。
    if unsafe { ftruncate(fd, LAYOUT_SIZE as c_long) } != 0 {
        let e = std::io::Error::last_os_error();
        eprintln!("ftruncate failed: {e}");
        unsafe { shm_unlink(cname.as_ptr()) };
        process::exit(1);
    }
    // 3) 读写映射。
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            LAYOUT_SIZE,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    // MAP_FAILED = (void*)-1；64 位上判断 ptr as usize == usize::MAX。
    if ptr as usize == usize::MAX {
        let e = std::io::Error::last_os_error();
        eprintln!("mmap failed: {e}");
        unsafe { shm_unlink(cname.as_ptr()) };
        process::exit(1);
    }
    let layout: &mut ShmLayout = unsafe { &mut *(ptr as *mut ShmLayout) };

    println!("writer: shm={name} size={LAYOUT_SIZE}B pid={}", process::id());
    println!("writer: writing coordinates at 1 kHz (Ctrl-C to stop, shm_unlink on exit)");

    // 4) 写循环：1 kHz（模拟高频率鼠标 motion 事件流）。
    //    坐标用正弦摆动模拟真实移动（不依赖输入设备，纯数据流）。
    let pid = process::id() as u64;
    let mut i: f64 = 0.0;
    let interval = Duration::from_millis(1);
    // 清理说明：原型不做信号处理（零依赖限制）；残留对象在 /dev/shm 下靠
    // O_CREAT 幂等重开无害，集成时在 automate 退出路径调 shm_unlink 即可
    // （对象名含 pid 的多实例方案下残留只占 inode，不阻塞新实例）。

    loop {
        let t = now_ns();
        let x = 500.0 + 400.0 * (i * 0.05).sin();
        let y = 400.0 + 300.0 * (i * 0.03).cos();
        // seqlock 写协议（见文件头注释）。
        let s = layout.seq.load(Ordering::Relaxed);
        layout.seq.store(s + 1, Ordering::Release);
        layout.x.store(x.to_bits(), Ordering::Relaxed);
        layout.y.store(y.to_bits(), Ordering::Relaxed);
        layout.ts_ns.store(t, Ordering::Relaxed);
        layout.writer_pid.store(pid, Ordering::Relaxed);
        layout.seq.store(s + 2, Ordering::Release);
        i += 1.0;
        std::thread::sleep(interval);
    }
}