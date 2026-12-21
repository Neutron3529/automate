// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! detect.rs —— transport 动态观测（见 DESIGN.md 3.9）。
//!
//! 双路全开（proxy seat + bridge X server 同时运行）后，目标应用自己选路；
//! 本模块运行后观测它实际连了哪条路，再清理闲置那条。不做静态探测（不猜
//! 程序名、不维护 wrapper 表，DESIGN.md 3.9 主人裁定）。
//!
//! pid 问题（DESIGN.md 7.2）：automate spawn 返回的是 bwrap 主进程 pid(B1)，
//! 非真身；进程链 automate → bwrap(B1) → fork+exec(gaming) → ... → 真身。
//! 只盯 B1 的 fd 看不到真身，故：
//! - Wayland 路（主力，可靠）：订阅 proxy.on_new_connection（回调给对端真实
//!   pid，SO_PEERCRED，与 spawn 链无关）+ 进程树穿透 B1（递归
//!   /proc/<pid>/task/<pid>/children 收集全部子孙 pid），peer_pid ∈ 子孙
//!   集合 → Wayland 路命中。
//! - X11 路（辅助，近似判断）：app 连接 socket 无路径（实测：connected 端
//!   在 /proc/net/unix 里无 Path 列），无法靠「app fd 连的路径」判断。改观测
//!   bridge X server 进程（/proc/<bridge-pid>/fd）：bridge 接受的 X11 客户端
//!   连接是「St=03（connected）」的连接 socket（相对 bridge 启动基线新增）。
//!   双路全开场景（只启动目标 app）bridge 的 X11 客户端唯一来源就是目标 app
//!   → bridge 出现新 X11 连接 + app 进程树存活 → X11 路命中。
//!
//! 延迟再确认（主人裁定）：首次命中某条路后不立刻返回，等 recheck_delay
//! （默认 5s）再查一遍是否双路混用（应用可能双路 / 启动期渐进切换）→ Both。
//! 超时（10s）仍无命中 → Unknown。
//!
//! 本模块是集成层模块：可引用 proxy（ProxySeat/AppConn/X11Bridge）与 consts。

#[cfg(feature = "x11")]
use std::collections::{HashMap, HashSet};
#[cfg(feature = "x11")]
use std::path::Path;
#[cfg(feature = "x11")]
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(feature = "x11")]
use std::time::Instant;

// x11 feature gate（主人指令 2026-12-11）：X11 路检测（bridge fd socket 对比）
// 关 feature 时不编译（wayland-only 不做 transport 观测）。
#[cfg(feature = "x11")]
use crate::proxy::{ProxySeat, X11Bridge};

/// 观测到的 transport（DESIGN.md 3.9）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedTransport {
    /// 目标应用直连 proxy seat（Wayland 路）。
    Wayland,
    /// 目标应用经 bridge X server（X11 路）。
    X11,
    /// 双路混用（延迟再确认时发现）。
    Both,
    /// 超时仍无命中。
    Unknown,
}

/// 观测总超时：未命中时轮询上限（DESIGN.md 3.9 流程第 4 步：超时 → Unknown）。
/// pub：seat.rs wayland-only 路观测超时同款引用（原硬编码 10s 对齐此值）。
#[cfg(feature = "x11")]
pub const OBSERVE_TIMEOUT: Duration = Duration::from_secs(10);

/// 轮询间隔（进程树/回调/bridge fd 都是轻查询，100ms 足够跟手）。
#[cfg(feature = "x11")]
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// WM 替身就绪等待上限（bridge 基线采集前等 x11_bridge.rs 的 WM 替身连接
/// 就绪；超时照采基线，不阻塞观测）。
#[cfg(feature = "x11")]
const WM_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// WM 替身就绪轮询间隔（wm_ready 轻查询，50ms 足够跟手）。
#[cfg(feature = "x11")]
const WM_READY_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// X11 路第二条件的连续确认轮询次数：tree connected socket 且 Wayland 未命中
/// 需连续这么多轮才判 X11 路，避开 on_new_connection 回调延迟窗口（Wayland
/// app 刚连、peer_pid 尚未收集时误判）。3 次 = 300ms，远大于回调延迟。
#[cfg(feature = "x11")]
const TREE_HIT_STREAK: u32 = 3;

/// /proc/net/unix 的 St 字段 connected 状态值（03；2 位十六进制，实测 01=unconnected/
/// 03=connected，见 parse_proc_net_unix 的解析注释）。仅 X11 路判定用（x11 gated：
/// bridge_accepts_x11_client / process_tree_has_connected_socket）。
#[cfg(feature = "x11")]
const ST_CONNECTED: u8 = 3;

/// 默认延迟再确认间隔（DESIGN.md 3.9 主人裁定：默认 5s）。
pub const DEFAULT_RECHECK_DELAY: Duration = Duration::from_secs(5);

/// 观测目标应用实际走了哪条路（DESIGN.md 3.9 / 7.2，阻塞调用）。
///
/// 应在 launch 编排的独立线程跑（内部轮询 + 延迟再确认，不卡主线程）。
/// bwrap_pid = launcher::spawn_target 返回的 bwrap 主进程 pid（非真身）；
/// recheck_delay = 延迟再确认间隔（首次命中后等这么久再查一遍是否双路混用）。
#[cfg(feature = "x11")]
pub fn observe_transport(
    bwrap_pid: u32,
    proxy: &ProxySeat,
    bridge: &X11Bridge,
    recheck_delay: Duration,
) -> ObservedTransport {
    // 1. 订阅 on_new_connection：收集所有 peer_pid（SO_PEERCRED，与 spawn 链
    //    无关）。回调是 ProxySeat 级全局的（无注销接口），一次 launch 只调一
    //    次 observe_transport；多次调用会重复注册（副作用只是多收集几份
    //    peer_pid，无害）。
    let peers: Arc<Mutex<HashSet<u32>>> = Arc::new(Mutex::new(HashSet::new()));
    {
        let peers = peers.clone();
        proxy.on_new_connection(Box::new(move |peer_pid, _app_id| {
            peers.lock().unwrap().insert(peer_pid);
        }));
    }

    // 2. X11 路基线：bridge 启动时的 fd socket inode 集合（相对基线的新增
    //    才是「X11 客户端连接」；Xwayland 自身连 proxy seat 的 fd 在基线内，
    //    不算 X11 客户端）。
    //
    //    采集前等待 WM 替身就绪（x11_bridge.rs）：WM 替身自身的 X 连接
    //    （connect + 握手 + 监听）必须落入基线，否则会被误判为 X11 客户端
    //    连接（Phase 4 实测：Wayland 路阶段 WM 替身连接导致 observe 误报
    //    Both）。等待上限 5s（WM 替身就绪通常远快于此；超时则照采基线，
    //    退化为可能误报，不阻塞观测）。
    let bridge_pid = bridge.pid();
    let wm_deadline = Instant::now() + WM_READY_TIMEOUT;
    while !bridge.wm_ready() && Instant::now() < wm_deadline {
        std::thread::sleep(WM_READY_POLL_INTERVAL);
    }
    let baseline: HashSet<u64> = socket_inodes_of(bridge_pid);

    // 3. 轮询 + 延迟再确认。
    let start = Instant::now();
    let mut wayland_hit = false;
    let mut x11_hit = false;
    let mut first_hit: Option<Instant> = None;
    // X11 路第二条件的连续确认计数（见 process_tree_has_connected_socket）。
    let mut tree_hit_streak = 0u32;
    loop {
        let tree = collect_process_tree(bwrap_pid);
        // Wayland 路：peer_pid ∈ 目标进程树（bwrap 的子孙集合）。
        if !wayland_hit {
            let peers = peers.lock().unwrap();
            if peers.iter().any(|p| tree.contains(p)) {
                wayland_hit = true;
            }
        }
        // X11 路：① bridge fd 新增「St=03（connected）」的 X11 客户端连接；
        // ② 第二条件：目标进程树有 connected socket 且 Wayland 路未命中
        //    （弥补 X11 app 连接早于基线建立的漏判）。第二条件需连续
        //    TREE_HIT_STREAK 次轮询确认，避开 on_new_connection 回调延迟
        //    窗口（Wayland app 刚连、peer_pid 尚未收集时误判 X11）。
        if !x11_hit {
            let new_conn_hit =
                bridge_accepts_x11_client(bridge_pid, &baseline, bridge.socket_path());
            let tree_cond = process_tree_has_connected_socket(&tree) && !wayland_hit;
            if tree_cond {
                tree_hit_streak += 1;
            } else {
                tree_hit_streak = 0;
            }
            let tree_hit = tree_hit_streak >= TREE_HIT_STREAK;
            if new_conn_hit || tree_hit {
                x11_hit = true;
            }
        }
        // 首次命中：记录命中时刻，开始 recheck 计时（不立刻返回）。
        if (wayland_hit || x11_hit) && first_hit.is_none() {
            first_hit = Some(Instant::now());
        }
        // 退出判定。
        if let Some(t) = first_hit {
            // 延迟再确认：首次命中后等 recheck_delay 再查一遍（是否双路混用）。
            if t.elapsed() >= recheck_delay {
                let tree = collect_process_tree(bwrap_pid);
                let peers = peers.lock().unwrap();
                wayland_hit |= peers.iter().any(|p| tree.contains(p));
                let new_conn_hit =
                    bridge_accepts_x11_client(bridge_pid, &baseline, bridge.socket_path());
                let tree_hit = process_tree_has_connected_socket(&tree) && !wayland_hit;
                x11_hit |= new_conn_hit || tree_hit;
                break;
            }
        } else if start.elapsed() >= OBSERVE_TIMEOUT {
            // 超时仍无命中 → Unknown（DESIGN.md 3.9 流程第 4 步）。
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    match (wayland_hit, x11_hit) {
        (true, true) => ObservedTransport::Both,
        (true, false) => ObservedTransport::Wayland,
        (false, true) => ObservedTransport::X11,
        (false, false) => ObservedTransport::Unknown,
    }
}

/// 事后清理（不对称，DESIGN.md 3.9）：
/// - Wayland → bridge.kill()（关闲置 X11 路，短时开启即关省内存）+ 置 None；
/// - X11 → 保留 bridge + proxy（应用的 X11 路依赖它们，关不得；本就无额外
///   浪费）；
/// - Both / Unknown → 保留双路（保守，不误杀）。
#[cfg(feature = "x11")]
pub fn cleanup_unused_route(observed: ObservedTransport, bridge: &mut Option<X11Bridge>) {
    match observed {
        ObservedTransport::Wayland => {
            // take 出 Option（置 None）再 kill：X11Bridge Drop 幂等，
            // take 后 drop 旧值不会二次 kill 进程，只重复删文件（NotFound 忽略）。
            if let Some(mut b) = bridge.take() {
                b.kill();
            }
        }
        ObservedTransport::X11 | ObservedTransport::Both | ObservedTransport::Unknown => {
            // 保留双路（保守，不误杀）。
        }
    }
}

// ------------------------------------------------------------------
// /proc 观测 helper（DESIGN.md 3.9）
// ------------------------------------------------------------------

/// 递归收集进程树：/proc/<pid>/task/<pid>/children（内核接口，列出直接子进程
/// pid，空格分隔）。root_pid 自身也算入。进程已退出 / children 不存在时跳过。
#[cfg(feature = "x11")]
fn collect_process_tree(root_pid: u32) -> HashSet<u32> {
    let mut tree = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !tree.insert(pid) {
            continue;
        }
        let path = format!("/proc/{pid}/task/{pid}/children");
        if let Ok(content) = std::fs::read_to_string(&path) {
            for tok in content.split_whitespace() {
                if let Ok(child) = tok.parse::<u32>() {
                    stack.push(child);
                }
            }
        }
    }
    tree
}

/// 解析 /proc/net/unix：inode -> (St, Option<Path>)。
///
/// 格式：`Num RefCount Protocol Flags Type St Inode Path`（实测空格分隔，
/// Path 可能为空 = 连接 socket；abstract socket 以 @ 开头，DESIGN.md 3.9）。
/// inode 第 7 列（1-based）、Path 第 8 列；header 行（"Num ..."）跳过。
#[cfg(feature = "x11")]
fn parse_proc_net_unix() -> HashMap<u64, (u8, Option<String>)> {
    let mut map = HashMap::new();
    let Ok(content) = std::fs::read_to_string("/proc/net/unix") else {
        return map;
    };
    for line in content.lines() {
        if line.starts_with("Num") {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        // 至少 7 列（Num/RefCount/Protocol/Flags/Type/St/Inode）；第 8 列可选。
        if fields.len() < 7 {
            continue;
        }
        // St 是 2 位十六进制（01=unconnected / 03=connected，实测）。
        let st = u8::from_str_radix(fields[5], 16).unwrap_or(0);
        let inode = fields[6].parse::<u64>().unwrap_or(0);
        let path = fields.get(7).map(|s| s.to_string());
        map.insert(inode, (st, path));
    }
    map
}

/// 某进程 fd 中的 socket inode 集合（readlink `socket:[inode]`）。
#[cfg(feature = "x11")]
fn socket_inodes_of(pid: u32) -> HashSet<u64> {
    let mut inodes = HashSet::new();
    let fd_dir = format!("/proc/{pid}/fd");
    let Ok(entries) = std::fs::read_dir(&fd_dir) else {
        return inodes;
    };
    for entry in entries.flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            if let Some(inode) = parse_socket_inode(&target) {
                inodes.insert(inode);
            }
        }
    }
    inodes
}

/// 解析 readlink 目标 "socket:[inode]" 得 inode。
#[cfg(feature = "x11")]
fn parse_socket_inode(target: &Path) -> Option<u64> {
    let s = target.to_str()?;
    let rest = s.strip_prefix("socket:[")?;
    rest.strip_suffix(']')?.parse().ok()
}

/// X11 路判定：bridge fd 相对基线新增的连接中，存在「St=03（connected）」
/// 的 unix socket（X11 客户端 accept 连接）。
///
/// 实测（2026-12 本机）：/proc/net/unix 里服务端 accept 的连接 socket 继承
/// listener 的 Path（St=03 + Path=socket 实体路径）；客户端 connected 端无
/// Path（St=03）。设计文档 3.9 的「无 Path」结论适用于客户端侧；bridge 侧
/// 观测取「St=03 且（无 Path 或 Path == bridge socket 路径）」双条件兼容。
#[cfg(feature = "x11")]
fn bridge_accepts_x11_client(
    bridge_pid: u32,
    baseline: &HashSet<u64>,
    socket_path: &Path,
) -> bool {
    let unix = parse_proc_net_unix();
    let current = socket_inodes_of(bridge_pid);
    for inode in current.difference(baseline) {
        if let Some((st, path)) = unix.get(inode) {
            if *st == ST_CONNECTED {
                // 无 Path（客户端侧）或 Path = bridge socket 路径（服务端 accept 侧）。
                let path_ok = path.as_deref().is_none_or(|p| Path::new(p) == socket_path);
                if path_ok {
                    return true;
                }
            }
        }
    }
    false
}

/// X11 路第二条件：目标进程树（bwrap 子孙）的进程持有 connected unix socket
/// （St=03）且 Wayland 路未命中。
///
/// 用途：WM 替身就绪等待（x11_bridge.rs wm_ready）使 X11 路基线采集变晚，
/// X11 app 的连接可能早于基线建立（落入基线，「新增 inode」判定漏判）。
/// 此时若目标进程树有 connected socket 且 Wayland 路未命中（X11 app 不连
/// proxy，peer_pid 不会进 on_new_connection 的 peers），判为 X11 路。
///
/// 误判风险：目标进程树的进程持有非 X11/Wayland 的 connected socket（如 app
/// 自身 IPC socket）且 Wayland 路未命中时，会误判为 X11 路。smoke/常见场景
/// （app 只有 X11 或 Wayland 连接之一）不受影响。
#[cfg(feature = "x11")]
fn process_tree_has_connected_socket(tree: &HashSet<u32>) -> bool {
    let unix = parse_proc_net_unix();
    for pid in tree {
        for inode in socket_inodes_of(*pid) {
            if let Some((st, _)) = unix.get(&inode) {
                if *st == ST_CONNECTED {
                    return true;
                }
            }
        }
    }
    false
}
