// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! bookkeeping.rs —— proxy 转发器的协议专属簿记结构（capture 读回 / 注入 /
//! 录制 tap 用）。从旧 conn.rs 迁移结构定义，自写实现不依赖 wayland-backend。
//!
//! 这些结构记录 app 侧对象的 capture/注入所需元数据（buffer fd、几何、焦点、
//! serial 等），由 conn.rs 的转发逻辑在转发请求/事件时填充，capture.rs /
//! input.rs 读取。

use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use super::types::KeyCombo;

/// dup 一个 fd（ OwnedFd 独占；转发簿记需保留副本时用）。
pub fn dup_fd(fd: BorrowedFd<'_>) -> OwnedFd {
    fd.try_clone_to_owned().expect("dup fd")
}

/// app 创建的 wl_shm pool（capture 读回源）。
#[derive(Debug)]
pub struct ShmPool {
    pub fd: OwnedFd,
    pub size: i32,
}

/// dmabuf 单个 plane（zwp_linux_buffer_params_v1.add 的参数）。
#[derive(Debug)]
pub struct DmaBufPlane {
    /// app 提交的 dmabuf fd（proxy dup 一份，app 销毁 buffer 后仍可读）。
    pub fd: OwnedFd,
    /// plane 内像素起始偏移（字节）。
    pub offset: u32,
    /// 行跨距（字节）。
    pub stride: u32,
    /// 布局 modifier（modifier_hi << 32 | modifier_lo）。LINEAR/INVALID 可直接
    /// mmap 读；tiled modifier 布局 CPU 无法直接读（capture 侧按 modifier 判断）。
    pub modifier: u64,
}

/// zwp_linux_buffer_params_v1 的累积参数（create/created 前完整）。
#[derive(Debug, Default)]
pub struct DmaBufParams {
    /// 已 add 的 plane（plane_idx 索引）。
    pub planes: HashMap<u32, DmaBufPlane>,
    /// create/create_immed 携带的 buffer 几何。
    pub width: i32,
    pub height: i32,
    pub format: u32,
    pub flags: u32,
}

impl DmaBufParams {
    /// 取 plane 0（单平面格式；多平面 YUV 游戏渲染不会用到，读 plane 0 即可）。
    fn plane0(&self) -> Option<&DmaBufPlane> {
        self.planes.get(&0)
    }

    /// 由 params 簿记构造可保留的 DmaBufFrame（dup fd）。
    pub fn to_frame(
        &self,
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    ) -> Option<DmaBufFrame> {
        let plane = self.plane0()?;
        Some(DmaBufFrame {
            fd: dup_fd(plane.fd.as_fd()),
            offset: plane.offset,
            stride: plane.stride,
            modifier: plane.modifier,
            width,
            height,
            format,
            flags,
        })
    }
}

/// app 可能 attach 到 surface 的 buffer 元数据（capture 读回用）。
#[derive(Debug)]
pub enum BufferKind {
    Shm {
        fd: OwnedFd,
        pool_size: i32,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    },
    /// GPU/dmabuf buffer：fd + 几何（capture 经 dmabuf 分支读回）。
    DmaBuf {
        fd: OwnedFd,
        offset: u32,
        stride: u32,
        modifier: u64,
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    },
}

/// wl_surface.attach 之后由 surface 持有的 shm 读回状态（保留 pool fd 副本）。
#[derive(Debug)]
pub struct ShmFrame {
    pub fd: OwnedFd,
    pub pool_size: i32,
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: u32,
}

/// wl_surface.attach 之后由 surface 持有的 dmabuf 读回状态（保留 fd 副本）。
#[derive(Debug)]
pub struct DmaBufFrame {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
    pub width: i32,
    pub height: i32,
    pub format: u32,
    pub flags: u32,
}

/// wl_surface.attach 之后由 surface 持有的读回状态。
/// app 在 attach 后可能立即销毁 wl_buffer/wl_shm_pool 协议对象，compositor
/// 仍持有底层存储，所以 proxy 必须保留自己的 fd。
#[derive(Debug)]
pub enum AttachedFrame {
    Shm(ShmFrame),
    Dmabuf(DmaBufFrame),
}

/// attach 簿记：把 buffer 元数据转为可保留的读回状态（dup fd）。
pub fn retain_frame(buffer: &BufferKind) -> Option<AttachedFrame> {
    match buffer {
        BufferKind::Shm {
            fd,
            pool_size,
            offset,
            width,
            height,
            stride,
            format,
        } => Some(AttachedFrame::Shm(ShmFrame {
            fd: dup_fd(fd.as_fd()),
            pool_size: *pool_size,
            offset: *offset,
            width: *width,
            height: *height,
            stride: *stride,
            format: *format,
        })),
        BufferKind::DmaBuf {
            fd,
            offset,
            stride,
            modifier,
            width,
            height,
            format,
            flags,
        } => Some(AttachedFrame::Dmabuf(DmaBufFrame {
            fd: dup_fd(fd.as_fd()),
            offset: *offset,
            stride: *stride,
            modifier: *modifier,
            width: *width,
            height: *height,
            format: *format,
            flags: *flags,
        })),
    }
}

/// 单个 surface 的 capture 状态。
#[derive(Debug, Default)]
pub struct SurfaceState {
    /// 最近 attach 的可读 buffer（None = 未 attach）。
    pub attached: Option<AttachedFrame>,
    /// 每次 commit 递增；capture 用它选主 surface（平局时）。
    pub commit_count: u64,
}

/// 转发线程 drain 的注入动作（任意线程经 AppConn::inject_* 入队）。
#[derive(Debug)]
pub enum Action {
    Motion { x: f64, y: f64 },
    Button { x: f64, y: f64, btn: u32, pressed: bool },
    Click { x: f64, y: f64, btn: u32, count: u32 },
    Key { combo: KeyCombo, pressed: bool },
    Text(String),
    Scroll { dx: i32, dy: i32 },
    /// 聚焦控制（rec 架构重构阶段 3：合成 enter/leave 修改窗口聚焦状态）。
    ///
    /// `surface` = app 面 surface id（None = 由 proxy 选当前最佳 surface，
    /// 即 input.rs 的 target_surface 语义）；`focused` = true 聚焦（合成
    /// pointer+keyboard enter）/ false 失活（合成 pointer+keyboard leave）。
    Focus { surface: Option<u32>, focused: bool },
}