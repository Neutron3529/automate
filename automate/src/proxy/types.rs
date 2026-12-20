// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! types.rs —— proxy 公共类型（见 DESIGN.md 3.4）。
//!
//! 复用边界：本文件只定义 proxy 对外暴露的类型，不引用任何 automate 专属类型
//! （Recorder / Injection / AutoDevice / consts 都留在集成层），保证 proxy 模块
//! 日后可整体提取为独立 crate。

/// 应用连接的传输方式（见 DESIGN.md 3.4）。
///
/// 双路全开时目标应用自行选路：直连 proxy seat = NativeWayland；
/// 经独立 bridge X server = Xwayland（Phase 4 实现，见 x11_bridge.rs）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// 目标应用直连 proxy seat（Wayland 路）。
    NativeWayland,
    /// 目标应用连 bridge X server，bridge 再经 proxy seat 转发（X11 路）。
    Xwayland,
}

/// 捕获帧（RGB8，surface-local 像素，见 DESIGN.md 3.4 / 6）。
///
/// `rgb` 为 width*height*3 行主序像素；`stride` 是底层 shm buffer 的 stride，
/// 可能大于 width*3（含行尾 padding），capture 时按 stride 对齐读取。
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// width*height*3，行主序，RGB 三通道。
    pub rgb: Vec<u8>,
    /// shm buffer 的 stride（字节；可能 > width*3，含 padding）。
    pub stride: u32,
}

/// proxy 内部连接 id（自增分配，全局唯一）。
pub type AppId = u64;

/// proxy 内部 surface id（连接内自增分配，用于 focused_surface 返回值）。
pub type SurfaceId = u64;

/// 修饰键位掩码（供 KeyCombo 使用）。
///
/// 位定义：SHIFT=bit0、CTRL=bit1、ALT=bit2、SUPER=bit3。
/// 自含实现（不依赖 bitflags crate），保持复用边界干净。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModMask(u32);

impl ModMask {
    pub const SHIFT: ModMask = ModMask(1 << 0);
    pub const CTRL: ModMask = ModMask(1 << 1);
    pub const ALT: ModMask = ModMask(1 << 2);
    pub const SUPER: ModMask = ModMask(1 << 3);

    /// 空掩码。
    pub const EMPTY: ModMask = ModMask(0);

    /// 原始位。
    pub fn bits(self) -> u32 {
        self.0
    }

    /// 是否包含某修饰位。
    pub fn contains(self, other: ModMask) -> bool {
        self.0 & other.0 == other.0
    }

    /// 加入某修饰位（链式）。
    pub fn with(self, other: ModMask) -> ModMask {
        ModMask(self.0 | other.0)
    }
}

/// 键组合（如 ctrl+shift+a）。proxy 内部负责 keysym → keycode 映射。
///
/// `key` 为 keysym 名（如 "a"、"enter"、"f1"）或单个字符；`modifiers` 为修饰位掩码。
#[derive(Debug, Clone)]
pub struct KeyCombo {
    pub modifiers: ModMask,
    pub key: String,
}

/// 输入 tap 钩子（见 DESIGN.md 3.2）。
///
/// 录制（record.rs）靠它捕获人工操作：app 收到真实输入（KWin → proxy → app）
/// 转发前同步回调。sink 实现应轻量（避免阻塞转发线程）。
pub trait TapSink: Send + Sync {
    /// app 收到真实输入前回调。坐标 = surface-local。
    fn on_input(&self, ev: &TappedEvent);
    /// tap 去重标识（2026-12-21 修复短连接 tap 累积）：返回非空字符串时，
    /// [AppConn::set_tap] 会用同 key 替换旧 tap（而非 push 累积）。默认空串
    /// = 不参与去重（每次 set_tap 都 push，保持旧语义）。
    ///
    /// 用途：control plane 短连接模式下 handle_client 每连接注册 LocTrackerTap，
    /// AppConn 共享导致 taps Vec 随连接次数累积（功能无害但浪费）。LocTrackerTap
    /// 实现固定 key "loc-tracker"，重复注册时替换旧实例。
    fn tap_key(&self) -> &'static str {
        ""
    }
}

/// tap 捕获到的输入事件（见 DESIGN.md 3.4）。
#[derive(Debug, Clone)]
pub enum TappedEvent {
    /// 指针移动（surface-local 坐标）。
    Motion { x: f64, y: f64 },
    /// 按钮按下/抬起。
    Button { btn: u32, pressed: bool },
    /// 按键按下/抬起（evdev keycode）。
    Key { keycode: u32, pressed: bool },
}

/// proxy 统一错误类型（见 DESIGN.md 3.4 / 5）。
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("socket: {0}")]
    Socket(String),
    #[error("connection closed")]
    ConnectionClosed,
    #[error("no focused surface")]
    NoFocus,
    #[error("no shm frame (app renders via dmabuf/gpu?)")]
    NoShmFrame,
    #[error("app not bound input objects yet")]
    NotReady,
    #[error("x11 bridge: {0}")]
    X11Bridge(String),
    #[error("{0}")]
    Other(String),
}

/// proxy 层统一结果类型。
pub type Result<T> = std::result::Result<T, ProxyError>;
