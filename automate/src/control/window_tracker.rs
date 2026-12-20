// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! 窗口记录 + KRunner Match 查询（kwin feature，主人裁定 2026-12-14）。
//!
//! 用 app_id 自动获取 proxied app 的窗口 UUID：
//! - automate 记录每一个打开的窗口（app_id + 时间戳 + 窗口 UUID）
//! - KRunner Match 接口（org.kde.KWin /WindowsRunner 的 org.kde.krunner1.Match）
//!   按 app_id 查窗口 UUID
//! - 确认窗口关闭后删掉相关记录（截图时 / 新窗口打开时检查）
//!
//! **AI 策略二结合**（主人转述）：automate 预记录 app_id + 时间戳，KRunner Match
//! 只回报 app_id 等于代理预设值、且创建时间在代理启动之后的窗口（零歧义）。
//!
//! **线程约定**：KRunner Match 查询是 D-Bus 同步调用，必须在自动化子线程调用
//! （防止阻塞主线程 calloop），同 screenshot_dbus 的约定。
//!
//! KRunner Match 接口（org.kde.KWin /WindowsRunner）：
//! - Match(s → a(sssuda{sv}))：查询字符串 → 窗口列表
//! - 每个窗口 (sssida{sv}) 实际签名：(icon?, caption, app_id/WM_CLASS, i32 优先级, double, 额外信息)
//! - 第一个字段实际是窗口 UUID（KRunner 的内部 ID，格式 0_{uuid}）

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedValue;

const KWIN_SERVICE: &str = "org.kde.KWin";
const WINDOWS_RUNNER_PATH: &str = "/WindowsRunner";
const KRUNNER1_IFACE: &str = "org.kde.krunner1";
/// KRunner 的 Match 方法名（查询窗口列表；org.kde.krunner1 接口约定）。
const METHOD_MATCH: &str = "Match";

/// 窗口记录：app_id + caption + 窗口 UUID + 创建时间戳（Unix 秒）。
///
/// automate 记录每一个打开的窗口（可能不止一个）；确认窗口关闭后删掉记录。
#[derive(Debug, Clone)]
pub struct WindowRecord {
    /// proxied app 的 app_id（xdg_toplevel.set_app_id 旁路记录，或 WM_CLASS）。
    pub app_id: String,
    /// 窗口标题（KRunner Match 返回的 caption，第二个字段）。
    /// 用途（主人裁定 2026-12-15）：xdg_app_id 与 WM_CLASS 不匹配时按
    /// caption 匹配锁定窗口（bevy：caption == xdg_app_id）。
    pub caption: String,
    /// KWin 窗口 UUID（KRunner Match 返回的内部 ID，格式 0_{uuid}）。
    pub window_uuid: String,
    /// 窗口创建时间戳（Unix 秒；AI 策略二：只回报创建时间在代理启动之后的窗口）。
    pub created_unix: u64,
}

/// 窗口记录表：记录每一个打开的窗口（app_id → 窗口记录列表）。
///
/// 一个 app_id 可能对应多个窗口（主人提醒：窗口可能不止一个），所以用
/// app_id → Vec<WindowRecord>（同一 app_id 的多个窗口）。
#[derive(Debug, Default)]
pub struct WindowTracker {
    /// app_id → 窗口记录列表（同一 app_id 可能多个窗口）。
    records: HashMap<String, Vec<WindowRecord>>,
    /// 代理启动时间戳（Unix 秒；AI 策略二：只回报创建时间在之后的窗口）。
    agent_start_unix: u64,
}

impl WindowTracker {
    /// 新建窗口记录表（记录代理启动时间戳）。
    pub fn new() -> Self {
        Self {
            records: HashMap::new(),
            agent_start_unix: now_unix(),
        }
    }

    /// 记录一个打开的窗口（app_id + caption + 窗口 UUID）。
    pub fn record_window(&mut self, app_id: &str, caption: &str, window_uuid: String) {
        let record = WindowRecord {
            app_id: app_id.to_string(),
            caption: caption.to_string(),
            window_uuid,
            created_unix: now_unix(),
        };
        self.records.entry(app_id.to_string()).or_default().push(record);
    }

    /// 按 app_id 查窗口 UUID 列表（记录表里该 app_id 的所有窗口）。
    pub fn uuids_for_app(&self, app_id: &str) -> Vec<String> {
        self.records
            .get(app_id)
            .map(|rs| rs.iter().map(|r| r.window_uuid.clone()).collect())
            .unwrap_or_default()
    }

    /// 按 caption 查窗口 UUID 列表（caption 匹配，xdg_app_id 不匹配 WM_CLASS 时用）。
    ///
    /// 用途（主人裁定 2026-12-15）：capture 自动锁定 uuid 时，xdg_app_id 与
    /// window_tracker 记录的 WM_CLASS 可能不一致（bevy：xdg_app_id =
    /// "bevy-input-client" vs WM_CLASS = "wayland"），但 caption（窗口标题）
    /// 与 xdg_app_id 相同（bevy caption = "bevy-input-client"），按 caption
    /// 匹配可锁定窗口。遍历所有 app_id 的记录（不限 app_id）。
    pub fn uuids_for_caption(&self, caption: &str) -> Vec<String> {
        self.records
            .values()
            .flatten()
            .filter(|r| r.caption == caption)
            .map(|r| r.window_uuid.clone())
            .collect()
    }

    /// 确认窗口关闭后删掉相关记录（截图时 / 新窗口打开时检查）。
    ///
    /// 对每个记录，用 KRunner Match 查窗口 UUID 是否还在窗口列表里；不在
    /// （窗口关闭）则删掉该记录。返回被删掉的窗口 UUID 列表（供调用方感知）。
    pub fn cleanup_closed_windows(&mut self) -> Vec<String> {
        let live_uuids = match query_all_window_uuids() {
            Ok(uuids) => uuids,
            Err(_) => return vec![], // 查询失败不删记录（保守：避免误删）
        };
        let mut removed = vec![];
        for (_app_id, records) in self.records.iter_mut() {
            records.retain(|r| {
                let alive = live_uuids.contains(&r.window_uuid);
                if !alive {
                    removed.push(r.window_uuid.clone());
                }
                alive
            });
        }
        // 懒清理空 app_id 条目。
        self.records.retain(|_, v| !v.is_empty());
        removed
    }

    /// AI 策略二：按 app_id + 创建时间过滤（只回报创建时间在代理启动之后的窗口）。
    pub fn records_after_agent_start(&self, app_id: &str) -> Vec<&WindowRecord> {
        self.records
            .get(app_id)
            .map(|rs| {
                rs.iter()
                    .filter(|r| r.created_unix >= self.agent_start_unix)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 同步窗口记录表（主人裁定 2026-12-14：截图时候 / 新窗口打开时候调用）：
    /// 1. 删关闭的窗口（cleanup_closed_windows：记录表里的窗口不在当前列表则删）
    /// 2. 记录新打开的窗口（query_all_windows：当前列表里的窗口不在记录表则记录）
    ///
    /// 返回 (删掉的窗口 UUID 列表, 新记录的窗口 UUID 列表)。
    /// KRunner Match 查询同步阻塞：调用方负责放到自动化子线程。
    pub fn sync_windows(&mut self) -> (Vec<String>, Vec<String>) {
        // 1. 删关闭的窗口。
        let removed = self.cleanup_closed_windows();
        // 2. 记录新打开的窗口（当前窗口列表对比记录表，新窗口记录 app_id + uuid）。
        let current = query_all_windows().unwrap_or_default();
        let recorded: std::collections::HashSet<String> = self
            .records
            .values()
            .flatten()
            .map(|r| r.window_uuid.clone())
            .collect();
        let mut added = vec![];
        for (uuid, caption, app_id) in current {
            if !recorded.contains(&uuid) {
                self.record_window(&app_id, &caption, uuid.clone());
                added.push(uuid);
            }
        }
        (removed, added)
    }
}

/// 当前 Unix 时间戳（秒）。
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// KRunner Match 查询：返回当前所有窗口的 UUID 列表。
///
/// 调用 org.kde.KWin /WindowsRunner 的 org.kde.krunner1.Match（空查询 = 所有窗口），
/// 解析返回的窗口列表，提取每个窗口的 UUID（第一个字段）。
/// 同步阻塞：调用方负责放到自动化子线程。
pub(crate) fn query_all_window_uuids() -> Result<Vec<String>, String> {
    let conn = Connection::session().map_err(|e| e.to_string())?;
    let proxy = Proxy::new(
        &conn,
        KWIN_SERVICE,
        WINDOWS_RUNNER_PATH,
        KRUNNER1_IFACE,
    )
    .map_err(|e| e.to_string())?;

    // Match(空查询) → a(sssuda{sv})：窗口列表，每个窗口第一个字段是 UUID。
    // zbus 解析成 Vec<(String, String, String, u32, f64, HashMap<String, Value>)>。
    let reply: Vec<(String, String, String, i32, f64, HashMap<String, OwnedValue>)> =
        proxy
            .call(METHOD_MATCH, &("",))
            .map_err(|e| format!("KRunner Match call failed: {e}"))?;

    let uuids: Vec<String> = reply.into_iter().map(|(uuid, _, _, _, _, _)| uuid).collect();
    Ok(uuids)
}

/// KRunner Match 查询：返回当前所有窗口的 (UUID, caption, app_id) 列表。
///
/// 比 query_all_window_uuids 多返回 caption（窗口标题）和 app_id（WM_CLASS），
/// 供 run_capture 记录新打开的窗口（app_id + 窗口 UUID）到 WindowTracker。
/// 同步阻塞：调用方负责放到自动化子线程。
pub(crate) fn query_all_windows() -> Result<Vec<(String, String, String)>, String> {
    let conn = Connection::session().map_err(|e| e.to_string())?;
    let proxy = Proxy::new(
        &conn,
        KWIN_SERVICE,
        WINDOWS_RUNNER_PATH,
        KRUNNER1_IFACE,
    )
    .map_err(|e| e.to_string())?;

    // Match(空查询) → a(sssida{sv})：(UUID, caption, app_id, i32, f64, 额外信息)。
    let reply: Vec<(String, String, String, i32, f64, HashMap<String, OwnedValue>)> = proxy
        .call(METHOD_MATCH, &("",))
        .map_err(|e| format!("KRunner Match call failed: {e}"))?;

    let windows: Vec<(String, String, String)> = reply
        .into_iter()
        .map(|(uuid, caption, app_id, _, _, _)| (uuid, caption, app_id))
        .collect();
    Ok(windows)
}

/// KRunner Match 查询：按 app_id 过滤，返回匹配的窗口 UUID 列表。
///
/// Match(app_id) 查询该 app_id 的窗口，返回匹配的窗口 UUID。
/// 同步阻塞：调用方负责放到自动化子线程。
/// 备用接口（日后再用：记录打开的窗口时按 app_id 查窗口 UUID；es2gears 的
/// xdg_app_id=None，KWin 的 app_id='wayland'，app_id 来源待解）。
#[allow(dead_code)]
pub(crate) fn query_window_uuids_by_app_id(app_id: &str) -> Result<Vec<String>, String> {
    let conn = Connection::session().map_err(|e| e.to_string())?;
    let proxy = Proxy::new(
        &conn,
        KWIN_SERVICE,
        WINDOWS_RUNNER_PATH,
        KRUNNER1_IFACE,
    )
    .map_err(|e| e.to_string())?;

    // Match(app_id) → 窗口列表，按 app_id（第三个字段 WM_CLASS）过滤。
    let reply: Vec<(String, String, String, i32, f64, HashMap<String, OwnedValue>)> =
        proxy
            .call(METHOD_MATCH, &(app_id,))
            .map_err(|e| format!("KRunner Match call failed: {e}"))?;

    // 第三个字段是 app_id/WM_CLASS，匹配 app_id 的窗口。
    let uuids: Vec<String> = reply
        .into_iter()
        .filter(|(_, _, aid, _, _, _)| aid == app_id)
        .map(|(uuid, _, _, _, _, _)| uuid)
        .collect();
    Ok(uuids)
}
