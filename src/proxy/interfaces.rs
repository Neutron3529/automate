//! interfaces.rs —— 接口 allow/deny 策略（见 DESIGN.md 3.3）。
//!
//! proxy 对 app 暴露 global 时按此过滤：deny 名单里的 global 不转发给 app
//! （app 永远 bind 不到）。`zwp_linux_dmabuf_v1` 被 deny 是为了逼应用走
//! `wl_shm`（capture 依赖 shm buffer 可读）——agent-seat 同款取舍。
//!
//! 复用边界：本文件只依赖 wayland-backend / wayland-client / wayland-protocols。

use wayland_backend::protocol::Interface;
use wayland_client::Proxy as _;

/// 接口 allow/deny 策略。proxy 对 app 暴露 global 时按此过滤。
#[derive(Clone)]
pub struct InterfacePolicy {
    /// deny 名单里的 global 不转发给 app（app bind 不到）。
    pub deny: Vec<String>,
}

impl InterfacePolicy {
    /// 默认策略：deny 特权/危险接口（app 不应拿到，或 proxy 需自行处理）：
    ///
    /// - `zwp_linux_dmabuf_v1` —— 逼 app 用 wl_shm（capture 需要 shm buffer）
    /// - `ext_session_lock_manager_v1` —— 会话锁（越权）
    /// - `ext_foreign_toplevel_list_v1` / `ext_foreign_toplevel_manager_v1` —— 看别的 toplevel
    /// - `zwp_input_method_manager_v2` —— IME 侧接口（proxy 自己就是文本来源，
    ///   不需要 IME 逻辑；app 也不用它）
    /// - `xdg_activation_v1` —— 激活他人窗口（越权）
    ///
    /// 注意：`zwp_text_input_manager_v3` **不 deny**（Phase 3 起 allow）：
    /// proxy 作为 compositor 提供 text-input global，app bind 后创建
    /// `zwp_text_input_v3` 对象，inject_text 经由它发 commit_string/done
    /// （任意 Unicode，layout 无关）。app 未 enable text-input 时回退
    /// evdev 键表（见 input.rs expand_text）。
    pub fn default_policy() -> Self {
        Self {
            deny: vec![
                "zwp_linux_dmabuf_v1".to_string(),
                "ext_session_lock_manager_v1".to_string(),
                "ext_foreign_toplevel_list_v1".to_string(),
                "ext_foreign_toplevel_manager_v1".to_string(),
                "zwp_input_method_manager_v2".to_string(),
                "xdg_activation_v1".to_string(),
            ],
        }
    }

    /// 某接口名是否被 deny。
    pub fn is_denied(&self, interface: &str) -> bool {
        self.deny.iter().any(|d| d == interface)
    }
}

/// 接口查找表：把 known global 名映射到静态 `Interface` 描述。
///
/// proxy 的 registry 转发只认这里列出的接口（未知 vendor 扩展静默跳过，app
/// 没有它们也能活）。deny 名单里的接口不在表内也安全（deny 检查先于查找）。
macro_rules! registry {
    ($($name:literal => $expr:expr),* $(,)?) => {
        /// 按 wire 名查找已知接口。
        pub fn by_name(name: &str) -> Option<&'static Interface> {
            $(if name == $name { return Some($expr); })*
            None
        }
    };
}

registry! {
    // ---- 核心（wayland-client 自带） ----
    "wl_compositor" => wayland_client::protocol::wl_compositor::WlCompositor::interface(),
    "wl_subcompositor" => wayland_client::protocol::wl_subcompositor::WlSubcompositor::interface(),
    "wl_shm" => wayland_client::protocol::wl_shm::WlShm::interface(),
    "wl_seat" => wayland_client::protocol::wl_seat::WlSeat::interface(),
    "wl_output" => wayland_client::protocol::wl_output::WlOutput::interface(),
    "wl_data_device_manager" =>
        wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager::interface(),

    // ---- stable ----
    "xdg_wm_base" =>
        wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase::interface(),
    "wp_viewporter" =>
        wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter::interface(),
    "wp_presentation" =>
        wayland_protocols::wp::presentation_time::client::wp_presentation::WpPresentation::interface(),

    // ---- staging ----
    "wp_fractional_scale_manager_v1" =>
        wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1::interface(),
    "wp_cursor_shape_manager_v1" =>
        wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1::interface(),
    "wp_content_type_manager_v1" =>
        wayland_protocols::wp::content_type::v1::client::wp_content_type_manager_v1::WpContentTypeManagerV1::interface(),
    "wp_single_pixel_buffer_manager_v1" =>
        wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1::interface(),
    "wp_tearing_control_manager_v1" =>
        wayland_protocols::wp::tearing_control::v1::client::wp_tearing_control_manager_v1::WpTearingControlManagerV1::interface(),
    "xdg_dialog_manager_v1" =>
        wayland_protocols::xdg::dialog::v1::client::xdg_wm_dialog_v1::XdgWmDialogV1::interface(),
    "ext_idle_notifier_v1" =>
        wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1::interface(),
    "xdg_system_bell_v1" =>
        wayland_protocols::xdg::system_bell::v1::client::xdg_system_bell_v1::XdgSystemBellV1::interface(),

    // ---- unstable ----
    "zxdg_decoration_manager_v1" =>
        wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1::interface(),
    "zxdg_output_manager_v1" =>
        wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1::interface(),
    "zwp_idle_inhibit_manager_v1" =>
        wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1::interface(),
    "zwp_pointer_constraints_v1" =>
        wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1::ZwpPointerConstraintsV1::interface(),
    "zwp_relative_pointer_manager_v1" =>
        wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1::interface(),
    "zwp_primary_selection_device_manager_v1" =>
        wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1::interface(),
    // text-input-v3：Phase 3 起 allow（inject_text 的 commit_string 路径需要
    // app 能 bind 此 manager 创建 zwp_text_input_v3 对象）。
    "zwp_text_input_manager_v3" =>
        wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3::interface(),
    "zwp_input_timestamps_manager_v1" =>
        wayland_protocols::wp::input_timestamps::zv1::client::zwp_input_timestamps_manager_v1::ZwpInputTimestampsManagerV1::interface(),
    "zwp_pointer_gestures_v1" =>
        wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gestures_v1::ZwpPointerGesturesV1::interface(),
    "zwp_tablet_manager_v2" =>
        wayland_protocols::wp::tablet::zv2::client::zwp_tablet_manager_v2::ZwpTabletManagerV2::interface(),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_the_essential_globals() {
        for name in [
            "wl_compositor",
            "wl_shm",
            "wl_seat",
            "wl_output",
            "xdg_wm_base",
            "wp_viewporter",
            "wp_fractional_scale_manager_v1",
        ] {
            assert!(by_name(name).is_some(), "missing interface {name}");
            assert_eq!(by_name(name).unwrap().name, name);
        }
    }

    #[test]
    fn default_policy_denies_privileged_interfaces() {
        let policy = InterfacePolicy::default_policy();
        assert!(policy.is_denied("zwp_linux_dmabuf_v1"));
        assert!(policy.is_denied("ext_session_lock_manager_v1"));
        assert!(policy.is_denied("ext_foreign_toplevel_list_v1"));
        assert!(policy.is_denied("ext_foreign_toplevel_manager_v1"));
        assert!(policy.is_denied("zwp_input_method_manager_v2"));
        assert!(policy.is_denied("xdg_activation_v1"));
        // text-input-v3 自 Phase 3 起 allow（inject_text 走 commit_string 路径）。
        assert!(!policy.is_denied("zwp_text_input_manager_v3"));
        assert!(!policy.is_denied("wl_compositor"));
        assert!(!policy.is_denied("xdg_wm_base"));
    }
}