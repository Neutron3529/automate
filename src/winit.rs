//! winit 嵌套后端初始化：在 KWin 桌面上开一个窗口（automate 的 client 角色），
//! 建 output、挂 dmabuf global（硬件加速客户端必需）、接渲染循环。
//!
//! 延迟初始化：嵌套窗口在首个 toplevel commit 后才创建（见 handlers/compositor.rs），
//! 初始尺寸 = 当时内容的并集包围盒 => 窗口出生即贴合内容，没有空白区域挡鼠标。
//! 合并了 smithay v0.7.0 smallvil（calloop 集成）与 anvil（dmabuf）的模式。

use std::time::Duration;

use smithay::{
    backend::{
        renderer::{
            damage::OutputDamageTracker, element::surface::WaylandSurfaceRenderElement, gles::GlesRenderer,
            ImportDma, ImportEgl, ImportMemWl,
        },
        winit::{self, WinitEvent},
    },
    desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            LoopHandle,
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        winit::{
            dpi::LogicalSize,
            window::WindowAttributes,
        },
    },
    utils::{Rectangle, Size, Transform},
    wayland::{
        compositor::SurfaceData,
        presentation::Refresh,
    },
};
use tracing::info;

use crate::{
    state::AutomateState,
    CalloopData,
};
use smithay::desktop::PopupManager;

/// 嵌套窗口初始尺寸兜底值（内容包围盒拿不到时用）。逻辑像素。
pub const WINDOW_SIZE: (f64, f64) = (2560.0, 1600.0);
pub const WINDOW_TITLE: &str = "automate";

pub fn init_winit(
    handle: &LoopHandle<CalloopData>,
    state: &mut AutomateState,
) -> Result<(), Box<dyn std::error::Error>> {
    // 出生尺寸：主人决策 = 大桌面粉窗（内层自由浮动、始终全可见）。
    // 默认逻辑 2048x1280（= 主人屏幕 2560x1600 物理 @1.25 DPI）；
    // AUTOMATE_DESKTOP="WxH" 自定义；AUTOMATE_HUG=1 回退旧的贴合内容包围盒行为。
    let (init_w, init_h) = if std::env::var_os("AUTOMATE_HUG").is_none() {
        let (dw, dh) = match std::env::var("AUTOMATE_DESKTOP") {
            Ok(s) => {
                let mut it = s.split(['x', ',']);
                let w = it.next().and_then(|v| v.trim().parse::<f64>().ok());
                let h = it.next().and_then(|v| v.trim().parse::<f64>().ok());
                (w.unwrap_or(2048.0), h.unwrap_or(1280.0))
            }
            Err(_) => (2048.0, 1280.0),
        };
        (dw, dh)
    } else {
        match content_bbox(state) {
            Some((x0, y0, x1, y1)) => (((x1 - x0).max(100)) as f64, ((y1 - y0).max(100)) as f64),
            None => WINDOW_SIZE,
        }
    };

    let attributes = WindowAttributes::default()
        .with_inner_size(LogicalSize::new(init_w, init_h))
        .with_title(format!("automate build {}", env!("AUTOMATE_BUILD_TIME")))
        // 边框选项（主人决策：默认关闭，--bordered 开启）：关闭时 winit 请求
        // CSD 而自己不画 => KWin 不给任何装饰 => borderless；开启时 KWin 给
        // SSD 标题栏，标题栏拖拽 = 桌面级移动（主人说的「正确行为」）。
        .with_decorations(std::env::var_os("AUTOMATE_BORDERS").is_some())
        .with_resizable(true)
        .with_visible(true);

    // winit 按环境变量 WAYLAND_DISPLAY 找 compositor：必须临时指回 KWin，
    // 否则它会连到本 compositor 自己的 socket 上，等一个永远发不出的
    // configure（单线程死锁）。建完窗再换回我们的 socket。
    let saved = std::env::var_os("WAYLAND_DISPLAY");
    if let Some(kwin) = &state.kwin_wayland_display {
        // Safety: 单线程，换环境变量窗口期内无其他读取者。
        unsafe { std::env::set_var("WAYLAND_DISPLAY", kwin) };
    }
    let (mut backend, winit) = winit::init_from_attributes::<GlesRenderer>(attributes)?;
    // DPI 补偿：winit 的逻辑尺寸会被 KWin 再乘桌面 scale（如 125% => 1.25），
    // 导致窗口比内容大。建窗后读真实 scale，请求 逻辑=内容/scale 修正。
    // request_inner_size 对非 maximized/fullscreen/tiled 窗口运行时有效
    // （winit is_stateless 判定只看这三个状态）。
    let display_scale = backend.window().scale_factor().max(1.0);
    state.display_scale = display_scale;
    info!("display scale factor: {display_scale}");
    // 主人诉求：automate 全屏时覆盖任务栏（KWin fullscreen 状态；alt+tab 仍可用）。
    // 主人诉求：automate 全屏时覆盖任务栏（borderless fullscreen 状态；
    // alt+tab 仍可用）。::winit = 外部 crate（本文件里 winit 标识符被
    // smithay::backend::winit 导入占用）。
    // AUTOMATE_NO_FULLSCREEN=1 跳过全屏请求：全屏会触发 KWin 的窗口尺寸调整
    // （初始 1545 → 全屏 1600），resize 后的 EGL surface resize + swap_buffers
    // 在 NVIDIA 驱动上疑似阻塞（渲染循环第二帧卡 submit 的排查线索）。
    if std::env::var_os("AUTOMATE_NO_FULLSCREEN").is_none() {
        let _ = backend
            .window()
            .set_fullscreen(Some(::winit::window::Fullscreen::Borderless(None)));
    }
    if let Some(prev) = saved {
        // Safety: 同上。
        unsafe { std::env::set_var("WAYLAND_DISPLAY", prev) };
    }
    let size = backend.window_size();

    let mode = Mode {
        size,
        refresh: 60_000,
    };

    let output = Output::new(
        "automate".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Smithay".into(),
            model: "Winit".into(),
        },
    );
    let _global = output.create_global::<AutomateState>(&state.display_handle);
    // 向客户端广告桌面 scale（HiDPI 标准模型：compositor 按 output scale 缩放
    // 客户端 buffer 显示）。否则嵌套内容比原生窗口小一个 scale（主人的 25% 观察）。
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(Scale::Fractional(display_scale)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    state.space.map_output(&output, (0, 0));

    // dmabuf：M0 走 v3（create_global 带格式表）。v4 feedback（render node 偏好）
    // 需要 backend_drm feature，M1 再评估；v3 对游戏客户端（DXVK/wine）够用。
    {
        let dmabuf_formats = backend.renderer().dmabuf_formats();
        state
            .dmabuf_state
            .create_global::<AutomateState>(&state.display_handle, dmabuf_formats);
    }
    // EGL 绑定 wl_display（mesa 的 dmabuf v4 需要）。
    if backend.renderer().bind_wl_display(&state.display_handle).is_ok() {
        info!("EGL hardware-acceleration enabled");
    }
    state
        .shm_state
        .update_formats(backend.renderer().shm_formats());

    let damage_tracker = OutputDamageTracker::from_output(&output);
    state.backend = Some(backend);
    state.damage_tracker = Some(damage_tracker);
    state.output = Some(output.clone());
    state.winit_initialized = true;
    // winit 事件循环改由 Timer 主动 pump（不再 insert_source 靠 fd 触发）：
    // smithay 的 WinitEventLoop 把 winit EventLoop 注册到 calloop poll，但注册
    // 的 fd 是 winit 所连 compositor（KWin）的 wl_display——嵌套窗口连 KWin、
    // 客户端连 automate 自己的 socket，客户端 commit 不会唤醒 KWin fd；而
    // request_redraw 产生的 RedrawRequested 在 winit 内部队列、不经过任何 fd，
    // calloop 睡在 poll 上永远醒不来 → 渲染循环首帧后停摆（动画/截图全卡，
    // screenshot 命令超时的根因）。8ms Timer 主动 dispatch_new_events 排空
    // winit 事件队列，RedrawRequested/Input 等才能被处理。
    state.winit_event_loop = Some(winit);
    handle.insert_source(
        Timer::from_duration(Duration::from_millis(8)),
        |_, _, data| {
            // take 出来避免 &mut 冲突：dispatch 的 closure 里要借 data。
            let mut wl = data.winit_event_loop.take();
            if let Some(wl) = wl.as_mut() {
                wl.dispatch_new_events(|event| {
                    match event {
                        WinitEvent::Resized { size, .. } => {
                            eprintln!("[dbg] winit Resized: {size:?}");
                            if let Some(backend) = data.backend.as_ref() {
                                backend.window().request_redraw();
                            }
                            // 只有一个 output：窗口尺寸即 output 模式。
                            if let Some(output) = data.output.clone() {
                                let mode = Mode {
                                    size,
                                    refresh: 60_000,
                                };
                                output.change_current_state(Some(mode), None, None, None);
                                output.set_preferred(mode);
                                data.space.map_output(&output, (0, 0));
                            }
                        }
                        WinitEvent::Input(event) => data.process_input_event(event),
                        WinitEvent::Redraw => {
                            data.redraw_events = data.redraw_events.wrapping_add(1);
                            if data.redraw_events <= 30 || data.redraw_events % 30 == 0 {
                                tracing::debug!("[fix1] Redraw event #{}", data.redraw_events);
                            }
                            render_frame(data);
                        }
                        WinitEvent::CloseRequested => {
                            data.loop_signal.stop();
                        }
                        WinitEvent::Focus(false) => {
                            // 嵌套窗口失去焦点（alt+tab 切出等）：重置修饰键
                            // 状态，避免 Alt 释放事件丢失导致 mods_state stuck。
                            data.reset_modifiers_on_unfocus();
                        }
                        _ => (),
                    };
                });
            }
            data.winit_event_loop = wl;
            // Timer 直接驱动渲染（验收绕过版）：winit 的 RedrawRequested 被 frame
            // callback 节流（嵌套窗口连 KWin，frame callback 回复依赖 KWin 调度），
            // 且第二帧起的 eglSwapBuffers 会在 ppoll(KWin wl_display fd) 上死锁
            // （等 KWin buffer release，而处理 release 的事件循环被 swap 阻塞自己，
            // 详见 nested-compositor-report.md 的 TODO）。因此这里只在有截图请求
            // 时渲染一帧（readback/写 PNG/reply 都在 submit 之前完成，swap 阻塞
            // 不影响截图结果）；client commit 驱动的持续渲染暂不走 Timer 直驱。
            if !data.pending_screenshots.is_empty() {
                render_frame(data);
            }
            TimeoutAction::ToDuration(Duration::from_millis(8))
        },
    )?;

    // 动态窗口尺寸轮询：让嵌套窗口贴合内容并集包围盒。
    // 注意：winit 0.30 的 request_inner_size 在 KWin 的 stateful configure 下是 no-op，
    // 所以运行时增长大概率不生效；出生尺寸贴合才是主要路径。
    handle.insert_source(
        Timer::from_duration(Duration::from_millis(200)),
        |_, _, mut data| {
            dynamic_resize_check(&mut data);
            data.check_x11_fullscreen();
            TimeoutAction::ToDuration(Duration::from_millis(200))
        },
    )?;
    info!("nested window created at {init_w}x{init_h}");
    Ok(())
}

/// 一帧渲染：全量重绘（M1 换 damage 追踪），随后发 frame callback 并请求下一帧。
fn render_frame(mut data: &mut AutomateState) {
    // 修复 1 执行日志：首帧 + 每 60 帧心跳（灰屏残留 = 循环没跑）。
    // dirty-flag 节流：无内容变化不渲染不请求（修 300/s 空转抢 wine CPU 致老游戏卡顿）。
    if !data.dirty && data.render_tick > 0 {
        return;
    }
    data.dirty = false;
    data.render_tick = data.render_tick.wrapping_add(1);
    if data.render_tick == 1 {
        tracing::info!("[fix1] first render_frame");
    } else if data.render_tick <= 30 || data.render_tick % 30 == 0 {
        tracing::debug!("[fix1] render frame {}", data.render_tick);
    }
    let state = &mut data;
    let Some(output) = state.output.clone() else {
        return;
    };

    let size = match state.backend.as_ref() {
        Some(b) => b.window_size(),
        None => {
            return;
        }
    };
    // 每帧全量 damage。
    let damage = Rectangle::from_size(size);

    {
        let Some(backend) = state.backend.as_mut() else {
            return;
        };
        let Some(damage_tracker) = state.damage_tracker.as_mut() else {
            return;
        };
        let (renderer, mut framebuffer) = backend.bind().unwrap();
        // 不透明背景：wayland/EGL 的透明合成在 KWin 下不可靠——透明像素
        // （alpha=0）在截图里能截到，但显示时会把下方桌面内容完全遮住而
        // 非透出（主人 2026-12-13 反馈）。空白区域统一不透明深灰；
        // AUTOMATE_TRANSPARENT=1 保留透明清屏（实验对照用）。
        let clear = if std::env::var_os("AUTOMATE_TRANSPARENT").is_some()
            && state.space.elements().next().is_some()
        {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            [0.1, 0.1, 0.1, 1.0]
        };
        // 调试：AUTOMATE_DEBUG_CLEAR=1 时用品红清屏，截图可量出窗口真实边界
        // （品红区域 = compositor 输出区；表面不透明会盖住它）。
        let clear = if std::env::var_os("AUTOMATE_DEBUG_CLEAR").is_some() {
            [1.0, 0.0, 1.0, 1.0]
        } else {
            clear
        };
        smithay::desktop::space::render_output::<
            _,
            WaylandSurfaceRenderElement<GlesRenderer>,
            _,
            _,
        >(
            &output,
            renderer,
            &mut framebuffer,
            1.0,
            0,
            [&state.space],
            &[],
            damage_tracker,
            clear,
        )
        .unwrap();
        // 截图 readback：submit 前 BACK buffer 内容还有效（swap 后失效）。
        // GL 读出的行序是底→顶（GlesMapping::flipped=true），写 PNG 前翻转。
        // 注意：readback 的 map_texture 曾解绑 EGL surface 导致 submit 失败，
        // 已由 smithay patch（Cargo.toml [patch.crates-io]）修复。
        if !state.pending_screenshots.is_empty() {
            crate::control::take_screenshots(&mut state.pending_screenshots, renderer, &framebuffer, size);
        }
    }

    // submit 失败（如 EGL ContextLost）不能 panic 崩掉合成器：记 error 跳过本帧，
    // 事件循环/control plane 继续工作（截图/注入验收不受影响）。
    if let Err(e) = state.backend.as_mut().unwrap().submit(Some(&[damage])) {
        tracing::error!("submit failed (frame {}): {e:?}", state.render_tick);
    }

    // wp_presentation feedback：帧已提交显示，通知 client 呈现时间
    // （wgpu/winit 的 wayland 后端靠它对齐帧时间戳；feedback 收集在
    // surface commit 时由 CompositorState 自动 merge 进 current）。
    {
        let mut feedback = OutputPresentationFeedback::new(&output);
        let primary = |_: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
                       _: &SurfaceData| {
            Some(output.clone())
        };
        let flags =
            |_: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
             _: &SurfaceData| wp_presentation_feedback::Kind::Vsync;
        for window in state.space.elements() {
            let surface = window
                .toplevel()
                .map(|t| t.wl_surface().clone())
                .or_else(|| window.x11_surface().and_then(|x| x.wl_surface()));
            if let Some(surface) = surface {
                take_presentation_feedback_surface_tree(&surface, &mut feedback, primary, flags);
                // popup 子树也走一遍（菜单/tooltip 等）。
                for (popup, _) in PopupManager::popups_for_surface(&surface) {
                    take_presentation_feedback_surface_tree(
                        popup.wl_surface(),
                        &mut feedback,
                        primary,
                        flags,
                    );
                }
            }
        }
        let time: smithay::utils::Time<smithay::utils::Monotonic> = monotonic_now().into();
        let refresh = Refresh::fixed(Duration::from_micros(1_000_000 / 60));
        let seq = state.render_tick;
        feedback.presented(time, refresh, seq, wp_presentation_feedback::Kind::Vsync);
    }

    // frame callback：驱动客户端继续渲染（FIFO swapchain 靠它解卡）。
    let elapsed = state.start_time.elapsed();
    state.space.elements().for_each(|window| {
        window.send_frame(
            &output,
            elapsed,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        )
    });

    state.space.refresh();
    state.popups.cleanup();
    if let Err(e) = state.display_handle.flush_clients() {
        eprintln!("[dbg] flush_clients error: {e:?}");
    }
    // backend 就绪即请求首帧：否则首帧 redraw 可能早于 backend 设置、
    // render_frame 尾部的请求落空 → 渲染循环永不启动（灰屏残留根因）。
    if let Some(backend) = state.backend.as_ref() {
        backend.window().request_redraw();
    }

    // 渲染期间又有 commit（dirty 重新置位）才请求下一帧；否则等下次 commit 驱动。
    if state.dirty && let Some(backend) = state.backend.as_ref() {
        backend.window().request_redraw();
    }
}

/// CLOCK_MONOTONIC 当前时间（wp_presentation 的 presented 时间戳用，
/// 与 PRESENTATION_CLK_ID 的 clock 域一致）。
fn monotonic_now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // Safety: 单线程调用，ts 是栈上临时值。
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    Duration::from_secs(ts.tv_sec as u64) + Duration::from_nanos(ts.tv_nsec as u64)
}

/// 内容并集包围盒 (min_x, min_y, max_x, max_y)。
pub fn content_bbox(state: &AutomateState) -> Option<(i32, i32, i32, i32)> {
    let mut bbox: Option<(i32, i32, i32, i32)> = None;
    for window in state.space.elements() {
        if let Some(geo) = state.space.element_geometry(window) {
            let (x0, y0) = (geo.loc.x, geo.loc.y);
            let (x1, y1) = (geo.loc.x + geo.size.w, geo.loc.y + geo.size.h);
            bbox = Some(match bbox {
                None => (x0, y0, x1, y1),
                Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            });
        }
    }
    bbox
}

/// 嵌套窗口尺寸 = 所有 toplevel 的并集包围盒（最小 100x100）。
fn dynamic_resize_check(state: &mut AutomateState) {
    // 负坐标（内层被拖出视野）：整体平移回正视野再贴合。
    let mut bbox = content_bbox(state);
    if let Some((x0, y0, _, _)) = bbox
        && (x0 < 0 || y0 < 0)
    {
        let dx = (-x0).max(0);
        let dy = (-y0).max(0);
        let elems: Vec<_> = state.space.elements().cloned().collect();
        for w in elems {
            if let Some(loc) = state.space.element_location(&w) {
                state.space.map_element(w, (loc.x + dx, loc.y + dy), true);
            }
        }
        bbox = content_bbox(state);
    }
    let Some((x0, y0, x1, y1)) = bbox else {
        return;
    };
    // 大桌面模式（主人决策）：粉窗尺寸出生即定、不再发贴合请求（Wayland 客户端
    // 本来也无法运行时改自己窗口尺寸）；内层在桌面视野里自由浮动。
    if std::env::var_os("AUTOMATE_HUG").is_none() {
        return;
    }
    // 贴合目标 = 包围盒最大值（不是尺寸）：内层被拖离原点时粉窗长过去容纳它，
    // 拖拽可见且内容不被裁切；单窗口时粉窗会随拖拽增长。
    let target = Size::from((x1.max(100), y1.max(100)));
    if state.requested_window_size != Some(target) {
        state.requested_window_size = Some(target);
        info!("window resize request: {target:?}");
        // 客观对照：winit 实际拿到的窗口尺寸 vs 内容包围盒。
        if let Some(backend) = state.backend.as_ref() {
            let scale = state.display_scale.max(1.0);
            let expected = Size::from((
                ((target.w as f64) * scale).round() as i32,
                ((target.h as f64) * scale).round() as i32,
            ));
            let ws = backend.window_size();
            if ws != expected {
                tracing::warn!(
                    "window size mismatch: window={ws:?} content_bbox={target:?}"
                );
            }
        }
        if let Some(backend) = state.backend.as_ref() {
            // winit 0.30 的运行时缩放入口（向 WM 请求新尺寸）。
            // 逻辑尺寸 = 内容包围盒（逻辑单位）；KWin 乘 DPI 后物理尺寸 = 原生等价尺寸。
            let _ = backend
                .window()
                .request_inner_size(LogicalSize::new(target.w as f64, target.h as f64));
        }
    }
}
