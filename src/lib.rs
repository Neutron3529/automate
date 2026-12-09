//! automate lib：暴露新 proxy 架构模块（M6 proxy 重构，见 DESIGN.md）。
//!
//! `main.rs`（smithay 嵌套 compositor 编排）暂时保留不动；proxy 架构成熟后
//! （migrate-control 阶段）main.rs 改接这些模块，届时移除 smithay 模块
//! （state/winit/handlers/grabs/input）。
//!
//! 验证 bin（`src/bin/proxy_smoke.rs`）用本 lib 独立验证 proxy 机制，不碰 main.rs——
//! 这样 Phase 2 止损点验证不破坏现有代码，smithay 分支随时可回退。

pub mod consts;
pub mod env;
// Phase 2 proxy-core：应用级 MITM Wayland 代理（DESIGN.md 2/3，独立于 smithay 编排）。
pub mod proxy;

// Phase 3：结构化录制/回放（DESIGN.md 3.10，M6 proxy 重构核心交付物）。
// 新模块，与旧 src/record.rs（M/B-K 格式，smithay 编排回退保险）并存；
// migrate-control 阶段（Phase 5）main.rs 改接 proxy 编排时再统一。
pub mod recording;

// Phase 4：transport 动态观测（DESIGN.md 3.9，双路全开 + 运行后观测 + 延迟
// 再确认 + 不对称清理）。集成层模块，可引用 proxy / consts。
pub mod detect;
