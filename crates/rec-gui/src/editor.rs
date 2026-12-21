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

// ------------------------------------------------------------------ 选区（批量选取）

/// 选区（批量选取，主人需求 2026-12-21 ②）：anchor = 锚点（普通点击重置为
/// 当前项），focus = 当前焦点项。选区 = [min(anchor,focus), max(anchor,focus)]
/// 连续索引闭区间；shift 点击只移动 focus（扩展/收缩选区），普通点击重置
/// anchor+focus（回到单选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// 锚点（选区起点参考：普通点击时重置）。
    pub anchor: usize,
    /// 焦点项（shift 点击移动它；选区 = anchor..=focus 的连续区间）。
    pub focus: usize,
}

impl Selection {
    /// 单选（普通点击）：锚点 = 焦点 = idx。
    pub fn single(idx: usize) -> Self {
        Self { anchor: idx, focus: idx }
    }

    /// shift 点击扩展：锚点不变，焦点移到 idx（选区 = anchor..=idx 或反向）。
    pub fn extend_to(self, idx: usize) -> Self {
        Self { anchor: self.anchor, focus: idx }
    }

    /// 选区闭区间 (start, end)（升序）。
    pub fn range(self) -> (usize, usize) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }

    /// 是否包含索引 idx。
    pub fn contains(self, idx: usize) -> bool {
        let (a, b) = self.range();
        a <= idx && idx <= b
    }
}
