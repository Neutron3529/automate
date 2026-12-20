// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! automate lib：proxy 架构模块（M6 proxy 重构，见 DESIGN.md）。
//!
//! Phase 5（migrate-control）：main.rs 已从 smithay 嵌套 compositor 编排切到
//! proxy 编排（AutomateSeat/launch/控制平面）。本 lib 暴露集成层全模块：
//! - proxy（Phase 2 MITM 代理核心）/ recording（Phase 3 结构化录制）/
//!   detect（Phase 4 transport 观测）/ consts / env；
//! - launcher（bwrap spawn，env 委托 env.rs）/ control（TCP 控制平面 + clicker DSL
//!   + rec 指令，注入后端 ControlledApp）/ seat（集成层编排，DESIGN.md 3.6）。
//!
//! smithay 嵌套 compositor 模块（state/winit/handlers/grabs/input/record）已移除
//! （smithay 分支保留作回退保险）；旧 record.rs（M/B-K 格式）由 recording.rs 接管。
//!
//! 验证工具（`tools/proxy_smoke/` 等独立 crate，主人问题 2 迁出 src/bin/）用本 lib 独立验证各机制。

pub mod consts;
// debug env 统一访问入口（feature gate 隔离，见 DESIGN.md 8.9；默认关时对应
// 读取代码不编译进二进制）。
pub mod debug;
pub mod env;
// Phase 2 proxy-core：应用级 MITM Wayland 代理（DESIGN.md 2/3，独立于编排后端）。
pub mod proxy;

// Phase 3：结构化录制/回放（DESIGN.md 3.10，M6 proxy 重构核心交付物）。
pub mod recording;

// Phase 4：transport 动态观测（DESIGN.md 3.9，双路全开 + 运行后观测 + 延迟
// 再确认 + 不对称清理）。集成层模块，可引用 proxy / consts。
pub mod detect;

// Phase 5（migrate-control）集成层：
// launcher（bwrap spawn，DESIGN.md 3.12，env 委托 env.rs）。
pub mod launcher;
// control（TCP 控制平面 + clicker DSL + rec 指令，DESIGN.md 3.11，注入后端
// ControlledApp）。
pub mod control;
// seat（集成层编排，DESIGN.md 3.6 / 7.1：proxy + bridge + launcher + detect +
// recording 集成为 launch 编排链）。
pub mod seat;
