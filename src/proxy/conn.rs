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
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::bookkeeping::{self, Action, BufferKind, DmaBufParams, ShmPool, SurfaceState};
use super::interface::{self, ArgType, InterfaceDef};
use super::object::{self, ObjectTable, Role, NULL_ID};
use super::types::{AppId, KeyCombo, ProxyError, Result, SurfaceId, TapSink, Transport};
use super::wire::{self, Argument, Message};

// ------------------------------------------------------------------
// Conn：单连接共享状态
// ------------------------------------------------------------------

/// upstream global 条目：KWin global name → 接口/版本 + app 面分配的 global name。
#[derive(Debug, Clone)]
struct GlobalEntry {
    iface: &'static InterfaceDef,
    /// KWin advertise 的版本（裁剪前）。
    kwin_version: u32,
    /// proxy 对 app 广播的版本（min(kwin, iface)）。
    advertised: u32,
    /// app 面 wl_registry.global 的 name（proxy 分配，≠ KWin name）。
    app_name: u32,
}

/// 单条 proxied 连接的共享状态。锁只被转发线程持有（AppConn 跨线程 inject 入队）。
pub struct Conn {
    self_weak: Weak<Mutex<Conn>>,

    // ---- 双 socket（server 面 = app，client 面 = KWin）----
    app_fd: RawFd,
    upstream_fd: RawFd,

    // ---- 对象表 + 映射 ----
    objects: ObjectTable,

    // ---- 核心对象 id ----
    server_display: u32,
    server_registry: u32,
    upstream_display: u32,
    upstream_registry: u32,

    // ---- globals：KWin global name → 条目 ----
    globals: HashMap<u32, GlobalEntry>,
    next_app_global_name: u32,
    /// app 是否已 get_registry（未 get 前缓存 global 事件，get 后补发）。
    app_got_registry: bool,
    /// app get_registry 前到达的 global（待补发）。
    pending_globals: Vec<u32>,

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
    surfaces: HashMap<u32, SurfaceState>,
    dmabuf_params: HashMap<u32, DmaBufParams>,
    surface_ids: HashMap<u32, SurfaceId>,
    next_surface_id: SurfaceId,

    // ---- 注入簿记 ----
    keymap_fd: Option<OwnedFd>,
    #[allow(dead_code)]
    keymap_size: u32,
    pointer_obj: Option<u32>,
    keyboard_obj: Option<u32>,
    text_input_obj: Option<u32>,
    focused_surface: Option<u32>,
    next_serial: u32,
    #[allow(dead_code)]
    mods_depressed: u32,
    text_input_pending_enabled: bool,
    text_input_enabled: bool,
    text_input_commit_serial: u32,

    // ---- 注入动作队列 + tap + 闸门 ----
    actions: Vec<Action>,
    pending_steps: VecDeque<(Instant, super::input::InjectStep)>,
    taps: Vec<Arc<dyn TapSink + Send>>,
    input_gate_open: bool,

    // ---- 元信息 ----
    app_id: AppId,
    peer_pid: u32,
    transport: Transport,
    policy: super::interfaces::InterfacePolicy,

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
        }
        if self.keyboard_obj == Some(server) {
            self.keyboard_obj = None;
        }
        if self.text_input_obj == Some(server) {
            self.text_input_obj = None;
            self.text_input_pending_enabled = false;
            self.text_input_enabled = false;
            self.text_input_commit_serial = 0;
        }
        if self.focused_surface == Some(server) {
            self.focused_surface = None;
        }
    }

    /// KWin 对象销毁：清映射。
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
        let mut buf = Vec::with_capacity(64);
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
    fn write_app(&mut self, msg: &Message, owned_fds: &[OwnedFd]) -> Result<()> {
        let mut buf = Vec::with_capacity(64);
        let mut dup_fds: Vec<OwnedFd> = Vec::new();
        wire::write_message(msg, &mut buf, &mut dup_fds)
            .map_err(|e| ProxyError::Other(format!("encode app msg: {e}")))?;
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
    app_id: AppId,
    peer_pid: u32,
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

    let conn = Arc::new_cyclic(|weak: &Weak<Mutex<Conn>>| {
        Mutex::new(Conn {
            self_weak: weak.clone(),
            app_fd,
            upstream_fd,
            objects: ObjectTable::new(),
            server_display: 0,
            server_registry: 0,
            upstream_display: 0,
            upstream_registry: 0,
            globals: HashMap::new(),
            next_app_global_name: 1,
            app_got_registry: false,
            pending_globals: Vec::new(),
            app_read_buf: Vec::new(),
            upstream_read_buf: Vec::new(),
            pending_syncs: HashMap::new(),
            shm_pools: HashMap::new(),
            buffers: HashMap::new(),
            surfaces: HashMap::new(),
            dmabuf_params: HashMap::new(),
            surface_ids: HashMap::new(),
            next_surface_id: 0,
            keymap_fd: None,
            keymap_size: 0,
            pointer_obj: None,
            keyboard_obj: None,
            text_input_obj: None,
            focused_surface: None,
            next_serial: 1,
            mods_depressed: 0,
            text_input_pending_enabled: false,
            text_input_enabled: false,
            text_input_commit_serial: 0,
            actions: Vec::new(),
            pending_steps: VecDeque::new(),
            taps: Vec::new(),
            input_gate_open: true,
            app_id,
            peer_pid,
            transport: Transport::NativeWayland,
            policy,
            dead: false,
        })
    });

    // ---- upstream registry 握手：get_registry + 收 globals ----
    {
        let mut guard = conn.lock().unwrap();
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
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buf = [0u8; 8192];
    loop {
        // 读 upstream socket（含 SCM_RIGHTS fd，这里 registry 握手无 fd）。
        let mut fds: Vec<OwnedFd> = Vec::new();
        let n = match wire::recv_raw(conn.upstream_fd, &mut buf) {
            Ok((n, f)) => {
                fds = f;
                n
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Err(ProxyError::Other(
                        "compositor advertised no globals within 3s".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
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
    Ok(())
}

/// 握手阶段解析 upstream 消息（只关心 wl_registry.global/global_remove）。
fn drain_upstream_handshake_messages(
    conn: &mut Conn,
    fdq: &mut VecDeque<OwnedFd>,
) -> Result<()> {
    let registry_iface = interface::by_name("wl_registry").unwrap();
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
            .map_err(|e| ProxyError::Other(format!("handshake parse: {e}")))?;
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
    let iface_name = std::str::from_utf8(
        iface_bytes
            .iter()
            .take_while(|b| **b != 0)
            .map(|b| *b as char)
            .collect::<Vec<_>>()
            .as_slice(),
    )
    .unwrap_or("");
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
        GlobalEntry { iface, kwin_version, advertised, app_name },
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
    let mut pollfds = [
        libc::pollfd { fd: conn.lock().unwrap().app_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: conn.lock().unwrap().upstream_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: notify_r, events: libc::POLLIN, revents: 0 },
    ];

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
        let ret = unsafe { libc::poll(pollfds.as_mut_ptr(), 3, 200) };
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
            let mut buf = [0u8; 64];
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
    let mut buf = [0u8; 16384];
    loop {
        let mut fds: Vec<OwnedFd> = Vec::new();
        let n = match wire::recv_raw(conn.app_fd, &mut buf) {
            Ok((n, f)) => {
                fds = f;
                n
            }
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

/// 转发一条 app 请求到 KWin。
fn forward_app_request(conn: &mut Conn, role: Role, iface: &'static InterfaceDef, msg: Message) -> Result<()> {
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [req] {} op={} args={:?}",
            iface.name,
            msg.opcode,
            msg.args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>()
        );
    }

    // ---- wl_display 特殊请求 ----
    if role == Role::Display {
        return forward_display_request(conn, msg);
    }
    // ---- wl_registry.bind ----
    if role == Role::Registry && msg.opcode == 0 {
        return forward_bind(conn, msg);
    }

    // ---- 簿记（capture/注入）----
    conn.track_request(role, &msg);

    // ---- 普通请求转发 ----
    let upstream_sender = conn.to_upstream(msg.sender_id);
    let has_new_id = msg.args.iter().any(|a| matches!(a, Argument::NewId(id) if *id != NULL_ID));

    // 子接口（new_id 的 interface）。
    let mut child_spec: Option<(&'static InterfaceDef, u32, u32)> = None; // (iface, version, role)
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
    let mut new_upstream_id = NULL_ID;
    let mut out_args: Vec<Argument> = Vec::with_capacity(msg.args.len());
    let mut fds_to_send: Vec<OwnedFd> = Vec::new();
    for arg in &msg.args {
        match arg {
            Argument::Object(id) => out_args.push(Argument::Object(conn.to_upstream(*id))),
            Argument::NewId(id) => {
                if *id == NULL_ID {
                    out_args.push(Argument::NewId(NULL_ID));
                } else {
                    // 分配 KWin 侧 new_id + 建对象 + 映射。
                    let kwin_id = conn.objects.alloc_upstream_id();
                    if let Some((child_iface, version, child_role)) = child_spec {
                        conn.objects.add_upstream(kwin_id, child_iface, version);
                        conn.track_created(child_role, kwin_id, &msg);
                        conn.link(*id, kwin_id);
                    }
                    new_upstream_id = kwin_id;
                    out_args.push(Argument::NewId(kwin_id));
                }
            }
            Argument::Fd(fd) => {
                // dup 一份送 KWin（SCM_RIGHTS）；簿记保活另计。
                let dup = bookkeeping::dup_fd(fd.as_fd());
                fds_to_send.push(dup);
                out_args.push(Argument::Fd(unsafe {
                    std::os::fd::OwnedFd::from(std::os::fd::BorrowedFd::borrow_raw(
                        dup.as_raw_fd(),
                    ))
                }));
            }
            other => out_args.push(other.clone()),
        }
    }

    let out = Message::new(upstream_sender, msg.opcode, out_args);
    conn.write_upstream(&out, &fds_to_send)?;

    // new_id：server 侧对象已由 app 分配（app 的 new_id），登记 + 映射。
    if has_new_id {
        if let Some(Argument::NewId(app_id)) = msg.args.iter().find(|a| matches!(a, Argument::NewId(x) if *x != NULL_ID)) {
            if let Some((child_iface, version, child_role)) = child_spec {
                conn.objects.add_server(*app_id, child_iface, version);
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
    let (Some(Argument::Uint(kwin_name)), Some(Argument::Str(Some(iface_bytes))), Some(Argument::Uint(req_version)), Some(Argument::NewId(new_id))) =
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
    let mut buf = [0u8; 16384];
    loop {
        let mut fds: Vec<OwnedFd> = Vec::new();
        let n = match wire::recv_raw(conn.upstream_fd, &mut buf) {
            Ok((n, f)) => {
                fds = f;
                n
            }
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
        forward_kwin_event(conn, obj.role, iface, msg, fdq)?;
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
    fdq: &mut VecDeque<OwnedFd>,
) -> Result<()> {
    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [ev] {} op={} args={:?}",
            iface.name,
            msg.opcode,
            msg.args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>()
        );
    }

    // 输入闸门：closed 时停转发真实输入（Pointer/Keyboard）。
    if !conn.input_gate_open && matches!(role, Role::Pointer | Role::Keyboard) {
        return Ok(());
    }
    // tap 钩子（录制）。
    if matches!(role, Role::Pointer | Role::Keyboard) {
        emit_taps(conn, role, &msg);
    }

    let server_sender = conn.to_server(msg.sender_id);

    // 事件 new_id：建 server 侧孪生对象 + 映射。
    let mut out_args: Vec<Argument> = Vec::with_capacity(msg.args.len());
    let mut fds_to_send: Vec<OwnedFd> = Vec::new();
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
                    let app_id = conn.objects.alloc_server_id();
                    let child_role = object::role_for_interface(child_iface.name);
                    conn.objects.add_server(app_id, child_iface, child_version);
                    conn.link(app_id, *id);
                    conn.track_created(child_role, app_id, &msg);
                    out_args.push(Argument::NewId(app_id));
                }
            }
            Argument::Fd(fd) => {
                let dup = bookkeeping::dup_fd(fd.as_fd());
                fds_to_send.push(dup);
                out_args.push(Argument::Fd(unsafe {
                    std::os::fd::OwnedFd::from(std::os::fd::BorrowedFd::borrow_raw(
                        dup.as_raw_fd(),
                    ))
                }));
            }
            other => out_args.push(other.clone()),
        }
    }

    let out = Message::new(server_sender, msg.opcode, out_args);
    conn.write_app(&out, &fds_to_send)?;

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
                        if let Some(params) = self.dmabuf_params.get_mut(&msg.sender_id) {
                            params.planes.insert(
                                idx,
                                bookkeeping::DmaBufPlane {
                                    fd,
                                    offset: off,
                                    stride: st,
                                    modifier: (u64::from(hi) << 32) | u64::from(lo),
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
                        }
                    }
                }
                _ => {}
            },
            Role::TextInput => match msg.opcode {
                1 => self.text_input_pending_enabled = true,
                2 => self.text_input_pending_enabled = false,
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
                // dmabuf create_immed：sender 是 params 对象。
                if let Some(params) = self.dmabuf_params.get(&msg.sender_id) {
                    let mut ints = Vec::new();
                    for arg in &msg.args {
                        match arg {
                            Argument::Int(v) => ints.push(*v),
                            Argument::Uint(v) => ints.push(*v as i32),
                            _ => {}
                        }
                    }
                    if ints.len() >= 4 {
                        if let Some(frame) =
                            params.to_frame(ints[0], ints[1], ints[2] as u32, ints[3] as u32)
                        {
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
}

/// 把 KWin 真实输入转成 TappedEvent 回调所有 tap sink。
fn emit_taps(conn: &mut Conn, role: Role, msg: &Message) {
    if conn.taps.is_empty() {
        return;
    }
    let events: Vec<super::types::TappedEvent> = match role {
        Role::Pointer => match msg.opcode {
            2 => {
                // wl_pointer.motion(time, x, y)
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
                // wl_pointer.button(serial, time, button, state)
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
                // wl_keyboard.key(serial, time, key, state)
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
        let conn = setup(&app_stream, &upstream_stream, app_id, peer_pid, policy)?;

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
    /// 对端真实 pid（SO_PEERCRED）。
    pub fn pid(&self) -> u32 {
        self.pid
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
            conn.actions.push(action);
        }
        // 唤醒转发线程（失败忽略：poll 循环 200ms 超时兜底）。
        // SAFETY: notify_w 是本连接创建的 pipe 写端；单次 1 字节写入。
        let _ = unsafe { libc::write(self.notify_w, b"x".as_ptr().cast(), 1) };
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
    /// TODO（簿记迁移后续轮）：capture.rs 适配自写 conn 的 bookkeeping 结构后
    /// 补完整读回实现；当前留桩。
    pub fn capture_frame(&self) -> Result<super::types::CapturedFrame> {
        Err(ProxyError::Other(
            "capture_frame: 自写 capture 读回待迁移（bookkeeping 结构已就绪）".into(),
        ))
    }

    /// 设录制 tap sink。
    pub fn set_tap(&self, sink: Box<dyn TapSink + Send>) {
        self.inner.lock().unwrap().taps.push(sink);
    }
    /// 设输入闸门（open=false 停转发真实输入，只放行注入）。
    pub fn set_input_gate(&self, open: bool) {
        self.inner.lock().unwrap().input_gate_open = open;
    }
    /// 当前聚焦 surface 的稳定 id（focused_surface 跟踪）。
    pub fn focused_surface(&self) -> Option<SurfaceId> {
        let conn = self.inner.lock().unwrap();
        conn.focused_surface.and_then(|s| conn.surface_ids.get(&s).copied())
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
