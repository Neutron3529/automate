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

/// 沙箱游戏挂载目录（launcher.rs 的 bwrap `--ro-bind` 源/目标 + seat_smoke.rs 断言共用）。
pub const GAME_DIR: &str = "/game";

/// X11 协议标准 socket 目录（x11_relay.rs / x11_bridge_smoke.rs 引用；
/// x11_bridge.rs 因「只依赖 wayland-*/libc/std」复用边界约束保留本地同名 const，值须与此一致）。
pub const X11_UNIX_DIR: &str = "/tmp/.X11-unix";

/// 目标退出后整组 SIGKILL 前的 grace 秒数默认值（debug::exit_grace 引用：
/// feature 关时恒用此值，开时 env 解析失败也用它兜底；跨 feature 生效）。
pub const EXIT_GRACE_DEFAULT_SECS: u64 = 3;
