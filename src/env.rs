// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! env.rs —— 环境变量注入策略（见 DESIGN.md 3.8）。
//!
//! 主人裁定：非必要不修改；A/B 两类严格区分；单独成文件方便日后编辑。
//! **子进程 env 隔离（主人裁定）**：一切要传给子进程（内部窗口）的 env 都直接改在
//! 子进程里（Command.envs 传 map），**不污染 automate 本体进程 env**（不用 set_var）。
//! 本体 env 保持原始（wayland-1 / :0），防止后续修改代码时忘了这个坑出现时序问题
//! （如 proxy 上游 KWin 连接读到被改的 env 把内容转发给自己）。
//! - A 类（gaming 默认）：本体已定义则子进程继承用户值（map 不含该 key）；
//!   本体未定义则 map 填默认值（等价旧 env_if_unset 语义，经继承 + map 覆盖实现）。
//! - B 类（强制路由）：map 强制覆盖原值（proxy 路由必需）。
//! - `LIBGL_ALWAYS_SOFTWARE` 完全不碰：需要者执行程序前自行 export（主人裁定）。

use std::env::var;
use std::ffi::OsString;

use crate::consts::FAKEHOME;

/// wine/proton 程序名匹配串（DOTNET_ROOT 强制路由触发条件，gaming 同款）。
const WINE_PROTON_MARKERS: [&str; 2] = ["wine", "proton"];

/// Windows dotnet 安装路径（DOTNET_ROOT 强制覆盖值，gaming 同款条件路由）。
const DOTNET_ROOT_WINDOWS: &str = "C:\\Program Files\\dotnet";

/// A 类 gaming 默认清单（参考 gaming/src/main.rs 清单）。
const GAMING_DEFAULTS: &[(&str, &str)] = &[
    // GPU 决策 = NVIDIA（M0 实锤 EGL 落 RTX 5090）：PRIME offload 三件套。
    ("__NV_PRIME_RENDER_OFFLOAD", "1"),
    ("__VK_LAYER_NV_optimus", "NVIDIA_only"),
    ("__GLX_VENDOR_LIBRARY_NAME", "nvidia"),
    // proton/wine + DXVK 调优（gaming 同款清单）。
    // PROTON_ENABLE_WAYLAND=1（主人裁定 2026-12-11 加回）：让 proton/wine 走
    // Wayland 路（不依赖 Xwayland bridge）。1667166（12-10）曾移除——当时是
    // 旧架构（wayland-backend），proton wayland 路对 PvZ 崩溃（黑屏+连接 ~10s
    // 死）；自写重写（8f3819c+）后新架构重新启用，配合屏蔽 x11 走纯 wayland 路
    // （避免 Xwayland bridge 全屏黑屏 + X11 路录制/注入缺失）。
    ("PROTON_ENABLE_WAYLAND", "1"),
    ("WINEDLLOVERRIDES", "winhttp,version=n,b"),
    ("DXVK_FRAME_RATE", "60"),
    ("PROTON_ENABLE_NVAPI", "1"),
    ("PROTON_USE_STEAM_LINUX_RUNTIME", "0"),
    ("DXVK_HUD", "fps,opacity=0.04,scale=3"),
    ("DXVK_HDR", "1"),
    ("PROTON_ENABLE_HDR", "1"),
    ("PROTON_USE_WOW64", "1"),
    ("PROTON_USE_NTSYNC", "1"),
    ("PROTON_NO_WM_DECORATION", "1"),
];

/// 子进程 env map（A 类 gaming 默认 + B 类强制路由），经 Command.envs 传给子进程，
/// **不 set_var 本体进程 env**（主人裁定：子进程 env 隔离，防时序坑）。
///
/// A 类：本体已定义（用户显式设置）则 map 不含该 key、子进程继承本体用户值；
/// 本体未定义则 map 填默认值（等价旧 env_if_unset 语义）。
/// B 类：map 强制覆盖原值，否则应用继承主人桌面 env（wayland-1 / :0）直连真实 KWin 绕过 proxy。
pub fn child_env(
    args: &[OsString],
    wayland_display: &str,
    xdisplay: u32,
) -> Vec<(OsString, OsString)> {
    let mut map: Vec<(OsString, OsString)> = Vec::new();
    tracing::debug!("child_env: gaming A 类默认 + B 类路由，target {:?}", args.first());
    // A 类：本体未定义才填默认；本体已定义跳过（子进程继承用户值）。
    for (key, value) in GAMING_DEFAULTS {
        if var(key).is_err() {
            map.push((OsString::from(*key), OsString::from(*value)));
        }
    }
    // B 类：强制路由（覆盖继承值）。
    map.push((
        OsString::from("WAYLAND_DISPLAY"),
        OsString::from(wayland_display),
    ));
    map.push((
        OsString::from("DISPLAY"),
        OsString::from(format!(":{xdisplay}")),
    ));
    map.push((OsString::from("HOME"), OsString::from(FAKEHOME)));
    // DOTNET_ROOT：gaming 同款条件（仅当 args 命中 wine/proton），B 类强制。
    if args.iter().any(|a| {
        let name = a.to_string_lossy();
        WINE_PROTON_MARKERS.iter().any(|m| name.contains(m))
    }) {
        map.push((
            OsString::from("DOTNET_ROOT"),
            OsString::from(DOTNET_ROOT_WINDOWS),
        ));
    }
    map
}
