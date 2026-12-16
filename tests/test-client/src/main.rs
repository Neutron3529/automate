// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! automate 测试客户端：验证嵌套 compositor 的渲染与输入路由。
//!
//! - 渲染：每帧动画（移动斜纹 + 帧计数条），证明 frame callback 与缓冲提交正常；
//! - 指针：十字线跟随鼠标位置，点击切换调色板并闪白，stdout 打印事件（验证路由与坐标）；
//! - 键盘：打印 raw keycode 与 utf8，并在右上角画一个按键色块（验证键盘焦点与按键送达）。
//!
//! 用法：`automate -- ./automate-test-client`（WAYLAND_DISPLAY 由 automate 注入），
//! 或手动 `WAYLAND_DISPLAY=wayland-N automate-test-client`。

use std::error::Error;

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_shm, delegate_seat, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    reexports::{
        calloop,
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
        },
    },
    seat::{
        keyboard::{Keymap, KeyEvent, KeyboardHandler, Keysym, Modifiers, RepeatInfo},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::Buffer, slot::SlotPool, Shm, ShmHandler},
};
use tracing::info;
use tracing_subscriber::EnvFilter;
use wayland_client::{Connection, QueueHandle};

const FALLBACK_W: u32 = 480;
const FALLBACK_H: u32 = 320;

/// shm 缓冲池容量（2 MiB；SlotPool::new 的池大小参数）。
const SHM_POOL_BYTES: usize = 2 * 1024 * 1024;

/// 点击循环切换的背景调色板（RGB）。
const PALETTES: [(u8, u8, u8); 8] = [
    (20, 24, 60),
    (60, 20, 24),
    (20, 60, 24),
    (50, 50, 16),
    (16, 50, 50),
    (40, 16, 50),
    (24, 40, 24),
    (56, 32, 8),
];

fn main() -> Result<(), Box<dyn Error>> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,automate_test_client=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let conn = Connection::connect_to_env()?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();
    let mut event_loop: calloop::EventLoop<App> = calloop::EventLoop::try_new()?;
    WaylandSource::new(conn.clone(), event_queue)
        .insert(event_loop.handle())
        .unwrap();

    let compositor = CompositorState::bind(&globals, &qh)?;
    let xdg_shell = XdgShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let seat_state = SeatState::new(&globals, &qh);
    let pool = SlotPool::new(SHM_POOL_BYTES, &shm)?;

    let surface = compositor.create_surface(&qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);

    // xdg-shell：窗口创建后必须做一次 initial commit（不带 buffer），
    // compositor 收到 toplevel commit 后才发送 configure（KWin 严格等
    // commit；smithay 嵌套下旧代码靠提前 draw 充当 initial commit，但那
    // 违反 buffer-before-configure 规则）。首次绘制由 configure handler 驱动。
    window.commit();

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state,
        shm,
        pool,
        window,
        width: FALLBACK_W,
        height: FALLBACK_H,
        buffer: None,
        frame: 0,
        palette: 0,
        pointer_pos: None,
        last_key: None,
        click_flash: 0,
        loop_signal: event_loop.get_signal(),
    };

    // 注意：xdg-shell 协议要求「第一次 configure 事件之前不得 attach buffer」。
    // 这里不再提前 draw（旧代码在 event_loop 启动前画一帧，KWin 严格检查会
    // 报 "attached a buffer before configure event" 并杀连接；smithay 嵌套
    // compositor 宽容所以之前没暴露）。首次绘制由 configure handler 驱动，
    // 后续由 frame callback 持续动画。
    event_loop.run(None, &mut app, |_| {})?;
    Ok(())
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    pool: SlotPool,
    window: Window,

    width: u32,
    height: u32,
    buffer: Option<Buffer>,

    frame: u32,
    palette: usize,
    pointer_pos: Option<(f64, f64)>,
    last_key: Option<u32>,
    click_flash: u32,
    loop_signal: calloop::LoopSignal,
}

impl App {
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let width = self.width as usize;
        let height = self.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let stride = self.width as i32 * 4;

        let buffer = self.buffer.get_or_insert_with(|| {
            self.pool
                .create_buffer(
                    self.width as i32,
                    self.height as i32,
                    stride,
                    wl_shm::Format::Argb8888,
                )
                .expect("shm buffer alloc")
                .0
        });

        let canvas = match self.pool.canvas(buffer) {
            Some(canvas) => canvas,
            None => {
                // compositor 还没释放上一块 buffer：双缓冲兜底。
                let (second, canvas) = self
                    .pool
                    .create_buffer(
                        self.width as i32,
                        self.height as i32,
                        stride,
                        wl_shm::Format::Argb8888,
                    )
                    .expect("shm buffer alloc");
                *buffer = second;
                canvas
            }
        };

        let (bg_r, bg_g, bg_b) = PALETTES[self.palette];
        let frame_i = self.frame as i32;
        let flash = self.click_flash > 0;
        let last_key = self.last_key;

        canvas.chunks_exact_mut(4).enumerate().for_each(|(i, chunk)| {
            let x = i % width;
            let y = i / width;
            let (x, y) = (x as i32, y as i32);

            let mut r = bg_r as i32;
            let mut g = bg_g as i32;
            let mut b = bg_b as i32;

            // 移动斜纹：证明帧回调在驱动重绘。
            let stripe = (((x + y + frame_i / 4) % 32) + 32) % 32;
            if stripe < 4 {
                r += 40;
                g += 40;
                b += 60;
            }

            // 十字线：指针位置（表面内坐标）。
            if let Some((px, py)) = self.pointer_pos {
                let (px, py) = (px as i32, py as i32);
                if (x - px).abs() <= 1 || (y - py).abs() <= 1 {
                    r = 240;
                    g = 240;
                    b = 240;
                }
            }

            // 边框。
            if x < 2 || y < 2 || x >= width as i32 - 2 || y >= height as i32 - 2 {
                r = 90;
                g = 160;
                b = 220;
            }

            // 按键色块（右上角 24x24）：颜色由 raw keycode 决定。
            if let Some(code) = last_key {
                let bx = width as i32 - 28;
                if x >= bx && x < bx + 24 && y >= 4 && y < 28 {
                    r = (code % 256) as i32;
                    g = ((code / 7) % 256) as i32;
                    b = ((code * 13) % 256) as i32;
                }
            }

            // 帧计数条（左下角 12 根柱，高度随 frame 变化）。
            let bar_h = (((self.frame % 13) + 1) * 4) as i32;
            if x % 8 < 6 && x / 8 < 12 && y >= height as i32 - bar_h - 4 {
                r = 80;
                g = 220;
                b = 120;
            }

            // 点击闪白。
            if flash && (x + y) % 3 != 0 {
                r = 255;
                g = 255;
                b = 255;
            }

            let argb: u32 = 0xFF000000
                | ((r.clamp(0, 255) as u32) << 16)
                | ((g.clamp(0, 255) as u32) << 8)
                | (b.clamp(0, 255) as u32);
            let arr: &mut [u8; 4] = chunk.try_into().unwrap();
            *arr = argb.to_le_bytes();
        });

        self.frame = self.frame.wrapping_add(1);
        if self.click_flash > 0 {
            self.click_flash -= 1;
        }

        self.window
            .wl_surface()
            .damage_buffer(0, 0, self.width as i32, self.height as i32);
        self.window
            .wl_surface()
            .frame(qh, self.window.wl_surface().clone());
        buffer
            .attach_to(self.window.wl_surface())
            .expect("buffer attach");
        self.window.commit();
    }
}

impl CompositorHandler for App {
    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        // 每个 frame callback 都重绘：持续动画验证渲染管线。
        self.draw(qh);
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.loop_signal.stop();
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        self.buffer = None;
        self.width = configure.new_size.0.map(|v| v.get()).unwrap_or(FALLBACK_W);
        self.height = configure.new_size.1.map(|v| v.get()).unwrap_or(FALLBACK_H);
        info!("configure: {}x{}", self.width, self.height);
        self.draw(qh);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Pointer => {
                self.seat_state.get_pointer(qh, &seat).ok();
                info!("pointer capability bound");
            }
            Capability::Keyboard => {
                self.seat_state.get_keyboard(qh, &seat, None).ok();
                info!("keyboard capability bound");
            }
            Capability::Touch => {}
            _ => {}
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match &event.kind {
                PointerEventKind::Enter { .. } => {
                    info!("pointer enter at {:?}", event.position);
                }
                PointerEventKind::Leave { .. } => {
                    info!("pointer leave");
                    self.pointer_pos = None;
                }
                PointerEventKind::Motion { .. } => {
                    self.pointer_pos = Some(event.position);
                }
                PointerEventKind::Press { button, serial: _, .. } => {
                    info!(
                        "CLICK button={} at ({:.1}, {:.1}) -> palette {}",
                        button,
                        event.position.0,
                        event.position.1,
                        (self.palette + 1) % PALETTES.len()
                    );
                    self.palette = (self.palette + 1) % PALETTES.len();
                    self.click_flash = 8;
                    self.pointer_pos = Some(event.position);
                }
                PointerEventKind::Release { button, .. } => {
                    info!("release button={} at ({:.1}, {:.1})", button, event.position.0, event.position.1);
                }
                PointerEventKind::Axis { .. } => {}
            }
        }
    }
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
    }
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        info!(
            "KEY press raw={} utf8={:?}",
            event.raw_code, event.utf8
        );
        self.last_key = Some(event.raw_code);
    }
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        info!("KEY release raw={}", event.raw_code);
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: u32,
    ) {
    }
    fn update_repeat_info(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: RepeatInfo) {}
    fn update_keymap(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: Keymap<'_>) {}
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);
delegate_seat!(App);
delegate_pointer!(App);
delegate_keyboard!(App);

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
