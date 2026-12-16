// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! editor.rs —— 录制文件加载/保存 + 编辑操作封装（GUI 层薄封装）。
//!
//! 编辑逻辑全部委托 rec_core::edit（事件增删改 / 标记 / 裁剪 / pacing / 校验），
//! 本模块只做「路径 -> Recording / Recording -> 路径」的 IO + 错误转字符串。

use std::path::Path;

use rec_core::Recording;

/// 加载录制文件（JSON -> Recording；版本/结构校验失败报字符串错误）。
pub fn load_recording(path: &str) -> Result<Recording, String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("file not found: {path}"));
    }
    let rec = rec_core::parse_recording(p).map_err(|e| e.to_string())?;
    // 加载即校验（GUI 展示校验结果，不阻断加载——空录制也可编辑）。
    Ok(rec)
}

/// 保存录制（Recording -> JSON；先校验，校验错误返回 Err 不写盘）。
pub fn save_recording(path: &str, rec: &Recording) -> Result<(), String> {
    let errs = rec_core::validate(rec);
    if !errs.is_empty() {
        return Err(format!("validate failed: {}", errs.join("; ")));
    }
    let json = serde_json::to_string_pretty(rec).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("write {path}: {e}"))
}

/// 事件摘要（GUI 列表行文本，委托 rec_core::edit::event_summary）。
pub fn event_line(rec: &Recording, idx: usize) -> String {
    match rec.events.get(idx) {
        Some(ev) => format!("{idx}: {}", rec_core::edit::event_summary(ev)),
        None => format!("{idx}: <out of range>"),
    }
}