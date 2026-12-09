//! x11_bridge.rs —— 独立 Xwayland 进程管理（Phase 4 实现，见 DESIGN.md 3.5）。
//!
//! 双路全开时 bridge 是「proxy seat 的 X11 客户端」：它自己用
//! `WAYLAND_DISPLAY=proxy socket` 连 proxy seat，作为 proxy 的一个普通 app
//! 连接；X11 应用再连 bridge 的 `DISPLAY=:N`。Phase 4（proxy-x11-bridge +
//! dynamic-observe）才实现，本阶段占位。
//!
//! 计划接口（DESIGN.md 3.5）：
//! - `X11Bridge::spawn(proxy: &ProxySeat, socket_dir: &Path) -> Result<X11Bridge>`
//!   - WAYLAND_DISPLAY=<proxy socket>（bridge 自身是 proxy seat 客户端）
//!   - 无 -auth（无认证，主人裁定）
//!   - socket 路径见 DESIGN.md 8.8（fakehome + symlink 方案，待主人定夺）
//!   - -displayfd 回写 display 号
//!   - -terminate 10（proxy seat 断开后 Xwayland 自退）
//! - `display_number() -> u32` / `display() -> String` / `socket_path() -> &Path`
//! - `kill(&mut self)`：kill bridge 进程 + 清 socket/lock 文件，幂等。
// TODO(Phase 4): 实现 X11Bridge（spawn/kill/display_number/socket_path）。