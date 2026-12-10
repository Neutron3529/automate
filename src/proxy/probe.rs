//! probe.rs —— upstream 输出探测（bridge Xwayland `-geometry`/`-dpi` 参数来源）。
//!
//! 为什么需要探测（根因，2026-12-10 分辨率排查结论）：
//! - bridge Xwayland 是 rootful 模式，Xwayland 源码（24.1.15 xwl_screen_init）
//!   中 rootful 恒 `use_fixed_size = 1`，screen 尺寸 = `-geometry` 指定值，
//!   缺省 640x480；fixed output 模式下 `apply_output_change` **不会**用
//!   wl_output/zxdg_output 事件更新 screen 尺寸（只 RRTellChanged）。
//! - `-fullscreen` 只是设 fullscreen 标志：Xwayland 用 viewport 把
//!   640x480 的 root window surface 缩放到 output 逻辑尺寸显示，但 X server
//!   报告的 screen 尺寸保持 640x480 → X11 应用（wine/PvZ）看到 640x480 屏幕，
//!   分辨率过低（游戏黑屏/异常的直接诱因之一）。
//! - 修复（主人裁定）：bridge 只 `-geometry <物理分辨率>` + `-dpi <本机 DPI>`，
//!   不用 `-fullscreen`（viewport 缩放会让画面模糊）。
//!
//! 探测内容：连 upstream compositor socket，收 wl_output.mode（物理分辨率，
//! `-geometry` 用；geometry 事件给的是位置+物理毫米尺寸，不是像素分辨率）+
//! zxdg_output_v1.logical_size（逻辑分辨率，算本机 DPI 用）。
//! DPI = round(96 * 物理宽 / 逻辑宽)（X11 基准 96 DPI，125% 缩放 → 120 DPI）。
//!
//! 复用边界：本模块只依赖 wayland-client / wayland-protocols（DESIGN.md 2），
//! 不引用 automate 专属类型；upstream socket 路径由调用方传入。

use std::path::Path;
use std::time::{Duration, Instant};

use wayland_client::{
    protocol::{wl_output, wl_registry},
    Connection, Dispatch, QueueHandle,
    globals::{registry_queue_init, GlobalListContents},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{Event as ZxdgOutputEvent, ZxdgOutputV1},
};

use super::types::{ProxyError, Result};

/// 探测结果：物理分辨率 + 本机 DPI（bridge Xwayland `-geometry`/`-dpi` 参数）。
#[derive(Debug, Clone, Copy)]
pub struct ProbeInfo {
    /// 物理分辨率宽（wl_output.mode，如 2560）。
    pub phys_width: u32,
    /// 物理分辨率高（wl_output.mode，如 1600）。
    pub phys_height: u32,
    /// 本机 DPI = round(96 * 物理宽 / 逻辑宽)（125% 缩放 → 120）。
    pub dpi: u32,
}

/// 探测状态（事件回调收集）。
struct ProbeState {
    /// wl_output.mode 的物理尺寸 (宽, 高)。
    phys: Option<(i32, i32)>,
    /// zxdg_output_v1.logical_size 的逻辑尺寸 (宽, 高)。
    logical: Option<(i32, i32)>,
    /// zxdg_output done（一轮反馈完成）。
    done: bool,
}

impl Dispatch<wl_output::WlOutput, ()> for ProbeState {
    fn event(
        state: &mut ProbeState,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<ProbeState>,
    ) {
        // mode：当前显示模式的宽/高（物理分辨率，-geometry 参数用）。
        // 注意 geometry 事件给的是位置 + 物理毫米尺寸（physical_width/height），
        // 不是像素分辨率；分辨率在 mode 事件。
        if let wl_output::Event::Mode {
            width, height, ..
        } = event
        {
            state.phys = Some((width, height));
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for ProbeState {
    fn event(
        _state: &mut ProbeState,
        _proxy: &ZxdgOutputManagerV1,
        _event: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<ProbeState>,
    ) {
        // zxdg_output_manager_v1 是纯 manager（无事件），bind 要求 Dispatch impl。
    }
}

impl Dispatch<ZxdgOutputV1, ()> for ProbeState {
    fn event(
        state: &mut ProbeState,
        _proxy: &ZxdgOutputV1,
        event: ZxdgOutputEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<ProbeState>,
    ) {
        match event {
            // logical_size：逻辑分辨率（DPI 计算用）。
            ZxdgOutputEvent::LogicalSize { width, height } => {
                state.logical = Some((width, height));
            }
            ZxdgOutputEvent::Done => {
                state.done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ProbeState {
    fn event(
        _state: &mut ProbeState,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<ProbeState>,
    ) {
        // 初始 global 列表由 registry_queue_init 处理；动态 global 变化
        // （热插拔输出）探测窗口内不关心，空实现即可。
    }
}

/// 探测 upstream compositor 的输出尺寸 + 本机 DPI。
///
/// 流程：连 upstream socket → registry_queue_init（收初始 globals）→ bind
/// wl_output + zxdg_output_manager → get_xdg_output → roundtrip（等 server
/// 处理完请求 + 收全部响应事件）→ 500ms 兜底轮询。失败返回 Err，调用方决定
/// fallback（如 640x480/96）或降级。
pub fn probe_upstream_output(socket: &Path) -> Result<ProbeInfo> {
    let stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|e| ProxyError::Socket(format!("probe upstream connect: {e}")))?;
    let conn = Connection::from_socket(stream)
        .map_err(|e| ProxyError::Socket(format!("probe upstream handshake: {e}")))?;
    let (globals, mut queue) = registry_queue_init::<ProbeState>(&conn)
        .map_err(|e| ProxyError::Socket(format!("probe registry init: {e}")))?;

    // bind wl_output（收 mode：物理分辨率）。版本取 1..=4（wl_output v4 起
    // 有 description；mode 从 v1 就有）。
    let output = globals
        .bind::<wl_output::WlOutput, _, _>(&queue.handle(), 1..=4, ())
        .map_err(|e| ProxyError::Socket(format!("probe bind wl_output: {e}")))?;
    // bind zxdg_output_manager（get_output 收 logical_size：逻辑分辨率）。
    // 版本取 1..=3（logical_size 从 v1 就有，name 是 v3）。
    let mgr = globals
        .bind::<ZxdgOutputManagerV1, _, _>(&queue.handle(), 1..=3, ())
        .map_err(|e| ProxyError::Socket(format!("probe bind zxdg_output_manager: {e}")))?;
    // get_xdg_output 签名（wayland-scanner 生成）：(output, qh, udata)。
    mgr.get_xdg_output(&output, &queue.handle(), ());
    // flush：bind/get 请求要发送到 server 才会触发事件回送（dispatch_pending
    // 只处理已收到事件，不自动 flush）。
    queue
        .flush()
        .map_err(|e| ProxyError::Socket(format!("probe flush: {e}")))?;

    let mut state = ProbeState {
        phys: None,
        logical: None,
        done: false,
    };
    // roundtrip：flush + 等 server 处理完 bind/get 请求 + 读全部响应事件并
    // dispatch。wl_output/zxdg_output 事件是 bind 的响应（server 处理 bind 时
    // 发送，早于后续 sync 回调），roundtrip 后应已全部收到。
    queue
        .roundtrip(&mut state)
        .map_err(|e| ProxyError::Socket(format!("probe roundtrip: {e}")))?;
    // 兜底：事件若分批到达（roundtrip 后仍有残留），再 dispatch 一轮 + 短轮询。
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if state.done && state.phys.is_some() && state.logical.is_some() {
            break;
        }
        let _ = queue.dispatch_pending(&mut state);
        std::thread::sleep(Duration::from_millis(10));
    }

    let (phys_w, phys_h) = state
        .phys
        .ok_or_else(|| ProxyError::Other("probe: no wl_output mode event".into()))?;
    let (log_w, _log_h) = state
        .logical
        .ok_or_else(|| ProxyError::Other("probe: no zxdg_output logical_size event".into()))?;
    if phys_w <= 0 || phys_h <= 0 || log_w <= 0 {
        return Err(ProxyError::Other(format!(
            "probe: invalid output size phys={phys_w}x{phys_h} logical={log_w}"
        )));
    }
    // DPI = 96 * 物理宽 / 逻辑宽（X11 基准 96 DPI；本机 125% 缩放 → 120）。
    let dpi = (96.0 * f64::from(phys_w) / f64::from(log_w)).round() as u32;
    Ok(ProbeInfo {
        phys_width: phys_w as u32,
        phys_height: phys_h as u32,
        dpi,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_calculation_matches_host_scale() {
        // 本机 2560x1600 @ 125% 缩放：逻辑 2048x1280 → DPI = 96*2560/2048 = 120。
        let phys_w = 2560i32;
        let log_w = 2048i32;
        let dpi = (96.0 * f64::from(phys_w) / f64::from(log_w)).round() as u32;
        assert_eq!(dpi, 120);

        // 100% 缩放：逻辑 = 物理 → DPI = 96。
        let dpi = (96.0f64 * 1920.0 / 1920.0).round() as u32;
        assert_eq!(dpi, 96);

        // 150% 缩放：2560/1707（round）≈ 96*1.5 = 144。
        let dpi = (96.0f64 * 2560.0 / (2560.0f64 / 1.5)).round() as u32;
        assert_eq!(dpi, 144);
    }
}
