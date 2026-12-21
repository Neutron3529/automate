// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! rec-gui —— automate 录制图形界面（渲染后端 feature gate 切换）。
//!
//! 主人中期目标「编辑录制内容的图形界面」交付物（2026-12-11）+ 主人要求
//! （2026-12-21）「尝试给 rec-gui 做一个 gpui 渲染的版本（使用 feature gate 切换）」
//! + 主人重排版需求（2026-12-21）：
//! - 连接控制平面（host/port 输入 + 端口发现（ports 文件夹） + 测试连接）；
//! - 发送录制命令（rec arm / mark start / mark end / rec stop [path] / export，
//!   区域命名分组「录制（rec）」）；
//! - 控制命令（clicker DSL：全局 stop / focus on / focus off / focus show /
//!   windows / capture / play 录制，区域命名分组「控制（clicker）」；run /
//!   run_command / 完整 DSL 由自定义命令框兜底）；
//! - 编辑录制结果（独立「编辑」标签页：加载 JSON -> 事件列表 -> 删除/interp/
//!   移动/插入/Loop/ScaleGap/pacing/按 Mark 裁剪 -> 保存；rec export 响应 JSON
//!   自动解析加载进编辑器）；
//! - 重放录制结果（rec replay <path> [speed]，经控制平面注入；异步提交语义）；
//! - 区域命名分组（分组标题 + 说明文字 + 控件，两个 stop 分属录制/控制区域）；
//! - 按钮悬停提示（GPUI 原生 tooltip / iced tooltip widget）；
//! - 路径输入框（端口目录 / 任意命令 / 录制路径）随窗口自适应缩放；
//! - 鼠标位置显示（shm 读端 seqlock 读，值变化才重绘的按需刷新）；
//! - clear 按钮（automate 异常退出残留检测：ports/<port> + /dev/shm，置红可清理）。
//!
//! 渲染后端 feature gate（主人裁定：iced 移出 default，未选定后端编译报错）：
//! - `--features iced`：iced 渲染（src/iced_app.rs）；
//! - `--features gpui`：GPUI 渲染版本（src/gpui_ui.rs），功能对齐；
//! - 不开任何 feature：编译报错（默认 feature 为空，必须显式选择后端）。
//!
//! 两个后端互斥且至少选一个（依赖层也隔离：iced / gpui 均 optional，开哪个
//! 只编译哪个的依赖树，见 Cargo.toml）；互斥由 compile_error +
//! BACKEND_PROVIDER const 双保险保证。
//!
//! 切换方式：
//! - iced：cargo run -p rec-gui --features iced；
//! - GPUI：cargo run -p rec-gui --features gpui。
//!
//! 架构：两个后端共享 control.rs（TCP 客户端）/ editor.rs（录制 IO）/
//! consts.rs（常量）/ cleanup.rs（残留检测清理）/ mouse_shm.rs（鼠标坐标
//! shm 读端）——协议层修复（2026-12-21 适配 automate 当前控制平面）对两个
//! 渲染后端同时生效；与 automate 解耦（TCP 控制平面协议，见 control.rs）。
//!
//! 用法：cargo run -p rec-gui --features iced（iced）/ cargo run -p rec-gui --features gpui（GPUI）

mod control;
mod editor;
mod consts;
/// automate 异常退出残留检测 + 清理（clear 按钮）：ports/<port> + /dev/shm
/// 残留扫描与清理，两个渲染后端共享（主人需求 2026-12-21）。
mod cleanup;
/// 鼠标坐标共享内存读端（主人裁定 2026-12-21）：rustix::shm 打开 automate
/// 的 /automate-mouse-<pid> + seqlock 读。UI 显示接入见 gpui_ui / iced_app
/// （按需刷新：值变化才重绘）。
mod mouse_shm;

// 渲染后端选择保护（双保险，见 Cargo.toml feature gate 说明）：
// 1. 至少一个后端：未选定任何后端 -> compile_error（默认 feature 为空，
//    cargo run -p rec-gui 不带 --features 时即触发此错误）；
// 2. 至多一个后端：BACKEND_PROVIDER 在每个选中的后端各定义一次，两个 feature
//    同时开启时同名 const 重复定义会触发 rustc "defined multiple times" 错误，
//    机械保证至多一个后端被选中；下面的互斥 compile_error 同时给出友好提示。
#[cfg(not(any(feature = "iced", feature = "gpui")))]
compile_error!(
    "rec-gui: 必须显式选择渲染后端（默认不开任何后端）。iced 用 --features iced，GPUI 用 --features gpui"
);
#[cfg(all(feature = "iced", feature = "gpui"))]
compile_error!(
    "rec-gui: 渲染后端互斥——iced 与 gpui 不能同时开启。只开其一：--features iced 或 --features gpui"
);

// 后端 provider 标记（机械互斥检查）：每个选中的后端各定义一次同名 const；
// 若同时开启 iced 与 gpui，同名定义重复会触发 rustc "defined multiple times"
// 错误，配合上方互斥 compile_error 双保险保证「至多一个后端」。
// const 仅作「定义即检查」标记（重复定义才报错），不参与实际使用，
// allow dead_code 消除未使用警告。
#[cfg(feature = "iced")]
#[allow(dead_code)]
const BACKEND_PROVIDER: () = ();
#[cfg(feature = "gpui")]
#[allow(dead_code)]
const BACKEND_PROVIDER: () = ();

#[cfg(feature = "iced")]
mod iced_app;
#[cfg(feature = "gpui")]
mod gpui_ui;

fn main() {
    #[cfg(feature = "iced")]
    {
        if let Err(e) = iced_app::run() {
            eprintln!("rec-gui 启动失败: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(feature = "gpui")]
    gpui_ui::run();
}

// ------------------------------------------------------------------ 测试（editor 逻辑 + 编辑操作 + 端口发现）

#[cfg(test)]
mod tests {
    use super::*;
    use rec_core::{RecordEvent, Recording};

    /// load/save round-trip：保存的录制加载回来结构一致。
    #[test]
    fn load_save_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rec-gui-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rec.json");
        let rec = Recording {
            version: rec_core::RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 1.0, y: 2.0, delta_ms: 0, interp: true },
                RecordEvent::Button { btn: 0x110, pressed: true, delta_ms: 100, pos: Some([1.0, 2.0]) },
            ],
            pacing: 1.5,
        };
        editor::save_recording(path.to_str().unwrap(), &rec).unwrap();
        let loaded = editor::load_recording(path.to_str().unwrap()).unwrap();
        assert_eq!(loaded, rec);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 编辑操作：interp / loop count / delete / pacing / trim（Mark 裁剪）。
    #[test]
    fn edit_ops() {
        let mut rec = Recording {
            version: rec_core::RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 1.0, y: 2.0, delta_ms: 0, interp: false },
                RecordEvent::Button { btn: 0x110, pressed: true, delta_ms: 100, pos: None },
                RecordEvent::LoopStart { count: 2 },
                RecordEvent::LoopEnd,
            ],
            pacing: 1.0,
        };
        // interp 切换。
        assert!(rec_core::edit::set_interp(&mut rec, 0, true));
        assert!(matches!(rec.events[0], RecordEvent::Motion { interp: true, .. }));
        // loop count。
        assert!(rec_core::edit::set_loop_count(&mut rec, 2, 5));
        // 删除 Button（v2：LoopStart/LoopEnd 两个标记，删除后剩 3 个）。
        assert!(rec_core::edit::delete_event(&mut rec, 1));
        assert_eq!(rec.events.len(), 3);
        // pacing。
        rec_core::edit::set_pacing(&mut rec, 2.0);
        assert_eq!(rec.pacing, 2.0);
        // Mark 裁剪：加 Mark(50)/Mark(200)，trim(0, 150) 后
        // Motion/LoopStart/LoopEnd/Mark(50) 保留（无 delta 标记全保留），Mark(200) 删。
        rec.events.push(RecordEvent::Mark { start: true, delta_ms: 50 });
        rec.events.push(RecordEvent::Mark { start: false, delta_ms: 200 });
        rec_core::edit::trim(&mut rec, 0, 150);
        assert_eq!(rec.events.len(), 4);
        // 校验通过。
        assert!(rec_core::validate(&rec).is_empty());
    }

    /// validate 报错：版本非法 / pacing 非法。
    #[test]
    fn validate_bad() {
        let mut rec = Recording {
            version: 999,
            events: vec![],
            pacing: 1.0,
        };
        assert!(!rec_core::validate(&rec).is_empty());
        rec.version = rec_core::RECORDING_VERSION;
        rec.pacing = -1.0;
        assert!(!rec_core::validate(&rec).is_empty());
    }

    // ------------------------------------------------------------------
    // 端口发现（ports 文件夹存储，主人裁定 2026-12-11：port 单文件 -> ports/<port>）
    // ------------------------------------------------------------------

    /// discover_port：读 ports/ 文件夹（文件名 = 端口号，内容 = pid）：
    /// - 有效端口文件（内容 = 存活 pid）-> 返回端口号；
    /// - crash 残留（pid 不存活）-> 跳过；全部无效/无文件 -> Err；
    /// - 多端口文件 -> 返回最小端口号（升序第一个存活）。
    #[test]
    fn discover_port_reads_ports_folder() {
        let dir = std::env::temp_dir().join(format!("rec-gui-port-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ports")).unwrap();
        let dir_str = dir.to_str().unwrap().to_string();

        // 有效端口文件：内容 = 当前进程 pid（存活）。
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "41419");

        // crash 残留：内容 = 不存在 pid（u32::MAX 远超 pid_max，必不存活）-> 跳过；
        // 41419 仍存活，discover 返回 41419（残留文件不反映真实占用，不返回它）。
        std::fs::write(dir.join("ports").join("44135"), format!("{}\n", u32::MAX)).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "41419", "残留文件应被跳过");

        // 只剩残留文件（44135）：无存活端口 -> Err。
        std::fs::remove_file(dir.join("ports").join("41419")).unwrap();
        assert!(control::discover_port(&dir_str).is_err(), "全残留时应 Err");

        // 恢复有效端口 + 多端口：升序返回最小端口号（40000 < 41419）。
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", std::process::id())).unwrap();
        std::fs::write(dir.join("ports").join("40000"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        // 无效文件：内容非 pid（乱写）-> 跳过。
        std::fs::write(dir.join("ports").join("42000"), "not-a-pid\n").unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        // 非数字文件名（其他文件）-> 跳过。
        std::fs::write(dir.join("ports").join("readme.txt"), "x\n").unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        std::fs::remove_dir_all(&dir).ok();
    }
}
