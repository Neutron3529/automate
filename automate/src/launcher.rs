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
//! - 环境变量注入逻辑**委托 env.rs**（child_env 返回 map），本文件只调用：
//!   bwrap 分支构造 envp = 父 env + map 覆盖（原 Command.envs 语义），no_sandbox
//!   分支经 Command.envs；A/B 类语义集中在 env.rs，方便日改。
//! - bwrap 参数（--dev-bind / / + --bind FAKEHOME REAL_HOME + --ro-bind src dst 映射）
//!   + uid/gid + process_group + stdio inherit + subreaper + 退出回收：全部保留。
//! - pdeathsig 内联（主人问题 1，2026-12-21）：不再 spawn pdeathsig_wrapper 中间
//!   进程，直接 fork 子进程内 prctl(PR_SET_PDEATHSIG, SIGTERM) 后 execve bwrap
//!   （见 fork_spawn_bwrap）。bwrap 子进程承载目标程序所必需，但不再是「额外的
//!   wrapper 进程」；机制内聚在本文件。
//!
//! 与 gaming 的差异：gaming 是独立进程、自己等子进程；automate 的退出回收改由
//! 后台线程 wait + kill(-pgid) 后经 LoopSignal 停主循环。

use std::{
    ffi::{CString, OsString},
    os::unix::{
        ffi::OsStrExt,
        process::{CommandExt, ExitStatusExt},
    },
    process::{Command, Stdio},
};

use crate::consts::{FAKEHOME, REAL_HOME, parse_ro_bindings};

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
/// env 注入委托 env.rs：child_env 返回 env map，bwrap 分支构造 envp = 父 env +
/// map 覆盖（原 Command.envs 语义），no_sandbox 分支经 Command.envs 传给子进程；
/// 不 set_var 污染 automate 本体进程 env（主人裁定：子进程 env 隔离，防时序坑，
/// 见 DESIGN.md 3.8）。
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
    // 主人裁定：子进程 env 隔离——child_env 返回 env map 传给子进程，不 set_var
    // 污染 automate 本体进程 env（防后续时序坑，如 proxy 上游读到被改 env）。
    let child_env_map = env::child_env(args, wayland_display, xdisplay);

    // 调试开关：AUTOMATE_NO_BWRAP=1 跳过沙箱直接起目标（隔离「游戏被 bwrap
    // 挂载/uid 搞坏」这类问题）；默认走 bwrap 沙箱。feature gate 隔离：
    // --features debug 时生效，默认（release）恒 false（debug.rs）。
    let no_sandbox = debug::no_bwrap();

    let pid = if no_sandbox {
        // debug 隔离路：直接 Command spawn 目标（无 bwrap、无 pdeathsig 内联——
        // 目标自生自灭，不纳入退出回收链）。
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]);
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
        // Child 对象不再使用（std Child drop 不 kill 进程，见 std 文档），
        // 进程由下方 wait 线程统一 waitpid 回收。
        std::mem::forget(child);
        info!("spawned target WITHOUT bwrap (debug): {:?} (pid {pid})", args);
        pid
    } else {
        // pdeathsig 内联（主人问题 1）：fork 子进程内 prctl(PR_SET_PDEATHSIG,
        // SIGTERM) 后 execve bwrap（替代 pdeathsig_wrapper 中间进程）。fork 返回
        // 的子进程 pid 即 bwrap 主进程 pid（execve 后 pid 不变）。
        let pid = fork_spawn_bwrap(args, &child_env_map)?;
        info!("spawned target via bwrap: {:?} (pid {pid})", args);
        pid
    };

    let signal = loop_signal.clone();
    let args = args.to_vec();
    std::thread::spawn(move || {
        // 阻塞等目标进程退出（原 std Child::wait 的等价：waitpid 指定 pid）。
        // ECHILD = 已被其它路径回收（subreaper drain 抢收），按已退出处理。
        let mut raw_status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(pid as libc::pid_t, &mut raw_status, 0) };
        let status: std::io::Result<std::process::ExitStatus> = if res == 0 {
            // wait status → ExitStatus（仅日志用；from_raw 要求 status 来自
            // waitpid/wait 的原始值）。
            Ok(ExitStatusExt::from_raw(raw_status))
        } else {
            Err(std::io::Error::last_os_error())
        };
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

/// fork + exec bwrap（pdeathsig 内联版，替代 pdeathsig_wrapper 中间进程）：
/// 返回 bwrap 主进程 pid（= fork 返回的子进程 pid，execve 后 pid 不变）。
/// 等价原「spawn pdeathsig_wrapper → wrapper exec bwrap」链路，少一个中间进程。
///
/// 实现要点（对照 std Command 语义，逐条复刻）：
/// - prctl(PR_SET_PDEATHSIG, SIGTERM)：原 pdeathsig_wrapper 的职责；
/// - setpgid(0,0)：原 Command::process_group(0)；
/// - setgid/setuid：原 Command::gid/uid；
/// - envp = 父 env + map 覆盖：原 Command::envs（同名覆盖、其余继承）；
/// - execve bwrap：原 wrapper 的 Command::exec（execvp 语义）——但 execvp 不接收
///   自定义 envp（用进程 environ，map 覆盖会丢），故用 execve + fork 前解析的
///   bwrap 绝对路径（resolve_bwrap_path）。
///
/// fork 后子进程只能调用 async-signal-safe 函数（prctl/setpgid/setgid/setuid/
/// execve/_exit/write 均是；getuid 等不是，故 uid/gid fork 前取好传入；分配器
/// 不保证安全，故 argv/envp 指针数组 fork 前构造，子进程内只读不分配）。
fn fork_spawn_bwrap(
    args: &[OsString],
    child_env_map: &[(OsString, OsString)],
) -> std::io::Result<u32> {
    // bwrap 绝对路径（execve 需要绝对路径；原 wrapper 的 Command::exec 用
    // execvp 搜索 PATH，fork 版自定义 envp 只能 execve，故 fork 前在父进程
    // 里解析 PATH 找 bwrap）。
    let bwrap_path = resolve_bwrap_path()?;

    // argv = bwrap + 挂载参数 + 目标命令行（原 wrapper arg 布局：bwrap
    // --dev-bind / / --bind FAKEHOME REAL_HOME [--ro-bind src dst]* + args）。
    // argv[0] 保持 "bwrap"（程序名，与原 execvp 行为一致；execve 的 path 参数
    // 才是实际执行路径）。
    let mut c_argv: Vec<CString> = Vec::with_capacity(args.len() + 8);
    c_argv.push(CString::new("bwrap").expect("bwrap name"));
    c_argv.push(CString::new("--dev-bind").expect("--dev-bind"));
    c_argv.push(CString::new("/").expect("/"));
    c_argv.push(CString::new("/").expect("/"));
    c_argv.push(CString::new("--bind").expect("--bind"));
    c_argv.push(CString::new(FAKEHOME).expect("FAKEHOME"));
    c_argv.push(CString::new(REAL_HOME).expect("REAL_HOME"));
    for (src, dst) in parse_ro_bindings() {
        c_argv.push(CString::new("--ro-bind").expect("--ro-bind"));
        c_argv.push(CString::new(src).expect("src"));
        c_argv.push(CString::new(dst).expect("dst"));
    }
    for a in args {
        c_argv.push(CString::new(a.as_bytes()).expect("arg contains NUL"));
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    // envp = 父进程 env + map 覆盖（原 Command.envs 语义：同名覆盖、其余继承）。
    let mut c_env: Vec<CString> = Vec::new();
    for (k, v) in std::env::vars_os() {
        c_env.push(env_pair(k.as_bytes(), v.as_bytes()));
    }
    for (k, v) in child_env_map {
        let kv = env_pair(k.as_bytes(), v.as_bytes());
        match c_env.iter().position(|c| c.as_bytes() == kv.as_bytes()) {
            Some(i) => c_env[i] = kv, // 同名覆盖
            None => c_env.push(kv),
        }
    }
    let mut envp_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|c| c.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    // uid/gid fork 前取好（getuid/getgid 非 async-signal-safe，子进程内不能调）。
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    // fork：父进程返回子进程 pid；子进程（pid == 0）进入 async-signal-safe 路径。
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if pid == 0 {
        // 子进程：prctl → setpgid → setgid/setuid → execve（成功不返回，
        // 失败 fork_child_abort 退出，exit 1 由父进程 wait 线程可见）。
        unsafe {
            fork_child_exec(bwrap_path.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr(), uid, gid)
        };
    }
    Ok(pid as u32)
}

/// 解析 bwrap 的绝对路径（execve 需要绝对路径；原 wrapper 用 execvp 搜索 PATH，
/// fork 版自定义 envp 只能 execve，故 fork 前在父进程里解析 PATH）。找不到返回
/// NotFound 错误（spawn_target 报错传播，与 wrapper spawn 失败语义一致）。
fn resolve_bwrap_path() -> std::io::Result<CString> {
    let path_var = std::env::var_os("PATH");
    for dir in std::env::split_paths(&path_var.unwrap_or_default()) {
        let candidate = dir.join("bwrap");
        if candidate.is_file() {
            return CString::new(candidate.as_os_str().as_bytes())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e));
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "bwrap not found in PATH",
    ))
}

/// fork 子进程内执行（替代 pdeathsig_wrapper）：prctl(PR_SET_PDEATHSIG) →
/// setpgid(0,0) → setgid → setuid → execve。全部 async-signal-safe（不调用
/// 分配器/std 函数）；argv/envp 指针数组必须 fork 前构造（子进程只读）。
///
/// 参数：
/// - path：bwrap 绝对路径（execve 执行目标，fork 前 resolve_bwrap_path 解析）；
/// - argv / envp：null 结尾的 C 字符串指针数组（fork 前构造）；
/// - uid / gid：目标 uid/gid（fork 前取好；getuid 非 async-signal-safe）。
///
/// 返回 `!`：execve 成功时进程被替换（不返回），失败路径 fork_child_abort 退出。
unsafe fn fork_child_exec(
    path: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> ! {
    // SAFETY: fork 子进程内只执行 async-signal-safe 操作（prctl/setpgid/
    // setgid/setuid/execve/fork_child_abort），argv/envp 指针数组 fork 前构造、
    // 子进程只读；uid/gid 由调用方 fork 前取好传入。
    unsafe {
        // 1. prctl PR_SET_PDEATHSIG = SIGTERM：父进程（automate）死亡（含 SIGKILL，
        //    无法拦截/转发）时 bwrap 收 SIGTERM 退出，不残留（主人裁定 2026-12-14）。
        //    内核兜底竞态：prctl 时父进程已死会立即触发信号，bwrap 仍能收到。
        //    设置进程级、exec 后保留，bwrap 继承。失败不致命（继续 exec，与
        //    pdeathsig_wrapper 行为一致）。
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGTERM as libc::c_ulong,
            0,
            0,
            0,
        );

        // 2. 独立进程组（原 Command::process_group(0) 语义：setpgid(0, 0) 把自己
        //    设为组长）。automate 退出时 kill(-pgid) 整组回收游戏链
        //    （主人反馈：关窗口后游戏本体不退出）。失败即退出（等价 spawn 失败）。
        if libc::setpgid(0, 0) != 0 {
            fork_child_abort("setpgid");
        }

        // 3. uid/gid（原 Command::gid/uid 语义：setgid/setuid；gid 先于 uid——改
        //    uid 后无法再改 gid）。失败即退出（等价 spawn 失败语义）。
        if libc::setgid(gid) != 0 {
            fork_child_abort("setgid");
        }
        if libc::setuid(uid) != 0 {
            fork_child_abort("setuid");
        }

        // 4. execve bwrap（绝对路径 + argv + envp；原 wrapper 用 Command::exec =
        //    execvp 搜索 PATH，但 execvp 不接收自定义 envp——用进程 environ，
        //    map 覆盖会丢，故 execve + fork 前解析的绝对路径）。exec 成功不返回
        //    （bwrap 替换子进程，pid 不变）；失败（目标不存在/权限）报错退出。
        libc::execve(path, argv, envp);
        fork_child_abort("execve");
    }
}

/// fork 子进程错误路径：写错误信息到 stderr（含 errno），然后 _exit(1)。
/// 不调用分配器/std 函数（fork 后多线程进程内只能 async-signal-safe 操作），
/// 错误信息在栈上拼装，数字手动转十进制。
unsafe fn fork_child_abort(what: &str) -> ! {
    // SAFETY: 读 errno（TLS，async-signal-safe）+ 栈上拼错误信息 + write/_exit
    //（均为 async-signal-safe）；不调用分配器/std 函数。
    unsafe {
        let errno = *libc::__errno_location();
        // 栈缓冲拼 "automate: <what> failed (errno <N>)\n"（容量 128 足够）。
        let mut buf = [0u8; 128];
        let mut n = 0usize;
        put_str(&mut buf, &mut n, b"automate: ");
        put_str(&mut buf, &mut n, what.as_bytes());
        put_str(&mut buf, &mut n, b" failed (errno ");
        put_u32(&mut buf, &mut n, errno as u32);
        put_str(&mut buf, &mut n, b")\n");
        libc::write(
            libc::STDERR_FILENO,
            buf.as_ptr() as *const libc::c_void,
            n,
        );
        libc::_exit(1);
    }
}

/// 向栈缓冲追加字节（截断不越界；纯内存操作，无函数调用，async-signal-safe）。
fn put_str(buf: &mut [u8], n: &mut usize, s: &[u8]) {
    for &b in s {
        if *n < buf.len() {
            buf[*n] = b;
            *n += 1;
        }
    }
}

/// 向栈缓冲追加无符号数十进制表示（纯内存操作，无分配，async-signal-safe）。
fn put_u32(buf: &mut [u8], n: &mut usize, v: u32) {
    if v == 0 {
        put_str(buf, n, b"0");
        return;
    }
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    let mut v = v;
    while v > 0 {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    put_str(buf, n, &digits[i..]);
}

/// 拼 "key=value" C 字符串（envp 用；参数来自父进程 env / env map，均不含 NUL，
/// expect 兜底）。
fn env_pair(k: &[u8], v: &[u8]) -> CString {
    let mut buf = k.to_vec();
    buf.push(b'=');
    buf.extend_from_slice(v);
    CString::new(buf).expect("env contains NUL")
}
