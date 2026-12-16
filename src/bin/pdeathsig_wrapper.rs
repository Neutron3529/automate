// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! pdeathsig_wrapper：设置 prctl PR_SET_PDEATHSIG 然后 exec 目标程序。
//!
//! 主人裁定 2026-12-14：automate 不应该响应 SIGKILL（SIGKILL 无法拦截/转发，
//! 技术限制），只应该转发 SIGKILL 给子进程。SIGKILL 无法转发，所以用
//! prctl PR_SET_PDEATHSIG 让子进程（bwrap）监控 automate（父进程）的死亡：
//! automate（含被 SIGKILL 杀死）死亡时，bwrap 自动收到 SIGTERM 退出，不残留。
//!
//! **用法**：pdeathsig_wrapper <command> [args...]
//! - 先 prctl(PR_SET_PDEATHSIG, SIGTERM)：父进程死亡时本进程收 SIGTERM
//! - 再 exec 目标程序（bwrap ...）：exec 替换当前进程，bwrap 继承 wrapper
//!   的 prctl 设置 + uid/gid（prctl/uid/gid 都是进程级的，exec 保留）
//!
//! automate 的 launcher spawn 本 wrapper（而不是直接 spawn bwrap），wrapper
//! 的 arg 是完整的 bwrap 命令（bwrap + 参数）。
//!
//! **竞态说明**：prctl PR_SET_PDEATHSIG 有一个内核语义——如果父进程在子进程
//! 调用 prctl 之前就死了，prctl 调用会立即返回并触发信号（内核检测父进程已死）。
//! 所以 wrapper 先设置 prctl 再 exec，即使 automate 在 exec 前死亡，bwrap 也能
//! 收到信号（内核兜底竞态）。

use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: pdeathsig_wrapper <command> [args...]");
        std::process::exit(1);
    }

    // 设置 prctl PR_SET_PDEATHSIG = SIGTERM：父进程（automate）死亡时本进程收
    // SIGTERM。exec 后目标程序（bwrap）继承这个 prctl 设置（进程级，exec 保留）。
    // SAFETY: prctl 是 libc 的进程级调用，PR_SET_PDEATHSIG 设置父进程死亡信号。
    unsafe {
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGTERM as libc::c_ulong,
            0,
            0,
            0,
        );
    }

    // exec 目标程序（替换当前进程为 bwrap）。exec 成功不会返回；失败返回 Err。
    let program = &args[0];
    let err = Command::new(program).args(&args[1..]).exec();

    // exec 失败（目标程序不存在 / 权限问题）：报错退出。
    eprintln!("pdeathsig_wrapper: exec {program} failed: {err:?}");
    std::process::exit(1);
}