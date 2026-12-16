// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! bevy-input-client
//!
//! 一个标准的 Wayland 图形程序：用 Bevy 渲染窗口，并把鼠标/键盘输入事件
//! 以单行文本形式持续记录到 stdout，方便后续分析。
//!
//! 事件行格式（timestamp 为程序启动后的毫秒数）：
//!   [12345] MOTION x=123.0 y=456.0
//!   [12345] BUTTON button=272 name=Left state=pressed
//!   [12345] SCROLL delta=(0.0, 1.0) unit=line
//!   [12345] KEY key=42 key_name=Digit4 state=pressed
//!   [12345] FOCUSED
//!   [12345] RESIZED w=800 h=600
//!
//! tiled 布局验证版：主窗口渲染一个有明确空间结构的测试图案（棋盘格 +
//! 行/列编码条 + 四角色块）。如果 capture 把 tiled 布局当 linear 读，
//! 图案会出现周期性的重排/条纹错乱，与原始画面对比即可确认布局问题。

use std::sync::LazyLock;
use std::time::Instant;

use bevy::asset::RenderAssetUsages;
use bevy::image::{
    Image, ImageAddressMode, ImageFilterMode, ImageSampler, ImageSamplerDescriptor,
};
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};

mod keycode;

use bevy::camera::ClearColor;
use bevy::color::Color;
use bevy::ecs::message::MessageReader;
use bevy::input::keyboard::KeyboardInput;
use bevy::input::mouse::{MouseButton, MouseButtonInput, MouseScrollUnit, MouseWheel};
use bevy::input::ButtonState;
use bevy::window::{CursorMoved, Window, WindowFocused, WindowPlugin, WindowResized};

/// 程序启动时刻，用于计算事件时间戳（启动后毫秒数）。
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn ts_ms() -> u128 {
    START.elapsed().as_millis()
}

/// 输出一行事件日志到 stdout（立即 flush，便于管道/文件分析）。
fn log_event(line: String) {
    println!("[{}] {}", ts_ms(), line);
}

/// 把 Bevy/winit 的鼠标按钮映射为 Linux evdev 按钮号（wayland 下的 BTN_* 值）。
/// 例如 Left=0x110(272)、Right=0x111(273)、Middle=0x112(274)。
fn button_code(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 0x110,    // 272 BTN_LEFT
        MouseButton::Right => 0x111,   // 273 BTN_RIGHT
        MouseButton::Middle => 0x112,  // 274 BTN_MIDDLE
        MouseButton::Back => 0x113,    // 275 BTN_SIDE
        MouseButton::Forward => 0x114, // 276 BTN_EXTRA
        MouseButton::Other(n) => n,
    }
}

fn button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "Left",
        MouseButton::Right => "Right",
        MouseButton::Middle => "Middle",
        MouseButton::Back => "Back",
        MouseButton::Forward => "Forward",
        MouseButton::Other(_) => "Other",
    }
}

fn state_str(state: ButtonState) -> &'static str {
    match state {
        ButtonState::Pressed => "pressed",
        ButtonState::Released => "released",
    }
}

/// 鼠标移动：`MOTION x=... y=...`
fn log_cursor_motion(mut reader: MessageReader<CursorMoved>) {
    for ev in reader.read() {
        log_event(format!(
            "MOTION x={:.1} y={:.1}",
            ev.position.x, ev.position.y
        ));
    }
}

/// 鼠标点击：`BUTTON button=<evdev 号> name=<按钮名> state=<pressed|released>`
fn log_mouse_button(mut reader: MessageReader<MouseButtonInput>) {
    for ev in reader.read() {
        log_event(format!(
            "BUTTON button={} name={} state={}",
            button_code(ev.button),
            button_name(ev.button),
            state_str(ev.state)
        ));
    }
}

/// 鼠标滚轮：`SCROLL delta=(x, y) unit=<line|pixel>`
fn log_mouse_wheel(mut reader: MessageReader<MouseWheel>) {
    for ev in reader.read() {
        let unit = match ev.unit {
            MouseScrollUnit::Line => "line",
            MouseScrollUnit::Pixel => "pixel",
        };
        log_event(format!(
            "SCROLL delta=({:.1}, {:.1}) unit={}",
            ev.x, ev.y, unit
        ));
    }
}

/// 键盘按下/释放：`KEY key=<keycode 数值> key_name=<名字> state=<pressed|released>`
///
/// KeyCode 是 `#[repr(u32)]` 枚举，判别值即 bevy/winit 的 keycode 数值；
/// 因含 fieldful 变体无法直接 `as u32`，用 `keycode::key_code_value` 映射。
fn log_keyboard(mut reader: MessageReader<KeyboardInput>) {
    for ev in reader.read() {
        let code = keycode::key_code_value(ev.key_code);
        log_event(format!(
            "KEY key={} key_name={:?} state={}",
            code,
            ev.key_code,
            state_str(ev.state)
        ));
    }
}

/// 窗口聚焦/失焦：`FOCUSED` / `UNFOCUSED`
fn log_window_focus(mut reader: MessageReader<WindowFocused>) {
    for ev in reader.read() {
        if ev.focused {
            log_event("FOCUSED".to_string());
        } else {
            log_event("UNFOCUSED".to_string());
        }
    }
}

/// 窗口尺寸变化：`RESIZED w=... h=...`
fn log_window_resized(mut reader: MessageReader<WindowResized>) {
    for ev in reader.read() {
        log_event(format!(
            "RESIZED w={} h={}",
            ev.width as u32, ev.height as u32
        ));
    }
}

/// 测试图案常量：默认窗口 1280x720（winit 默认值，RESIZED 事件确认）。
const PATTERN_W: u32 = 1280;
const PATTERN_H: u32 = 720;
/// 棋盘格单元格边长（像素）。32x32 棋盘格对 GOB/block 尺寸敏感，
/// 若布局按 N 像素块重排，棋盘格会呈现 N 周期的块状错乱。
const CHECKER_CELL: u32 = 32;
/// 行/列编码条宽度（像素）：左 96 列、上 96 行，灰度编码 x/y 值。
const EDGE_BAND: u32 = 96;
/// 四角标记色块边长（像素）。
const CORNER_BLOCK: u32 = 32;

/// 生成测试图案像素（RGBA8 Unorm，行主序，无 alpha 透明）。
///
/// 布局：
/// - 背景：32x32 棋盘格（黑/白），反推 GOB/block 的块状重排尺寸；
/// - 左侧 96 列：列编码条，灰度 = (x*5)%256，反推列（水平）映射；
/// - 顶部 96 行：行编码条，灰度 = (y*5)%256（覆盖列编码），反推行（垂直）映射；
/// - 四角 32x32 色块：红/绿/蓝/黄，用于目视确认画面朝向（是否翻转）。
fn build_pattern(width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut rgba = vec![0u8; w * h * 4];

    for y in 0..h {
        for x in 0..w {
            // 棋盘格背景：奇偶格黑白交替。
            let (mut r, mut g, mut b) = if (x / CHECKER_CELL as usize + y / CHECKER_CELL as usize) % 2 == 0 {
                (255u8, 255u8, 255u8)
            } else {
                (0u8, 0u8, 0u8)
            };

            // 列编码条：左 EDGE_BAND 列，灰度随 x 线性变化（5 与 256 互质，单射）。
            if (x as u32) < EDGE_BAND {
                let v = (x as u32 * 5 % 256) as u8;
                r = v;
                g = v;
                b = v;
            }
            // 行编码条：上 EDGE_BAND 行，灰度随 y 线性变化（覆盖列编码）。
            if (y as u32) < EDGE_BAND {
                let v = (y as u32 * 5 % 256) as u8;
                r = v;
                g = v;
                b = v;
            }
            // 四角标记色块（最后覆盖，确认画面朝向）。
            let cw = CORNER_BLOCK as usize;
            let is_tl = x < cw && y < cw;
            let is_tr = x >= w - cw && y < cw;
            let is_bl = x < cw && y >= h - cw;
            let is_br = x >= w - cw && y >= h - cw;
            if is_tl {
                (r, g, b) = (255, 0, 0);
            } else if is_tr {
                (r, g, b) = (0, 255, 0);
            } else if is_bl {
                (r, g, b) = (0, 0, 255);
            } else if is_br {
                (r, g, b) = (255, 255, 0);
            }

            let i = (y * w + x) * 4;
            rgba[i] = r;
            rgba[i + 1] = g;
            rgba[i + 2] = b;
            rgba[i + 3] = 255;
        }
    }
    rgba
}

/// Startup：生成图案纹理（NEAREST 采样，避免双线性模糊影响反推精度），
/// spawn 2D camera + 全屏 sprite。
fn setup_pattern(mut commands: Commands, mut images: ResMut<Assets<Image>>) {
    let data = build_pattern(PATTERN_W, PATTERN_H);
    let mut image = Image::new(
        Extent3d {
            width: PATTERN_W,
            height: PATTERN_H,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::default(),
    );
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
        label: Some("tiled-pattern-sampler".to_string()),
        address_mode_u: ImageAddressMode::ClampToEdge,
        address_mode_v: ImageAddressMode::ClampToEdge,
        address_mode_w: ImageAddressMode::ClampToEdge,
        mag_filter: ImageFilterMode::Nearest,
        min_filter: ImageFilterMode::Nearest,
        mipmap_filter: ImageFilterMode::Nearest,
        lod_min_clamp: 0.0,
        lod_max_clamp: 1000.0,
        compare: None,
        anisotropy_clamp: 1,
        border_color: None,
    });
    let handle = images.add(image);
    commands.spawn(Camera2d);
    commands.spawn(Sprite {
        image: handle,
        custom_size: None,
        ..default()
    });
}

fn main() {
    // 无渲染模式（BEVY_NO_RENDER=1）：去掉 RenderPlugin，只留窗口 + 输入。
    // DSH 沙箱无 GPU（/dev/dri 不可见）时 bevy 0.20.1 的自动渲染初始化在
    // wayland + gles 软件渲染下会因 wl_display 不一致 abort（bevy 拿不到
    // 窗口 display handle 传给 wgpu instance）。验收目标是按键事件接收，
    // 渲染非必需；无渲染模式下 winit 窗口照常创建、键盘事件照常进。
    // 注意：tiled 布局验证需要真实画面，测试时不要设置 BEVY_NO_RENDER。
    let no_render = std::env::var_os("BEVY_NO_RENDER").is_some();
    // WindowPlugin 配置用 set 合并进 DefaultPlugins（DefaultPlugins 自带
    // WindowPlugin，再 add_plugins 一次会报 "plugin was already added"）。
    let window_plugin = WindowPlugin {
        primary_window: Some(Window {
            title: "bevy-input-client-test".to_string(),
            ..default()
        }),
        ..default()
    };
    let mut app = App::new();
    if no_render {
        // NO_RENDER 模式：只验收键鼠输入，不要渲染。DefaultPlugins 里的渲染
        // 插件链（CorePipeline/Sprite/Camera/...）在 plugin build 阶段就加载
        // Shader/Mesh 等 asset，disable RenderPlugin 不够——CorePipelinePlugin
        // 是独立插件，build 时 AssetServer::load::<Shader> 会 panic
        // （asset 未初始化）。整条渲染链都 disable 掉。
        app.add_plugins(
            DefaultPlugins
                .build()
                .disable::<bevy::render::RenderPlugin>()
                .disable::<bevy::render::pipelined_rendering::PipelinedRenderingPlugin>()
                .disable::<bevy::core_pipeline::CorePipelinePlugin>()
                .disable::<bevy::post_process::PostProcessPlugin>()
                .disable::<bevy::anti_alias::AntiAliasPlugin>()
                .disable::<bevy::image::ImagePlugin>()
                .disable::<bevy::mesh::MeshPlugin>()
                .disable::<bevy::camera::CameraPlugin>()
                .disable::<bevy::light::LightPlugin>()
                .disable::<bevy::sprite::SpritePlugin>()
                .disable::<bevy::sprite_render::SpriteRenderPlugin>()
                .disable::<bevy::text::TextPlugin>()
                .disable::<bevy::ui::UiPlugin>()
                .disable::<bevy::ui_render::UiRenderPlugin>()
                .disable::<bevy::pbr::PbrPlugin>()
                .disable::<bevy::animation::AnimationPlugin>()
                .disable::<bevy::gizmos::GizmoPlugin>()
                .disable::<bevy::gizmos_render::GizmoRenderPlugin>()
                .set(window_plugin),
        );
        // UiPlugin 被 disable 后 UiScale 资源缺失，ui_widgets 的 text_input
        // system（Res<UiScale> 参数）校验失败 panic；手动补上（plugin group
        // 不能直接 disable::<Group>，disable 只收具体 Plugin）。
        app.init_resource::<bevy::ui::UiScale>();
        // ImagePlugin 被 disable 后 Assets<Image>/Assets<TextureAtlasLayout>
        // 资源缺失，bevy_winit 的 update_cursors system（Res<Assets<...>> 参数）
        // 校验失败 panic；手动注册 asset 类型（只注册资源，不需要 loader）。
        app.init_asset::<bevy::image::Image>();
        app.init_asset::<bevy::image::prelude::TextureAtlasLayout>();
    } else {
        app.add_plugins(DefaultPlugins.set(window_plugin));
    }
    // 给窗口一个背景色，便于确认渲染管线正常工作。
    app.insert_resource(ClearColor(Color::srgb(0.07, 0.08, 0.14)));
    // 图案渲染只在有渲染插件时启用（no_render 模式没有 RenderPlugin，
    // sprite 无法显示；此模式只验收输入事件）。
    if !no_render {
        app.add_systems(Startup, setup_pattern);
    }
    app.add_systems(
            Update,
            (
                log_cursor_motion,
                log_mouse_button,
                log_mouse_wheel,
                log_keyboard,
                log_window_focus,
                log_window_resized,
            ),
        );
    app.run();
}