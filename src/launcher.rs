// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! bwrap 沙箱 launcher（移植自 /me/test/gaming）：subreaper + 孤儿 drain + 进程树回收。
//!
//! Phase 5（migrate-control）改动（DESIGN.md 3.12）：
//! - spawn_target 签名按 §3.12：wayland_display（proxy socket 名）+ xdisplay（bridge
//!   display 号）；返回值仍是 bwrap 主进程 pid（detect
//!   进程树穿透的根）。
//! - 环境变量注入逻辑**委托 env.rs**（inject_gaming_defaults + route_display），本文件
//!   只调用，不自己做 env 注入（A/B 类语义集中在 env.rs，方便日改）。
//! - bwrap 参数（--dev-bind / / + --bind FAKEHOME REAL_HOME + --ro-bind /game /game）
//!   + uid/gid + process_group + stdio inherit + subreaper + 退出回收：全部保留。
//!
//! 与 gaming 的差异：gaming 是独立进程、自己等子进程；automate 的退出回收改由
//! 后台线程 wait + kill(-pgid) 后经 LoopSignal 停主循环。

use std::{
    ffi::OsString,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

use crate::consts::{FAKEHOME, REAL_HOME, parse_read_only_dirs};

use tracing::{info, warn};

use crate::{debug, env};

/// 把 automate 设为孤儿改挂的 subreaper（PR_SET_CHILD_SUBREAPER，Linux >= 3.15）。
/// bwrap 退出后，游戏及其全部后代会被内核改挂到 automate 名下，从而可以被
/// drain_orphaned_descendants 用 waitid 逐个等到退出（gaming 同款注释语义）。
pub fn enable_child_subreaper() -> std::io::Result<()> {
    let res = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    if res != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// bwrap 退出后，阻塞等待所有改挂到 automate 名下的孤儿后代退出。
/// waitid(P_ALL, WEXITED) 是内核态阻塞等待：每 reap 一个就继续等下一个，
/// 直到 ECHILD 为止，全程无 sleep 轮询。
pub fn drain_orphaned_descendants() {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let res = unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED) };
        if res == 0 {
            continue;
        }
        let errno = std::io::Error::last_os_error();
        if errno.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if errno.raw_os_error() != Some(libc::ECHILD) {
            warn!("orphan drain stopped unexpectedly: {errno}");
        }
        break;
    }
}

/// spawn 目标程序：bwrap 沙箱 + gaming 同款挂载/uid/stdio（DESIGN.md 3.12）。
///
/// 参数（§3.12）：
/// - args：完整目标命令行（args[0] = 程序，其余 = 参数）；
/// - loop_signal：主循环信号（子进程退出回收后停主循环）；
/// - wayland_display：proxy seat 的 socket 名（B 类路由，子进程 WAYLAND_DISPLAY）；
/// - xdisplay：bridge X server 的 display 号（B 类路由，子进程 DISPLAY=:N）；
///   bridge 缺失（降级仅 Wayland 路）时传 0，DISPLAY=:0 直连真实 X（X11 路失效，
///   符合 DESIGN.md 5「bridge 起不来则 X11 应用无法走」的降级语义）。
///
/// env 注入委托 env.rs：child_env 返回 env map（A 类 gaming 默认 + B 类强制路由），
/// 经 Command.envs 传给子进程；不 set_var 污染 automate 本体进程 env（主人裁定：
/// 子进程 env 隔离，防时序坑，见 DESIGN.md 3.8）。
///
/// 返回 bwrap 主进程 pid（独立进程组，退出回收 kill(-pid) 整组）。
pub fn spawn_target(
    args: &[OsString],
    loop_signal: calloop::LoopSignal,
    wayland_display: &str,
    xdisplay: u32,
) -> std::io::Result<u32> {
    // 必须在 spawn bwrap 之前启用 subreaper，否则孤儿 drain 退化（gaming 同款警告）。
    if let Err(e) = enable_child_subreaper() {
        warn!("Cannot enable child subreaper, orphan drain degraded: {e}");
    }

    // env 注入委托 env.rs（DESIGN.md 3.8 / 3.12）：A 类 gaming 默认 + B 类双路路由。
    // 主人裁定：子进程 env 隔离——child_env 返回 env map 经 Command.envs 传给子进程，
    // 不 set_var 污染 automate 本体进程 env（防后续时序坑，如 proxy 上游读到被改 env）。
    let child_env_map = env::child_env(args, wayland_display, xdisplay);

    // 调试开关：AUTOMATE_NO_BWRAP=1 跳过沙箱直接起目标（隔离「游戏被 bwrap
    // 挂载/uid 搞坏」这类问题）；默认走 bwrap 沙箱。feature gate 隔离：
    // --features debug 时生效，默认（release）恒 false（debug.rs）。
    let no_sandbox = debug::no_bwrap();
    let mut cmd = if no_sandbox {
        let mut c = Command::new(&args[0]);
        c.args(&args[1..]);
        c
    } else {
        // pdeathsig_wrapper 设置 prctl PR_SET_PDEATHSIG = SIGTERM（automate 死亡
        // 时 bwrap 收 SIGTERM 退出，解决 SIGKILL 无法转发导致的残留），然后 exec
        // bwrap（继承 prctl + uid/gid，进程级设置 exec 保留）。主人裁定 2026-12-14。
        // wrapper 在 automate exe 同目录（target/release/pdeathsig_wrapper），用
        // current_exe() 的父目录拼完整路径（相对命令名不在 PATH 会 spawn 失败）。
        let wrapper_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("pdeathsig_wrapper")))
            .unwrap_or_else(|| std::path::PathBuf::from("pdeathsig_wrapper"));
        let mut c = Command::new(&wrapper_path);
        c.arg("bwrap");
        c.args(["--dev-bind", "/", "/"])
            .args(["--bind", FAKEHOME, REAL_HOME]);
        for dir in parse_read_only_dirs() {
            c.args(["--ro-bind", dir, dir]);
        }
        c.args(args);
        // uid/gid 设置在 wrapper 上，wrapper exec bwrap 后继承（exec 保留 uid/gid）。
        c.uid(unsafe { libc::getuid() })
            .gid(unsafe { libc::getgid() });
        c
    };
    // 子进程 env 隔离（主人裁定）：env map 经 Command.envs 传给子进程，不污染本体 env。
    cmd.envs(child_env_map);
    // 独立进程组：automate 退出时可以 kill(-pgid) 整组回收游戏链
    // （主人反馈：关窗口后游戏本体不退出）。
    cmd.process_group(0);
    let child = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pid = child.id();
    if no_sandbox {
        info!("spawned target WITHOUT bwrap (debug): {:?} (pid {pid})", args);
    } else {
        info!("spawned target via bwrap: {:?} (pid {pid})", args);
    }

    let signal = loop_signal.clone();
    let mut child = child;
    let args = args.to_vec();
    std::thread::spawn(move || {
        let status = child.wait();
        // 退出回收（主人反馈：游戏退出后 automate 不退出）：bwrap 退出后给
        // 游戏链一个 grace（默认 3s，AUTOMATE_EXIT_GRACE）收尾，然后整组
        // SIGKILL（独立进程组）兜住 srt supervisor/wineserver 这类不死 daemon，
        // 最后停事件循环。不再阻塞等孤儿（drain 会永远等下去）。
        // feature gate 隔离：--features debug 时生效，默认（release）恒 3（debug.rs）。
        let grace: u64 = debug::exit_grace();
        std::thread::sleep(std::time::Duration::from_secs(grace));
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
        info!("target {:?} finished with {:?}", args, status);
        // 停主循环：calloop LoopSignal::stop() 只设 AtomicBool 标志（run 下次完成
        // 等待后才检查），proxy 主循环无 source、run(None) 无超时一直阻塞在 epoll_wait，
        // 标志没人检查 -> 必须再 wakeup() 发 dummy event 唤醒 wait，run 才能返回
        // （见 calloop 0.14 LoopSignal::{stop,wakeup} 注释；旧 smithay 编排有大量
        // source 频繁唤醒顺便检查标志，故当时 stop() 单独够用）。
        signal.stop();
        signal.wakeup();
    });
    Ok(pid)
}
