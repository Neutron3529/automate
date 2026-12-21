// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version of the License, or
// (at your option) any later version. See the LICENSE file for the full text.

//! 鼠标坐标共享内存写端（automate 侧，主人裁定 2026-12-21）。
//!
//! rustix::shm 流程（与主人指定的方式一致）：
//! 1. `shm::open` 创建对象 `/automate-mouse-<pid>`（O_CREAT|O_EXCL|O_RDWR，
//!    0600 同 uid 可访问；底层映射到 `/dev/shm/automate-mouse-<pid>`）；
//! 2. `ftruncate` 到 [`MouseLocShared`] 布局大小；
//! 3. `mmap` MAP_SHARED READ|WRITE 映射进本进程地址空间；
//! 4. loc 更新点顺手 `seqlock_write` 坐标（事件驱动，不做固定频率轮询写）；
//! 5. 退出时 `shm::unlink` 删除对象名（映射随进程退出回收）。
//!
//! 布局与 seqlock 读写协议在 [`rec_core::mouse_shm`]（纯 std，automate 写端 /
//! rec-gui 读端共享）；本模块只负责 shm 对象生命周期 + 全局写入口。
//!
//! 命名与发现：对象名 `/automate-mouse-<pid>`（pid = automate 进程）。外部
//! 客户端（rec-gui 等）从 `ports/<port>` 文件内容读 pid 构造名字——端口发现
//! 机制零新增通道（write_port_files 已把 pid 写进 ports/<port>，见 mod.rs）。
//!
//! 全局状态：[`OnceLock`]（main.rs [`init_mouse_shm`] 初始化一次）；
//! [`write_mouse_loc`] 在 loc 更新点调用（未初始化时 no-op，降级不阻塞
//! automate 主功能）。所有写点都在 loc 锁内串行调用（单写者，seqlock 无
//! 并发交错）：
//! - `device.rs` [`LocTrackerTap::on_input`]（proxy 转发真实移动）；
//! - `device.rs` `AutoDevice::move_abs`（clicker DSL 注入移动，控制线程）；
//! - `mod.rs` `apply_injection` Motion 分支（消费线程注入）。

use std::sync::OnceLock;

use rustix::fd::OwnedFd;
use rustix::fs::{ftruncate, Mode};
use rustix::mm::{mmap, MapFlags, ProtFlags};
use rustix::shm;

use rec_core::mouse_shm::{seqlock_write, MouseLocShared};

/// 共享内存对象名（POSIX shm 名字；内核映射到 `/dev/shm/<去掉前导斜杠>`）。
///
/// 外部客户端用同规则构造：读 `ports/<port>` 内容得 automate pid ->
/// `format!("/automate-mouse-{pid}")`。
pub fn shm_name(pid: u32) -> String {
    format!("/automate-mouse-{pid}")
}

/// 全局写端状态（OnceLock：init_mouse_shm 初始化一次，之后只读）。
static SHM: OnceLock<ShmState> = OnceLock::new();

/// shm 写端状态：mmap 指针 + 对象 fd + 对象名。
struct ShmState {
    /// mmap 映射的共享内存布局指针（进程生命周期内有效；随进程退出回收）。
    ptr: *const MouseLocShared,
    /// shm 对象 fd（mmap 后映射已独立于 fd，持有无害；进程退出自动关闭）。
    _fd: OwnedFd,
    /// 对象名（unlink_mouse_shm 清理用）。
    name: String,
}

// SAFETY: ptr 指向 mmap MAP_SHARED 的 POSIX 共享内存，内容仅通过原子操作
// （rec_core::mouse_shm 的 seqlock 协议：AtomicU64 load/store）访问；
// ShmState 经 OnceLock 初始化后字段不再变更（ptr / name 不可变，_fd 只
// 持有），跨线程共享读取安全（写坐标的线程也在 loc 锁内串行）。
// OnceLock<T> 的 static 用法要求 T: Send + Sync：ptr 不拥有共享内存
// （所有权在 /dev/shm 对象，mmap 映射只是视图），跨线程转移/共享不产生
// 别名可变引用（所有访问经原子协议），Send/Sync 成立。
unsafe impl Send for ShmState {}
unsafe impl Sync for ShmState {}

/// 初始化共享内存写端（main.rs 启动时调用一次；重复调用返回 Err）。
///
/// 失败语义：调用方（main.rs）warn 后继续运行（共享内存是坐标外发通道，
/// 创建失败不应阻塞 automate 主功能；write_mouse_loc 未初始化时 no-op）。
pub fn init_mouse_shm() -> std::io::Result<()> {
    let pid = std::process::id();
    let name = shm_name(pid);
    // 1. 创建对象（O_EXCL：同名已存在报错，防多实例/残留冲突；0600 同 uid）。
    let fd = shm::open(
        name.as_str(),
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        Mode::RUSR | Mode::WUSR,
    )?;
    // 2. 调整对象大小到布局大小。
    ftruncate(&fd, MouseLocShared::SIZE as u64)?;
    // 3. mmap MAP_SHARED 映射。
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            MouseLocShared::SIZE,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            &fd,
            0,
        )?
    } as *mut MouseLocShared;
    // 显式初始化零值布局（mmap 内存对 Rust 是未初始化字节；新对象内核
    // 清零，但 ptr::write 保证类型层面的初始状态明确，seq=0 偶数可读）。
    // SAFETY: ptr 来自上方成功的 mmap，SIZE 与布局一致，无其他访问者。
    unsafe { std::ptr::write(ptr, MouseLocShared::new()) };
    let state = ShmState { ptr, _fd: fd, name };
    tracing::info!(
        "mouse shm created: {}（{} bytes，/dev/shm；读端按 /automate-mouse-<pid> 打开）",
        state.name,
        MouseLocShared::SIZE
    );
    SHM.set(state).map_err(|_| std::io::Error::other("mouse shm already initialized"))?;
    Ok(())
}

/// 写当前鼠标坐标（loc 更新点顺手调用；shm 未初始化时 no-op）。
///
/// 调用点都在 loc 锁内（单写者串行，见模块头注释）。写端语义（主人裁定）：
/// 收到鼠标事件时顺手写，不需要同步 CLOCK_MONOTONIC（坐标是最新值语义）。
pub fn write_mouse_loc(x: f64, y: f64) {
    if let Some(state) = SHM.get() {
        // SAFETY: ptr 来自 init_mouse_shm 的 mmap MAP_SHARED，进程生命周期
        // 内有效（unlink_mouse_shm 只删名字不解除映射）；seqlock_write 只
        // 做原子 store，无 UB。
        unsafe { seqlock_write(&*state.ptr, x, y) };
    }
}

/// 退出清理：`shm::unlink` 删除对象名（/dev/shm 下的名字移除；已 mmap 的
/// 内存仍有效直到进程退出，映射随进程回收）。main.rs 退出时调用（幂等：
/// 未初始化时 no-op）。
pub fn unlink_mouse_shm() {
    if let Some(state) = SHM.get() {
        match shm::unlink(state.name.as_str()) {
            Ok(()) => tracing::info!("mouse shm unlinked: {}", state.name),
            Err(e) => tracing::warn!("mouse shm unlink failed: {e}"),
        }
    }
}

// ------------------------------------------------------------------ 单元测试

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::mm::{munmap, MapFlags as MF, ProtFlags as PF};
    use rec_core::mouse_shm::seqlock_read;

    /// shm_name 格式：/automate-mouse-<pid>。
    #[test]
    fn shm_name_format() {
        assert_eq!(shm_name(41419), "/automate-mouse-41419");
        assert_eq!(shm_name(1), "/automate-mouse-1");
    }

    /// 完整链路（本测试进程内唯一调用 init_mouse_shm 的测试）：
    /// init 创建对象 -> write 坐标 -> 独立 open+mmap 读回一致 -> unlink 清理。
    /// 验证 rustix::shm 流程 + seqlock 协议跨「写端/读端」句柄成立。
    #[test]
    fn init_write_read_unlink_roundtrip() {
        // 前置：同名对象不存在（测试进程独占；残留则先清理）。
        let name = shm_name(std::process::id());
        let _ = shm::unlink(name.as_str());

        init_mouse_shm().expect("init_mouse_shm");
        write_mouse_loc(123.5, -456.25);

        // 读端模拟：独立 open（不 CREATE）+ mmap 只读 + seqlock_read。
        let fd = shm::open(name.as_str(), shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR)
            .expect("open existing shm");
        let ptr = mmap_shm(&fd);
        let got = unsafe { seqlock_read(&*ptr) };
        assert_eq!(got, Some((123.5, -456.25)), "读端应读回写端坐标");
        // SAFETY: ptr 来自上方 mmap，SIZE 一致。
        unsafe { munmap(ptr as *mut std::ffi::c_void, MouseLocShared::SIZE) }.unwrap();

        // 清理：unlink 后对象名消失（再 open 不 CREATE 应报 ENOENT）。
        unlink_mouse_shm();
        let err = shm::open(name.as_str(), shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR).unwrap_err();
        // rustix::io::Errno::raw_os_error 直接返回 i32 错误码（非 Option）。
        assert_eq!(err.raw_os_error(), libc::ENOENT, "unlink 后对象名应消失");
    }

    /// 测试 helper：mmap 已有 shm 对象（读端视角）。
    fn mmap_shm(fd: &OwnedFd) -> *const MouseLocShared {
        // SAFETY: fd 是打开的 shm 对象，SIZE 与布局一致，新映射无其他访问者。
        unsafe {
            mmap(
                std::ptr::null_mut(),
                MouseLocShared::SIZE,
                PF::READ,
                MF::SHARED,
                fd,
                0,
            )
        }
        .expect("mmap shm") as *const MouseLocShared
    }
}