// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version of the License, or
// (at your option) any later version. See the LICENSE file for the full text.

//! 鼠标坐标共享内存协议（布局 + seqlock 读写，纯 std）。
//!
//! automate（写端）与 rec-gui / 外部客户端（读端）跨进程共享鼠标坐标：
//! POSIX 共享内存对象（`/dev/shm/automate-mouse-<pid>`），seqlock 无锁读。
//!
//! 分工（主人裁定 2026-12-21，rustix::shm 流程）：
//! - 本模块只定义**布局**（[`MouseLocShared`]）与**读写协议**
//!   （[`seqlock_write`] / [`seqlock_read`]），纯 std、无系统调用依赖；
//! - shm 对象的创建 / 映射 / 清理由宿主各自封装：automate 写端
//!   （`automate/src/control/mouse_shm.rs`）、rec-gui 读端
//!   （`crates/rec-gui/src/mouse_shm.rs`），都走 rustix::shm 的
//!   open -> ftruncate -> mmap -> 读写 -> unlink 流程。
//!
//! 写端语义（主人裁定 2026-12-21）：收到鼠标事件时顺手写（事件驱动，
//! 不做固定频率轮询写）；读端直接读（比如按刷新率读），不需要同步
//! CLOCK_MONOTONIC 时间戳（坐标是「最新值」语义，读到什么就是什么）。

use std::sync::atomic::{AtomicU64, Ordering};

/// 共享内存布局：64B 单 cacheline（`align(64)`），seqlock 无锁读。
///
/// - `seq`：seqlock 序号。**偶数 = 数据稳定可读；奇数 = 写端正在写**
///   （读端看到奇数应重试）。
/// - `x_bits` / `y_bits`：f64 坐标的 bit pattern（`f64::to_bits` /
///   `f64::from_bits`），surface-local 像素（与 DESIGN.md 6 坐标语义一致）。
///   用 AtomicU64 存 bits 而非裸 f64：seqlock 下读端无需 unsafe 即原子读。
/// - `_pad`：补齐到 64B 单 cacheline，避免写端（automate 转发/消费线程）
///   与读端（rec-gui）共享 cacheline 造成 false sharing。
#[repr(C, align(64))]
pub struct MouseLocShared {
    /// seqlock 序号（偶数 = 稳定；奇数 = 写中）。
    pub seq: AtomicU64,
    /// x 坐标 f64 bit pattern。
    pub x_bits: AtomicU64,
    /// y 坐标 f64 bit pattern。
    pub y_bits: AtomicU64,
    /// 填充到 64B（单 cacheline）。
    _pad: [u64; 5],
}

impl MouseLocShared {
    /// 共享内存对象大小（`ftruncate` / `mmap` 长度用）。
    pub const SIZE: usize = size_of::<MouseLocShared>();

    /// 零值布局（新对象内核清零，此处显式构造供栈上测试 / 初始化用）。
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            x_bits: AtomicU64::new(0),
            y_bits: AtomicU64::new(0),
            _pad: [0; 5],
        }
    }
}

impl Default for MouseLocShared {
    fn default() -> Self {
        Self::new()
    }
}

/// seqlock 写端：`seq` 奇数标记写中 -> 写坐标 -> `seq` 偶数标记稳定。
///
/// 内存序：两个 `fetch_add(Release)` 保证「坐标写」不会被重排到 seq 偶数
/// 之后（读端看到偶数 seq 时坐标必然写完）。单写者假设：automate 侧所有
/// 写点都在 `loc` 锁内串行调用（见 control/mouse_shm.rs 的 write_mouse_loc），
/// 多写者并发交错在鼠标坐标「最新值」语义下可接受。
pub fn seqlock_write(s: &MouseLocShared, x: f64, y: f64) {
    // 标记写中（seq 变奇数）。
    s.seq.fetch_add(1, Ordering::Release);
    // 写坐标（bit pattern，原子 store）。
    s.x_bits.store(x.to_bits(), Ordering::Relaxed);
    s.y_bits.store(y.to_bits(), Ordering::Relaxed);
    // 标记写毕（seq 变偶数；Release 保证坐标 store 先于它对外可见）。
    s.seq.fetch_add(1, Ordering::Release);
}

/// seqlock 读端：重试上限内读到稳定 seq 对（前后一致且偶数）则返回坐标，
/// 否则 `None`。
///
/// 重试上限 [`SEQLOCK_READ_MAX_RETRY`]：写端崩溃可能让 seq 永远停在奇数
/// （读端空转），上限兜底返回 None（调用方可视为「坐标暂不可用」）。
/// 正常路径下读端几乎一次成功（写端临界区只有 2 条原子 store）。
pub fn seqlock_read(s: &MouseLocShared) -> Option<(f64, f64)> {
    for _ in 0..SEQLOCK_READ_MAX_RETRY {
        // Acquire：读到 seq 后，后续坐标读不被重排到它之前。
        let s1 = s.seq.load(Ordering::Acquire);
        if s1 & 1 == 1 {
            // 写中：让出流水线重试（写端临界区极短）。
            std::hint::spin_loop();
            continue;
        }
        let xb = s.x_bits.load(Ordering::Relaxed);
        let yb = s.y_bits.load(Ordering::Relaxed);
        let s2 = s.seq.load(Ordering::Acquire);
        if s1 == s2 {
            // seq 未变 = 读期间无写入，坐标有效。
            return Some((f64::from_bits(xb), f64::from_bits(yb)));
        }
        // seq 变了 = 读期间有写入，坐标可能是混合值，整体重试。
        std::hint::spin_loop();
    }
    None
}

/// seqlock 读端重试上限（写端崩溃兜底；正常路径远用不到）。
const SEQLOCK_READ_MAX_RETRY: u32 = 1024;

// ------------------------------------------------------------------ 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    /// 布局尺寸：单 cacheline 64B。
    #[test]
    fn layout_is_64_bytes() {
        assert_eq!(MouseLocShared::SIZE, 64);
        assert_eq!(align_of::<MouseLocShared>(), 64);
    }

    /// seqlock round-trip：写后读回一致（含负数 / 极值 / NaN bit pattern）。
    #[test]
    fn seqlock_roundtrip() {
        let s = MouseLocShared::new();
        // 初始零值（seq=0 偶数，坐标 bits=0 -> 0.0）。
        assert_eq!(seqlock_read(&s), Some((0.0, 0.0)));
        seqlock_write(&s, 100.0, 200.0);
        assert_eq!(seqlock_read(&s), Some((100.0, 200.0)));
        // 负数 / 极值 / 小数值。
        seqlock_write(&s, -1.5, f64::MAX);
        assert_eq!(seqlock_read(&s), Some((-1.5, f64::MAX)));
        seqlock_write(&s, 0.1, -0.25);
        assert_eq!(seqlock_read(&s), Some((0.1, -0.25)));
        // NaN bit pattern 往返（from_bits(to_bits) 保持位模式）。
        seqlock_write(&s, f64::NAN, 1.0);
        let (x, y) = seqlock_read(&s).unwrap();
        assert!(x.is_nan() && y == 1.0);
    }

    /// 连续写：最后一次生效（最新值语义）。
    #[test]
    fn seqlock_last_write_wins() {
        let s = MouseLocShared::new();
        for i in 0..1000u64 {
            seqlock_write(&s, i as f64, -(i as f64));
        }
        assert_eq!(seqlock_read(&s), Some((999.0, -999.0)));
    }

    /// 写端崩溃模拟：seq 停在奇数时读端重试上限兜底返回 None（不空转）。
    #[test]
    fn seqlock_stalled_writer_returns_none() {
        let s = MouseLocShared::new();
        // 手动把 seq 置奇数（模拟写端 fetch_add 后崩溃）。
        s.seq.store(1, Ordering::Relaxed);
        // 重试上限内读不到稳定值 -> None。
        assert_eq!(seqlock_read(&s), None);
    }
}