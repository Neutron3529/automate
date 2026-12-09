//! bwrap 沙箱 launcher（移植自 /me/test/gaming）：subreaper + 孤儿 drain + 自动化 env。
//!
//! 与 gaming 的差异：gaming 是独立进程、自己等子进程；automate 的事件循环在
//! calloop 里跑，子进程退出改由后台线程 wait + drain 后通过 LoopSignal 停循环。
//!
//! env 语义沿用 gaming：只补缺省（env_if_unset），HOME 强制 /me/fakehome
//! （游戏配置落在 fakehome，不污染真实家目录）。

use std::{
    env::{set_var, var},
    ffi::OsString,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

use tracing::{info, warn};

/// 只补缺省值（gaming 的 env() 语义）：外部已显式设置的不覆盖。
fn env_if_unset(key: &str, value: &str) {
    if var(key).is_err() {
        // Safety: spawn 子进程前的单线程初始化阶段。
        unsafe { set_var(key, value) };
    }
}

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

/// 自动化环境变量（gaming 同款）：proton/wine 走 Wayland + DXVK 参数。
fn setup_env(args: &[OsString]) {
    // 默认 plain env（主人实测：gaming env 套会让 PvZ 直接起不来/没声音）。
    // AUTOMATE_GAMING_ENV=1 opt-in 恢复 gaming 套；AUTOMATE_PLAIN_ENV=1 旧开关
    // 兼容保留（显式 plain）。
    if std::env::var_os("AUTOMATE_GAMING_ENV").is_none() {
        info!("gaming env skipped by default (AUTOMATE_GAMING_ENV=1 to opt in)");
        return;
    }
    if std::env::var_os("AUTOMATE_PLAIN_ENV").is_some() {
        info!("setup_env skipped (AUTOMATE_PLAIN_ENV)");
        return;
    }
    if args.first().map(|a| a.to_string_lossy()).map(|a| a.contains("wine") || a.contains("proton")).unwrap_or(false) {
        // 取消 dotnet_root 的不恰当定义（gaming 同款）。
        unsafe { set_var("DOTNET_ROOT", "C:\\Program Files\\dotnet") };
    }
    // GPU 决策 = NVIDIA（M0 实锤 EGL 落在 RTX 5090）：PRIME offload 环境变量。
    env_if_unset("__NV_PRIME_RENDER_OFFLOAD", "1");
    env_if_unset("__VK_LAYER_NV_optimus", "NVIDIA_only");
    env_if_unset("__GLX_VENDOR_LIBRARY_NAME", "nvidia");

    unsafe { set_var("HOME", "/me/fakehome") }; // gaming 同款：强制 fakehome。
    env_if_unset("PROTON_ENABLE_WAYLAND", "1");
    env_if_unset("WINEDLLOVERRIDES", "winhttp,version=n,b");
    env_if_unset("DXVK_FRAME_RATE", "60");
    env_if_unset("PROTON_ENABLE_NVAPI", "1");
    env_if_unset("PROTON_USE_STEAM_LINUX_RUNTIME", "0");
    env_if_unset("DXVK_HUD", "fps,opacity=0.04,scale=3");
    env_if_unset("DXVK_HDR", "1");
    env_if_unset("PROTON_ENABLE_HDR", "1");
    env_if_unset("PROTON_USE_WOW64", "1");
    env_if_unset("PROTON_USE_NTSYNC", "1");
    env_if_unset("PROTON_NO_WM_DECORATION", "1");
}

/// spawn 目标程序：bwrap 沙箱 + gaming 同款挂载/uid/stdio。
/// 子进程退出后由后台线程 drain 孤儿并停事件循环。返回子进程 pid。
pub fn spawn_target(
    args: &[OsString],
    loop_signal: smithay::reexports::calloop::LoopSignal,
    wayland_display: &OsString,
    xdisplay: Option<u32>,
) -> std::io::Result<u32> {
    // 必须在 spawn bwrap 之前启用 subreaper，否则孤儿 drain 退化（gaming 同款警告）。
    if let Err(e) = enable_child_subreaper() {
        warn!("Cannot enable child subreaper, orphan drain degraded: {e}");
    }
    setup_env(args);

    // 调试开关：AUTOMATE_NO_BWRAP=1 跳过沙箱直接起目标（隔离「游戏被 bwrap
    // 挂载/uid 搞坏」这类问题）；默认走 bwrap 沙箱。
    let no_sandbox = std::env::var_os("AUTOMATE_NO_BWRAP").is_some();
    let mut cmd = if no_sandbox {
        let mut c = Command::new(&args[0]);
        c.args(&args[1..]);
        c
    } else {
        let mut c = Command::new("bwrap");
        c.args(["--dev-bind", "/", "/"])
            .args(["--bind", "/me/fakehome", "/home/neutron"])
            .args(["--ro-bind", "/game", "/game"])
            .args(args)
            .uid(unsafe { libc::getuid() })
            .gid(unsafe { libc::getgid() });
        c
    };
    // 独立进程组：automate 退出时可以 kill(-pgid) 整组回收游戏链
    // （主人反馈：关窗口后游戏本体不退出）。
    cmd.process_group(0);
    // 环境路由（核心嵌套修复）：子进程的 WAYLAND_DISPLAY/DISPLAY 必须指向我们的
    // compositor，否则继承主人的桌面 env（wayland-1/:0）→ 游戏直连 KWin 飘在
    // 粉窗背后（「灰屏」根因之一）。X11 游戏走我们的 xwayland（DISPLAY=:N）。
    cmd.env("WAYLAND_DISPLAY", wayland_display);
    if let Some(n) = xdisplay {
        cmd.env("DISPLAY", format!(":{n}"));
    }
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
        let grace: u64 = std::env::var("AUTOMATE_EXIT_GRACE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        std::thread::sleep(std::time::Duration::from_secs(grace));
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
        info!("target {:?} finished with {:?}", args, status);
        signal.stop();
    });
    Ok(pid)
}