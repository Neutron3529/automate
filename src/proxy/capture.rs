//! capture.rs —— wl_shm 帧捕获（见 DESIGN.md 3.2 / 7.6）。
//!
//! proxied app 把渲染结果 attach 到它的 surface 上。软件渲染的应用（cairo
//! 等）用的是 `wl_shm` buffer：共享内存 pool + offset/stride/format。我们直接
//! 从 pool 的 fd 读像素——不需要 compositor 往返、不需要 portal、不需要授权，
//! 且与窗口是否在前台无关。
//!
//! 机制参考 agent-seat-linux 的 seat/capture.rs，自研实现；返回裸 RGB
//! （types::CapturedFrame），不依赖 image crate（复用边界保持最小）。

use std::os::fd::{AsFd, AsRawFd};

use super::conn::Conn;
use super::types::{CapturedFrame, ProxyError};

/// wl_shm 可解码格式（小端，所以 ARGB8888 是 B-G-R-A 字节序）。
const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;

/// 一帧读回所需的 fd + 几何（从 conn 锁内复制出来，锁外读）。
pub(crate) struct OwnedShmFrame {
    pub fd: std::os::fd::OwnedFd,
    pub pool_size: i32,
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: u32,
}

/// 选最可能是 app 主窗口的 surface：最大 attached shm buffer，commit 次数
/// 只做平局裁决。启动图标/splash helper 的 commit 次数可能远超最终主窗口，
/// 所以不能只用 commit 次数（agent-seat 同款教训）。
///
/// 返回 owned 数据（dup fd + 复制元数据），调用方锁外读。
pub(crate) fn primary_shm_frame(conn: &Conn) -> Option<OwnedShmFrame> {
    let mut best: Option<(i64, u64, &super::conn::ShmFrame)> = None;
    for state in conn.surfaces.values() {
        let Some(attached) = state.attached.as_ref() else {
            continue;
        };
        let area = i64::from(attached.width.max(0)) * i64::from(attached.height.max(0));
        match &best {
            Some((best_area, best_commits, _))
                if (*best_area, *best_commits) >= (area, state.commit_count) => {}
            _ => best = Some((area, state.commit_count, attached)),
        }
    }
    best.map(|(_, _, frame)| OwnedShmFrame {
        fd: super::conn::dup_fd(frame.fd.as_fd()),
        pool_size: frame.pool_size,
        offset: frame.offset,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        format: frame.format,
    })
}

/// 从 shm pool fd 读当前帧并解码为 RGB（mmap 只读 + 拷贝 + munmap）。
pub(crate) fn read_shm_frame(frame: &OwnedShmFrame) -> Result<CapturedFrame, ProxyError> {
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

    let result = decode_frame(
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

/// 解码 B-G-R-(A/X) 行到 RGB（行主序 width*height*3）。
fn decode_frame(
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