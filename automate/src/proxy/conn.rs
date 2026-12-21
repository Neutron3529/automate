// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! conn.rs —— 单应用连接转发器（自实现 MITM 核心，见 DESIGN.md 3.2）。
//!
//! 主人裁定 2026-12-11：自实现 wayland 支持（防供应链攻击 + 少依赖），替代
//! wayland-backend 的 server/client backend。每条 app 连接独立一个 `AppConn`：
//! - **server 面**面向 app：扮演 compositor（广播 globals、应答 bind、拦截 sync）；
//! - **client 面**面向真实 KWin：扮演客户端（转发请求、收事件）。
//!
//! 双向转发每条消息 + 对象 protocol_id 双向重映射（ObjectTable s2u/u2s）+
//! Role 记账 + 注入 + tap。消息编解码 + SCM_RIGHTS 见 wire.rs；对象模型见
//! object.rs；接口定义表见 interface.rs（build.rs 从宿主机 xml 生成）。
//!
//! # sync 拦截（根因修复，DESIGN.md 8.12）
//!
//! 旧实现用 wayland-backend 内置 `wl_display.sync` → 立即应答 `done(0)`，破坏
//! roundtrip 时序承诺（done 时 KWin 还没处理完 app 请求 / configure 事件没到），
//! es2gears/libdecor 强依赖该承诺 → frame 状态机错乱 → SIGSEGV。
//!
//! 自实现版本 **拦截 sync**：不本地应答，而是转发 sync 到 KWin（建 KWin 侧
//! callback 对象 + 映射），KWin 真实处理完回 `callback.done(serial)`，经事件
//! 转发回传 app —— 真实 roundtrip（wl-proxy 式）。

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::bookkeeping::{self, Action, BufferKind, DmaBufParams, ShmPool, SurfaceState};
use super::focus::{FocusEvent, FocusFilter, FocusState, classify_event, surface_from_args};
use super::interface::{self, ArgType, InterfaceDef};
use super::object::{self, ObjectTable, Role, NULL_ID};
use super::types::{AppId, KeyCombo, ProxyError, Result, SurfaceId, TapSink, Transport};
use super::wire::{self, Argument, Message};

// ------------------------------------------------------------------
// 常量（proxy 复用边界内本地定义：不引用 src/consts.rs，见 mod.rs 头注释）
// ------------------------------------------------------------------

/// registry 握手超时：轮询读 upstream 收齐 globals 的最长等待。
const REGISTRY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// 握手读缓冲：upstream socket 单次 recv_raw 的读入容量。
const HANDSHAKE_READ_BUF_SIZE: usize = 8192;

/// 握手轮询间隔：non-blocking 读 WouldBlock 时的 sleep 时长。
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// 转发循环 poll 超时（ms）：无事件时定期唤醒，检查 stopping 标志。
const POLL_TIMEOUT_MS: i32 = 200;

/// notify pipe 读缓冲：注入唤醒时一次读空管道。
const NOTIFY_READ_BUF_SIZE: usize = 64;

/// app/upstream 转发读缓冲：drain 循环单次 recv_raw 的读入容量。
const READ_BUF_SIZE: usize = 16384;

/// 消息编码缓冲初始容量（Vec::with_capacity）：wayland 消息头 8B + 参数，
/// 常规消息一次分配够。
const ENC_BUF_SIZE: usize = 64;

// ------------------------------------------------------------------
// Conn：单连接共享状态
// ------------------------------------------------------------------

/// upstream global 条目：KWin global name → 接口/版本 + app 面分配的 global name。
#[derive(Debug, Clone)]
struct GlobalEntry {
    iface: &'static InterfaceDef,
    /// proxy 对 app 广播的版本（min(kwin, iface)）。
    advertised: u32,
    /// app 面 wl_registry.global 的 name（proxy 分配，≠ KWin name）。
    app_name: u32,
}

/// 单条 proxied 连接的共享状态。锁只被转发线程持有（AppConn 跨线程 inject 入队）。
pub struct Conn {
    // ---- 双 socket（server 面 = app，client 面 = KWin）----
    app_fd: RawFd,
    upstream_fd: RawFd,

    // ---- 对象表 + 映射 ----
    objects: ObjectTable,

    // ---- 核心对象 id ----
    server_registry: u32,
    upstream_display: u32,
    upstream_registry: u32,

    // ---- globals：KWin global name → 条目 ----
    globals: HashMap<u32, GlobalEntry>,
    next_app_global_name: u32,
    /// app 是否已 get_registry（未 get 前缓存 global 事件，get 后补发）。
    app_got_registry: bool,

    // ---- 读缓冲（每方向累积字节，按消息边界解析）----
    app_read_buf: Vec<u8>,
    upstream_read_buf: Vec<u8>,

    // ---- sync 拦截簿记 ----
    /// 待回传的 sync：app callback id → KWin callback id。KWin 回 done 时据此
    /// 映射回 app callback（其实 forward_event 的 u2s 映射已覆盖，此表仅作
    /// 调试/兜底）。
    #[allow(dead_code)]
    pending_syncs: HashMap<u32, u32>,

    // ---- capture 簿记 ----
    shm_pools: HashMap<u32, ShmPool>,
    buffers: HashMap<u32, BufferKind>,
    pub(crate) surfaces: HashMap<u32, SurfaceState>,
    dmabuf_params: HashMap<u32, DmaBufParams>,
    surface_ids: HashMap<u32, SurfaceId>,
    next_surface_id: SurfaceId,

    // ---- 注入簿记（input.rs 读/写）----
    pub(crate) pointer_obj: Option<u32>,
    pub(crate) keyboard_obj: Option<u32>,
    pub(crate) text_input_obj: Option<u32>,
    /// 最近活动的键盘 object（app 侧 id，主人裁定 2026-12-15）：代理转发 KWin
    /// 的键盘事件（role=Keyboard）时记录 sender（to_server 后的 app 侧 object
    /// id）。键盘注入（按键/release）往这里发，而不是固定的 keyboard_obj——
    /// 解决多 app 连接（zenity + 游戏）场景下 keyboard_obj 绑错（绑到 zenity
    /// 的 wl_keyboard 而非游戏的）导致注入按键到达不了游戏的问题。
    pub(crate) last_keyboard_object: Option<u32>,
    /// 最近活动的鼠标 object（app 侧 id，主人裁定 2026-12-15）：代理转发 KWin
    /// 的鼠标事件（role=Pointer）时记录 sender。鼠标注入（motion/button）往
    /// 这里发，而不是固定的 pointer_obj——鼠标事件发送也有明确目标。
    pub(crate) last_pointer_object: Option<u32>,
    /// 聚焦状态跟踪（真实输入 enter/leave + 注入合成 enter/leave 更新，
    /// rec 架构重构阶段 1；pointer_focus/keyboard_focus/focused_surface 三字段
    /// 合并为状态结构，见 focus.rs）。
    pub(crate) focus: FocusState,
    pub(crate) next_serial: u32,
    pub(crate) mods_depressed: u32,
    text_input_pending_enabled: bool,
    pub(crate) text_input_enabled: bool,
    pub(crate) text_input_commit_serial: u32,

    // ---- 注入动作队列 + tap + 闸门 ----
    actions: Vec<Action>,
    pub(crate) pending_steps: VecDeque<(Instant, super::input::InjectStep)>,
    taps: Vec<Arc<dyn TapSink + Send>>,
    input_gate_open: bool,

    // ---- 聚焦过滤 + rec 命令钩子（rec 架构重构阶段 3）----
    /// 聚焦过滤策略（默认 unfocus 过滤、focus 不过滤；Arc 共享，控制平面
    /// 命令线程 set、转发线程 allow 读判断，见 focus.rs 的 PolicyFocusFilter）。
    pub(crate) focus_filter: Arc<super::focus::PolicyFocusFilter>,
    /// 聚焦 rec 命令钩子（阶段 3：识别 focus/unfocus 生成 rec 命令交 rec 子线程，
    /// 不放入录制 json；main.rs 接线 WorkerFocusRecorder，见 focus.rs）。
    pub(crate) focus_recorder: Option<Arc<dyn super::focus::FocusRecorder>>,

    // ---- 元信息 ----
    policy: super::interfaces::InterfacePolicy,

    /// 该连接 xdg_toplevel.set_app_id 旁路记录的 app_id 字符串（元信息：
    /// 日志/调试用；阶段 A 的辅助工具黑名单已被主人否决 2026-12-12，不再
    /// 用于 bind_app_conn 识别主游戏连接）。只记录不拦截：set_app_id
    /// 照常转发给 KWin（KWin 需要该 app_id 做窗口管理，见 forward_app_request
    /// 的记录点）。覆盖式：后设置的**非空**值生效。
    xdg_app_id: Option<String>,
    /// 该连接 xdg_toplevel.set_title 旁路记录的窗口标题（元信息 + capture
    /// 自动锁定 caption 匹配输入：bevy 不发 set_app_id（winit 只在
    /// window.name 设置时才发），用 set_title 值做 caption 匹配；KRunner 的
    /// caption 字段同款值）。只记录不拦截：set_title 照常转发给 KWin。
    /// 覆盖式：后设置的**非空**值生效。
    window_title: Option<String>,

    /// 任一侧挂断时置 true，转发线程退出。
    dead: bool,
}

impl Conn {
    fn link(&mut self, server: u32, upstream: u32) {
        self.objects.link(server, upstream);
    }

    /// app 对象销毁：清映射 + 簿记，并销毁 KWin 侧孪生对象（转发 destroy）。
    fn unlink_server(&mut self, server: u32) {
        if let Some(upstream) = self.objects.unlink_server(server) {
            // 转发 destroy 到 KWin（销毁孪生对象）。
            self.send_upstream_destroy(upstream);
        }
        self.shm_pools.remove(&server);
        self.buffers.remove(&server);
        self.surfaces.remove(&server);
        self.dmabuf_params.remove(&server);
        self.surface_ids.remove(&server);
        if self.pointer_obj == Some(server) {
            self.pointer_obj = None;
            self.focus.pointer_focus = None;
        }
        if self.keyboard_obj == Some(server) {
            self.keyboard_obj = None;
            self.focus.keyboard_focus = None;
        }
        if self.text_input_obj == Some(server) {
            self.text_input_obj = None;
            self.text_input_pending_enabled = false;
            self.text_input_enabled = false;
            self.text_input_commit_serial = 0;
        }
        // 综合聚焦兜底清理（对象销毁时 focused_surface 若指向被销毁 surface 则清空；
        // pointer/keyboard 对象销毁的清理已在上面分支完成，重复清理无害）。
        self.focus.clear_surface(server);
    }

    /// KWin 对象销毁：清映射（预留：KWin 主动销毁 client 对象的场景，当前
    /// proxy 是唯一 client，KWin 不会主动发 destroy；保留接线点）。
    #[allow(dead_code)]
    fn unlink_upstream(&mut self, upstream: u32) {
        self.objects.unlink_upstream(upstream);
    }

    fn to_upstream(&self, server_id: u32) -> u32 {
        self.objects.to_upstream(server_id)
    }
    fn to_server(&self, upstream_id: u32) -> u32 {
        self.objects.to_server(upstream_id)
    }

    /// 向 KWin 发送一条 destroy 请求（销毁孪生对象）。dest_iface 用于查 destroy opcode。
    fn send_upstream_destroy(&mut self, upstream_id: u32) {
        let Some(obj) = self.objects.upstream_object(upstream_id) else {
            return;
        };
        let Some(destroy) = obj.iface.requests.iter().find(|r| r.name == "destroy") else {
            return;
        };
        let msg = Message::new(upstream_id, destroy.opcode as u16, vec![]);
        let _ = self.write_upstream(&msg, &[]);
    }

    /// 编码并写一条消息到 KWin socket（fds 经 SCM_RIGHTS）。
    fn write_upstream(&mut self, msg: &Message, fds: &[OwnedFd]) -> Result<()> {
        let mut buf = Vec::with_capacity(ENC_BUF_SIZE);
        let mut owned_fds: Vec<OwnedFd> = Vec::new();
        wire::write_message(msg, &mut buf, &mut owned_fds)
            .map_err(|e| ProxyError::Other(format!("encode upstream msg: {e}")))?;
        // write_message 已 dup fd 到 owned_fds；调用方传的 fds 用于簿记保活由调用方处理。
        let _ = fds;
        wire::send_raw(self.upstream_fd, &buf, &owned_fds)
            .map_err(|e| ProxyError::Socket(format!("upstream send: {e}")))?;
        Ok(())
    }

    /// 编码并写一条消息到 app socket。
    pub(crate) fn write_app(&mut self, msg: &Message, owned_fds: &[OwnedFd]) -> Result<()> {
        let mut buf = Vec::with_capacity(ENC_BUF_SIZE);
        let mut dup_fds: Vec<OwnedFd> = Vec::new();
        wire::write_message(msg, &mut buf, &mut dup_fds)
            .map_err(|e| ProxyError::Other(format!("encode app msg: {e}")))?;
        // write_message 已 dup fd 到 dup_fds（SCM_RIGHTS 实际发送队列）；
        // 调用方传的 owned_fds 仅为语义占位（当前无额外 fd 需要发送）。
        let _ = owned_fds;
        wire::send_raw(self.app_fd, &buf, &dup_fds)
            .map_err(|e| ProxyError::Socket(format!("app send: {e}")))?;
        Ok(())
    }
}

// ------------------------------------------------------------------
// 连接建立（setup）
// ------------------------------------------------------------------

/// 为一条已接受的 app 流构建代理连接：双 socket + upstream registry 握手。
///
/// upstream registry 握手发生在返回前：连 KWin、get_registry、收全部 globals
/// （记入 Conn.globals）。app 面 global 广播在 app 发 get_registry 时进行
/// （见 handle_app_get_registry）。
pub(crate) fn setup(
    app_stream: &UnixStream,
    upstream_stream: &UnixStream,
    policy: super::interfaces::InterfacePolicy,
) -> Result<Arc<Mutex<Conn>>> {
    app_stream
        .set_nonblocking(true)
        .map_err(|e| ProxyError::Socket(format!("app socket: {e}")))?;
    upstream_stream
        .set_nonblocking(true)
        .map_err(|e| ProxyError::Socket(format!("upstream socket: {e}")))?;

    // socket 生命周期：conn 只持有 raw fd；UnixStream 本体由 AppConn 移入转发
    // 线程闭包持有，转发线程结束时 drop（关 fd）。
    let app_fd = app_stream.as_raw_fd();
    let upstream_fd = upstream_stream.as_raw_fd();

    let conn = Arc::new(Mutex::new(Conn {
        app_fd,
        upstream_fd,
        objects: ObjectTable::new(),
        server_registry: 0,
        upstream_display: 0,
        upstream_registry: 0,
        globals: HashMap::new(),
        next_app_global_name: 1,
        app_got_registry: false,
        app_read_buf: Vec::new(),
        upstream_read_buf: Vec::new(),
        pending_syncs: HashMap::new(),
        shm_pools: HashMap::new(),
        buffers: HashMap::new(),
        surfaces: HashMap::new(),
        dmabuf_params: HashMap::new(),
        surface_ids: HashMap::new(),
        next_surface_id: 0,
        pointer_obj: None,
        keyboard_obj: None,
        text_input_obj: None,
        // 最近活动的键盘/鼠标 object（主人裁定 2026-12-15）：代理转发键盘/鼠标
        // 事件时分别记录，键盘注入往 last_keyboard_object 发，鼠标注入往
        // last_pointer_object 发。初始 None（还没活动）。
        last_keyboard_object: None,
        last_pointer_object: None,
        focus: FocusState::default(),
        next_serial: 1,
        mods_depressed: 0,
        text_input_pending_enabled: false,
        text_input_enabled: false,
        text_input_commit_serial: 0,
        actions: Vec::new(),
        pending_steps: VecDeque::new(),
        taps: Vec::new(),
        input_gate_open: true,
        focus_filter: Arc::new(super::focus::PolicyFocusFilter::default()),
        focus_recorder: None,
        policy,
        xdg_app_id: None,
        window_title: None,
        dead: false,
    }));

    // ---- upstream registry 握手：get_registry + 收 globals ----
    {
        let mut guard = conn.lock().unwrap();
        // KWin 面 display 对象登记（wayland 约定：新连接 display id = 1；
        // KWin 的 wl_display 事件（delete_id/error）sender 必为 display，
        // 未登记会被 drain_upstream_messages 当未知对象跳过）。
        let display_iface = interface::by_name("wl_display").unwrap();
        guard.objects.add_upstream(1, display_iface, 1);
        // app 面 display 对象登记（同样约定 id = 1；app 第一条消息 sender
        // 必为 display，未登记 get_registry 会被当未知对象跳过）。
        guard.objects.add_server(1, display_iface, 1);
        // display id 双向映射（server 1 ↔ KWin 1，两侧约定一致）：KWin 的
        // wl_display 事件（delete_id/error，sender=1）转发时 to_server(1)
        // 必须得 1，否则 es2gears 收到 sender=0 被 libwayland discarded
        // （delete_id 全丢 → client id 回收状态错乱）。
        guard.objects.link(1, 1);
        upstream_handshake(&mut guard)?;
    }

    Ok(conn)
}

/// upstream（KWin）registry 握手：发 get_registry，轮询收齐 globals。
fn upstream_handshake(conn: &mut Conn) -> Result<()> {
    // KWin 侧 display 对象 id 约定为 1（wayland 协议：新连接的 display id = 1）。
    conn.upstream_display = 1;
    // 发 wl_display.get_registry(new_id)：new_id 由 proxy 分配（KWin 面 id）。
    let reg_id = conn.objects.alloc_upstream_id();
    conn.objects.add_upstream(reg_id, interface::by_name("wl_registry").unwrap(), 1);
    conn.upstream_registry = reg_id;
    let msg = Message::new(
        conn.upstream_display,
        1, // get_registry opcode
        vec![Argument::NewId(reg_id)],
    );
    conn.write_upstream(&msg, &[])?;

    // 轮询读 upstream，收 wl_registry.global 事件（最多 3s）。
    let deadline = Instant::now() + REGISTRY_HANDSHAKE_TIMEOUT;
    let mut buf = [0u8; HANDSHAKE_READ_BUF_SIZE];
    loop {
        // 读 upstream socket（含 SCM_RIGHTS fd，这里 registry 握手无 fd）。
        let (n, fds) = match wire::recv_raw(conn.upstream_fd, &mut buf) {
            Ok((n, f)) => (n, f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Err(ProxyError::Other(
                        "compositor advertised no globals within 3s".into(),
                    ));
                }
                std::thread::sleep(HANDSHAKE_POLL_INTERVAL);
                continue;
            }
            Err(e) => {
                return Err(ProxyError::Socket(format!(
                    "lost compositor connection during registry handshake: {e}"
                )));
            }
        };
        if n == 0 {
            return Err(ProxyError::Socket("upstream closed during handshake".into()));
        }
        conn.upstream_read_buf.extend_from_slice(&buf[..n]);
        let mut fdq: VecDeque<OwnedFd> = fds.into();
        // 解析缓冲里的所有完整消息（registry.global）。
        drain_upstream_handshake_messages(conn, &mut fdq)?;
        if !conn.globals.is_empty() && conn.upstream_read_buf.is_empty() {
            break;
        }
        if Instant::now() > deadline && !conn.globals.is_empty() {
            break;
        }
    }
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: upstream handshake done: {} globals",
            conn.globals.len()
        );
        // 任务 3 调研（2026-12-14）：打印 KWin 支持的截图相关 global，确认
        // ext-image-copy-capture / wlr-screencopy / zoom 等截图协议的支持情况。
        let mut ifaces: Vec<&str> = conn
            .globals
            .values()
            .map(|e| e.iface.name)
            .filter(|n| {
                n.contains("screencopy")
                    || n.contains("image_copy")
                    || n.contains("capture")
                    || n.contains("zoom")
                    || n.contains("screenshot")
            })
            .collect();
        ifaces.sort();
        eprintln!("automate proxy: capture-related globals: {:?}", ifaces);
        // 全量接口名（调试用，看 KWin 到底广播了哪些 global）。
        let mut all: Vec<&str> = conn.globals.values().map(|e| e.iface.name).collect();
        all.sort();
        eprintln!("automate proxy: all globals: {:?}", all);
    }
    Ok(())
}

/// 握手阶段解析 upstream 消息（只关心 wl_registry.global/global_remove）。
fn drain_upstream_handshake_messages(
    conn: &mut Conn,
    fdq: &mut VecDeque<OwnedFd>,
) -> Result<()> {
    loop {
        if conn.upstream_read_buf.len() < 8 {
            return Ok(());
        }
        let sender = u32::from_ne_bytes([
            conn.upstream_read_buf[0],
            conn.upstream_read_buf[1],
            conn.upstream_read_buf[2],
            conn.upstream_read_buf[3],
        ]);
        let word2 = u32::from_ne_bytes([
            conn.upstream_read_buf[4],
            conn.upstream_read_buf[5],
            conn.upstream_read_buf[6],
            conn.upstream_read_buf[7],
        ]);
        let length = (word2 >> 16) as usize;
        if length < 8 || length > conn.upstream_read_buf.len() {
            return Ok(()); // 数据不足或非消息，等更多
        }
        // registry 事件只有 global(name,iface,ver) / global_remove(name)，
        // args 类型固定，直接构造 signature 解析。
        let opcode = (word2 & 0xffff) as u16;
        let signature: Vec<ArgType> = match opcode {
            0 => vec![ArgType::Uint, ArgType::Str, ArgType::Uint], // global
            1 => vec![ArgType::Uint],                              // global_remove
            _ => vec![],
        };
        let (msg, rest) = wire::parse_message(&conn.upstream_read_buf, &signature, fdq)
            .map_err(|e| {
                ProxyError::Other(format!(
                    "handshake parse: {e} (sender={sender} opcode={opcode} length={length} \
                     buf={:?})",
                    &conn.upstream_read_buf[..length.min(48)]
                ))
            })?;
        conn.upstream_read_buf = rest.to_vec();
        if sender == conn.upstream_registry {
            match opcode {
                0 => {
                    // global(name, interface, version)
                    if let (Some(Argument::Uint(name)), Some(Argument::Str(Some(iface))), Some(Argument::Uint(version))) =
                        (msg.args.first(), msg.args.get(1), msg.args.get(2))
                    {
                        record_upstream_global(conn, *name, iface.as_bytes(), *version);
                    }
                }
                _ => {}
            }
        }
    }
}

/// 记录一个 KWin global（裁剪版本 + 分配 app 面 name）。deny/未知接口跳过。
fn record_upstream_global(conn: &mut Conn, kwin_name: u32, iface_bytes: &[u8], kwin_version: u32) {
    // iface 是 NUL 结尾 CString 字节。
    let iface_bytes: Vec<u8> = iface_bytes.iter().take_while(|b| **b != 0).copied().collect();
    let iface_name = std::str::from_utf8(&iface_bytes).unwrap_or("");
    if iface_name.is_empty() || conn.policy.is_denied(iface_name) {
        return;
    }
    let Some(iface) = interface::by_name(iface_name) else {
        return; // 未知 vendor 扩展：app 没它也能活。
    };
    let advertised = kwin_version.min(iface.version);
    let app_name = conn.next_app_global_name;
    conn.next_app_global_name += 1;
    conn.globals.insert(
        kwin_name,
        GlobalEntry { iface, advertised, app_name },
    );
}

// ------------------------------------------------------------------
// 转发循环
// ------------------------------------------------------------------

/// 转发线程事件循环：poll app fd + upstream fd + notify pipe。
pub(crate) fn run_forward_loop(
    conn: &Arc<Mutex<Conn>>,
    stopping: &AtomicBool,
    notify_r: RawFd,
    app_stream: UnixStream,
    upstream_stream: UnixStream,
) {
    // stream 本体移入此函数持有，保证 raw fd 存活到转发线程结束。
    let _hold_app = app_stream;
    let _hold_upstream = upstream_stream;
    let dbg = super::proxy_debug_enabled();
    // 一次 lock 取出双 fd（数组字面量里多次 conn.lock() 会因 MutexGuard 临时值
    // 生命周期延长到整个数组表达式结束而同线程重入死锁——实测验证）。
    let (app_fd, upstream_fd) = {
        let g = conn.lock().unwrap();
        (g.app_fd, g.upstream_fd)
    };
    if dbg {
        eprintln!(
            "automate proxy: forward loop start: app_fd={app_fd} upstream_fd={upstream_fd} notify_r={notify_r}"
        );
    }
    let mut pollfds = [
        libc::pollfd { fd: app_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: upstream_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: notify_r, events: libc::POLLIN, revents: 0 },
    ];
    if dbg {
        eprintln!("automate proxy: pollfds ready, entering loop");
    }

    while !stopping.load(Ordering::Acquire) {
        {
            let guard = conn.lock().unwrap();
            if guard.dead {
                if dbg {
                    eprintln!("automate proxy: forward loop exit: dead");
                }
                break;
            }
        }
        let ret = unsafe { libc::poll(pollfds.as_mut_ptr(), 3, POLL_TIMEOUT_MS) };
        // 空轮（200ms 超时无事件）不打日志，避免 debug 模式刷屏；有事件才打。
        if dbg && (pollfds[0].revents != 0 || pollfds[1].revents != 0 || pollfds[2].revents != 0) {
            eprintln!(
                "automate proxy: poll app_fd={app_fd} ret={ret} app_revents={} up_revents={} notify_revents={}",
                pollfds[0].revents, pollfds[1].revents, pollfds[2].revents
            );
        }
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            conn.lock().unwrap().dead = true;
            break;
        }

        // 注入唤醒：读空 notify pipe。
        if pollfds[2].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; NOTIFY_READ_BUF_SIZE];
            loop {
                let n = unsafe { libc::read(notify_r, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }

        // app -> KWin。
        if pollfds[0].revents & libc::POLLIN != 0 {
            let mut guard = conn.lock().unwrap();
            if let Err(e) = drain_app_to_upstream(&mut guard) {
                if !stopping.load(Ordering::Acquire) && !guard.dead {
                    eprintln!("automate proxy: app drain error: {e:?}");
                }
                guard.dead = true;
            }
        }
        // KWin -> app。
        if pollfds[1].revents & libc::POLLIN != 0 {
            let mut guard = conn.lock().unwrap();
            if let Err(e) = drain_upstream_to_app(&mut guard) {
                if !stopping.load(Ordering::Acquire) && !guard.dead {
                    eprintln!("automate proxy: upstream drain error: {e:?}");
                }
                guard.dead = true;
            }
        }

        // drain 注入动作。
        let actions: Vec<Action> = {
            let mut guard = conn.lock().unwrap();
            std::mem::take(&mut guard.actions)
        };
        // 调试日志（主人 2026-12-15 键盘注入 bug 定位）：drain 注入动作的 actions 数量。
        if super::proxy_debug_enabled() && !actions.is_empty() {
            eprintln!("automate proxy: [drain-action] {} action(s) to execute", actions.len());
        }
        for action in actions {
            let mut guard = conn.lock().unwrap();
            if guard.dead {
                break;
            }
            super::input::execute_action(&mut guard, action);
        }
        {
            let mut guard = conn.lock().unwrap();
            super::input::drain_steps(&mut guard, Instant::now());
        }
    }
    if dbg {
        eprintln!("automate proxy: forward loop exited");
    }
}

// ------------------------------------------------------------------
// app -> KWin（请求转发）
// ------------------------------------------------------------------

/// 读 app socket，解析消息，逐条转发到 KWin。
fn drain_app_to_upstream(conn: &mut Conn) -> Result<()> {
    let mut buf = [0u8; READ_BUF_SIZE];
    loop {
        let (n, fds) = match wire::recv_raw(conn.app_fd, &mut buf) {
            Ok((n, f)) => (n, f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                conn.dead = true;
                return Ok(());
            }
            Err(e) => return Err(ProxyError::Socket(format!("app recv: {e}"))),
        };
        if n == 0 {
            conn.dead = true;
            return Ok(());
        }
        conn.app_read_buf.extend_from_slice(&buf[..n]);
        if super::proxy_debug_enabled() {
            eprintln!("automate proxy: [drain-app] app_fd={} read {n} bytes", conn.app_fd);
        }
        let mut fdq: VecDeque<OwnedFd> = fds.into();
        drain_app_messages(conn, &mut fdq)?;
    }
}

/// 解析 app 读缓冲里的完整消息并逐条转发。
fn drain_app_messages(conn: &mut Conn, fdq: &mut VecDeque<OwnedFd>) -> Result<()> {
    loop {
        if conn.app_read_buf.len() < 8 {
            return Ok(());
        }
        let sender = u32::from_ne_bytes([
            conn.app_read_buf[0],
            conn.app_read_buf[1],
            conn.app_read_buf[2],
            conn.app_read_buf[3],
        ]);
        let word2 = u32::from_ne_bytes([
            conn.app_read_buf[4],
            conn.app_read_buf[5],
            conn.app_read_buf[6],
            conn.app_read_buf[7],
        ]);
        let opcode = (word2 & 0xffff) as u16;
        let length = (word2 >> 16) as usize;
        if length < 8 {
            conn.dead = true;
            return Err(ProxyError::Other("malformed app message".into()));
        }
        if length > conn.app_read_buf.len() {
            return Ok(()); // 数据不足，等更多
        }
        // 查 sender 对象的接口定义，取该 opcode 的 args signature。
        let Some(obj) = conn.objects.server_object(sender) else {
            // 未知对象：跳过整条消息（按 length）。
            conn.app_read_buf = conn.app_read_buf[length..].to_vec();
            continue;
        };
        let iface = obj.iface;
        let signature: Vec<ArgType> = interface::request_def(iface, opcode as u32)
            .map(|def| def.args.to_vec())
            .unwrap_or_default();
        let (msg, rest) = wire::parse_message(&conn.app_read_buf, &signature, fdq)
            .map_err(|e| ProxyError::Other(format!("app parse: {e}")))?;
        conn.app_read_buf = rest.to_vec();
        forward_app_request(conn, obj.role, iface, msg)?;
    }
}

/// xdg_toplevel 窗口元信息旁路记录（set_app_id + set_title，只记录不拦截）。
///
/// - set_app_id（opcode 3）→ Conn.xdg_app_id：app 设置的窗口 app_id 字符串
///   （如 "ProtonFixes" / "PlantsVsZombies"）。wine/Proton 启动会建立多条
///   wayland 连接（ProtonFixes 修复工具 + wine server + 游戏主连接），辅助
///   连接的 app_id 是辅助工具名（黑名单见 seat.rs 的 AUXILIARY_APP_IDS）。
/// - set_title（opcode 2）→ Conn.window_title：窗口标题字符串（如
///   "bevy-input-client"）。用途（主人裁定 2026-12-15）：bevy 不发
///   set_app_id（winit 只在 window.name 设置时才发），capture 自动锁定
///   需要窗口标题做 caption 匹配（bevy caption = set_title 值，KRunner 的
///   caption 字段同款）。
///
/// 这里在转发**前**旁路记录 app_id 字符串到 `Conn.xdg_app_id` —— **只记录不拦截**，
/// set_app_id 照常转发给 KWin（KWin 需要该 app_id 做窗口管理）。记录策略：
/// 覆盖式（后设置的**非空**值生效）；空字符串 / NULL 参数跳过（防御性）。
///
/// xdg_toplevel request opcode（xdg-shell v7，build.rs 按 xml 声明顺序赋值）：
/// destroy=0 / set_parent=1 / set_title=2 / set_app_id=3。
fn record_xdg_app_id(conn: &mut Conn, iface: &InterfaceDef, msg: &Message) {
    if iface.name != "xdg_toplevel" || (msg.opcode != 2 && msg.opcode != 3) {
        return;
    }
    if let Some(Argument::Str(Some(s))) = msg.args.first() {
        let value = s.to_string_lossy().into_owned();
        if value.is_empty() {
            return;
        }
        if msg.opcode == 3 {
            // set_app_id（opcode 3）：app_id 字符串。
            conn.xdg_app_id = Some(value);
        } else {
            // set_title（opcode 2）：窗口标题（capture 自动锁定的 caption 匹配输入）。
            conn.window_title = Some(value);
        }
    }
}

/// 转发一条 app 请求到 KWin。
fn forward_app_request(conn: &mut Conn, role: Role, iface: &'static InterfaceDef, msg: Message) -> Result<()> {
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [req] app_fd={} sender={} {} op={} args={:?}",
            conn.app_fd,
            msg.sender_id,
            iface.name,
            msg.opcode,
            msg.args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>()
        );
    }

    // ---- xdg_toplevel 窗口元信息旁路记录（set_app_id + set_title；只记录
    // 不拦截，照常转发给 KWin；set_title 供 capture 自动锁定 caption 匹配）----
    record_xdg_app_id(conn, iface, &msg);

    // ---- wl_display 特殊请求 ----
    if role == Role::Display {
        return forward_display_request(conn, msg);
    }
    // ---- wl_registry.bind ----
    if role == Role::Registry && msg.opcode == 0 {
        return forward_bind(conn, msg);
    }

    // ---- destroy 请求：走 unlink 路径（unlink_server 转发 destroy 到 KWin +
    // 清 server 侧簿记），避免与下面的普通转发重复发送 destroy。----
    if let Some(def) = interface::request_def(iface, msg.opcode as u32) {
        if def.name == "destroy" {
            conn.unlink_server(msg.sender_id);
            return Ok(());
        }
    }

    // ---- wl_fixes.destroy_registry：proxy 侧 registry 对象无 KWin 孪生
    // （get_registry 由 proxy 自己应答广播 globals，不转发 KWin），Object 参数
    // 映射结果是 NULL——转发 destroy_registry(NULL) 会让 KWin 断连（实测
    // Broken pipe，es2gears EGLUT 失败）。proxy 侧消化：es2gears/mesa 的
    // EGL 初始化清理语义（registry 已不用），忽略不转发，无功能影响。----
    if iface.name == "wl_fixes" && msg.opcode == 1 {
        return Ok(());
    }

    // ---- 簿记（capture/注入）----
    conn.track_request(role, &msg);

    // ---- 普通请求转发 ----
    let upstream_sender = conn.to_upstream(msg.sender_id);
    let has_new_id = msg.args.iter().any(|a| matches!(a, Argument::NewId(id) if *id != NULL_ID));

    // 子接口（new_id 的 interface）。
    let mut child_spec: Option<(&'static InterfaceDef, u32, Role)> = None; // (iface, version, role)
    if has_new_id {
        let req_def = interface::request_def(iface, msg.opcode as u32);
        // 找 new_id 参数的 child interface。
        for (i, arg) in msg.args.iter().enumerate() {
            if let Argument::NewId(id) = arg {
                if *id == NULL_ID {
                    continue;
                }
                let child_name = req_def
                    .and_then(|d| d.args.get(i))
                    .and_then(interface::arg_child)
                    .unwrap_or("");
                let Some(child_iface) = interface::by_name(child_name) else {
                    continue;
                };
                let version = conn
                    .objects
                    .server_object(msg.sender_id)
                    .map(|o| o.version)
                    .unwrap_or(1);
                let child_role = object::role_for_interface(child_iface.name);
                child_spec = Some((child_iface, version, child_role));
                break;
            }
        }
    }

    // 构造 upstream 消息：object 映射 + new_id 分配 + fd dup。
    let mut out_args: Vec<Argument> = Vec::with_capacity(msg.args.len());
    for arg in &msg.args {
        match arg {
            Argument::Object(id) => out_args.push(Argument::Object(conn.to_upstream(*id))),
            Argument::NewId(id) => {
                if *id == NULL_ID {
                    out_args.push(Argument::NewId(NULL_ID));
                } else {
                    // 分配 KWin 侧 new_id + 建对象 + 映射。
                    let kwin_id = conn.objects.alloc_upstream_id();
                    if let Some((child_iface, version, _child_role)) = child_spec {
                        conn.objects.add_upstream(kwin_id, child_iface, version);
                        // track_created 是 server 面（app）簿记（shm_pools/buffers/
                        // pointer_obj/keyboard_obj/surface_ids 的 key 都是 app 面 id），
                        // 移到下面 server 侧登记块传 app_id 调用；此处传 kwin_id 会让
                        // 簿记 key 错位（track_request 的 attach 用 app id 查 buffers
                        // 查不到 → capture 永远 NoShmFrame，注入 sender 错位）。
                        conn.link(*id, kwin_id);
                    }
                    out_args.push(Argument::NewId(kwin_id));
                }
            }
            Argument::Fd(fd) => {
                // 转发时 dup 一份（write_message 会再 dup 一份送 SCM_RIGHTS；
                // 簿记保活由 track_request 的 dup 负责）。
                let dup = bookkeeping::dup_fd(fd.as_fd());
                out_args.push(Argument::Fd(dup));
            }
            other => out_args.push(other.clone()),
        }
    }

    let out = Message::new(upstream_sender, msg.opcode, out_args);
    conn.write_upstream(&out, &[])?;

    // new_id：server 侧对象已由 app 分配（app 的 new_id），登记 + 映射 + 簿记。
    if has_new_id {
        if let Some(Argument::NewId(app_id)) = msg.args.iter().find(|a| matches!(a, Argument::NewId(x) if *x != NULL_ID)) {
            if let Some((child_iface, version, child_role)) = child_spec {
                conn.objects.add_server(*app_id, child_iface, version);
                // track_created 登记 server 面（app）簿记：pointer_obj/keyboard_obj/
                // surface_ids/surfaces/shm_pools/buffers 的 key 都是 app 面 id，传
                // *app_id（对齐 forward_kwin_event 的 NewId 分支传 app_id）。之前
                // upstream 块误传 kwin_id 导致簿记 key 错位（注入 sender 是 KWin 面
                // id 被 app libwayland 当 unknown 丢弃、capture attach 查不到 buffer）。
                conn.track_created(child_role, *app_id, &msg);
            }
        }
    }
    Ok(())
}

/// wl_display 请求：sync 拦截（根因修复）/ get_registry / delete_id。
fn forward_display_request(conn: &mut Conn, msg: Message) -> Result<()> {
    match msg.opcode {
        // wl_display.sync(new_id callback)：拦截，转发到 KWin，真实 done 回传。
        0 => {
            let app_cb = msg.args.first().and_then(|a| match a {
                Argument::NewId(id) if *id != NULL_ID => Some(*id),
                _ => None,
            });
            let Some(app_cb) = app_cb else { return Ok(()) };
            // 登记 app 面 callback 对象。
            let cb_iface = interface::by_name("wl_callback").unwrap();
            conn.objects.add_server(app_cb, cb_iface, 1);
            // KWin 面分配 callback id + 建对象 + 映射。
            let kwin_cb = conn.objects.alloc_upstream_id();
            conn.objects.add_upstream(kwin_cb, cb_iface, 1);
            conn.link(app_cb, kwin_cb);
            conn.pending_syncs.insert(app_cb, kwin_cb);
            // 转发 sync 到 KWin（KWin display id = 1）。
            let out = Message::new(conn.upstream_display, 0, vec![Argument::NewId(kwin_cb)]);
            conn.write_upstream(&out, &[])?;
            // 不本地应答 done——KWin 真实处理完回 callback.done，经事件转发回 app。
            Ok(())
        }
        // wl_display.get_registry(new_id registry)
        1 => {
            let app_reg = msg.args.first().and_then(|a| match a {
                Argument::NewId(id) if *id != NULL_ID => Some(*id),
                _ => None,
            });
            let Some(app_reg) = app_reg else { return Ok(()) };
            let reg_iface = interface::by_name("wl_registry").unwrap();
            conn.objects.add_server(app_reg, reg_iface, 1);
            conn.server_registry = app_reg;
            conn.app_got_registry = true;
            // 向 app 广播所有已知 globals。
            broadcast_globals(conn)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// app bind global：转发 bind 到 KWin（用 KWin global name + 协商版本）+ 建映射。
fn forward_bind(conn: &mut Conn, msg: Message) -> Result<()> {
    // wl_registry.bind(name uint, interface str, version uint, new_id)
    // app 传的 interface 信任 global 表反查结果（app 名从 global 事件拿到，
    // 与表一致），忽略 app 传的字符串（防 app 传错接口名绕过策略）。
    let (Some(Argument::Uint(kwin_name)), Some(Argument::Str(Some(_iface_bytes))), Some(Argument::Uint(req_version)), Some(Argument::NewId(new_id))) =
        (msg.args.first(), msg.args.get(1), msg.args.get(2), msg.args.get(3))
    else {
        return Ok(());
    };
    // app bind 传的是 app 面 global name；globals 表按 KWin name 索引，反查
    // (kwin_name, entry)。
    let app_name = *kwin_name;
    let Some((kwin_global_name, entry)) = conn
        .globals
        .iter()
        .find(|(_, g)| g.app_name == app_name)
        .map(|(k, v)| (*k, v.clone()))
    else {
        return Ok(());
    };
    // 版本协商：app 请求版本裁剪到 advertised。
    let version = (*req_version).min(entry.advertised);
    let iface_name = entry.iface.name;
    let role = object::role_for_interface(iface_name);

    // 登记 app 面对象。
    let Some(bind_iface) = interface::by_name(iface_name) else {
        return Ok(());
    };
    conn.objects.add_server(*new_id, bind_iface, version);

    // KWin 面：bind 用 KWin 的 global name。new_id 由 KWin 分配？不——bind 的
    // new_id 是 client（proxy）分配。proxy 作为 KWin client，分配一个 KWin id。
    let kwin_id = conn.objects.alloc_upstream_id();
    conn.objects.add_upstream(kwin_id, bind_iface, version);
    conn.link(*new_id, kwin_id);

    // 转发 bind 到 KWin registry。
    let name_c = std::ffi::CString::new(iface_name).unwrap();
    let out = Message::new(
        conn.upstream_registry,
        0, // bind opcode
        vec![
            Argument::Uint(kwin_global_name),
            Argument::Str(Some(name_c)),
            Argument::Uint(version),
            Argument::NewId(kwin_id),
        ],
    );
    conn.write_upstream(&out, &[])?;

    // 注入簿记（pointer/keyboard/text_input 对象跟踪）。
    conn.track_created_bind(role, *new_id);
    Ok(())
}

impl Conn {
    /// bind 后的注入簿记（pointer/keyboard/text_input 对象）。
    fn track_created_bind(&mut self, role: Role, server_id: u32) {
        match role {
            Role::Pointer => self.pointer_obj = Some(server_id),
            Role::Keyboard => self.keyboard_obj = Some(server_id),
            Role::TextInput => self.text_input_obj = Some(server_id),
            Role::Surface => {
                self.next_surface_id = self.next_surface_id.wrapping_add(1);
                self.surface_ids.insert(server_id, self.next_surface_id);
                self.surfaces.entry(server_id).or_default();
            }
            _ => {}
        }
    }
}

/// 向 app 广播所有已知 globals（wl_registry.global 事件）。
fn broadcast_globals(conn: &mut Conn) -> Result<()> {
    // 收集 globals（按 app_name 排序，稳定顺序）。
    let mut entries: Vec<GlobalEntry> = conn.globals.values().cloned().collect();
    entries.sort_by_key(|e| e.app_name);
    for entry in entries {
        let iface_c = std::ffi::CString::new(entry.iface.name).unwrap();
        let msg = Message::new(
            conn.server_registry,
            0, // wl_registry.global opcode
            vec![
                Argument::Uint(entry.app_name),
                Argument::Str(Some(iface_c)),
                Argument::Uint(entry.advertised),
            ],
        );
        conn.write_app(&msg, &[])?;
    }
    Ok(())
}

// ------------------------------------------------------------------
// KWin -> app（事件转发）
// ------------------------------------------------------------------

/// 读 KWin socket，解析消息，逐条转发到 app。
fn drain_upstream_to_app(conn: &mut Conn) -> Result<()> {
    let mut buf = [0u8; READ_BUF_SIZE];
    loop {
        let (n, fds) = match wire::recv_raw(conn.upstream_fd, &mut buf) {
            Ok((n, f)) => (n, f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                conn.dead = true;
                return Ok(());
            }
            Err(e) => return Err(ProxyError::Socket(format!("upstream recv: {e}"))),
        };
        if n == 0 {
            conn.dead = true;
            return Ok(());
        }
        conn.upstream_read_buf.extend_from_slice(&buf[..n]);
        let mut fdq: VecDeque<OwnedFd> = fds.into();
        drain_upstream_messages(conn, &mut fdq)?;
    }
}

/// 解析 KWin 读缓冲里的完整消息并逐条转发到 app。
fn drain_upstream_messages(conn: &mut Conn, fdq: &mut VecDeque<OwnedFd>) -> Result<()> {
    loop {
        if conn.upstream_read_buf.len() < 8 {
            return Ok(());
        }
        let sender = u32::from_ne_bytes([
            conn.upstream_read_buf[0],
            conn.upstream_read_buf[1],
            conn.upstream_read_buf[2],
            conn.upstream_read_buf[3],
        ]);
        let word2 = u32::from_ne_bytes([
            conn.upstream_read_buf[4],
            conn.upstream_read_buf[5],
            conn.upstream_read_buf[6],
            conn.upstream_read_buf[7],
        ]);
        let opcode = (word2 & 0xffff) as u16;
        let length = (word2 >> 16) as usize;
        if length < 8 {
            conn.dead = true;
            return Err(ProxyError::Other("malformed upstream message".into()));
        }
        if length > conn.upstream_read_buf.len() {
            return Ok(());
        }
        // registry 事件特殊处理（global/global_remove 不转发，proxy 自己广播）。
        if sender == conn.upstream_registry {
            let signature: Vec<ArgType> = match opcode {
                0 => vec![ArgType::Uint, ArgType::Str, ArgType::Uint],
                1 => vec![ArgType::Uint],
                _ => vec![],
            };
            let (msg, rest) = wire::parse_message(&conn.upstream_read_buf, &signature, fdq)
                .map_err(|e| ProxyError::Other(format!("upstream registry parse: {e}")))?;
            conn.upstream_read_buf = rest.to_vec();
            handle_registry_event(conn, opcode, &msg);
            continue;
        }
        let Some(obj) = conn.objects.upstream_object(sender) else {
            conn.upstream_read_buf = conn.upstream_read_buf[length..].to_vec();
            continue;
        };
        let iface = obj.iface;
        let signature: Vec<ArgType> = interface::event_def(iface, opcode as u32)
            .map(|def| def.args.to_vec())
            .unwrap_or_default();
        let (msg, rest) = wire::parse_message(&conn.upstream_read_buf, &signature, fdq)
            .map_err(|e| ProxyError::Other(format!("upstream parse: {e}")))?;
        conn.upstream_read_buf = rest.to_vec();
        forward_kwin_event(conn, obj.role, iface, msg)?;
    }
}

/// 处理 KWin registry 事件（global/global_remove）：记录 + 向 app 广播/移除。
fn handle_registry_event(conn: &mut Conn, opcode: u16, msg: &Message) {
    match opcode {
        0 => {
            // global(name, interface, version)
            if let (Some(Argument::Uint(name)), Some(Argument::Str(Some(iface))), Some(Argument::Uint(version))) =
                (msg.args.first(), msg.args.get(1), msg.args.get(2))
            {
                let before = conn.globals.len();
                record_upstream_global(conn, *name, iface.as_bytes(), *version);
                if conn.globals.len() > before {
                    // 新 global：若 app 已 get_registry，补广播给 app。
                    if conn.app_got_registry {
                        if let Some(entry) = conn.globals.get(name).cloned() {
                            let _ = broadcast_one_global(conn, &entry);
                        }
                    }
                }
            }
        }
        1 => {
            // global_remove(name)
            if let Some(Argument::Uint(name)) = msg.args.first() {
                if let Some(entry) = conn.globals.remove(name) {
                    if conn.app_got_registry {
                        let _ = remove_one_global(conn, entry.app_name);
                    }
                }
            }
        }
        _ => {}
    }
}

/// 广播单个新 global 给 app。
fn broadcast_one_global(conn: &mut Conn, entry: &GlobalEntry) -> Result<()> {
    let iface_c = std::ffi::CString::new(entry.iface.name).unwrap();
    let msg = Message::new(
        conn.server_registry,
        0,
        vec![
            Argument::Uint(entry.app_name),
            Argument::Str(Some(iface_c)),
            Argument::Uint(entry.advertised),
        ],
    );
    conn.write_app(&msg, &[])
}

/// 向 app 发 global_remove。
fn remove_one_global(conn: &mut Conn, app_name: u32) -> Result<()> {
    let msg = Message::new(conn.server_registry, 1, vec![Argument::Uint(app_name)]);
    conn.write_app(&msg, &[])
}

/// 转发一条 KWin 事件到 app。
fn forward_kwin_event(
    conn: &mut Conn,
    role: Role,
    iface: &'static InterfaceDef,
    msg: Message,
) -> Result<()> {
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [ev] app_fd={} sender={} {} op={} args={:?}",
            conn.app_fd,
            msg.sender_id,
            iface.name,
            msg.opcode,
            msg.args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>()
        );
    }

    // ---- 聚焦事件识别 + 状态跟踪（rec 架构重构阶段 1）+ 过滤/rec 命令钩子（阶段 3）----
    // 真实输入的 wl_pointer/wl_keyboard enter/leave 更新 focus 跟踪
    // （pointer_focus/keyboard_focus/focused_surface，见 focus.rs）。
    // 放在 input gate 检查**之前**：gate 只影响「转发给 app」，不影响 proxy
    // 内部状态跟踪——gate 关闭（回放过滤人工操作）时 KWin 的焦点事件照常
    // 更新跟踪，保证注入 target_surface 选 surface 时聚焦状态是最新的。
    // 阶段 3：识别到聚焦事件即回调 FocusRecorder（生成 rec 命令，不受 gate/
    // 过滤影响），并按 FocusFilterPolicy 决定是否放行转发给 app（unfocus
    // 默认过滤、focus 默认不过滤，见 focus.rs / control 的 focus filter 命令）。
    let focus_ev = if matches!(role, Role::Pointer | Role::Keyboard) {
        track_focus_event(conn, iface.name, &msg)
    } else {
        None
    };
    // FocusRecorder 回调：识别到聚焦事件即生成 rec 命令（focus/unfocus 都要，
    // 无论后续过滤/gate 是否拦截——过滤只影响「转发给 app」，rec 命令照生成，
    // 交 rec 子线程响应：回放期间保持窗口聚焦，见 control/batch.rs）。
    if let Some(ev) = &focus_ev {
        if let Some(recorder) = &conn.focus_recorder {
            recorder.on_focus(ev);
        }
    }

    // 输入闸门：closed 时停转发真实输入（Pointer/Keyboard）。
    if !conn.input_gate_open && matches!(role, Role::Pointer | Role::Keyboard) {
        return Ok(());
    }
    // 聚焦过滤（阶段 3）：gate 拦截的事件不到这里（gate 已过滤全部
    // Pointer/Keyboard 事件）；gate 开时按策略判断放行（unfocus 默认过滤、
    // focus 默认不过滤）。被过滤的聚焦事件不转发给 app（游戏不知道失焦，
    // 避免后台暂停），rec 命令已在上面生成。
    if let Some(ev) = &focus_ev {
        if !conn.focus_filter.allow(ev) {
            if super::proxy_debug_enabled() {
                eprintln!(
                    "automate proxy: [focus-filter] filtered {} surface={}",
                    ev.kind_label(),
                    ev.surface
                );
            }
            // unfocus 时释放 Alt/Tab 修饰键（主人裁定 2026-12-15）：wine 侧
            // Alt 键 stuck 是 wine 内部状态（release 事件丢失），unfocus 被
            // 过滤时发送 Alt 左/右 + Tab 的 release 事件清除 stuck 状态。
            if ev.kind.is_unfocus() {
                super::input::release_unfocus_modifiers(conn);
            }
            return Ok(());
        }
    }
    // tap 钩子（录制）。
    if matches!(role, Role::Pointer | Role::Keyboard) {
        emit_taps(conn, role, &msg);
    }

    let server_sender = conn.to_server(msg.sender_id);

    // 记录最近活动的键盘/鼠标 object（主人裁定 2026-12-15）：代理转发 KWin 的
    // 键盘/鼠标事件给 app 时，分别记录 sender（to_server 后的 app 侧 object id）。
    // 键盘注入往 last_keyboard_object 发，鼠标注入往 last_pointer_object 发，
    // 而不是固定的 keyboard_obj/pointer_obj——解决多 app 连接（zenity + 游戏）
    // 场景下 object 绑错（绑到 zenity 的 wl_keyboard/wl_pointer 而非游戏的）
    // 导致注入事件到达不了游戏的问题。
    //
    // 目标切换日志用 cfg(feature = "debug-object-track")（主人裁定 2026-12-15）：
    // 更换追踪目标（prev != now）时打印之前的目标和现在的目标。debug feature
    // 引用 debug-object-track（开启 debug 即开启），但注入逻辑不直接绑
    // cfg(feature = "debug")——单独开关目标切换日志。
    if server_sender != NULL_ID {
        match role {
            Role::Keyboard => {
                #[cfg(feature = "debug-object-track")]
                let prev = conn.last_keyboard_object;
                conn.last_keyboard_object = Some(server_sender);
                #[cfg(feature = "debug-object-track")]
                if prev != Some(server_sender) {
                    eprintln!(
                        "automate proxy: [last-active] keyboard target switch: prev={:?} now={}",
                        prev, server_sender
                    );
                }
            }
            Role::Pointer => {
                #[cfg(feature = "debug-object-track")]
                let prev = conn.last_pointer_object;
                conn.last_pointer_object = Some(server_sender);
                #[cfg(feature = "debug-object-track")]
                if prev != Some(server_sender) {
                    eprintln!(
                        "automate proxy: [last-active] pointer target switch: prev={:?} now={}",
                        prev, server_sender
                    );
                }
            }
            _ => {}
        }
    }

    // wl_display.delete_id / error 的 object_id 是 KWin 侧 id（Uint 参数，
    // 通用 object 映射不覆盖 Uint）：显式映射成 server 侧 id 转发，否则
    // client 收到 KWin 侧 id 数值会误销毁自己同名 id 的对象（实测 es2gears
    // 渲染卡死：delete_id 误杀 buffer/callback，动画停在第 3 帧）。
    // delete_id 映射为 NULL（KWin 侧 id 无 server 孪生，如 proxy 自己应答
    // get_registry 建的 KWin registry）时**跳过整条事件**：libwayland 没有
    // 「全局 delete_id」语义，转发 delete_id(0) 会让 client 报
    // "received delete_id for unknown id (0)"。error 的 object_id=0 是合法
    // 全局错误（不指向特定对象），保留转发。
    let mut msg = msg;
    if iface.name == "wl_display" && matches!(msg.opcode, 0 | 1) {
        if let Some(Argument::Uint(oid)) = msg.args.first() {
            let mapped = conn.to_server(*oid);
            if msg.opcode == 1 && mapped == NULL_ID {
                return Ok(());
            }
            msg.args[0] = Argument::Uint(mapped);
        }
    }

    // 事件 new_id：建 server 侧孪生对象 + 映射。
    let mut out_args: Vec<Argument> = Vec::with_capacity(msg.args.len());
    let ev_def = interface::event_def(iface, msg.opcode as u32);
    for (i, arg) in msg.args.iter().enumerate() {
        match arg {
            Argument::Object(id) => out_args.push(Argument::Object(conn.to_server(*id))),
            Argument::NewId(id) => {
                if *id == NULL_ID {
                    out_args.push(Argument::NewId(NULL_ID));
                } else {
                    let child_name = ev_def
                        .and_then(|d| d.args.get(i))
                        .and_then(interface::arg_child)
                        .unwrap_or("");
                    let Some(child_iface) = interface::by_name(child_name) else {
                        out_args.push(Argument::NewId(NULL_ID));
                        continue;
                    };
                    let child_version = conn
                        .objects
                        .upstream_object(msg.sender_id)
                        .map(|o| o.version.min(child_iface.version))
                        .unwrap_or(child_iface.version);
                    let child_role = object::role_for_interface(child_iface.name);
                    // wl-proxy 式透传（P0 根因修复，对比 wl-proxy 0.1.5 object.rs
                    // set_server_id：server id >= MIN_SERVER_ID=0xff000000）：KWin 分配
                    // 的 server 侧 new_id 全在高位段（>= 0xff000000），与 app 自己分配
                    // 的低位 client id 空间天然分离，**直接透传给 app，不重新分配**。
                    // app 后续引用此对象时 to_upstream 走恒等映射（link(id, id)）。
                    // 之前用 alloc_server_id（0x8000_0000 起）替换 KWin 的高位 id，
                    // es2gears 的 libwayland 对 0x80000000 这个「中间值」语义混乱
                    // （既非 client 分配的低位、也非 KWin 分配的高位），mesa 的 buffer
                    // 状态机错乱 → eglCreateWindowSurface 收到 created 仍判 EGLUT 失败
                    // （strace 实锤：es2gears recvmsg 收到 12 字节 created 后仍
                    // "EGLUT: failed to create surface"）。
                    let app_id = if *id >= crate::proxy::MIN_SERVER_ID {
                        *id // 透传 KWin 的 server 侧 id（高位），恒等映射
                    } else {
                        // 回退：KWin server id 理论上都 >= 0xff000000，此分支不该进。
                        conn.objects.alloc_server_id()
                    };
                    conn.objects.add_server(app_id, child_iface, child_version);
                    conn.link(app_id, *id);
                    conn.track_created(child_role, app_id, &msg);
                    out_args.push(Argument::NewId(app_id));
                }
            }
            Argument::Fd(fd) => {
                // 转发时 dup 一份（write_message 会再 dup 一份送 SCM_RIGHTS）。
                let dup = bookkeeping::dup_fd(fd.as_fd());
                out_args.push(Argument::Fd(dup));
            }
            other => out_args.push(other.clone()),
        }
    }

    let out = Message::new(server_sender, msg.opcode, out_args);
    conn.write_app(&out, &[])?;

    // wl_callback.done：销毁 server 侧 callback（destructor 语义）。
    if role == Role::Callback && msg.opcode == 0 {
        if let Some(server_cb) = conn.objects.server_object(msg.sender_id).map(|o| o.protocol_id) {
            // 找映射的 app callback id（u2s: kwin sender -> server）。
            let app_cb = conn.to_server(msg.sender_id);
            if app_cb != NULL_ID {
                conn.objects.unlink_server(app_cb);
            }
            let _ = server_cb;
        }
    }
    Ok(())
}

/// 聚焦事件识别 + 状态跟踪（阶段 1；forward_kwin_event 在 input gate 之前调用）。
///
/// 流程：classify_event 识别（iface.name + opcode）→ surface_from_args 提取
/// args[1] 的 KWin 面 surface id → to_server 映射成 app 面 id → FocusState.apply
/// 更新跟踪（pointer_focus/keyboard_focus/focused_surface）。
///
/// surface 映射语义：聚焦跟踪沿用现有 focused_surface 的语义——**跟踪 app 面
/// （server）surface id**（unlink_server 清理、surface_ids 映射、
/// AppConn::focused_surface() 返回值都以 app 面 id 为 key/值），故 KWin 面
/// surface id 必须 to_server 映射后再跟踪（NULL_ID/未映射 = 无有效 surface，
/// 跳过跟踪）。
///
/// 返回 Some(FocusEvent) = 识别到聚焦事件（阶段 3 接线用：FocusRecorder 回调
/// + FocusFilter 放行判断都在 forward_kwin_event 基于本返回值做）；None =
/// 非聚焦事件 / 无有效 surface（照常转发，不影响 focus 状态）。
fn track_focus_event(conn: &mut Conn, iface_name: &str, msg: &Message) -> Option<FocusEvent> {
    let Some(kind) = classify_event(iface_name, msg.opcode) else {
        return None;
    };
    let Some(kwin_surface) = surface_from_args(&msg.args) else {
        return None;
    };
    let server_surface = conn.to_server(kwin_surface);
    if server_surface == NULL_ID {
        // KWin 面 surface 无 app 孪生（理论不该发生：surface 都在 ObjectTable
        // 有映射；防御性跳过）。
        return None;
    }
    let ev = FocusEvent::new(kind, server_surface);
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [focus] {} surface={} pointer_focus={:?} keyboard_focus={:?} focused_surface={:?}",
            ev.kind_label(),
            ev.surface,
            conn.focus.pointer_focus,
            conn.focus.keyboard_focus,
            conn.focus.focused_surface,
        );
    }
    conn.focus.apply(ev.kind, ev.surface);
    Some(ev)
}

// ------------------------------------------------------------------
// 簿记（capture / 注入）—— 迁移自旧 conn.rs
// ------------------------------------------------------------------

impl Conn {
    /// 转发前记录协议专属状态（capture 簿记）。
    fn track_request(&mut self, role: Role, msg: &Message) {
        match role {
            Role::Surface => {
                // wl_surface.attach(buffer, x, y)：opcode 1。
                if msg.opcode == 1 {
                    if let Some(Argument::Object(buf)) = msg.args.first() {
                        let attached = (*buf != NULL_ID)
                            .then(|| self.buffers.get(buf).and_then(bookkeeping::retain_frame))
                            .flatten();
                        let entry = self.surfaces.entry(msg.sender_id).or_default();
                        entry.attached = attached;
                    }
                }
                // wl_surface.commit：opcode 6。
                if msg.opcode == 6 {
                    let entry = self.surfaces.entry(msg.sender_id).or_default();
                    entry.commit_count += 1;
                }
            }
            Role::ShmPool => {
                // wl_shm_pool.resize：opcode 2。
                if msg.opcode == 2 {
                    if let Some(Argument::Int(size)) = msg.args.first() {
                        if let Some(pool) = self.shm_pools.get_mut(&msg.sender_id) {
                            pool.size = *size;
                        }
                    }
                }
            }
            Role::DmaBufParams => match msg.opcode {
                // add(fd, plane_idx, offset, stride, modifier_hi, modifier_lo)
                1 => {
                    let mut fd = None;
                    let mut uints = Vec::new();
                    for arg in &msg.args {
                        match arg {
                            Argument::Fd(f) => fd = Some(bookkeeping::dup_fd(f.as_fd())),
                            Argument::Uint(v) => uints.push(*v),
                            _ => {}
                        }
                    }
                    if let (Some(fd), Some(&idx), Some(&off), Some(&st), Some(&hi), Some(&lo)) = (
                        fd,
                        uints.first(),
                        uints.get(1),
                        uints.get(2),
                        uints.get(3),
                        uints.get(4),
                    ) {
                        let modifier = (u64::from(hi) << 32) | u64::from(lo);
                        if super::proxy_debug_enabled() {
                            eprintln!(
                                "dmabuf add: plane={} offset={} stride={} modifier={modifier:#018x} fd={}",
                                idx,
                                off,
                                st,
                                fd.as_raw_fd()
                            );
                        }
                        if let Some(params) = self.dmabuf_params.get_mut(&msg.sender_id) {
                            params.planes.insert(
                                idx,
                                bookkeeping::DmaBufPlane {
                                    fd,
                                    offset: off,
                                    stride: st,
                                    modifier,
                                },
                            );
                        }
                    }
                }
                // create(width, height, format, flags)
                2 | 3 => {
                    if let Some(params) = self.dmabuf_params.get_mut(&msg.sender_id) {
                        let mut ints = Vec::new();
                        for arg in &msg.args {
                            match arg {
                                Argument::Int(v) => ints.push(*v),
                                Argument::Uint(v) => ints.push(*v as i32),
                                _ => {}
                            }
                        }
                        if ints.len() >= 4 {
                            params.width = ints[0];
                            params.height = ints[1];
                            params.format = ints[2] as u32;
                            params.flags = ints[3] as u32;
                            if super::proxy_debug_enabled() {
                                eprintln!(
                                    "dmabuf create: {}x{} format={:#x} flags={}",
                                    params.width, params.height, params.format, params.flags
                                );
                            }
                        }
                    }
                }
                _ => {}
            },
            Role::TextInput => match msg.opcode {
                // zwp_text_input_v3.enable：opcode 1。
                1 => self.text_input_pending_enabled = true,
                // zwp_text_input_v3.disable：opcode 2。
                2 => self.text_input_pending_enabled = false,
                // zwp_text_input_v3.commit：opcode 7。
                7 => {
                    self.text_input_commit_serial = self.text_input_commit_serial.wrapping_add(1);
                    self.text_input_enabled = self.text_input_pending_enabled;
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// 注册新建对象（带 new_id 的请求/事件）的簿记。
    fn track_created(&mut self, role: Role, new_server: u32, msg: &Message) {
        match role {
            Role::ShmPool => {
                // wl_shm.create_pool：注册 shm pool（fd + size），create_buffer
                // 的 ShmBuffer 分支按 sender（pool id）查这里。
                let mut fd = None;
                let mut size = 0;
                for arg in &msg.args {
                    match arg {
                        Argument::Fd(f) => fd = Some(bookkeeping::dup_fd(f.as_fd())),
                        Argument::Int(v) => size = *v,
                        _ => {}
                    }
                }
                if let Some(fd) = fd {
                    self.shm_pools.insert(new_server, ShmPool { fd, size });
                }
            }
            Role::ShmBuffer => {
                // dmabuf buffer 的两种注册路径（都要求 sender 是 params 对象，
                // 但 sender 面不同）：
                // - create_immed（app 请求）：sender 是 app 面 params id，
                //   args 带几何（width/height/format/flags）。
                // - created 事件（KWin→app，create 异步路径）：sender 是 KWin
                //   面 params id，dmabuf_params 的 key 是 app 面 id，需经
                //   to_server（u2s：KWin 面 → app 面）映射；事件 args 只有
                //   buffer new_id 无几何，用 create 请求时 track_request 存进
                //   params 的 width/height/format/flags 构造。
                // 不映射 sender 会让 created 路径查不到 params → buffer 不注册
                // → attach 簿记 attached=None → capture 读不到 dmabuf 帧
                //（PvZ/wine DXVK 走 create 异步路径，实测 attach 的 buffer id
                // 全是 KWin 分配的高位 id，attached 簿记永远空）。
                let params_sender = self.dmabuf_params_key(msg.sender_id);
                if let Some(params) = self.dmabuf_params.get(&params_sender) {
                    let mut ints = Vec::new();
                    for arg in &msg.args {
                        match arg {
                            Argument::Int(v) => ints.push(*v),
                            Argument::Uint(v) => ints.push(*v as i32),
                            _ => {}
                        }
                    }
                    // create_immed：args 自带几何；created 事件：无几何，用
                    // params 存储的 create 几何（track_request 已填）。
                    let frame = if ints.len() >= 4 {
                        params.to_frame(ints[0], ints[1], ints[2] as u32, ints[3] as u32)
                    } else {
                        params.to_frame(params.width, params.height, params.format, params.flags)
                    };
                    if let Some(frame) = frame {
                        self.buffers.insert(
                            new_server,
                            BufferKind::DmaBuf {
                                fd: frame.fd,
                                offset: frame.offset,
                                stride: frame.stride,
                                modifier: frame.modifier,
                                width: frame.width,
                                height: frame.height,
                                format: frame.format,
                                flags: frame.flags,
                            },
                        );
                    }
                    return;
                }
                let mut ints = Vec::new();
                for arg in &msg.args {
                    match arg {
                        Argument::Int(v) => ints.push(*v),
                        Argument::Uint(v) => ints.push(*v as i32),
                        _ => {}
                    }
                }
                if ints.len() >= 5 {
                    if let Some(pool) = self.shm_pools.get(&msg.sender_id) {
                        self.buffers.insert(
                            new_server,
                            BufferKind::Shm {
                                fd: bookkeeping::dup_fd(pool.fd.as_fd()),
                                pool_size: pool.size,
                                offset: ints[0],
                                width: ints[1],
                                height: ints[2],
                                stride: ints[3],
                                format: ints[4] as u32,
                            },
                        );
                    }
                }
            }
            Role::DmaBufParams => {
                self.dmabuf_params.insert(new_server, DmaBufParams::default());
            }
            Role::Pointer => self.pointer_obj = Some(new_server),
            Role::Keyboard => self.keyboard_obj = Some(new_server),
            Role::TextInput => self.text_input_obj = Some(new_server),
            Role::Surface => {
                self.next_surface_id = self.next_surface_id.wrapping_add(1);
                self.surface_ids.insert(new_server, self.next_surface_id);
                self.surfaces.entry(new_server).or_default();
            }
            _ => {}
        }
    }

    /// dmabuf params 簿记的 key（app 面 id）：app 请求（create_immed）的 sender
    /// 就是 app 面 params id；KWin 事件（created）的 sender 是 KWin 面 params id，
    /// dmabuf_params 的 key 是 app 面 id，需经 to_server（u2s：KWin 面 → app 面）
    /// 映射。查不到映射时回退原 sender（不会命中，走 shm 分支）。
    fn dmabuf_params_key(&self, sender: u32) -> u32 {
        if self.dmabuf_params.contains_key(&sender) {
            sender
        } else {
            self.to_server(sender)
        }
    }
}

/// 把 KWin 真实输入转成 TappedEvent 回调所有 tap sink。
fn emit_taps(conn: &mut Conn, role: Role, msg: &Message) {
    if conn.taps.is_empty() {
        return;
    }
    let events: Vec<super::types::TappedEvent> = match role {
        Role::Pointer => match msg.opcode {
            2 => {
                // wl_pointer.motion(time, x, y)；wl_fixed 24.8 → f64：÷256.0（2^8）。
                if let (Some(Argument::Fixed(x)), Some(Argument::Fixed(y))) =
                    (msg.args.get(1), msg.args.get(2))
                {
                    vec![super::types::TappedEvent::Motion {
                        x: *x as f64 / 256.0,
                        y: *y as f64 / 256.0,
                    }]
                } else {
                    Vec::new()
                }
            }
            3 => {
                // wl_pointer.button(serial, time, button, state)；state=1：pressed。
                if let (Some(Argument::Uint(btn)), Some(Argument::Uint(state))) =
                    (msg.args.get(2), msg.args.get(3))
                {
                    vec![super::types::TappedEvent::Button { btn: *btn, pressed: *state == 1 }]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        },
        Role::Keyboard => match msg.opcode {
            3 => {
                // wl_keyboard.key(serial, time, key, state)；state=1：pressed。
                if let (Some(Argument::Uint(key)), Some(Argument::Uint(state))) =
                    (msg.args.get(2), msg.args.get(3))
                {
                    vec![super::types::TappedEvent::Key { keycode: *key, pressed: *state == 1 }]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    if events.is_empty() {
        return;
    }
    let taps: Vec<Arc<dyn TapSink + Send>> = conn.taps.iter().cloned().collect();
    for sink in taps {
        for ev in &events {
            sink.on_input(ev);
        }
    }
}

// ------------------------------------------------------------------
// AppConn：单连接对外句柄（DESIGN.md 3.2）
// ------------------------------------------------------------------

/// 单条 proxied 应用连接的对外句柄（线程安全，可跨线程 clone 使用）。
///
/// 注入与转发都在该连接的转发线程内串行执行；inject_* 从任意线程调用时
/// 入队，转发线程 drain（DESIGN.md 4 线程模型）。
pub struct AppConn {
    inner: Arc<Mutex<Conn>>,
    app_id: AppId,
    pid: u32,
    transport: Transport,
    /// notify pipe 写端：inject_* 唤醒转发线程。
    notify_w: RawFd,
    /// 转发线程句柄（shutdown 时 join）。
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl AppConn {
    /// 为一条已接受的 app 流建立代理：setup + notify pipe + 转发线程。
    ///
    /// app_stream / upstream_stream 移入转发线程持有（保证 raw fd 存活到线程
    /// 结束，线程退出 drop 时关 fd）。
    pub(crate) fn new(
        app_stream: UnixStream,
        upstream_stream: UnixStream,
        app_id: AppId,
        peer_pid: u32,
        policy: super::interfaces::InterfacePolicy,
        stopping: Arc<AtomicBool>,
    ) -> Result<Self> {
        let conn = setup(&app_stream, &upstream_stream, policy)?;

        // notify pipe：读端进转发线程 poll，写端供 inject_* 唤醒。
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: fds 是合法两元素数组，libc::pipe 写回读/写端 fd。
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(ProxyError::Socket(format!(
                "pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        // 两端非阻塞：写端注入调用方绝不因 pipe 满阻塞；读端转发线程「读空循环」
        // 在 pipe 空时 read 返回 EAGAIN 而非阻塞（否则 poll 唤醒后读空死锁）。
        // SAFETY: fds[0]/fds[1] 是刚创建的 pipe 端，fcntl 只设 O_NONBLOCK 位。
        for fd in [fds[0], fds[1]] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags >= 0 {
                unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
            }
        }

        let conn_for_thread = conn.clone();
        let stopping_for_thread = stopping.clone();
        let join = std::thread::Builder::new()
            .name(format!("automate-proxy-{app_id}"))
            .spawn(move || {
                run_forward_loop(
                    &conn_for_thread,
                    &stopping_for_thread,
                    fds[0],
                    app_stream,
                    upstream_stream,
                );
                // 转发线程退出：标记 dead + 关 pipe（stream 已随闭包 drop 关 fd）。
                conn_for_thread.lock().unwrap().dead = true;
                // SAFETY: fds[0]/fds[1] 是本函数创建的 pipe fd，退出后关闭。
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
            })
            .map_err(|e| ProxyError::Other(format!("could not start proxy thread: {e}")))?;

        Ok(Self {
            inner: conn,
            app_id,
            pid: peer_pid,
            transport: Transport::NativeWayland,
            notify_w: fds[1],
            join: Mutex::new(Some(join)),
        })
    }

    /// 该连接的应用 id（ProxySeat 分配）。
    pub fn app_id(&self) -> AppId {
        self.app_id
    }
    /// 该连接 xdg_toplevel.set_app_id 旁路记录的 app_id 字符串（元信息；
    /// None = 未记录/未设置）。与 [`AppConn::app_id`]（ProxySeat 分配的 u64
    /// 连接 id）语义不同，这里返回 app 设置的窗口 app_id 字符串（如
    /// "ProtonFixes" / "PlantsVsZombies"）。阶段 A 的辅助工具黑名单已被
    /// 主人否决（2026-12-12），此字段保留作元信息（日志/调试），不再用于
    /// bind_app_conn 识别主游戏连接。
    pub fn xdg_app_id(&self) -> Option<String> {
        self.inner.lock().unwrap().xdg_app_id.clone()
    }
    /// 该连接 xdg_toplevel.set_title 旁路记录的窗口标题（None = 未记录/未设置）。
    /// capture 自动锁定用（主人裁定 2026-12-15）：xdg_app_id 缺失（bevy 不发
    /// set_app_id）时用窗口标题做 caption 匹配（KRunner 的 caption 字段同款值）。
    pub fn window_title(&self) -> Option<String> {
        self.inner.lock().unwrap().window_title.clone()
    }
    /// 对端真实 pid（SO_PEERCRED）。
    pub fn pid(&self) -> u32 {
        self.pid
    }
    /// 该连接的对端 socket fd（accept 的 app stream 原始 fd；capture_10/
    /// capture_all 截图文件名 `$pid.$fd.png` 与 capture_select `<pid>.<fd>`
    /// 定位用——外部用户从截图文件名反查连接）。
    pub fn app_fd(&self) -> RawFd {
        self.inner.lock().unwrap().app_fd
    }
    /// 该连接当前 attached buffer 的最大分辨率（[super::capture::primary_frame]
    /// 同款选面逻辑：area 最大 + commit_count 平局裁决；无 attached buffer /
    /// 连接死 = None）。
    ///
    /// capture_10/capture_all 按分辨率（area）排序的依据 + 分辨率自动连接
    /// 规则（seat.rs）比较「新连接 vs 当前绑定连接」的依据。注意与
    /// [`AppConn::capture_frame`] 一致：两者都从 surfaces 选同一 surface
    /// （area 最大 + commit_count 平局），截图尺寸 = 分辨率返回值。
    pub fn resolution(&self) -> Option<(u32, u32)> {
        let conn = self.inner.lock().unwrap();
        if conn.dead {
            return None;
        }
        let mut best: Option<(i64, u64, (u32, u32))> = None;
        for state in conn.surfaces.values() {
            let Some(attached) = state.attached.as_ref() else {
                continue;
            };
            let (width, height) = match attached {
                super::bookkeeping::AttachedFrame::Shm(f) => (f.width, f.height),
                super::bookkeeping::AttachedFrame::Dmabuf(f) => (f.width, f.height),
            };
            let area = i64::from(width.max(0)) * i64::from(height.max(0));
            match &best {
                Some((best_area, best_commits, _))
                    if (*best_area, *best_commits) >= (area, state.commit_count) => {}
                _ => best = Some((area, state.commit_count, (width as u32, height as u32))),
            }
        }
        best.map(|(_, _, wh)| wh)
    }
    /// 该连接走的 transport（直连 proxy = NativeWayland）。
    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// 入队动作并唤醒转发线程（DESIGN.md 3.2：任意线程可调）。
    fn enqueue(&self, action: Action) -> Result<()> {
        {
            let mut conn = self.inner.lock().unwrap();
            if conn.dead {
                return Err(ProxyError::ConnectionClosed);
            }
            // 调试日志（主人 2026-12-15 键盘注入 bug 定位）：enqueue push 到哪个
            // conn（app_fd）+ actions 数量 + action 类型（push 前打印，避免 move）。
            if super::proxy_debug_enabled() {
                let variant = match &action {
                    Action::Motion { .. } => "Motion",
                    Action::Button { .. } => "Button",
                    Action::Click { .. } => "Click",
                    Action::Key { .. } => "Key",
                    Action::Text(_) => "Text",
                    Action::Scroll { .. } => "Scroll",
                    Action::Focus { .. } => "Focus",
                };
                eprintln!(
                    "automate proxy: [enqueue] app_fd={} actions_before={} action={}",
                    conn.app_fd,
                    conn.actions.len(),
                    variant
                );
            }
            conn.actions.push(action);
        }
        // 唤醒转发线程（失败忽略：poll 循环 200ms 超时兜底）。
        // SAFETY: notify_w 是本连接创建的 pipe 写端；单次 1 字节写入。
        let wret = unsafe { libc::write(self.notify_w, b"x".as_ptr().cast(), 1) };
        // 调试日志：notify_w 写入返回值（定位 notify pipe 唤醒是否成功）。
        if super::proxy_debug_enabled() {
            eprintln!("automate proxy: [enqueue] notify_w write ret={wret}");
        }
        Ok(())
    }

    /// 注入指针移动（surface-local 坐标，DESIGN.md 6）。
    pub fn inject_motion(&self, x: f64, y: f64) -> Result<()> {
        self.enqueue(Action::Motion { x, y })
    }
    /// 注入指针按钮。
    pub fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<()> {
        self.enqueue(Action::Button { x, y, btn, pressed })
    }
    /// 注入点击。
    pub fn inject_click(&self, x: f64, y: f64, btn: u32, count: u32) -> Result<()> {
        self.enqueue(Action::Click { x, y, btn, count })
    }
    /// 注入按键组合。
    pub fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<()> {
        self.enqueue(Action::Key { combo: combo.clone(), pressed })
    }
    /// 注入 Unicode 文本。
    pub fn inject_text(&self, text: &str) -> Result<()> {
        self.enqueue(Action::Text(text.to_string()))
    }
    /// 注入滚动。
    pub fn inject_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.enqueue(Action::Scroll { dx, dy })
    }

    /// 截取一帧（capture 读回）。
    ///
    /// 簿记读回（bookkeeping 结构）：primary_frame 从 surfaces 选最可能是主窗口
    /// 的 attached buffer（dup fd 保活），read_frame mmap 读像素解码为 RGB。
    pub fn capture_frame(&self) -> Result<super::types::CapturedFrame> {
        let conn = self.inner.lock().unwrap();
        if conn.dead {
            return Err(ProxyError::ConnectionClosed);
        }
        let frame = super::capture::primary_frame(&conn).ok_or(ProxyError::NoShmFrame)?;
        super::capture::read_frame(&frame)
    }

    /// 设录制 tap sink（2026-12-21 修复短连接 tap 累积：同 [TapSink::tap_key]
    /// 去重）。
    ///
    /// 去重语义：sink 的 [TapSink::tap_key] 返回非空字符串时，先移除 taps 里
    /// 已有同 key 的旧实例再 push（替换而非累积）；返回空串（默认）保持旧
    /// 语义（每次 push）。用途：control plane 短连接模式下 handle_client 每
    /// 连接注册 LocTrackerTap，AppConn 共享导致 taps Vec 随连接次数累积
    /// （所有实例写同一共享 loc，替换无损）。
    pub fn set_tap(&self, sink: Box<dyn TapSink + Send>) {
        let mut inner = self.inner.lock().unwrap();
        let key = sink.tap_key();
        if !key.is_empty() {
            // 同 key 替换：移除已有同 key 旧实例，避免短连接 tap 累积。
            inner.taps.retain(|t| t.tap_key() != key);
        }
        inner.taps.push(sink.into());
        // 诊断日志（主人 BUG 1 排查 2026-12-21）：recorder sink 变化时打印
        // taps 状态——正常应只有 1 个 recorder sink；>1 = 累积异常（重复记录
        // 根因）。LocTrackerTap 等普通 sink 不打（短连接每连接注册，刷屏）。
        if key == "recorder" {
            let recorder_sinks = inner.taps.iter().filter(|t| t.tap_key() == "recorder").count();
            eprintln!(
                "automate proxy: [set-tap] recorder attached (taps_now={}, recorder_sinks={recorder_sinks}{})",
                inner.taps.len(),
                if recorder_sinks > 1 { ", 累积异常！" } else { "" }
            );
        }
    }
    /// 设输入闸门（open=false 停转发真实输入，只放行注入）。
    pub fn set_input_gate(&self, open: bool) {
        self.inner.lock().unwrap().input_gate_open = open;
    }
    /// 当前聚焦 surface 的稳定 id（focused_surface 跟踪）。
    pub fn focused_surface(&self) -> Option<SurfaceId> {
        let conn = self.inner.lock().unwrap();
        conn.focus.focused_surface.and_then(|s| conn.surface_ids.get(&s).copied())
    }
    /// 当前聚焦 surface 的 app 面 id（rec 架构重构阶段 3：rec 子线程判断
    /// 「窗口是否聚焦 / 聚焦到哪个 surface」用——与 [`AppConn::focused_surface`]
    /// 的稳定 id 语义不同，这里直接给 app 面 surface id（合成 enter/leave 的
    /// 目标 id 空间，与 FocusCommand.surface 一致）。
    pub fn focused_app_surface(&self) -> Option<u32> {
        self.inner.lock().unwrap().focus.focused_surface
    }

    // ---- 聚焦过滤 + rec 命令钩子（rec 架构重构阶段 3）----

    /// 修改聚焦过滤策略（控制平面 `focus filter <policy>` 命令；原子写，
    /// 下一个聚焦事件立即按新策略判断，见 focus.rs 的 PolicyFocusFilter）。
    pub fn set_focus_filter_policy(&self, policy: super::focus::FocusFilterPolicy) {
        self.inner.lock().unwrap().focus_filter.set(policy);
    }
    /// 当前聚焦过滤策略（查询；`focus show` 命令 / debug 用）。
    pub fn focus_filter_policy(&self) -> super::focus::FocusFilterPolicy {
        self.inner.lock().unwrap().focus_filter.policy()
    }
    /// 设聚焦 rec 命令钩子（main.rs 接线：WorkerFocusRecorder，识别 focus/
    /// unfocus 生成 rec 命令交 rec 子线程，不放入录制 json）。
    pub fn set_focus_recorder(&self, recorder: Arc<dyn super::focus::FocusRecorder>) {
        self.inner.lock().unwrap().focus_recorder = Some(recorder);
    }
    /// 聚焦控制（rec 架构重构阶段 3）：合成 enter/leave 修改窗口聚焦状态。
    ///
    /// `surface` = app 面 surface id（None = 由 proxy 选当前最佳 surface：
    /// focused=true 选 target_surface（commit_count 最多），focused=false 选
    /// 当前聚焦 surface 回退最佳）；`focused` = true 聚焦（合成 pointer+
    /// keyboard enter）/ false 失活（合成 pointer+keyboard leave）。入队
    /// Action，转发线程 drain 后即时执行（focus_action 语义，见 input.rs）。
    pub fn inject_focus(&self, surface: Option<u32>, focused: bool) -> Result<()> {
        self.enqueue(super::bookkeeping::Action::Focus { surface, focused })
    }

    /// 关闭连接（标记 dead + 唤醒转发线程）。
    pub(crate) fn close(&self) {
        self.inner.lock().unwrap().dead = true;
        // SAFETY: notify_w 是本连接创建的 pipe 写端；单次 1 字节写入。
        let _ = unsafe { libc::write(self.notify_w, b"x".as_ptr().cast(), 1) };
    }
    /// join 转发线程（shutdown 用）。
    pub(crate) fn join_thread(&self) {
        if let Some(handle) = self.join.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

// ------------------------------------------------------------------
// 单元测试（聚焦事件识别 + 跟踪，rec 架构重构阶段 1/3）
// ------------------------------------------------------------------

/// 构造最小 Conn（单元测试用；假 fd = -1，不碰 socket；track_focus_event
/// 只读对象表 + 更新 focus 跟踪，不读写 fd）。pub(crate)：input.rs 的聚焦
/// 动作测试共享（conn 结构字段多，避免重复构造）。
#[cfg(test)]
pub(crate) fn test_conn() -> Conn {
    Conn {
        app_fd: -1,
        upstream_fd: -1,
        objects: ObjectTable::new(),
        server_registry: 0,
        upstream_display: 0,
        upstream_registry: 0,
        globals: HashMap::new(),
        next_app_global_name: 1,
        app_got_registry: false,
        app_read_buf: Vec::new(),
        upstream_read_buf: Vec::new(),
        pending_syncs: HashMap::new(),
        shm_pools: HashMap::new(),
        buffers: HashMap::new(),
        surfaces: HashMap::new(),
        dmabuf_params: HashMap::new(),
        surface_ids: HashMap::new(),
        next_surface_id: 0,
        pointer_obj: None,
        keyboard_obj: None,
        text_input_obj: None,
        // 最近活动的键盘/鼠标 object（主人裁定 2026-12-15）：代理转发键盘/鼠标
        // 事件时分别记录，键盘注入往 last_keyboard_object 发，鼠标注入往
        // last_pointer_object 发。初始 None（还没活动）。
        last_keyboard_object: None,
        last_pointer_object: None,
        focus: FocusState::default(),
        next_serial: 1,
        mods_depressed: 0,
        text_input_pending_enabled: false,
        text_input_enabled: false,
        text_input_commit_serial: 0,
        actions: Vec::new(),
        pending_steps: VecDeque::new(),
        taps: Vec::new(),
        input_gate_open: true,
        focus_filter: Arc::new(super::focus::PolicyFocusFilter::default()),
        focus_recorder: None,
        policy: super::interfaces::InterfacePolicy::default_policy(),
        xdg_app_id: None,
        window_title: None,
        dead: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_conn;

    /// dmabuf create 异步路径（PvZ/wine DXVK）：created 事件（KWin→app）的
    /// sender 是 KWin 面 params id，dmabuf_params 的 key 是 app 面 id，需经
    /// to_server 映射；事件 args 只有 buffer new_id 无几何，用 create 请求时
    /// track_request 存进 params 的 width/height/format/flags 构造。
    /// 修复前：sender 未映射 → dmabuf_params 查不到 → buffer 不注册 → attach
    /// 簿记 attached=None → capture 读不到 dmabuf 帧（PvZ 游戏窗口读不回的根因）。
    #[test]
    fn dmabuf_created_event_registers_buffer_and_attach() {
        let mut conn = test_conn();
        let buffer_iface = interface::by_name("wl_buffer").unwrap();
        let params_iface = interface::by_name("zwp_linux_buffer_params_v1").unwrap();
        let surf_iface = interface::by_name("wl_surface").unwrap();

        // 1. create_params：app 面 params=155，KWin 面 params=153（link 建映射）。
        conn.objects.add_server(155, params_iface, 1);
        conn.objects.add_upstream(153, params_iface, 1);
        conn.objects.link(155, 153);
        conn.dmabuf_params.insert(155, DmaBufParams::default());

        // 2. add（app 请求）：fd + plane_idx=0 + offset=0 + stride + modifier_hi/lo。
        let add = Message::new(
            155,
            1,
            vec![
                Argument::Fd(std::fs::File::open("/dev/null").unwrap().into()),
                Argument::Uint(0),
                Argument::Uint(0),
                Argument::Uint(10240),
                Argument::Uint(50331648),
                Argument::Uint(6316052),
            ],
        );
        conn.track_request(Role::DmaBufParams, &add);

        // 3. create（app 请求）：width=2560, height=1600, format=XRGB8888, flags=0。
        let create = Message::new(
            155,
            2,
            vec![
                Argument::Int(2560),
                Argument::Int(1600),
                Argument::Uint(0x34325258), // DRM_FORMAT_XRGB8888
                Argument::Uint(0),
            ],
        );
        conn.track_request(Role::DmaBufParams, &create);

        // 4. created 事件（KWin→app）：sender 是 KWin 面 params=153，
        //    new_id = KWin 分配的 buffer id 0xFF000007（透传，高位段）。
        let buffer_id = 0xff00_0007u32;
        let created = Message::new(153, 0, vec![Argument::NewId(buffer_id)]);
        conn.objects.add_server(buffer_id, buffer_iface, 1);
        conn.track_created(Role::ShmBuffer, buffer_id, &created);

        // 5. 断言：buffer 注册进 buffers（修复前这里没有）。
        assert!(
            conn.buffers.contains_key(&buffer_id),
            "created 事件应注册 dmabuf buffer"
        );
        match &conn.buffers[&buffer_id] {
            BufferKind::DmaBuf {
                width, height, format, ..
            } => {
                assert_eq!((*width, *height, *format), (2560, 1600, 0x34325258));
            }
            _ => panic!("应为 DmaBuf buffer"),
        }

        // 6. attach（app 请求）：surface=127 attach buffer_id。
        conn.objects.add_server(127, surf_iface, 1);
        let attach = Message::new(
            127,
            1,
            vec![Argument::Object(buffer_id), Argument::Int(0), Argument::Int(0)],
        );
        conn.track_request(Role::Surface, &attach);

        // 7. 断言：surface 127 的 attached 是 Dmabuf（修复前是 None）。
        let state = conn.surfaces.get(&127).expect("surface 127");
        match &state.attached {
            Some(super::super::bookkeeping::AttachedFrame::Dmabuf(f)) => {
                assert_eq!((f.width, f.height, f.format), (2560, 1600, 0x34325258));
            }
            other => panic!("attached 应为 Dmabuf，实际 {:?}", other),
        }
    }

    /// create_immed 路径（app 请求，sender 是 app 面 params id，args 带几何）：
    /// 修复不影响（sender 直接命中 dmabuf_params，几何用 args 的）。
    #[test]
    fn dmabuf_create_immed_registers_buffer() {
        let mut conn = test_conn();
        let buffer_iface = interface::by_name("wl_buffer").unwrap();
        let params_iface = interface::by_name("zwp_linux_buffer_params_v1").unwrap();
        conn.objects.add_server(155, params_iface, 1);
        conn.dmabuf_params.insert(155, DmaBufParams::default());

        // add（app 请求）：fd + plane_idx=0 + offset=0 + stride + hi/lo。
        let add = Message::new(
            155,
            1,
            vec![
                Argument::Fd(std::fs::File::open("/dev/null").unwrap().into()),
                Argument::Uint(0),
                Argument::Uint(0),
                Argument::Uint(3200),
                Argument::Uint(0),
                Argument::Uint(0),
            ],
        );
        conn.track_request(Role::DmaBufParams, &add);

        // create_immed（app 请求）：new_id=200（app 分配低位 id）+ 几何。
        let buffer_id = 200u32;
        let immed = Message::new(
            155,
            3,
            vec![
                Argument::NewId(buffer_id),
                Argument::Int(800),
                Argument::Int(600),
                Argument::Uint(0x34325258), // DRM_FORMAT_XRGB8888
                Argument::Uint(0),
            ],
        );
        conn.objects.add_server(buffer_id, buffer_iface, 1);
        conn.track_created(Role::ShmBuffer, buffer_id, &immed);

        assert!(
            conn.buffers.contains_key(&buffer_id),
            "create_immed 应注册 dmabuf buffer"
        );
        match &conn.buffers[&buffer_id] {
            BufferKind::DmaBuf {
                width, height, format, ..
            } => {
                assert_eq!((*width, *height, *format), (800, 600, 0x34325258));
            }
            _ => panic!("应为 DmaBuf buffer"),
        }
    }

    /// shm 路径回归：wl_shm.create_pool 注册 pool + wl_shm_pool.create_buffer
    /// 注册 buffer + wl_surface.attach 拦截（确认 ShmPool 分支完好，与 dmabuf
    /// 修复互不影响）。
    #[test]
    fn shm_create_pool_and_buffer_registers_and_attach() {
        let mut conn = test_conn();
        let surf_iface = interface::by_name("wl_surface").unwrap();

        // 1. wl_shm.create_pool（opcode 0）：pool=10（app 面），fd + size。
        let pool_id = 10u32;
        let create_pool = Message::new(
            8, // wl_shm sender（app 面）
            0,
            vec![
                Argument::NewId(pool_id),
                Argument::Fd(std::fs::File::open("/dev/null").unwrap().into()),
                Argument::Int(800 * 600 * 4),
            ],
        );
        conn.track_created(Role::ShmPool, pool_id, &create_pool);
        assert!(conn.shm_pools.contains_key(&pool_id), "create_pool 应注册 shm pool");

        // 2. wl_shm_pool.create_buffer（opcode 0）：buffer=11，
        //    offset=0, 800x600, stride=3200, format=ARGB8888。
        let buffer_id = 11u32;
        let create_buffer = Message::new(
            pool_id,
            0,
            vec![
                Argument::NewId(buffer_id),
                Argument::Int(0),
                Argument::Int(800),
                Argument::Int(600),
                Argument::Int(3200),
                Argument::Uint(0),
            ],
        );
        conn.track_created(Role::ShmBuffer, buffer_id, &create_buffer);
        assert!(
            conn.buffers.contains_key(&buffer_id),
            "create_buffer 应注册 shm buffer"
        );

        // 3. wl_surface.attach(buffer)：surface=43 拦截（shm 分支）。
        conn.objects.add_server(43, surf_iface, 1);
        let attach = Message::new(
            43,
            1,
            vec![Argument::Object(buffer_id), Argument::Int(0), Argument::Int(0)],
        );
        conn.track_request(Role::Surface, &attach);
        let state = conn.surfaces.get(&43).expect("surface 43");
        match &state.attached {
            Some(super::super::bookkeeping::AttachedFrame::Shm(f)) => {
                assert_eq!((f.width, f.height, f.stride), (800, 600, 3200));
            }
            other => panic!("attached 应为 Shm，实际 {:?}", other),
        }
    }

    /// 真实输入 enter/leave 更新 focus 跟踪（阶段 1 验收）：
    /// wl_pointer.enter/leave + wl_keyboard.enter/leave → 映射到 app 面
    /// surface id（to_server）后更新 pointer_focus/keyboard_focus/focused_surface。
    /// 阶段 3 扩展：track_focus_event 返回识别到的 FocusEvent（过滤/recorder 接线用）。
    #[test]
    fn track_focus_event_updates_tracking() {
        let mut conn = test_conn();
        // 建映射：app 面 surface 100 <-> KWin 面 surface 50。
        let surf_iface = interface::by_name("wl_surface").unwrap();
        conn.objects.add_server(100, surf_iface, 1);
        conn.objects.add_upstream(50, surf_iface, 1);
        conn.objects.link(100, 50);

        // wl_pointer.enter（opcode 0）：serial, surface(KWin 50), x, y。
        let enter = Message::new(
            1,
            0,
            vec![
                Argument::Uint(1),
                Argument::Object(50),
                Argument::Fixed(0),
                Argument::Fixed(0),
            ],
        );
        let ev = track_focus_event(&mut conn, "wl_pointer", &enter);
        assert_eq!(ev.map(|e| (e.kind, e.surface)), Some((super::super::focus::FocusEventKind::PointerEnter, 100)));
        assert_eq!(conn.focus.pointer_focus, Some(100));
        assert_eq!(conn.focus.focused_surface, Some(100));

        // wl_pointer.leave（opcode 1）：serial, surface。
        let leave = Message::new(1, 1, vec![Argument::Uint(2), Argument::Object(50)]);
        let ev = track_focus_event(&mut conn, "wl_pointer", &leave);
        assert_eq!(ev.map(|e| (e.kind, e.surface)), Some((super::super::focus::FocusEventKind::PointerLeave, 100)));
        assert_eq!(conn.focus.pointer_focus, None);
        assert_eq!(conn.focus.focused_surface, None);

        // wl_keyboard.enter（opcode 1）：serial, surface, keys 数组。
        let kenter = Message::new(
            1,
            1,
            vec![
                Argument::Uint(3),
                Argument::Object(50),
                Argument::Array(std::rc::Rc::from(Vec::<u8>::new())),
            ],
        );
        let ev = track_focus_event(&mut conn, "wl_keyboard", &kenter);
        assert_eq!(ev.map(|e| (e.kind, e.surface)), Some((super::super::focus::FocusEventKind::KeyboardEnter, 100)));
        assert_eq!(conn.focus.keyboard_focus, Some(100));
        assert_eq!(conn.focus.focused_surface, Some(100));

        // wl_keyboard.leave（opcode 2）：serial, surface。
        let kleave = Message::new(1, 2, vec![Argument::Uint(4), Argument::Object(50)]);
        let ev = track_focus_event(&mut conn, "wl_keyboard", &kleave);
        assert_eq!(ev.map(|e| (e.kind, e.surface)), Some((super::super::focus::FocusEventKind::KeyboardLeave, 100)));
        assert_eq!(conn.focus.keyboard_focus, None);
        assert_eq!(conn.focus.focused_surface, None);
    }

    /// 未映射 surface（KWin 面无 app 孪生）跳过跟踪（防御性）；返回 None。
    #[test]
    fn track_focus_event_skips_unmapped_surface() {
        let mut conn = test_conn();
        // 无 link：KWin 面 surface 50 无 app 孪生。
        let msg = Message::new(1, 0, vec![Argument::Uint(1), Argument::Object(50)]);
        assert!(track_focus_event(&mut conn, "wl_pointer", &msg).is_none());
        assert_eq!(conn.focus.pointer_focus, None);
        assert_eq!(conn.focus.focused_surface, None);
    }

    /// 非聚焦事件不跟踪（motion/key 等照常转发，不影响 focus 状态）；返回 None。
    #[test]
    fn track_focus_event_ignores_non_focus_events() {
        let mut conn = test_conn();
        let surf_iface = interface::by_name("wl_surface").unwrap();
        conn.objects.add_server(100, surf_iface, 1);
        conn.objects.add_upstream(50, surf_iface, 1);
        conn.objects.link(100, 50);
        // wl_pointer.motion（opcode 2）：不跟踪。
        let motion = Message::new(
            1,
            2,
            vec![Argument::Uint(1), Argument::Fixed(0), Argument::Fixed(0)],
        );
        assert!(track_focus_event(&mut conn, "wl_pointer", &motion).is_none());
        assert_eq!(conn.focus.pointer_focus, None);
        // wl_keyboard.key（opcode 3）：不跟踪。
        let key = Message::new(
            1,
            3,
            vec![Argument::Uint(1), Argument::Uint(0), Argument::Uint(30), Argument::Uint(1)],
        );
        assert!(track_focus_event(&mut conn, "wl_keyboard", &key).is_none());
        assert_eq!(conn.focus.keyboard_focus, None);
    }

    // ------------------------------------------------------------------
    // 阶段 3：聚焦过滤判断 + FocusRecorder 回调接线
    // ------------------------------------------------------------------

    /// 聚焦过滤判断（阶段 3 接线语义）：track_focus_event 返回的事件经
    /// FocusFilter 判断——默认 unfocus 过滤 / focus 放行；配置后按新策略。
    #[test]
    fn focus_filter_decision_on_tracked_events() {
        let mut conn = test_conn();
        let surf_iface = interface::by_name("wl_surface").unwrap();
        conn.objects.add_server(100, surf_iface, 1);
        conn.objects.add_upstream(50, surf_iface, 1);
        conn.objects.link(100, 50);

        // enter（focus）：默认放行。
        let enter = Message::new(1, 0, vec![Argument::Uint(1), Argument::Object(50), Argument::Fixed(0), Argument::Fixed(0)]);
        let ev = track_focus_event(&mut conn, "wl_pointer", &enter).unwrap();
        assert!(conn.focus_filter.allow(&ev), "默认策略 focus 应放行");
        // leave（unfocus）：默认过滤。
        let leave = Message::new(1, 1, vec![Argument::Uint(2), Argument::Object(50)]);
        let ev = track_focus_event(&mut conn, "wl_pointer", &leave).unwrap();
        assert!(!conn.focus_filter.allow(&ev), "默认策略 unfocus 应过滤");
        // keyboard enter/leave 同理。
        let kenter = Message::new(1, 1, vec![Argument::Uint(3), Argument::Object(50), Argument::Array(std::rc::Rc::from(Vec::<u8>::new()))]);
        let ev = track_focus_event(&mut conn, "wl_keyboard", &kenter).unwrap();
        assert!(conn.focus_filter.allow(&ev));
        let kleave = Message::new(1, 2, vec![Argument::Uint(4), Argument::Object(50)]);
        let ev = track_focus_event(&mut conn, "wl_keyboard", &kleave).unwrap();
        assert!(!conn.focus_filter.allow(&ev));
        // 配置为全不过滤（Pass）：unfocus 也放行。
        conn.focus_filter.set(super::super::focus::FocusFilterPolicy::Pass);
        assert!(conn.focus_filter.allow(&ev));
    }

    /// 聚焦 rec 命令钩子接线（阶段 3）：识别到聚焦事件回调 FocusRecorder，
    /// 生成 FocusCommand 交 rec 子线程（不放入录制 json）。
    ///
    /// 接线段模拟 forward_kwin_event 的聚焦处理（track_focus_event 返回值 +
    /// recorder 回调），验证回调收到正确事件 + 命令生成语义。
    #[test]
    fn focus_recorder_receives_events() {
        use super::super::focus::{FocusCommand, FocusRecorder};

        /// mock FocusRecorder：收集回调的聚焦事件。
        struct MockFocusRecorder {
            events: std::sync::Mutex<Vec<FocusEvent>>,
        }
        impl FocusRecorder for MockFocusRecorder {
            fn on_focus(&self, ev: &FocusEvent) {
                self.events.lock().unwrap().push(*ev);
            }
        }

        let mut conn = test_conn();
        let surf_iface = interface::by_name("wl_surface").unwrap();
        conn.objects.add_server(100, surf_iface, 1);
        conn.objects.add_upstream(50, surf_iface, 1);
        conn.objects.link(100, 50);
        let recorder = Arc::new(MockFocusRecorder {
            events: std::sync::Mutex::new(Vec::new()),
        });
        conn.focus_recorder = Some(recorder.clone());

        // 模拟 forward_kwin_event 的聚焦接线段（track + recorder 回调）。
        let enter = Message::new(1, 0, vec![Argument::Uint(1), Argument::Object(50), Argument::Fixed(0), Argument::Fixed(0)]);
        let focus_ev = track_focus_event(&mut conn, "wl_pointer", &enter);
        if let Some(ev) = &focus_ev {
            if let Some(recorder) = &conn.focus_recorder {
                recorder.on_focus(ev);
            }
        }
        let leave = Message::new(1, 1, vec![Argument::Uint(2), Argument::Object(50)]);
        let focus_ev = track_focus_event(&mut conn, "wl_pointer", &leave);
        if let Some(ev) = &focus_ev {
            if let Some(recorder) = &conn.focus_recorder {
                recorder.on_focus(ev);
            }
        }

        let recorded = recorder.events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        // enter → FocusCommand::Focus；leave → FocusCommand::Unfocus。
        assert_eq!(FocusCommand::from_focus_event(&recorded[0]), FocusCommand::Focus { surface: 100 });
        assert_eq!(FocusCommand::from_focus_event(&recorded[1]), FocusCommand::Unfocus { surface: 100 });
    }

    /// 非聚焦事件不回调 FocusRecorder（motion/key 等不生成 rec 命令）。
    #[test]
    fn focus_recorder_ignores_non_focus_events() {
        use super::super::focus::FocusRecorder;

        struct MockFocusRecorder {
            events: std::sync::Mutex<Vec<FocusEvent>>,
        }
        impl FocusRecorder for MockFocusRecorder {
            fn on_focus(&self, ev: &FocusEvent) {
                self.events.lock().unwrap().push(*ev);
            }
        }

        let mut conn = test_conn();
        let surf_iface = interface::by_name("wl_surface").unwrap();
        conn.objects.add_server(100, surf_iface, 1);
        conn.objects.add_upstream(50, surf_iface, 1);
        conn.objects.link(100, 50);
        let recorder = Arc::new(MockFocusRecorder {
            events: std::sync::Mutex::new(Vec::new()),
        });
        conn.focus_recorder = Some(recorder.clone());

        // wl_pointer.motion（opcode 2）：非聚焦事件，不跟踪也不回调。
        let motion = Message::new(1, 2, vec![Argument::Uint(1), Argument::Fixed(0), Argument::Fixed(0)]);
        let focus_ev = track_focus_event(&mut conn, "wl_pointer", &motion);
        if let Some(ev) = &focus_ev {
            if let Some(recorder) = &conn.focus_recorder {
                recorder.on_focus(ev);
            }
        }
        assert!(recorder.events.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------------------
    // 阶段 A：xdg_toplevel.set_app_id 旁路记录 app_id（bind_app_conn 识别
    // 主游戏连接用）
    // ------------------------------------------------------------------

    /// xdg_toplevel.set_app_id 旁路记录：opcode=3 request 记录 app_id 字符串到
    /// Conn.xdg_app_id；覆盖式（后设置的**非空**值生效）；不拦截转发（调用方
    /// 照常转发给 KWin）。set_app_id 不污染 window_title（两种元信息分开记录）。
    #[test]
    fn record_xdg_app_id_records_app_id() {
        let mut conn = test_conn();
        let toplevel = interface::by_name("xdg_toplevel").unwrap();
        // set_app_id（opcode 3）：app_id 字符串。
        let msg = Message::new(
            1,
            3,
            vec![Argument::Str(Some(std::ffi::CString::new("ProtonFixes").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg);
        assert_eq!(conn.xdg_app_id.as_deref(), Some("ProtonFixes"));
        assert_eq!(conn.window_title, None);

        // 覆盖式：后设置的值生效（wine 场景：主连接后续改 app_id）。
        let msg2 = Message::new(
            1,
            3,
            vec![Argument::Str(Some(std::ffi::CString::new("PlantsVsZombies").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg2);
        assert_eq!(conn.xdg_app_id.as_deref(), Some("PlantsVsZombies"));
    }

    /// xdg_app_id 之外的 request 不记录 xdg_app_id：非 xdg_toplevel 接口 /
    /// 空字符串 / NULL 参数都跳过（防御性；空与 NULL 视为未识别）。
    /// set_title（opcode 2）记录到 window_title（见 record_xdg_window_title）。
    #[test]
    fn record_xdg_app_id_ignores_other_requests() {
        let mut conn = test_conn();
        let toplevel = interface::by_name("xdg_toplevel").unwrap();
        // 非 xdg_toplevel 接口（wl_surface）不记录。
        let surf = interface::by_name("wl_surface").unwrap();
        let msg2 = Message::new(
            1,
            3,
            vec![Argument::Str(Some(std::ffi::CString::new("x").unwrap()))],
        );
        record_xdg_app_id(&mut conn, surf, &msg2);
        assert_eq!(conn.xdg_app_id, None);
        assert_eq!(conn.window_title, None);
        // 空字符串不记录（无信息量，视为未识别）。
        let msg3 = Message::new(
            1,
            3,
            vec![Argument::Str(Some(std::ffi::CString::new("").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg3);
        assert_eq!(conn.xdg_app_id, None);
        // NULL 参数不记录（协议错误防御）。
        let msg4 = Message::new(1, 3, vec![Argument::Str(None)]);
        record_xdg_app_id(&mut conn, toplevel, &msg4);
        assert_eq!(conn.xdg_app_id, None);
    }

    /// set_title（opcode 2）旁路记录窗口标题到 Conn.window_title（capture
    /// 自动锁定的 caption 匹配输入；bevy 不发 set_app_id 时用标题匹配 caption，
    /// 主人裁定 2026-12-15）。覆盖式（后设置的**非空**值生效）；空字符串 /
    /// NULL 参数跳过；不污染 xdg_app_id。
    #[test]
    fn record_xdg_window_title_records_title() {
        let mut conn = test_conn();
        let toplevel = interface::by_name("xdg_toplevel").unwrap();
        // set_title（opcode 2）：窗口标题字符串。
        let msg = Message::new(
            1,
            2,
            vec![Argument::Str(Some(std::ffi::CString::new("bevy-input-client").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg);
        assert_eq!(conn.window_title.as_deref(), Some("bevy-input-client"));
        assert_eq!(conn.xdg_app_id, None);

        // 覆盖式：后设置的值生效。
        let msg2 = Message::new(
            1,
            2,
            vec![Argument::Str(Some(std::ffi::CString::new("other-title").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg2);
        assert_eq!(conn.window_title.as_deref(), Some("other-title"));

        // 空字符串不记录（保留上一个值）。
        let msg3 = Message::new(
            1,
            2,
            vec![Argument::Str(Some(std::ffi::CString::new("").unwrap()))],
        );
        record_xdg_app_id(&mut conn, toplevel, &msg3);
        assert_eq!(conn.window_title.as_deref(), Some("other-title"));

        // NULL 参数不记录（协议错误防御）。
        let msg4 = Message::new(1, 2, vec![Argument::Str(None)]);
        record_xdg_app_id(&mut conn, toplevel, &msg4);
        assert_eq!(conn.window_title.as_deref(), Some("other-title"));
    }

    /// 生成表确认：xdg_toplevel request 顺序 destroy=0 / set_parent=1 /
    /// set_title=2 / set_app_id=3（build.rs 按 xml 声明顺序赋 opcode，
    /// record_xdg_app_id 的 opcode==3 判定依赖该顺序，xml 漂移时本测试失败）。
    #[test]
    fn xdg_toplevel_set_app_id_opcode_is_3() {
        let toplevel = interface::by_name("xdg_toplevel").unwrap();
        let names: Vec<_> = toplevel.requests.iter().map(|r| r.name).collect();
        assert_eq!(
            &names[..4],
            ["destroy", "set_parent", "set_title", "set_app_id"],
            "xdg_toplevel request order drifted from xdg-shell v7: {names:?}"
        );
    }
}
