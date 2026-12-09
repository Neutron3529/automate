//! env.rs —— 环境变量注入策略（见 DESIGN.md 3.8）。
//!
//! 主人裁定：非必要不修改；A/B 两类严格区分；单独成文件方便日后编辑。
//! - A 类（`env_if_unset`）：默认注入，外部已定义则不覆盖（gaming `env()` 同款语义）。
//! - B 类（`env_force`）：强制路由，必须覆盖原值（proxy 路由必需）。
//! - `LIBGL_ALWAYS_SOFTWARE` 完全不碰：需要者执行程序前自行 export（主人裁定）。

use std::env::{set_var, var};
use std::ffi::OsString;

use crate::consts::FAKEHOME;

/// A 类：只补缺省值（gaming 的 `env()` 语义）：外部已显式设置的不覆盖。
fn env_if_unset(key: &str, value: &str) {
    if var(key).is_err() {
        // Safety: spawn 子进程前的单线程初始化阶段。
        unsafe { set_var(key, value) };
    }
}

/// B 类：必须覆盖原值（否则应用连到真实 KWin 绕过 proxy）。
fn env_force(key: &str, value: &str) {
    // Safety: spawn 子进程前的单线程初始化阶段。
    unsafe { set_var(key, value) };
}

/// A 类：gaming 基础环境变量（参考 gaming/src/main.rs 清单，已定义不覆盖）。
///
/// `gaming_env=false`（默认 plain env，主人实测 gaming env 套会让 PvZ 起不来/没声音）
/// 时跳过整个 A 类注入。
pub fn inject_gaming_defaults(args: &[OsString], gaming_env: bool) {
    if !gaming_env {
        tracing::info!("gaming env skipped (plain env default; gaming_env=true 注入 A 类)");
        return;
    }
    tracing::debug!("inject gaming A-class env, target {:?}", args.first());
    // GPU 决策 = NVIDIA（M0 实锤 EGL 落 RTX 5090）：PRIME offload 三件套。
    env_if_unset("__NV_PRIME_RENDER_OFFLOAD", "1");
    env_if_unset("__VK_LAYER_NV_optimus", "NVIDIA_only");
    env_if_unset("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
    // proton/wine + DXVK 调优（gaming 同款清单）。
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

/// B 类：强制路由（双路全开，WAYLAND_DISPLAY + DISPLAY 都设，见 DESIGN.md 7.1）。
///
/// 这些变量必须覆盖原值，否则应用继承主人桌面 env（wayland-1 / :0）直连真实 KWin 绕过 proxy。
pub fn route_display(wayland_display: &str, xdisplay: u32, args: &[OsString]) {
    env_force("WAYLAND_DISPLAY", wayland_display);
    env_force("DISPLAY", &format!(":{xdisplay}"));
    env_force("HOME", FAKEHOME);
    // DOTNET_ROOT：gaming 同款条件（仅当 args 命中 wine/proton），B 类强制。
    if args.iter().any(|a| {
        let s = a.to_string_lossy();
        s.contains("wine") || s.contains("proton")
    }) {
        env_force("DOTNET_ROOT", "C:\\Program Files\\dotnet");
    }
}
