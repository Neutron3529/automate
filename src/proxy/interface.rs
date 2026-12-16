// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! interface.rs —— wayland 接口定义表 + 查找。
//!
//! 定义表由 build.rs 从**宿主机 wayland xml** 生成（OUT_DIR/wayland_interfaces.rs，
//! 主人裁定 2026-12-11：自实现 wayland 支持，防供应链攻击 + 少依赖）。本模块
//! include! 它并提供按名字 / opcode 的查找函数，供 proxy 转发时解析消息 args、
//! 识别 object/new_id/fd 字段、创建孪生对象使用。
//!
//! include! 置于模块顶部：生成文件无内部属性，`#![allow(dead_code)]` 在模块
//! 顶部声明（生成表里部分接口/枚举本 crate 未引用，避免 dead_code 噪音）。

#![allow(dead_code)]

include!(concat!(env!("OUT_DIR"), "/wayland_interfaces.rs"));

/// 按 wire 名查找接口定义（KWin global 名 / app bind 的 interface 名）。
pub fn by_name(name: &str) -> Option<&'static InterfaceDef> {
    ALL_INTERFACES.iter().find(|i| i.name == name)
}

/// 按接口 + opcode 查找 request 定义。
pub fn request_def(iface: &InterfaceDef, opcode: u32) -> Option<&'static MemberDef> {
    iface.requests.iter().find(|r| r.opcode == opcode)
}

/// 按接口 + opcode 查找 event 定义。
pub fn event_def(iface: &InterfaceDef, opcode: u32) -> Option<&'static MemberDef> {
    iface.events.iter().find(|e| e.opcode == opcode)
}

/// 取 object / new_id 参数的子接口名（ArgType::Object/NewId 的 &str）。
pub fn arg_child(arg: &ArgType) -> Option<&'static str> {
    match arg {
        ArgType::Object(child) | ArgType::NewId(child) => {
            if child.is_empty() {
                None
            } else {
                Some(child)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_interfaces_present() {
        for name in [
            "wl_display",
            "wl_registry",
            "wl_compositor",
            "wl_surface",
            "wl_shm",
            "wl_seat",
            "wl_callback",
            "wl_region",
            "wl_buffer",
        ] {
            assert!(by_name(name).is_some(), "missing core interface {name}");
        }
    }

    #[test]
    fn xdg_shell_v7_event_order() {
        let toplevel = by_name("xdg_toplevel").expect("xdg_toplevel");
        // v7 事件表：configure(0) / close(1) / configure_bounds(2) / wm_capabilities(3)
        let names: Vec<_> = toplevel.events.iter().map(|e| e.name).collect();
        assert_eq!(
            names,
            vec!["configure", "close", "configure_bounds", "wm_capabilities"],
            "xdg_toplevel event order drifted from xdg-shell v7"
        );
    }

    #[test]
    fn dmabuf_feedback_v6_events() {
        let fb = by_name("zwp_linux_dmabuf_feedback_v1").expect("feedback");
        let names: Vec<_> = fb.events.iter().map(|e| e.name).collect();
        assert!(names.contains(&"format_table"), "missing format_table: {names:?}");
        assert!(names.contains(&"tranche_done"), "missing tranche_done: {names:?}");
    }

    #[test]
    fn sync_request_has_new_id_callback() {
        let display = by_name("wl_display").expect("wl_display");
        let sync = request_def(display, 0).expect("sync");
        assert_eq!(sync.name, "sync");
        assert!(matches!(sync.args[0], ArgType::NewId("wl_callback")));
    }
}