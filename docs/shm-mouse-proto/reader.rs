// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// 调研原型：POSIX 共享内存鼠标坐标读端（shm_open + mmap + 零系统调用忙轮询）。
//
// 对应 automate 集成点：外部客户端（rec-gui / replay-3529.sh / 游戏脚本）不再
// 走 control plane TCP 的 l/location 查询，而是 shm_open 同一对象 + mmap 后
// 直接读 seqlock——每帧更新零系统调用（无 write/read/sendmsg），延迟 ns 级。
//
// 用法：reader [shm_name] [duration_ms] [print]
//   默认 shm_name=/automate-mouse-proto，duration_ms=5000，print=不打印。
//   print 参数传入时每秒打印一行采样（坐标 + 延迟）。
//
// 延迟统计口径：writer 每帧写入 ts_ns（CLOCK_MONOTONIC，系统级单调时钟，
// 跨进程可比）；reader 读到新帧后取 now_ns()，差值 = 写端写入 → 读端命中的
// 端到端传播延迟（含写端调度抖动 + 内存可见性 + 读端轮询间隔）。

use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_void},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// shm 布局（与 writer.rs 定义一致；repr(C) 保证字段顺序与对齐）。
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

// glibc 常量（不用 libc crate，保持零依赖单文件可编译）。
const O_RDONLY: c_int = 0;
const PROT_READ: c_int = 1;
const MAP_SHARED: c_int = 1;
const CLOCK_MONOTONIC: c_int = 1;

#[repr(C)]
struct TimeSpec {
    tv_sec: i64,
    tv_nsec: i64,
}

// shm_open：只读打开命名 shm 对象（0600 权限下读端必须同 uid）。
#[link(name = "rt")]
extern "C" {
    fn shm_open(name: *const c_char, oflag: c_int, mode: c_uint) -> c_int;
}
extern "C" {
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

fn now_ns() -> u64 {
    let mut ts = TimeSpec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let name = args.get(1).cloned().unwrap_or_else(|| "/automate-mouse-proto".to_string());
    let duration_ms: u64 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5000);
    let print_sample = args.get(3).is_some();
    let cname = std::ffi::CString::new(name.clone()).expect("shm name contains NUL");

    // 1) 只读打开 + mmap（对象不存在 = writer 没启动，报错退出）。
    let fd = unsafe { shm_open(cname.as_ptr(), O_RDONLY, 0) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        eprintln!("reader: shm_open({name}) failed: {e}（writer 未启动？）");
        process::exit(1);
    }
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            LAYOUT_SIZE,
            PROT_READ,
            MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr as usize == usize::MAX {
        let e = std::io::Error::last_os_error();
        eprintln!("reader: mmap failed: {e}");
        process::exit(1);
    }
    let layout: &ShmLayout = unsafe { &*(ptr as *const ShmLayout) };

    println!(
        "reader: shm={name} size={LAYOUT_SIZE}B pid={} polling for {duration_ms}ms",
        process::id()
    );

    // 2) 忙轮询统计（无 sleep：读端循环间隔 << 写端 1 ms 更新间隔，命中即读）。
    //    连续奇数 seq（写进行中）超过 ~10 ms 视为写端异常，报错退出。
    let dur_ns = duration_ms * 1_000_000;
    let start = now_ns();
    let mut min_ns = u64::MAX;
    let mut max_ns = 0u64;
    let mut sum_ns = 0u128;
    let mut count = 0u64;
    let mut outliers = 0u64;
    let mut last_ts = u64::MAX;
    let mut odd_streak = 0u32;
    let mut print_last = Instant::now();

    loop {
        let now = now_ns();
        if now - start >= dur_ns {
            break;
        }
        // seqlock 读协议（见 writer.rs 文件头注释）：
        // 1) Acquire load seq；奇数 = 写进行中，重试（spin_loop 让出超线程）。
        let s1 = layout.seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            odd_streak += 1;
            if odd_streak > 1_000_000 {
                eprintln!("reader: seq stuck odd for ~10ms (writer crashed mid-write?)");
                process::exit(2);
            }
            std::hint::spin_loop();
            continue;
        }
        odd_streak = 0;
        // 2) 读数据（Relaxed load 在 Acquire 之后，不会被重排到前面）。
        let x = f64::from_bits(layout.x.load(Ordering::Relaxed));
        let y = f64::from_bits(layout.y.load(Ordering::Relaxed));
        let ts = layout.ts_ns.load(Ordering::Relaxed);
        // 3) 再读 seq 确认没有并发写（seq 未变 = 数据稳定）。
        let s2 = layout.seq.load(Ordering::Acquire);
        if s1 != s2 {
            std::hint::spin_loop();
            continue;
        }
        // 4) 新帧判定：ts 变化 = writer 更新了坐标。
        if ts != last_ts {
            last_ts = ts;
            let latency = now.wrapping_sub(ts);
            // 时钟过滤：跨进程 CLOCK_MONOTONIC 有几十 ns 抖动（per-cpu
            // clocksource 偏移），偶发 now < ts 回绕成 u64 巨值；正常传播
            // 延迟 << 写端更新间隔（1ms），超过 5ms 上限视为异常丢弃。
            if latency < 5_000_000 {
                min_ns = min_ns.min(latency);
                max_ns = max_ns.max(latency);
                sum_ns += latency as u128;
                count += 1;
            } else {
                outliers += 1;
            }
            if print_sample && print_last.elapsed() >= Duration::from_secs(1) {
                print_last = Instant::now();
                println!(
                    "sample: x={x:.2} y={y:.2} ts={ts} latency={latency}ns (frames={count})"
                );
            }
        }
    }

    // 5) 统计输出。
    if count == 0 {
        println!("reader: no updates observed in {duration_ms}ms (writer 未写?)");
        return;
    }
    let avg = sum_ns as f64 / count as f64;
    println!(
        "reader: frames={count} avg={avg:.1}ns min={min_ns}ns max={max_ns}ns outliers={outliers} over {duration_ms}ms"
    );
}