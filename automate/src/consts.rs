// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! consts.rs —— 必须硬编码的语义常量集中处（见 DESIGN.md 3.7）。
//!
//! 主人裁定：非必要不硬编码，动态数据一律运行时获取（HOME / XDG_RUNTIME_DIR /
//! display 号 / socket 名）。以下属必须硬编码的例外，集中此处方便日后一处改全局生效。

/// 沙箱/游戏配置 HOME（替换真实家目录；gaming 同款 `--bind /me/fakehome /home/neutron`）。
/// 编译时可用 AUTOMATE_FAKEHOME 覆盖，未设置则用默认值。
pub const FAKEHOME: &str = match option_env!("AUTOMATE_FAKEHOME") {
    Some(v) => v,
    None => "/me/fakehome",
};

/// 真实家目录（动态读 HOME 失败时的兜底；仅 fallback 用，见 DESIGN.md 3.7）。
/// 编译时可用 AUTOMATE_REAL_HOME 覆盖，未设置则用默认值。
pub const REAL_HOME: &str = match option_env!("AUTOMATE_REAL_HOME") {
    Some(v) => v,
    None => env!("HOME"),
};

/// 端口/信息落盘根目录（control 模块的 ports/ + info.json 所在目录）。
/// 编译时可用 AUTOMATE_PORT_FILE_DIR 覆盖，未设置则用默认值。
pub const PORT_FILE_DIR: &str = match option_env!("AUTOMATE_PORT_FILE_DIR") {
    Some(v) => v,
    None => "/me/fakehome/automate",
};

/// 默认录制文件路径（基于 PORT_FILE_DIR 派生；const 无法拼接 option_env! 值，故用 fn 转类型）。
pub fn default_rec_path() -> String {
    format!("{}/recording.json", PORT_FILE_DIR)
}

/// 默认截图路径（基于 PORT_FILE_DIR 派生；const 无法拼接 option_env! 值，故用 fn 转类型）。
pub fn default_capture_path() -> String {
    format!("{}/capture.png", PORT_FILE_DIR)
}

/// 沙箱只读挂载映射（launcher.rs 的 bwrap `--ro-bind src dst` 源/目标；格式
/// `src1=>dst1:src2=>dst2`，每段「宿主路径=>沙箱路径」，多个映射用冒号分隔，
/// 经 [parse_ro_bindings] 拆分）。编译时可用 AUTOMATE_READ_ONLY_DIRS 覆盖，
/// 未设置则用默认值。
pub const READ_ONLY_DIRS: &str = match option_env!("AUTOMATE_READ_ONLY_DIRS") {
    Some(v) => v,
    None => "/game=>/me/fakehome/game:/home/neutron/.rustup=>/me/fakehome/.rustup",
};

/// 把 READ_ONLY_DIRS 拆成 (宿主路径, 沙箱路径) 只读映射迭代器（过滤空段；每段按
/// `=>` 拆分，缺 `=>` 的段跳过），供 bwrap 逐个 --ro-bind src dst。
pub fn parse_ro_bindings() -> impl Iterator<Item = (&'static str, &'static str)> {
    READ_ONLY_DIRS
        .split(':')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.split_once("=>"))
}

/// 目标退出后整组 SIGKILL 前的 grace 秒数默认值（debug::exit_grace 引用：
/// feature 关时恒用此值，开时 env 解析失败也用它兜底；跨 feature 生效）。
/// 注：u64 类型无法用 option_env!（&str→u64 需 parse，非 const fn，const 上下文不可调），
/// 故保持硬编码；运行时覆盖走 debug feature 的 AUTOMATE_EXIT_GRACE env（debug.rs 已支持）。
pub const EXIT_GRACE_DEFAULT_SECS: u64 = 3;

/// drain_wake 排空 pipe 读端的缓冲区大小（device.rs 的 Level 模式排空读取；
/// 非协议值，任意选择，64 字节足够一次排空）。主人裁定：存疑点直接提常量，
/// 不必上 option_env!。
pub const DRAIN_WAKE_BUF_SIZE: usize = 64;

/// x11 feature 相关常量集中处（feature gate：--features x11 才编译；
/// 引用方同样需 #[cfg(feature = "x11")] gate）。
#[cfg(feature = "x11")]
pub mod x11 {
    /// bridge X server socket 目录（沙箱可见；X socket 发现机制见 DESIGN.md 8.8）。
    /// 编译时可用 AUTOMATE_X11_SOCKET_DIR 覆盖，未设置则用默认值。
    pub const SOCKET_DIR: &str = match option_env!("AUTOMATE_X11_SOCKET_DIR") {
        Some(v) => v,
        None => "/me/fakehome/automate/x11",
    };

    /// X11 协议标准 socket 目录（x11_relay.rs / x11_bridge_smoke.rs 引用；
    /// x11_bridge.rs 因「只依赖 wayland-*/libc/std」复用边界约束保留本地同名 const，值须与此一致）。
    /// 编译时可用 AUTOMATE_X11_UNIX_DIR 覆盖，未设置则用默认值。
    pub const UNIX_DIR: &str = match option_env!("AUTOMATE_X11_UNIX_DIR") {
        Some(v) => v,
        None => "/tmp/.X11-unix",
    };

    /// x11_relay 的 capture PPM 输出目录（原型工作目录约定；日后可改动态获取）。
    /// x11_relay.rs 是 required-features=["x11"] 的 bin，故放 x11 mod。
    pub const CAPTURE_OUTPUT_DIR: &str = "/me/test";
}
