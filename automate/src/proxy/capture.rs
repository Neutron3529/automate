// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! capture.rs —— wl_shm / dmabuf 帧捕获（见 DESIGN.md 3.2 / 7.6）。
//!
//! proxied app 把渲染结果 attach 到它的 surface 上。软件渲染的应用（cairo
//! 等）用的是 `wl_shm` buffer：共享内存 pool + offset/stride/format；GPU
//! 渲染的应用（EGL/GBM，es2gears / glxgears / PvZ OpenGL）用的是 dmabuf
//! buffer：GPU 驱动分配的 GEM 对象 + offset/stride/modifier/format。
//!
//! 两条路径都读：shm 直接 mmap pool fd；dmabuf 直接 mmap 拦截下来的 fd。
//! dmabuf 布局按 modifier 判断：
//! - linear（vendor NONE，或 NVIDIA pitch）：CPU 可直接 mmap 读；
//! - NVIDIA TEGRA_TILED / BLOCK_LINEAR_2D（tiled/压缩）：布局规则专有
//!   （GOB/sector/PageKind/SectorLayout 无公开文档），CPU 无法解码，报错
//!   并 skip（不保存错乱图片）。详见 /me/test/capture-decode-research.md。
//! 读回统一解码为 RGB（types::CapturedFrame）。
//!
//! 机制参考 agent-seat-linux 的 seat/capture.rs，自研实现；返回裸 RGB
//! （types::CapturedFrame），不依赖 image crate（复用边界保持最小）。

use std::os::fd::{AsFd, AsRawFd};

use super::bookkeeping::AttachedFrame;
use super::conn::Conn;
use super::types::{CapturedFrame, ProxyError};

/// 原始字节 dump 路径 env 名（feature gate 隔离：release 不编译此常量与读取代码）。
#[cfg(feature = "debug")]
const DUMP_RAW_ENV: &str = "AUTOMATE_DUMP_RAW";

/// wl_shm 可解码格式（小端，所以 ARGB8888 是 B-G-R-A 字节序）。
const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;

/// dmabuf 可解码的 DRM fourcc（linux/drm-fourcc.h）。
/// 游戏渲染常用的 32bpp 格式 + RGB565；其余（10bit/YUV）暂不支持，报错。
/// fourcc_code(a,b,c,d) = a | b<<8 | c<<16 | d<<24。
const DRM_FORMAT_ARGB8888: u32 = 0x34325241; // 'A','R','2','4'
const DRM_FORMAT_XRGB8888: u32 = 0x34325258; // 'X','R','2','4'
const DRM_FORMAT_ABGR8888: u32 = 0x34324241; // 'A','B','2','4'
const DRM_FORMAT_XBGR8888: u32 = 0x34324258; // 'X','B','2','4'
const DRM_FORMAT_RGB565: u32 = 0x36314752; // 'R','G','1','6'

/// DRM_FORMAT_MOD_VENDOR_*（drm_fourcc.h 的 vendor 位，modifier 高 8 位）。
const MOD_VENDOR_NONE: u64 = 0x00;
/// NVIDIA：桌面 GPU（nvidia-drm）经 GBM 分配的 buffer 可能是 linear（pitch）
/// 也可能是 tiled/压缩（BLOCK_LINEAR_2D / TEGRA_TILED）。modifier 带 NVIDIA
/// vendor 位时按布局参数细分（parse_nvidia_modifier），tiled/压缩布局 CPU
/// 无法解码，报错。
const MOD_VENDOR_NVIDIA: u64 = 0x03;

/// NVIDIA modifier 布局解析结果（drm_fourcc.h 的 NVIDIA 块定义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NvidiaLayout {
    /// LINEAR / INVALID（vendor NONE，或 NVIDIA vendor 的非 tiled 参数）。
    Linear,
    /// NVIDIA TEGRA_TILED：16x16 字节 tile（Tegra 2/3/4）。
    TegraTiled,
    /// NVIDIA BLOCK_LINEAR_2D(c, s, g, k, h)：GOB  arranged in 3D blocks
    /// （桌面 GPU NV50/G80 起 + Tegra K1+）。
    BlockLinear2D { c: u8, s: u8, g: u8, k: u16, h: u8 },
}

/// 解析 modifier 的布局类型（drm_fourcc.h 的 NVIDIA 位段定义）。
///
/// - vendor != NVIDIA（0x03）：非 NVIDIA 布局，Linear（调用方另行处理）；
/// - vendor == NVIDIA 且 params bit4 == 0：非 block-linear（TEGRA_TILED=1 或
///   其他保留参数），按 Linear/不可读分支处理；
/// - bit4 == 1：BLOCK_LINEAR_2D，解析 c/s/g/k/h（宏定义见 drm_fourcc.h）。
pub(crate) fn parse_nvidia_modifier(modifier: u64) -> NvidiaLayout {
    let vendor = (modifier >> 56) & 0xff;
    if vendor != MOD_VENDOR_NVIDIA {
        return NvidiaLayout::Linear;
    }
    let params = modifier & 0x00ff_ffff_ffff_ffff;
    if params & 0x10 == 0 {
        // 非 block-linear：TEGRA_TILED（params == 1）；其余参数保守按 Linear。
        if params == 1 {
            return NvidiaLayout::TegraTiled;
        }
        return NvidiaLayout::Linear;
    }
    // BLOCK_LINEAR_2D(c, s, g, k, h)：
    //   h   = params bits 0-3（log2 block height，GOB 数）
    //   k   = params bits 12-19（page kind）
    //   g   = params bits 20-21（GOB height 代次 + page kind 映射）
    //   s   = bit22 | ((bits 25-26) & 0x6)（sector 布局，宏编码见 drm_fourcc.h）
    //   c   = params bits 23-25（无损压缩类型）
    let h = (params & 0xf) as u8;
    let k = ((params >> 12) & 0xff) as u16;
    let g = ((params >> 20) & 0x3) as u8;
    let s = (((params >> 22) & 0x1) | ((params >> 25) & 0x6)) as u8;
    let c = ((params >> 23) & 0x7) as u8;
    NvidiaLayout::BlockLinear2D { c, s, g, k, h }
}

/// NVIDIA tiled/压缩布局的不可解码错误（Linear 返回 None，继续正常读）。
///
/// 布局规则均为 NVIDIA 专有、无公开文档/实现，CPU 无法解码：
/// - TEGRA_TILED：Tegra 2/3/4 的 16x16 字节 tile，桌面 GPU 不会分配；
/// - BLOCK_LINEAR_2D c=0：无压缩 tiled，GOB/sector 排列规则专有；
/// - BLOCK_LINEAR_2D c=1/2：ROP/3D 无损帧缓冲压缩，编码格式专有；
/// - BLOCK_LINEAR_2D c=3/4：CDE 无损压缩，编码格式专有。
/// 调研与实验反推过程详见 /me/test/capture-decode-research.md。
fn nvidia_layout_error(modifier: u64, layout: &NvidiaLayout) -> Option<ProxyError> {
    match layout {
        NvidiaLayout::Linear => None,
        NvidiaLayout::TegraTiled => Some(ProxyError::Other(format!(
            "NVIDIA TEGRA_TILED (modifier {modifier:#018x}) not CPU-decodable: 16x16-byte tile layout is a Tegra 2/3/4 format; desktop GPUs do not allocate it"
        ))),
        NvidiaLayout::BlockLinear2D { c, s, g, k, h } => {
            let reason = match c {
                0 => "uncompressed tiled layout: GOB/sector arrangement rules are proprietary (no public spec, reverse-engineering inconclusive)",
                1 | 2 => "ROP/3D lossless framebuffer compression: encoding format is proprietary (no public spec)",
                3 | 4 => "CDE lossless compression: encoding format is proprietary (no public spec)",
                _ => "reserved compression type",
            };
            Some(ProxyError::Other(format!(
                "NVIDIA BLOCK_LINEAR_2D{{c:{c},s:{s},g:{g},k:{k},h:{h}}} (modifier {modifier:#018x}) not CPU-decodable: {reason}"
            )))
        }
    }
}

/// 调试：把 mmap 到的原始字节 dump 到 AUTOMATE_DUMP_RAW 指定路径（feature
/// debug 才编译）。用于反推 tiled 布局（GOB size / 排列）与验证解码。
#[cfg(feature = "debug")]
fn maybe_dump_raw(frame: &OwnedDmaBufFrame, mapped: *const u8) {
    let Ok(path) = std::env::var(DUMP_RAW_ENV) else {
        return;
    };
    let len = frame.offset as usize + (frame.stride as usize) * (frame.height as usize);
    // SAFETY: mapped 来自上面成功的 mmap，len 与 read_dmabuf_frame 的 len 一致。
    let bytes = unsafe { std::slice::from_raw_parts(mapped, len) };
    if let Err(e) = std::fs::write(&path, bytes) {
        eprintln!("AUTOMATE_DUMP_RAW write failed ({path}): {e}");
    }
}

#[cfg(not(feature = "debug"))]
fn maybe_dump_raw(_frame: &OwnedDmaBufFrame, _mapped: *const u8) {}

/// 一帧读回所需的 fd + 几何（从 conn 锁内复制出来，锁外读）。
pub(crate) enum OwnedFrame {
    Shm(OwnedShmFrame),
    Dmabuf(OwnedDmaBufFrame),
}

#[derive(Debug)]
pub(crate) struct OwnedShmFrame {
    pub fd: std::os::fd::OwnedFd,
    pub pool_size: i32,
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: u32,
}

#[derive(Debug)]
pub(crate) struct OwnedDmaBufFrame {
    pub fd: std::os::fd::OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
    pub width: i32,
    pub height: i32,
    pub format: u32,
    pub flags: u32,
}

/// 选最可能是 app 主窗口的 surface：最大 attached buffer（shm/dmabuf 同权），
/// commit 次数只做平局裁决。启动图标/splash helper 的 commit 次数可能远超
/// 最终主窗口，所以不能只用 commit 次数（agent-seat 同款教训）。
///
/// 返回 owned 数据（dup fd + 复制元数据），调用方锁外读。
pub(crate) fn primary_frame(conn: &Conn) -> Option<OwnedFrame> {
    let mut best: Option<(i64, u64, &AttachedFrame)> = None;
    for state in conn.surfaces.values() {
        let Some(attached) = state.attached.as_ref() else {
            continue;
        };
        let (width, height) = match attached {
            AttachedFrame::Shm(f) => (f.width, f.height),
            AttachedFrame::Dmabuf(f) => (f.width, f.height),
        };
        let area = i64::from(width.max(0)) * i64::from(height.max(0));
        match &best {
            Some((best_area, best_commits, _))
                if (*best_area, *best_commits) >= (area, state.commit_count) => {}
            _ => best = Some((area, state.commit_count, attached)),
        }
    }
    best.map(|(_, _, attached)| match attached {
        AttachedFrame::Shm(f) => OwnedFrame::Shm(OwnedShmFrame {
            fd: super::bookkeeping::dup_fd(f.fd.as_fd()),
            pool_size: f.pool_size,
            offset: f.offset,
            width: f.width,
            height: f.height,
            stride: f.stride,
            format: f.format,
        }),
        AttachedFrame::Dmabuf(f) => OwnedFrame::Dmabuf(OwnedDmaBufFrame {
            fd: super::bookkeeping::dup_fd(f.fd.as_fd()),
            offset: f.offset,
            stride: f.stride,
            modifier: f.modifier,
            width: f.width,
            height: f.height,
            format: f.format,
            flags: f.flags,
        }),
    })
}

/// 从 owned 帧读像素：按 buffer 类型分支（shm mmap / dmabuf mmap）。
pub(crate) fn read_frame(frame: &OwnedFrame) -> Result<CapturedFrame, ProxyError> {
    match frame {
        OwnedFrame::Shm(f) => read_shm_frame(f),
        OwnedFrame::Dmabuf(f) => read_dmabuf_frame(f),
    }
}

/// 从 shm pool fd 读当前帧并解码为 RGB（mmap 只读 + 拷贝 + munmap）。
fn read_shm_frame(frame: &OwnedShmFrame) -> Result<CapturedFrame, ProxyError> {
    let OwnedShmFrame {
        fd,
        pool_size,
        offset,
        width,
        height,
        stride,
        format,
    } = frame;

    if *offset < 0 || *width <= 0 || *height <= 0 || *stride <= 0 || *pool_size <= 0 {
        return Err(ProxyError::Other(format!(
            "invalid shm frame offset={offset}, geometry={width}x{height}, stride={stride}, pool={pool_size}"
        )));
    }

    let need = (*offset as i64) + (*stride as i64) * (*height as i64);
    if need > *pool_size as i64 {
        return Err(ProxyError::Other(format!(
            "frame ({need} bytes) exceeds shm pool size ({} bytes)",
            pool_size
        )));
    }

    // 只读 mmap pool 并拷贝帧。
    let fd = fd.as_raw_fd();
    // SAFETY: fd 是拥有的、打开的 shm pool 描述符，pool_size 已校验为正。
    // 返回的映射使用前检查。
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            *pool_size as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(ProxyError::Other(format!(
            "mmap of the shm pool failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let result = decode_shm_frame(
        mapped as *const u8,
        *offset,
        *width,
        *height,
        *stride,
        *format,
    );

    // SAFETY: mapped 来自上面成功的 mmap，解码完成后以相同长度解除映射。
    unsafe {
        libc::munmap(mapped, *pool_size as usize);
    }

    let rgb = result?;
    Ok(CapturedFrame {
        width: *width as u32,
        height: *height as u32,
        rgb,
        stride: *stride as u32,
    })
}

/// 从 dmabuf fd 读当前帧并解码为 RGB（mmap 只读 + 拷贝 + munmap）。
///
/// dmabuf fd 由 conn 在 add 请求时 dup 保留（app 销毁 wl_buffer 后仍有效）。
/// 布局要求：linear / 隐式 modifier（NVIDIA GBM 分配的就是 linear）可直接
/// mmap 读；vendor tiled modifier 的布局 CPU 无法直接读，报错。
fn read_dmabuf_frame(frame: &OwnedDmaBufFrame) -> Result<CapturedFrame, ProxyError> {
    let OwnedDmaBufFrame {
        fd,
        offset,
        stride,
        modifier,
        width,
        height,
        format,
        flags,
    } = frame;

    if *width <= 0 || *height <= 0 || *stride == 0 {
        return Err(ProxyError::Other(format!(
            "invalid dmabuf frame geometry={width}x{height}, stride={stride}"
        )));
    }

    // 布局判断：解析 modifier 布局。LINEAR（vendor NONE，或 NVIDIA pitch）
    // 直接 mmap 读；NVIDIA tiled/压缩布局（TEGRA_TILED / BLOCK_LINEAR_2D）
    // 布局规则专有（GOB/sector/PageKind/SectorLayout 无公开文档），CPU 无法
    // 解码，报错 skip（不保存错乱图片）；其他 vendor 的 tiled/压缩布局同样
    // 报错。调研详见 /me/test/capture-decode-research.md。
    let vendor = (modifier >> 56) & 0xff;
    let layout = parse_nvidia_modifier(*modifier);
    if vendor != MOD_VENDOR_NONE && vendor != MOD_VENDOR_NVIDIA {
        return Err(ProxyError::Other(format!(
            "dmabuf modifier {modifier:#018x} has vendor {vendor:#x}; tiled/compressed layouts are not CPU-readable"
        )));
    }
    if let Some(err) = nvidia_layout_error(*modifier, &layout) {
        return Err(err);
    }
    // 调试：记录 modifier 布局解析结果（AUTOMATE_PROXY_DEBUG 时）。
    if super::proxy_debug_enabled() {
        eprintln!(
            "dmabuf layout: modifier={modifier:#018x} vendor={vendor:#x} layout={layout:?}"
        );
    }

    let len = *offset as usize + (*stride as usize) * (*height as usize);
    if len == 0 {
        return Err(ProxyError::Other("dmabuf frame length is zero".into()));
    }

    // 只读 mmap dmabuf 并拷贝帧。fd 是 GPU 分配的 GEM 对象（NVIDIA 支持
    // mmap，linear 布局 CPU 直接可读）。
    let fd = fd.as_raw_fd();
    // SAFETY: fd 是拥有的、打开的 dmabuf 描述符，len 已校验为正。
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(ProxyError::Other(format!(
            "mmap of the dmabuf fd failed ({len} bytes): {}",
            std::io::Error::last_os_error()
        )));
    }

    let result = decode_dmabuf_frame(
        mapped as *const u8,
        *offset,
        *width,
        *height,
        *stride,
        *format,
        *flags,
    );

    // 调试：dump 原始字节（AUTOMATE_DUMP_RAW，feature debug）。
    maybe_dump_raw(frame, mapped as *const u8);

    // SAFETY: mapped 来自上面成功的 mmap，解码完成后以相同长度解除映射。
    unsafe {
        libc::munmap(mapped, len);
    }

    let rgb = result?;
    Ok(CapturedFrame {
        width: *width as u32,
        height: *height as u32,
        rgb,
        stride: *stride as u32,
    })
}

/// 解码 B-G-R-(A/X) 行到 RGB（行主序 width*height*3）。
fn decode_shm_frame(
    base: *const u8,
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
    format: u32,
) -> Result<Vec<u8>, ProxyError> {
    match format {
        WL_SHM_FORMAT_ARGB8888 | WL_SHM_FORMAT_XRGB8888 => {}
        other => {
            return Err(ProxyError::Other(format!(
                "unsupported wl_shm format {other:#x} (only ARGB8888/XRGB8888 are decoded)"
            )));
        }
    }

    let w = width as usize;
    let h = height as usize;
    let stride = stride as usize;
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        // SAFETY: 调用方已按 pool 大小校验 offset + stride * height。y 小于
        // height，slice 上限取一行有效字节。
        let row = unsafe {
            std::slice::from_raw_parts(
                base.add(offset as usize + y * stride),
                stride.min(w * 4),
            )
        };
        for x in 0..w {
            let px = x * 4;
            if px + 2 >= row.len() {
                break;
            }
            // 小端 ARGB/XRGB => 字节是 B, G, R, (A/X)。
            let b = row[px];
            let g = row[px + 1];
            let r = row[px + 2];
            let dst = (y * w + x) * 3;
            rgb[dst] = r;
            rgb[dst + 1] = g;
            rgb[dst + 2] = b;
        }
    }
    Ok(rgb)
}

/// 解码 dmabuf 像素到 RGB（行主序 width*height*3）。
///
/// y_invert flag 置位时行序翻转（GPU 缓冲常见 bottom-up 布局）。
fn decode_dmabuf_frame(
    base: *const u8,
    offset: u32,
    width: i32,
    height: i32,
    stride: u32,
    format: u32,
    flags: u32,
) -> Result<Vec<u8>, ProxyError> {
    const Y_INVERT: u32 = 1;

    let w = width as usize;
    let h = height as usize;
    let stride = stride as usize;
    let y_inverted = flags & Y_INVERT != 0;

    // 每像素字节数（32bpp 格式 4 字节，RGB565 2 字节）。
    let bpp = match format {
        DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 | DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => 4,
        DRM_FORMAT_RGB565 => 2,
        other => {
            return Err(ProxyError::Other(format!(
                "unsupported dmabuf format {other:#x} (only 32bpp XRGB/ARGB/XBGR/ABGR and RGB565 are decoded)"
            )));
        }
    };

    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        // y_invert：GPU 缓冲从底行开始存，翻转行序。
        let src_y = if y_inverted { h - 1 - y } else { y };
        // SAFETY: 调用方已校验 offset + stride * height 在映射内；stride >= w*bpp
        //（stride 是实际行宽，含对齐 padding）。
        let row = unsafe {
            std::slice::from_raw_parts(
                base.add(offset as usize + src_y * stride),
                stride.min(w * bpp),
            )
        };
        for x in 0..w {
            let px = x * bpp;
            if px + bpp > row.len() {
                break;
            }
            let (b, g, r) = match format {
                // 小端：XRGB/ARGB 字节序是 B, G, R, X/A；XBGR/ABGR 是 R, G, B, X/A。
                DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => (row[px], row[px + 1], row[px + 2]),
                DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => (row[px + 2], row[px + 1], row[px]),
                // RGB565（小端）：byte0 = G:R[4:0]（低 3 位 G），byte1 = B:R[4:0]。
                DRM_FORMAT_RGB565 => {
                    let v = u16::from_le_bytes([row[px], row[px + 1]]);
                    let r5 = (v >> 11) as u8;
                    let g6 = ((v >> 5) & 0x3f) as u8;
                    let b5 = (v & 0x1f) as u8;
                    (b5, g6, r5)
                }
                _ => unreachable!(),
            };
            let dst = (y * w + x) * 3;
            rgb[dst] = r;
            rgb[dst + 1] = g;
            rgb[dst + 2] = b;
        }
    }
    Ok(rgb)
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    /// parse_nvidia_modifier：实测 modifier 解析（drm_fourcc.h 位段）。
    #[test]
    fn parse_nvidia_modifier实测() {
        // bevy（Vulkan，RTX 5090）：0x0300000000e08014
        //   → BlockLinear2D{c:1, s:1, g:2, k:8, h:4}
        assert_eq!(
            parse_nvidia_modifier(0x0300_0000_00e0_8014),
            NvidiaLayout::BlockLinear2D { c: 1, s: 1, g: 2, k: 8, h: 4 }
        );
        // PvZ（wine/proton）：0x0300000000606014
        //   → BlockLinear2D{c:0, s:1, g:2, k:6, h:4}
        assert_eq!(
            parse_nvidia_modifier(0x0300_0000_0060_6014),
            NvidiaLayout::BlockLinear2D { c: 0, s: 1, g: 2, k: 6, h: 4 }
        );
        // TEGRA_TILED：params == 1
        assert_eq!(
            parse_nvidia_modifier(0x0300_0000_0000_0001),
            NvidiaLayout::TegraTiled
        );
        // vendor NONE（LINEAR）→ Linear
        assert_eq!(parse_nvidia_modifier(0x0000_0000_0000_0000), NvidiaLayout::Linear);
        // NVIDIA vendor 但 params bit4 == 0 且 params != 1 → Linear（非 block-linear）
        assert_eq!(
            parse_nvidia_modifier(0x0300_0000_0000_0002),
            NvidiaLayout::Linear
        );
        // 16BX2_BLOCK(v) = BLOCK_LINEAR_2D(0,0,0,0,v)：h=v，其余 0
        assert_eq!(
            parse_nvidia_modifier(0x0300_0000_0000_0010 | 3),
            NvidiaLayout::BlockLinear2D { c: 0, s: 0, g: 0, k: 0, h: 3 }
        );
    }

    /// nvidia_layout_error：Linear 无错误；tiled/压缩布局报错且信息含布局与原因。
    #[test]
    fn nvidia_layout_error_messages() {
        // Linear → None
        assert!(nvidia_layout_error(0, &NvidiaLayout::Linear).is_none());

        // TegraTiled → 报错含 TEGRA_TILED
        let e = nvidia_layout_error(0x0300_0000_0000_0001, &NvidiaLayout::TegraTiled).unwrap();
        let msg = format!("{e}");
        assert!(msg.contains("TEGRA_TILED"), "{msg}");

        // BLOCK_LINEAR_2D 各压缩类型 → 报错含布局参数与原因
        for (c, expect) in [
            (0u8, "uncompressed tiled"),
            (1, "ROP/3D"),
            (2, "ROP/3D"),
            (3, "CDE"),
            (4, "CDE"),
        ] {
            let layout = NvidiaLayout::BlockLinear2D { c, s: 1, g: 2, k: 8, h: 4 };
            let e = nvidia_layout_error(0x0300_0000_00e0_8014, &layout).unwrap();
            let msg = format!("{e}");
            assert!(msg.contains("BLOCK_LINEAR_2D"), "{msg}");
            assert!(msg.contains(&format!("c:{c}")), "{msg}");
            assert!(msg.contains(expect), "{msg}");
        }
    }
}
