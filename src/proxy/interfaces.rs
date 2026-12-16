// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! interfaces.rs —— 接口 allow/deny 策略（见 DESIGN.md 3.3）。
//!
//! proxy 对 app 暴露 global 时按此过滤：deny 名单里的 global 不转发给 app
//! （app 永远 bind 不到）。**Phase 7 起 deny 名单清空（全部 allow）**：app
//! 拿到完整 global 集合，减少「app 依赖某 global 被 deny」的隐性 BUG。
//! `zwp_linux_dmabuf_v1` 自 Phase 6 起 allow（GPU 渲染应用必须能 bind
//! dmabuf 工厂，capture 已支持 dmabuf buffer 读回，见 capture.rs）。
//!
//! 接口查找不在本文件：自写实现（主人裁定 2026-12-11）后，接口定义表由
//! build.rs 从宿主机 wayland xml 生成（interface.rs 的 `by_name`，覆盖全部
//! 177 接口 + 运行期 global），deny 检查在查找之前（conn.rs
//! `record_upstream_global`）。旧 wayland-protocols registry! 宏表删除。
//!
//! 复用边界：本文件零第三方依赖（wayland-client / wayland-protocols /
//! wayland-backend 全移除）。

/// 接口 allow/deny 策略。proxy 对 app 暴露 global 时按此过滤。
#[derive(Clone)]
pub struct InterfacePolicy {
    /// deny 名单里的 global 不转发给 app（app bind 不到）。
    pub deny: Vec<String>,
}

impl InterfacePolicy {
    /// 默认策略：**deny 名单清空（Phase 7 起全部 allow）**。
    ///
    /// 主人拍板全部 allow：app/Xwayland 拿到完整 global 集合，减少「app
    /// 依赖某 global 被 deny」的隐性 BUG。deny 机制保留（`deny` 字段 +
    /// `is_denied`），需要时可再配置。
    ///
    /// 注意：`zwp_linux_dmabuf_v1` 自 Phase 6 起 allow：GPU 渲染应用
    /// （EGL/GBM，如 es2gears / glxgears / PvZ OpenGL）必须能 bind dmabuf 工厂，
    /// 否则 EGL 初始化失败直接挂。proxy 会拦截 dmabuf buffer 创建的参数（fd +
    /// format/modifier）供 capture 读回，同时把请求透明转发给 upstream KWin
    /// （见 conn.rs dmabuf 簿记）。
    ///
    /// 注意：`zwp_text_input_manager_v3` 自 Phase 3 起 allow：proxy 作为
    /// compositor 提供 text-input global，app bind 后创建 `zwp_text_input_v3`
    /// 对象，inject_text 经由它发 commit_string/done（任意 Unicode，layout
    /// 无关）。app 未 enable text-input 时回退 evdev 键表（见 input.rs
    /// expand_text）。
    pub fn default_policy() -> Self {
        Self { deny: vec![] }
    }

    /// 某接口名是否被 deny。
    pub fn is_denied(&self, interface: &str) -> bool {
        self.deny.iter().any(|d| d == interface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 接口查找表验证（by_name 改 interface.rs 生成表后仍覆盖 essential globals）。
    #[test]
    fn lookup_covers_the_essential_globals() {
        for name in [
            "wl_compositor",
            "wl_shm",
            "wl_seat",
            "wl_output",
            "xdg_wm_base",
            "wp_viewporter",
            "wp_fractional_scale_manager_v1",
            // dmabuf 工厂：GPU 应用 bind 它（Phase 6 起 allow）。
            "zwp_linux_dmabuf_v1",
            // Phase 7 起 allow 的 staging 协议。
            "ext_session_lock_manager_v1",
            "ext_foreign_toplevel_list_v1",
            "xdg_activation_v1",
            // text-input-v3（inject_text 路径）。
            "zwp_text_input_manager_v3",
            "zxdg_output_manager_v1",
        ] {
            assert!(
                super::super::interface::by_name(name).is_some(),
                "missing interface {name}"
            );
        }
    }

    #[test]
    fn default_policy_allows_everything_phase7() {
        let policy = InterfacePolicy::default_policy();
        // Phase 7 起 deny 名单清空：全部 allow。
        assert!(policy.deny.is_empty());
        assert!(!policy.is_denied("ext_session_lock_manager_v1"));
        assert!(!policy.is_denied("ext_foreign_toplevel_list_v1"));
        assert!(!policy.is_denied("ext_foreign_toplevel_manager_v1"));
        assert!(!policy.is_denied("zwp_input_method_manager_v2"));
        assert!(!policy.is_denied("xdg_activation_v1"));
        // dmabuf 工厂自 Phase 6 起 allow（capture 已支持 dmabuf buffer 读回）。
        assert!(!policy.is_denied("zwp_linux_dmabuf_v1"));
        // text-input-v3 自 Phase 3 起 allow（inject_text 走 commit_string 路径）。
        assert!(!policy.is_denied("zwp_text_input_manager_v3"));
        assert!(!policy.is_denied("wl_compositor"));
        assert!(!policy.is_denied("xdg_wm_base"));
    }
}