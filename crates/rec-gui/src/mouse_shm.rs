// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version of the License, or
// (at your option) any later version. See the LICENSE file for the full text.

//! 鼠标坐标共享内存读端（rec-gui 侧，主人裁定 2026-12-21）。
//!
//! rustix::shm 流程（与 automate 写端对称）：
//! 1. `shm::open` 打开 automate 创建的对象 `/automate-mouse-<pid>`（不
//!    CREATE；对象不存在报 ENOENT -> Err，提示 automate 未启动）；
//! 2. `mmap` MAP_SHARED 只读映射（fd 映射后关闭，映射独立于 fd）；
//! 3. [`seqlock_read`] 读坐标（写端事件驱动写入，读端直接读，比如按刷新率
//!    读；不需要同步 CLOCK_MONOTONIC，坐标是最新值语义）。
//!
//! 对象名发现：从 `ports/<port>` 文件内容读 automate pid（与
//! [`crate::control::discover_port`] 同源——端口发现机制零新增通道，
//! write_port_files 已把 pid 写进 ports/<port>）。crash 残留检测同
//! discover_port（/proc/<pid> 存在 = 存活）。
//!
//! 布局与 seqlock 协议在 [`rec_core::mouse_shm`]（与 automate 写端共享）。
//!
//! 当前状态：读端已接入 UI（主人重排版需求 2026-12-21）——GPUI 版
//! （gpui_ui.rs spawn 轮询循环）与 iced 版（iced_app.rs subscription 后台线程）
//! 都按 MOUSE_POLL_MS 轮询读坐标，值变化才刷新显示（按需刷新）。

use std::path::Path;

use rustix::fs::Mode;
use rustix::mm::{mmap, munmap, MapFlags, ProtFlags};
use rustix::shm;

use rec_core::mouse_shm::{seqlock_read, MouseLocShared};

/// 共享内存对象名（与 automate 写端 `automate/src/control/mouse_shm.rs` 的
/// shm_name 同规则：`/automate-mouse-<pid>`，pid = automate 进程）。
pub fn shm_name(pid: u32) -> String {
    format!("/automate-mouse-{pid}")
}

/// 读端句柄：mmap 映射的共享内存布局指针 + 对象名（调试/错误信息用）+
/// 对应 automate pid（UI 轮询判断 automate 重启 / pid 变化后重开映射）。
///
/// Drop 时 munmap 解除映射（shm 对象本身由 automate 写端 unlink 清理；
/// 读端只解除自己的映射，不影响其他读端 / 写端）。
pub struct MouseShmReader {
    /// mmap 映射的布局指针（Drop 前有效）。
    ptr: *const MouseLocShared,
    /// 对象名（错误信息 / 日志用）。
    #[allow(dead_code)]
    name: String,
    /// 对应 automate 进程 pid（对象名 /automate-mouse-<pid> 的 pid）。
    pid: u32,
}

// SAFETY: ptr 指向 mmap MAP_SHARED 的 POSIX 共享内存，内容仅通过原子操作
// （rec_core::mouse_shm 的 seqlock_read：AtomicU64 load）读取；ptr 初始化后
// 不再变更，跨线程共享读取安全（GUI 框架常要求 Send/Sync）。ptr 不拥有
// 共享内存（所有权在 /dev/shm 对象），跨线程转移/共享不产生别名可变引用。
unsafe impl Send for MouseShmReader {}
unsafe impl Sync for MouseShmReader {}

impl MouseShmReader {
    /// 打开指定 pid 的 automate 鼠标坐标共享内存。
    ///
    /// 对象须已存在（automate 运行中且 init_mouse_shm 成功）；不存在报
    /// ENOENT -> Err（提示 automate 未启动或 shm 初始化失败）。
    ///
    /// 调用方：gpui_ui.rs 轮询循环（pid 变化时重开）、iced_app.rs 订阅线程。
    pub fn open(pid: u32) -> Result<Self, String> {
        let name = shm_name(pid);
        // open 已有对象（不 CREATE；O_RDWR：seqlock 读端映射要求与写端
        // 兼容，只读语义靠 PROT_READ 控制）。
        let fd = shm::open(name.as_str(), shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR)
            .map_err(|e| format!("open {name}: {e}（automate 未启动或 shm 初始化失败？）"))?;
        // mmap MAP_SHARED 只读（fd 映射后关闭：OwnedFd drop，映射独立于 fd）。
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                MouseLocShared::SIZE,
                ProtFlags::READ,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|e| format!("mmap {name}: {e}"))?;
        drop(fd);
        Ok(Self {
            ptr: ptr as *const MouseLocShared,
            name,
            pid,
        })
    }

    /// 对应 automate 进程 pid（对象名 /automate-mouse-<pid> 的 pid）。
    ///
    /// UI 轮询用：对比当前 `discover_pid` 结果，pid 变化（automate 重启）即
    /// 重开映射；pid 不存活（automate 退出）即清空句柄。
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 从 ports 落盘目录发现 automate pid 并打开共享内存。
    ///
    /// pid 发现逻辑与 [`crate::control::discover_port`] 同源：读 `ports/`
    /// 文件夹，文件名 = 端口号，内容 = automate pid；crash 残留（pid 不
    /// 存活）跳过。多个存活端口时取最小端口号对应的 pid（与 discover_port
    /// 的升序取第一个一致）。
    ///
    /// 调用方：gpui_ui.rs 启动时初始化 reader（automate 未启动则 None，
    /// 轮询循环里自动重开）。
    pub fn open_for_port_dir(port_dir: &str) -> Result<Self, String> {
        let pid = discover_pid(port_dir)?;
        Self::open(pid)
    }

    /// 读当前鼠标坐标（seqlock 无锁读）。
    ///
    /// 返回 `None`：写端尚未写（初始零值也算有效读，返回 Some((0.0, 0.0))；
    /// None 仅出现在写端崩溃 seq 停奇数、重试上限兜底）或读端映射失效。
    ///
    /// 调用方：gpui_ui.rs / iced_app.rs 轮询（值变化才刷新显示）。
    pub fn read(&self) -> Option<(f64, f64)> {
        // SAFETY: ptr 来自 open 的 mmap MAP_SHARED，Drop 前有效；
        // seqlock_read 只做原子 load，无 UB。
        unsafe { seqlock_read(&*self.ptr) }
    }
}

impl Drop for MouseShmReader {
    fn drop(&mut self) {
        // SAFETY: ptr 来自 mmap，SIZE 一致，本句柄独占该映射。
        unsafe {
            let _ = munmap(self.ptr as *mut std::ffi::c_void, MouseLocShared::SIZE);
        }
    }
}

/// 检查 pid 是否存活（与 control.rs 的 pid_alive 同语义：/proc/<pid> 存在）。
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// 从 ports 落盘目录发现存活的 automate pid（crash 残留检测 + 升序取第一个，
/// 与 control::discover_port 的端口选择规则一致）。
///
/// UI 轮询用（GPUI / iced 版鼠标位置显示）：每次轮询先发现 pid，对比 reader
/// 的 pid 判断 automate 是否重启；全不存活 / 无文件 → Err。
pub fn discover_pid(port_dir: &str) -> Result<u32, String> {
    let ports_dir = Path::new(port_dir).join("ports");
    let entries = std::fs::read_dir(&ports_dir)
        .map_err(|e| format!("read {}: {e}", ports_dir.display()))?;
    // 收集 (端口号, pid)，按端口号升序取第一个 pid 存活的。
    let mut found: Vec<(u16, u32)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let port: u16 = match name.parse() {
            Ok(p) => p,
            Err(_) => continue, // 非数字文件名跳过
        };
        let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let pid: u32 = match content.trim().parse() {
            Ok(p) => p,
            Err(_) => continue, // 内容非 pid 跳过
        };
        if !pid_alive(pid) {
            continue; // crash 残留跳过
        }
        found.push((port, pid));
    }
    if found.is_empty() {
        return Err(format!(
            "{} 下无存活 automate（未启动或端口文件全是 crash 残留）",
            ports_dir.display()
        ));
    }
    found.sort_unstable();
    Ok(found[0].1)
}

// ------------------------------------------------------------------ 单元测试

#[cfg(test)]
mod tests {
    use super::*;
    use rec_core::mouse_shm::seqlock_write;
    use rustix::fs::ftruncate;

    /// shm_name 格式（与 automate 写端同规则）。
    #[test]
    fn shm_name_format() {
        assert_eq!(shm_name(41419), "/automate-mouse-41419");
    }

    /// 完整链路：手动创建 shm 对象（模拟 automate 写端）+ seqlock_write ->
    /// MouseShmReader::open 读回一致 -> Drop munmap -> 清理对象。
    #[test]
    fn reader_reads_writer_value() {
        // 测试用唯一名字（避免与真实 automate / 其他测试冲突）。
        let name = format!("/automate-mouse-gui-test-{}", std::process::id());
        let _ = shm::unlink(name.as_str()); // 残留清理

        // 模拟写端：创建对象 + ftruncate + mmap 读写 + seqlock_write。
        let fd = shm::open(
            name.as_str(),
            shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )
        .expect("create test shm");
        ftruncate(&fd, MouseLocShared::SIZE as u64).expect("ftruncate");
        let wptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                MouseLocShared::SIZE,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .expect("mmap write side") as *mut MouseLocShared;
        // SAFETY: 新对象内核清零，显式初始化布局。
        unsafe { std::ptr::write(wptr, MouseLocShared::new()) };
        // SAFETY: wptr 有效。
        unsafe { seqlock_write(&*wptr, 42.0, -99.5) };

        // 读端：MouseShmReader 不能直接按名字 open（open 按 pid 构造名字），
        // 这里用底层流程验证读端语义（open 已有对象 + mmap 只读 + seqlock_read）。
        let rfd = shm::open(name.as_str(), shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR)
            .expect("open test shm for read");
        let rptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                MouseLocShared::SIZE,
                ProtFlags::READ,
                MapFlags::SHARED,
                &rfd,
                0,
            )
        }
        .expect("mmap read side") as *const MouseLocShared;
        // SAFETY: rptr 有效。
        let got = unsafe { seqlock_read(&*rptr) };
        assert_eq!(got, Some((42.0, -99.5)), "读端应读回写端坐标");

        // 清理：解除映射 + unlink 对象名。
        // SAFETY: 两个映射各自 SIZE。
        unsafe {
            munmap(wptr as *mut std::ffi::c_void, MouseLocShared::SIZE).ok();
            munmap(rptr as *mut std::ffi::c_void, MouseLocShared::SIZE).ok();
        }
        shm::unlink(name.as_str()).expect("unlink test shm");
    }

    /// discover_pid：读 ports/ 文件夹（内容 = pid，存活检测 + 升序取第一个）。
    #[test]
    fn discover_pid_reads_ports_folder() {
        let dir = std::env::temp_dir().join(format!("rec-gui-mouse-shm-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ports")).unwrap();
        let dir_str = dir.to_str().unwrap().to_string();

        // 无文件 -> Err。
        assert!(discover_pid(&dir_str).is_err());

        // 存活 pid（当前进程）-> 返回它。
        std::fs::write(
            dir.join("ports").join("41419"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        assert_eq!(discover_pid(&dir_str).unwrap(), std::process::id());

        // crash 残留（u32::MAX 必不存活）跳过；加一个更小端口的存活 pid -> 取它。
        std::fs::write(dir.join("ports").join("44135"), format!("{}\n", u32::MAX)).unwrap();
        std::fs::write(
            dir.join("ports").join("40000"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        assert_eq!(discover_pid(&dir_str).unwrap(), std::process::id());

        std::fs::remove_dir_all(&dir).ok();
    }
}
