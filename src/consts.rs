//! consts.rs —— 必须硬编码的语义常量集中处（见 DESIGN.md 3.7）。
//!
//! 主人裁定：非必要不硬编码，动态数据一律运行时获取（HOME / XDG_RUNTIME_DIR /
//! display 号 / socket 名）。以下属必须硬编码的例外，集中此处方便日后一处改全局生效。

/// 沙箱/游戏配置 HOME（替换真实家目录；gaming 同款 `--bind /me/fakehome /home/neutron`）。
pub const FAKEHOME: &str = "/me/fakehome";

/// 真实家目录（动态读 HOME 失败时的兜底；仅 fallback 用，见 DESIGN.md 3.7）。
pub const REAL_HOME: &str = "/home/neutron";

/// bridge X server socket 目录（沙箱可见；X socket 发现机制见 DESIGN.md 8.8）。
pub const X11_SOCKET_DIR: &str = "/me/fakehome/automate/x11";
