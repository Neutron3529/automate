// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! object.rs —— wayland 对象模型 + protocol_id 分配 / 双向映射（自实现，主人裁定
//! 2026-12-11：替代 wayland-backend 的 ObjectId/Handle/对象管理）。
//!
//! # 模型
//!
//! proxy 两侧各有一套对象：
//! - **server 面（app）**：app 看到的对象（protocol_id 由 app 或 proxy 分配）；
//! - **upstream 面（KWin）**：KWin 看到的对象（protocol_id 由 proxy 作为 KWin
//!   的 client 分配，或 KWin 事件 new_id 时 proxy 分配 server 侧孪生 id）。
//!
//! 转发时按 `s2u` / `u2s` 双向映射重写消息里的 object / new_id 字段。
//!
//! # new_id 语义（wayland 协议）
//!
//! new_id 由 **client 分配**：app 发请求带 new_id（app 分配 server 面 id），proxy
//! 转发给 KWin 时须另分配一个 KWin 面 id（proxy 作为 KWin 的 client）；反向，KWin
//! 事件带 new_id（KWin 分配），proxy 转发给 app 时须分配一个 server 面 id。两侧
//! id 经 `link` 建映射。null（0）表示空 id，不映射。

use std::collections::HashMap;

use super::interface::InterfaceDef;

/// 对象角色标签：供转发器在通用转发之上做协议专属簿记（capture/注入/tap）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Display,
    Registry,
    Callback,
    Surface,
    ShmPool,
    ShmBuffer,
    /// zwp_linux_buffer_params_v1：dmabuf buffer 参数收集对象（capture 拦截 fd）。
    DmaBufParams,
    Seat,
    Pointer,
    Keyboard,
    TextInput,
    Generic,
}

/// 按接口名给对象打 Role 标签（与旧 conn.rs role_for_interface 一致）。
pub fn role_for_interface(iface_name: &str) -> Role {
    match iface_name {
        "wl_surface" => Role::Surface,
        "wl_shm_pool" => Role::ShmPool,
        "wl_buffer" => Role::ShmBuffer,
        "zwp_linux_buffer_params_v1" => Role::DmaBufParams,
        "wl_seat" => Role::Seat,
        "wl_pointer" => Role::Pointer,
        "wl_keyboard" => Role::Keyboard,
        "zwp_text_input_v3" => Role::TextInput,
        "wl_callback" => Role::Callback,
        "wl_registry" => Role::Registry,
        "wl_display" => Role::Display,
        _ => Role::Generic,
    }
}

/// null protocol_id（wayland 约定：0 = 空对象 id）。
pub const NULL_ID: u32 = 0;

/// app 面（server）对象。
#[derive(Debug)]
pub struct ServerObject {
    pub protocol_id: u32,
    pub iface: &'static InterfaceDef,
    pub version: u32,
    pub role: Role,
}

/// KWin 面（upstream）对象。
#[derive(Debug)]
pub struct UpstreamObject {
    /// 预留：KWin 侧对象 id（当前以 map key 使用，结构内副本未被读取）。
    #[allow(dead_code)]
    pub protocol_id: u32,
    pub iface: &'static InterfaceDef,
    pub version: u32,
    pub role: Role,
}

/// 对象表 + id 分配 + 双向映射。
#[derive(Debug)]
pub struct ObjectTable {
    /// app 面：protocol_id → 对象。
    server_objects: HashMap<u32, ServerObject>,
    /// app 面 new_id 分配器（proxy 为 KWin 事件 new_id 分配 server 侧 id 用）。
    next_server_id: u32,
    /// KWin 面：protocol_id → 对象。
    upstream_objects: HashMap<u32, UpstreamObject>,
    /// KWin 面 new_id 分配器（proxy 作为 KWin client，为 app 请求 new_id 分配）。
    next_upstream_id: u32,
    /// app id → KWin id。
    s2u: HashMap<u32, u32>,
    /// KWin id → app id。
    u2s: HashMap<u32, u32>,
}

impl ObjectTable {
    pub fn new() -> Self {
        Self {
            server_objects: HashMap::new(),
            // server 面（proxy 为 KWin 事件的 new_id 分配 app 侧 id）：
            // P0 透传修复后（对比 wl-proxy 0.1.5），KWin 分配的 server 事件 new_id
            // 全在 >= MIN_SERVER_ID=0xff000000 的高位段，conn.rs forward_kwin_event
            // 直接透传给 app（不重新分配），不再走 alloc_server_id。
            // alloc_server_id 仅作回退（KWin id < 0xff000000 时，理论不该进），
            // 起点也对齐 0xff000000（wl-proxy 式 server id 高位段），避开 app 自己
            // 从 1 递增分配的低位 client id 空间。
            // 历史教训：之前用 alloc_server_id 从低位/0x8000_0000 起替换 KWin 的高位
            // id，es2gears 的 libwayland 对替换后的「中间值」语义混乱 → mesa buffer
            // 状态机错乱 → EGLUT 失败（strace 实锤：es2gears 收到 created 仍失败）。
            // display 对象 id = 1 的约定不变（setup 时 add_server(1, wl_display)）。
            next_server_id: super::MIN_SERVER_ID,
            upstream_objects: HashMap::new(),
            // upstream 面同理：display id = 1（KWin 侧约定），proxy 作为 KWin
            // client 分配的 new_id 从 2 起。
            next_upstream_id: 2,
            s2u: HashMap::new(),
            u2s: HashMap::new(),
        }
    }

    /// 登记一个 app 面已存在对象（app 自己分配 new_id 后，proxy 补登记）。
    pub fn add_server(&mut self, protocol_id: u32, iface: &'static InterfaceDef, version: u32) -> Role {
        let role = role_for_interface(iface.name);
        self.server_objects.insert(
            protocol_id,
            ServerObject { protocol_id, iface, version, role },
        );
        role
    }

    /// 登记一个 KWin 面已存在对象。
    pub fn add_upstream(&mut self, protocol_id: u32, iface: &'static InterfaceDef, version: u32) -> Role {
        let role = role_for_interface(iface.name);
        self.upstream_objects.insert(
            protocol_id,
            UpstreamObject { protocol_id, iface, version, role },
        );
        role
    }

    /// 分配一个新的 app 面 protocol_id（proxy 为 KWin 事件 new_id 建孪生对象用）。
    pub fn alloc_server_id(&mut self) -> u32 {
        // 跳过已占用的 id（app 可能也分配了同段 id）。
        loop {
            let id = self.next_server_id;
            self.next_server_id = self.next_server_id.wrapping_add(1);
            if id != NULL_ID && !self.server_objects.contains_key(&id) && !self.s2u.contains_key(&id) {
                return id;
            }
        }
    }

    /// 分配一个新的 KWin 面 protocol_id（proxy 作为 KWin client，为 app 请求 new_id 用）。
    pub fn alloc_upstream_id(&mut self) -> u32 {
        loop {
            let id = self.next_upstream_id;
            self.next_upstream_id = self.next_upstream_id.wrapping_add(1);
            if id != NULL_ID && !self.upstream_objects.contains_key(&id) {
                return id;
            }
        }
    }

    /// 建映射（app id ↔ KWin id）。
    pub fn link(&mut self, server_id: u32, upstream_id: u32) {
        if server_id == NULL_ID || upstream_id == NULL_ID {
            return;
        }
        self.s2u.insert(server_id, upstream_id);
        self.u2s.insert(upstream_id, server_id);
    }

    /// app 对象销毁：清映射（簿记清理由 conn 层做）。
    pub fn unlink_server(&mut self, server_id: u32) -> Option<u32> {
        self.server_objects.remove(&server_id);
        let upstream = self.s2u.remove(&server_id);
        if let Some(u) = upstream {
            self.u2s.remove(&u);
        }
        upstream
    }

    /// KWin 对象销毁：清映射。
    pub fn unlink_upstream(&mut self, upstream_id: u32) -> Option<u32> {
        self.upstream_objects.remove(&upstream_id);
        let server = self.u2s.remove(&upstream_id);
        if let Some(s) = server {
            self.s2u.remove(&s);
        }
        server
    }

    /// app id → KWin id（null / 未映射返回 NULL_ID）。
    pub fn to_upstream(&self, server_id: u32) -> u32 {
        if server_id == NULL_ID {
            NULL_ID
        } else {
            self.s2u.get(&server_id).copied().unwrap_or(NULL_ID)
        }
    }

    /// KWin id → app id。
    pub fn to_server(&self, upstream_id: u32) -> u32 {
        if upstream_id == NULL_ID {
            NULL_ID
        } else {
            self.u2s.get(&upstream_id).copied().unwrap_or(NULL_ID)
        }
    }

    pub fn server_object(&self, id: u32) -> Option<&ServerObject> {
        self.server_objects.get(&id)
    }
    /// 预留：转发器完善后（如 bind 版本升级重映射）可能用到的可变访问。
    #[allow(dead_code)]
    pub fn server_object_mut(&mut self, id: u32) -> Option<&mut ServerObject> {
        self.server_objects.get_mut(&id)
    }
    pub fn upstream_object(&self, id: u32) -> Option<&UpstreamObject> {
        self.upstream_objects.get(&id)
    }
    /// 预留：同上，upstream 面可变访问。
    #[allow(dead_code)]
    pub fn upstream_object_mut(&mut self, id: u32) -> Option<&mut UpstreamObject> {
        self.upstream_objects.get_mut(&id)
    }

    /// app 面某接口当前已绑定的最大版本（bind 协商参考）。
    #[allow(dead_code)]
    pub fn max_server_version(&self, iface_name: &str) -> Option<u32> {
        self.server_objects
            .values()
            .filter(|o| o.iface.name == iface_name)
            .map(|o| o.version)
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::interface;

    #[test]
    fn link_and_map_roundtrip() {
        let mut t = ObjectTable::new();
        let iface = interface::by_name("wl_surface").unwrap();
        t.add_server(100, iface, 1);
        t.add_upstream(50, iface, 1);
        t.link(100, 50);
        assert_eq!(t.to_upstream(100), 50);
        assert_eq!(t.to_server(50), 100);
        assert_eq!(t.to_upstream(NULL_ID), NULL_ID);
        assert_eq!(t.to_server(NULL_ID), NULL_ID);
    }

    #[test]
    fn unlink_server_clears_mapping() {
        let mut t = ObjectTable::new();
        let iface = interface::by_name("wl_surface").unwrap();
        t.add_server(100, iface, 1);
        t.add_upstream(50, iface, 1);
        t.link(100, 50);
        let up = t.unlink_server(100);
        assert_eq!(up, Some(50));
        assert_eq!(t.to_upstream(100), NULL_ID);
        assert_eq!(t.to_server(50), NULL_ID);
        assert!(t.server_object(100).is_none());
    }

    #[test]
    fn alloc_ids_unique_and_skip_null() {
        let mut t = ObjectTable::new();
        let a = t.alloc_server_id();
        let b = t.alloc_server_id();
        assert_ne!(a, b);
        assert_ne!(a, NULL_ID);
        assert_ne!(b, NULL_ID);
    }

    #[test]
    fn role_tags() {
        assert_eq!(role_for_interface("wl_surface"), Role::Surface);
        assert_eq!(role_for_interface("zwp_linux_buffer_params_v1"), Role::DmaBufParams);
        assert_eq!(role_for_interface("zwp_text_input_v3"), Role::TextInput);
        assert_eq!(role_for_interface("wl_foo"), Role::Generic);
    }
}
