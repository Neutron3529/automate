//! 指针 grab：窗口移动/缩放交互。移植自 smithay smallvil v0.7.0 的 grabs。

mod move_grab;
pub mod resize_grab;

pub use move_grab::MoveSurfaceGrab;
pub use resize_grab::{ResizeEdge, ResizeSurfaceGrab};