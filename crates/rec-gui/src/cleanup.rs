// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! cleanup.rs —— automate 异常退出残留检测 + 清理（rec-gui 侧，主人需求
//! 2026-12-21：clear 按钮）。
//!
//! 残留来源：automate 正常退出会清理端口占用标记（automate
//! `control::remove_port_files`：ports/<port> + 旧版 port/pid 单文件）与鼠标
//! 共享内存对象名（automate `control::mouse_shm::unlink_mouse_shm`）；crash /
//! 被 kill 时这些文件残留。rec-gui 的 clear 按钮据此检测并清理：
//! - `ports/<port>`：文件名 = 端口号，内容 = automate 进程 pid；pid 不存活
//!   （/proc/<pid> 不存在）或存活但进程不是 automate（pid 复用）→ 残留；
//! - `/dev/shm/automate-mouse-<pid>`：对象名含 pid，同样判定。
//!
//! 清理动作：删除残留 ports/<port> + `rustix::shm::unlink` 残留对象 + 顺带删
//! 旧版 port/pid 单文件（存在才删，与 automate `remove_port_files` 对称）。
//!
//! 判定细节：
//! - [`pid_is_automate`]：/proc/<pid> 不存在 → false（残留）；存在但
//!   /proc/<pid>/comm trim 后 != "automate" → false（pid 被复用，对应 port
//!   无 automate 程序）；comm 读取失败但 /proc/<pid> 存在 → true（保守按
//!   存活，不误删）。
//! - ports/ 下非数字文件名 / 内容非 pid 的文件跳过（无效文件不算残留，避免误删）。
//! - /dev/shm 不可读 → 跳过 shm 检测（调用方记日志）。
//!
//! 与渲染后端无关（纯文件 / proc / shm 操作），GPUI 版与 iced 版共享。

use std::path::Path;

use rustix::shm;

/// 残留项：端口文件残留 / 共享内存对象残留。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResidueItem {
    /// `ports/<port>` 残留（port = 端口号，pid = 文件内容里的 automate pid）。
    PortFile { port: u16, pid: u32 },
    /// `/dev/shm/automate-mouse-<pid>` 残留。
    ShmObject { pid: u32 },
}

/// 共享内存对象名前缀（与 automate 写端 / rec-gui 读端同规则：
/// `/automate-mouse-<pid>`；/dev/shm 下文件名去掉前导斜杠）。
const SHM_PREFIX: &str = "automate-mouse-";

/// 旧版废弃单文件名（与 automate control 的 LEGACY_* 常量对称，清理时顺带删）。
const LEGACY_PORT_FILE_NAME: &str = "port";
const LEGACY_PID_FILE_NAME: &str = "pid";

/// 检测残留：扫 `port_dir/ports/` + `/dev/shm/automate-mouse-*`，返回残留项
/// 列表（空 = 无残留，clear 按钮保持灰色）。
pub fn detect(port_dir: &str) -> Vec<ResidueItem> {
    let mut items = Vec::new();
    // 1. ports/<port> 残留（文件名 = 端口号，内容 = pid）。
    let ports_dir = Path::new(port_dir).join("ports");
    if let Ok(entries) = std::fs::read_dir(&ports_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let port: u16 = match name.parse() {
                Ok(p) => p,
                Err(_) => continue, // 非数字文件名跳过（其他文件/隐藏文件）
            };
            let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let pid: u32 = match content.trim().parse() {
                Ok(p) => p,
                Err(_) => continue, // 内容非 pid（空/乱写）：无效文件，跳过
            };
            if !pid_is_automate(pid) {
                items.push(ResidueItem::PortFile { port, pid });
            }
        }
    }
    // 2. /dev/shm/automate-mouse-* 残留（对象名含 pid）。
    if let Ok(entries) = std::fs::read_dir("/dev/shm") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(pid_str) = name.strip_prefix(SHM_PREFIX) else {
                continue; // 非 automate-mouse-* 文件跳过（不碰其他进程的 shm）
            };
            let pid: u32 = match pid_str.parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            if !pid_is_automate(pid) {
                items.push(ResidueItem::ShmObject { pid });
            }
        }
    }
    items
}

/// 清理残留：删除残留 ports/<port> 文件 + unlink 残留 shm 对象 + 顺带删旧版
/// port/pid 单文件（存在才删）。返回逐条日志行（调用方写入日志区）。
pub fn clean(port_dir: &str, items: &[ResidueItem]) -> Vec<String> {
    let mut logs = Vec::new();
    for item in items {
        match item {
            ResidueItem::PortFile { port, pid } => {
                let path = Path::new(port_dir).join("ports").join(port.to_string());
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        logs.push(format!("已删除残留端口文件 {}（pid={}）", path.display(), pid))
                    }
                    Err(e) => logs.push(format!("删除 {} 失败: {e}", path.display())),
                }
            }
            ResidueItem::ShmObject { pid } => {
                // shm 对象名带前导斜杠（rustix::shm::unlink 按名字删）。
                let name = format!("/{SHM_PREFIX}{pid}");
                match shm::unlink(name.as_str()) {
                    Ok(()) => logs.push(format!("已清理残留共享内存对象 {name}（pid={pid}）")),
                    Err(e) => logs.push(format!("清理 {name} 失败: {e}")),
                }
            }
        }
    }
    // 旧版 port/pid 单文件（已废弃的旧存储，存在才删——与 automate
    // remove_port_files 的对称清理一致）。
    for legacy in [LEGACY_PORT_FILE_NAME, LEGACY_PID_FILE_NAME] {
        let path = Path::new(port_dir).join(legacy);
        if path.exists() {
            match std::fs::remove_file(&path) {
                Ok(()) => logs.push(format!("已删除旧版残留文件 {}", path.display())),
                Err(e) => logs.push(format!("删除 {} 失败: {e}", path.display())),
            }
        }
    }
    logs
}

/// pid 是否对应存活的 automate 进程：
/// - /proc/<pid> 不存在 → false（进程已退出，残留）；
/// - 存在但 /proc/<pid>/comm trim 后 != "automate" → false（pid 被其他进程
///   复用，对应 port 无 automate 程序）；
/// - comm 读取失败但 /proc/<pid> 存在 → true（保守按存活，不误删）。
fn pid_is_automate(pid: u32) -> bool {
    let proc_dir = format!("/proc/{pid}");
    let proc_path = Path::new(&proc_dir);
    if !proc_path.exists() {
        return false;
    }
    match std::fs::read_to_string(proc_path.join("comm")) {
        Ok(comm) => comm.trim() == "automate",
        Err(_) => true, // 读取失败（进程刚退出等）保守按存活
    }
}

// ------------------------------------------------------------------ 单元测试

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::Mode;

    /// 测试用临时目录（唯一名，避免并发冲突）。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rec-gui-cleanup-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ports")).unwrap();
        dir
    }

    /// ports 残留：pid 不存活（u32::MAX 必不存活）→ 检出 PortFile。
    #[test]
    fn detect_finds_stale_port_file() {
        let dir = temp_dir("stale-port");
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", u32::MAX)).unwrap();
        let items = detect(dir.to_str().unwrap());
        assert!(
            items.contains(&ResidueItem::PortFile { port: 41419, pid: u32::MAX }),
            "应检出端口残留: {items:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// pid 复用：pid 存活但 comm 不是 automate（测试进程 comm 为测试二进制名）
    /// → 检出残留（对应 port 无 automate 程序）。
    #[test]
    fn detect_flags_reused_pid() {
        let dir = temp_dir("reused-pid");
        std::fs::write(
            dir.join("ports").join("41419"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let items = detect(dir.to_str().unwrap());
        assert!(
            items.contains(&ResidueItem::PortFile {
                port: 41419,
                pid: std::process::id()
            }),
            "comm 非 automate 应判残留: {items:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 空 ports 目录 + 无效文件（非数字名 / 非 pid 内容）→ 无端口残留。
    #[test]
    fn detect_skips_invalid_port_files() {
        let dir = temp_dir("invalid");
        std::fs::write(dir.join("ports").join("readme.txt"), "x\n").unwrap();
        std::fs::write(dir.join("ports").join("42000"), "not-a-pid\n").unwrap();
        let items = detect(dir.to_str().unwrap());
        assert!(
            !items.iter().any(|i| matches!(i, ResidueItem::PortFile { .. })),
            "无效文件不应判残留: {items:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// shm 残留：创建 /dev/shm/automate-mouse-<u32::MAX> 对象（pid 必不存活）
    /// → detect 检出 → clean 删除 → 对象名消失（再 open 不 CREATE 报 ENOENT）。
    ///
    /// robust 化（并行测试环境下实测偶发竞争）：测试线程之间无同步，对象可能
    /// 在 detect 检出后、clean 执行前被并行时序影响而消失（clean 的 unlink 报
    /// ENOENT）。故：
    /// - 步骤 1（detect 检出）重试多次，应对外部/并行时序导致的偶发漏检；
    /// - 步骤 2（clean）断言核心 = 「clean 处理了该项（日志含对象名，unlink
    ///   成功/失败皆含）+ 最终对象名不存在」，不强制 unlink 成功。
    #[test]
    fn detect_and_clean_shm_object() {
        let pid = u32::MAX;
        let name = format!("/{SHM_PREFIX}{pid}");
        let shm_file_name = format!("{}{}", SHM_PREFIX, pid);
        let object_exists = || {
            std::fs::read_dir("/dev/shm")
                .map(|entries| {
                    entries.flatten().any(|e| e.file_name().to_string_lossy() == shm_file_name)
                })
                .unwrap_or(false)
        };
        // 确保对象存在（先幂等清理残留，再创建）。
        let ensure_object = || {
            let _ = shm::unlink(name.as_str());
            let fd = shm::open(
                name.as_str(),
                shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
                Mode::RUSR | Mode::WUSR,
            )
            .expect("create test shm");
            drop(fd);
        };

        let dir = temp_dir("shm");

        // 步骤 1：detect 检出 shm 残留（重试应对偶发竞争漏检）。
        let mut detected = false;
        for _ in 0..8 {
            ensure_object();
            let items = detect(dir.to_str().unwrap());
            if items.contains(&ResidueItem::ShmObject { pid }) {
                detected = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(detected, "应检出 shm 残留（重试 8 次后）");

        // 步骤 2：clean 清理（重建 + 立刻清理；断言核心 = 处理后对象名不存在）。
        ensure_object();
        let logs = clean(dir.to_str().unwrap(), &[ResidueItem::ShmObject { pid }]);
        assert!(
            logs.iter().any(|l| l.contains(&shm_file_name)),
            "clean 应处理 shm 项（日志含对象名）: {logs:?}"
        );
        assert!(!object_exists(), "clean 后对象名应不存在");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// clean 删除残留端口文件 + 旧版 port/pid 单文件（存在才删）。
    #[test]
    fn clean_removes_port_and_legacy_files() {
        let dir = temp_dir("clean-files");
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", u32::MAX)).unwrap();
        std::fs::write(dir.join("port"), "41419\n").unwrap(); // 旧版 port 单文件
        std::fs::write(dir.join("pid"), "123\n").unwrap(); // 旧版 pid 单文件
        let items = detect(dir.to_str().unwrap());
        let logs = clean(dir.to_str().unwrap(), &items);
        assert!(!logs.is_empty(), "clean 应有日志");
        assert!(!dir.join("ports").join("41419").exists(), "残留端口文件应被删除");
        assert!(!dir.join("port").exists(), "旧版 port 文件应被删除");
        assert!(!dir.join("pid").exists(), "旧版 pid 文件应被删除");
        std::fs::remove_dir_all(&dir).ok();
    }
}