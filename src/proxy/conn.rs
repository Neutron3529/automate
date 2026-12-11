//! conn.rs —— 单应用连接转发器（MITM 核心，见 DESIGN.md 3.2）。
//!
//! 每条 app 连接独立一个 `AppConn`：
//! - server 面（`wayland_backend::server`）面向 app：扮演 compositor；
//! - client 面（`wayland_backend::client`）面向真实 KWin：扮演客户端。
//! 双向转发每条消息 + 对象 ID 双向重映射（s2u/u2s）+ Role 记账 + 注入 + tap。
//!
//! 机制复刻 agent-seat-linux 的 seat/proxy.rs（双 backend 转发 + ID 重映射 +
//! registry 转发 + Role 记账），自研实现，不引用该 crate。
//!
//! fd 所有权规则：消息结构持有自己的 fd（`OwnedFd`）；backend 只在同步 send
//! 期间借用裸 fd，owned 消息在每次 send 调用期间保活、之后丢弃。

use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use smallvec::{smallvec, SmallVec};
use wayland_backend::client::{Backend as CBackend, ObjectId as CId};
use wayland_backend::protocol::{Argument, Interface, Message};
use wayland_backend::server::{
    Backend as SBackend, ClientData, ClientId, GlobalHandler, GlobalId, Handle, ObjectData,
    ObjectId as SId,
};
use wayland_client::protocol::wl_display::WlDisplay;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::Proxy as _;

use super::interfaces;
use super::types::{
    AppId, KeyCombo, ProxyError, Result, SurfaceId, TapSink, Transport,
};

// ------------------------------------------------------------------
// Role 记账：给转发对象打接口标签（DESIGN.md 1.1）
// ------------------------------------------------------------------

/// 对象角色标签，供转发器在通用转发之上做协议专属簿记（capture/注入/tap）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Display,
    Registry,
    Callback,
    Surface,
    ShmPool,
    ShmBuffer,
    /// zwp_linux_buffer_params_v1：dmabuf buffer 参数收集对象（capture 拦截 fd）。
    DmaBufParams,
    Seat,
    Pointer,
    Keyboard,
    TextInput,
    Generic,
}

/// 按接口名给对象打 Role 标签。
fn role_for_interface(iface: &Interface) -> Role {
    match iface.name {
        "wl_surface" => Role::Surface,
        "wl_shm_pool" => Role::ShmPool,
        "wl_buffer" => Role::ShmBuffer,
        // dmabuf buffer 的参数对象：add 请求携带 fd，capture 拦截读回（见 capture.rs）。
        "zwp_linux_buffer_params_v1" => Role::DmaBufParams,
        "wl_seat" => Role::Seat,
        "wl_pointer" => Role::Pointer,
        "wl_keyboard" => Role::Keyboard,
        "zwp_text_input_v3" => Role::TextInput,
        "wl_callback" => Role::Callback,
        "wl_registry" => Role::Registry,
        "wl_display" => Role::Display,
        _ => Role::Generic,
    }
}

// ------------------------------------------------------------------
// capture 簿记结构
// ------------------------------------------------------------------

/// app 创建的 wl_shm pool（capture 读回源）。
#[derive(Debug)]
pub(crate) struct ShmPool {
    pub fd: OwnedFd,
    pub size: i32,
}

/// dmabuf 单个 plane（zwp_linux_buffer_params_v1.add 的参数）。
#[derive(Debug)]
pub(crate) struct DmaBufPlane {
    /// app 提交的 dmabuf fd（proxy dup 一份，app 销毁 buffer 后仍可读）。
    pub fd: OwnedFd,
    /// plane 内像素起始偏移（字节）。
    pub offset: u32,
    /// 行跨距（字节）。
    pub stride: u32,
    /// 布局 modifier（modifier_hi << 32 | modifier_lo）。LINEAR/INVALID 可直接
    /// mmap 读；tiled modifier 布局 CPU 无法直接读（capture 侧按 modifier 判断）。
    pub modifier: u64,
}

/// zwp_linux_buffer_params_v1 的累积参数（create/created 前完整）。
#[derive(Debug, Default)]
pub(crate) struct DmaBufParams {
    /// 已 add 的 plane（plane_idx 索引）。
    pub planes: HashMap<u32, DmaBufPlane>,
    /// create/create_immed 携带的 buffer 几何。
    pub width: i32,
    pub height: i32,
    pub format: u32,
    pub flags: u32,
}

impl DmaBufParams {
    /// 取 plane 0（单平面格式；多平面 YUV 游戏渲染不会用到，读 plane 0 即可）。
    fn plane0(&self) -> Option<&DmaBufPlane> {
        self.planes.get(&0)
    }

    /// 由 params 簿记构造可保留的 DmaBufFrame（dup fd）。
    fn to_frame(&self, width: i32, height: i32, format: u32, flags: u32) -> Option<DmaBufFrame> {
        let plane = self.plane0()?;
        Some(DmaBufFrame {
            fd: dup_fd(plane.fd.as_fd()),
            offset: plane.offset,
            stride: plane.stride,
            modifier: plane.modifier,
            width,
            height,
            format,
            flags,
        })
    }
}

/// app 可能 attach 到 surface 的 buffer 元数据（capture 读回用）。
#[derive(Debug)]
pub(crate) enum BufferKind {
    Shm {
        fd: OwnedFd,
        pool_size: i32,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    },
    /// GPU/dmabuf buffer：fd + 几何（capture 经 dmabuf 分支读回）。
    DmaBuf {
        fd: OwnedFd,
        offset: u32,
        stride: u32,
        modifier: u64,
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    },
}

/// wl_surface.attach 之后由 surface 持有的 shm 读回状态（保留 pool fd 副本）。
#[derive(Debug)]
pub(crate) struct ShmFrame {
    pub fd: OwnedFd,
    pub pool_size: i32,
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: u32,
}

/// wl_surface.attach 之后由 surface 持有的 dmabuf 读回状态（保留 fd 副本）。
#[derive(Debug)]
pub(crate) struct DmaBufFrame {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
    pub width: i32,
    pub height: i32,
    pub format: u32,
    pub flags: u32,
}

/// wl_surface.attach 之后由 surface 持有的读回状态。
/// app 在 attach 后可能立即销毁 wl_buffer/wl_shm_pool 协议对象，compositor
/// 仍持有底层存储，所以 proxy 必须保留自己的 fd。
#[derive(Debug)]
pub(crate) enum AttachedFrame {
    Shm(ShmFrame),
    Dmabuf(DmaBufFrame),
}

/// attach 簿记：把 buffer 元数据转为可保留的读回状态（dup fd）。
fn retain_frame(buffer: &BufferKind) -> Option<AttachedFrame> {
    match buffer {
        BufferKind::Shm {
            fd,
            pool_size,
            offset,
            width,
            height,
            stride,
            format,
        } => Some(AttachedFrame::Shm(ShmFrame {
            fd: dup_fd(fd.as_fd()),
            pool_size: *pool_size,
            offset: *offset,
            width: *width,
            height: *height,
            stride: *stride,
            format: *format,
        })),
        BufferKind::DmaBuf {
            fd,
            offset,
            stride,
            modifier,
            width,
            height,
            format,
            flags,
        } => Some(AttachedFrame::Dmabuf(DmaBufFrame {
            fd: dup_fd(fd.as_fd()),
            offset: *offset,
            stride: *stride,
            modifier: *modifier,
            width: *width,
            height: *height,
            format: *format,
            flags: *flags,
        })),
    }
}

/// 单个 surface 的 capture 状态。
#[derive(Debug, Default)]
pub(crate) struct SurfaceState {
    /// 最近 attach 的可读 buffer（None = 未 attach）。
    pub attached: Option<AttachedFrame>,
    /// 每次 commit 递增；capture 用它选主 surface（平局时）。
    pub commit_count: u64,
}

// ------------------------------------------------------------------
// 注入动作队列（DESIGN.md 3.2：inject_* 入队 → 转发线程 drain）
// ------------------------------------------------------------------

/// 转发线程 drain 的注入动作（任意线程经 AppConn::inject_* 入队）。
#[derive(Debug)]
pub(crate) enum Action {
    Motion { x: f64, y: f64 },
    Button { x: f64, y: f64, btn: u32, pressed: bool },
    Click { x: f64, y: f64, btn: u32, count: u32 },
    Key { combo: KeyCombo, pressed: bool },
    Text(String),
    Scroll { dx: i32, dy: i32 },
}

// ------------------------------------------------------------------
// Conn：单连接共享状态
// ------------------------------------------------------------------

/// 单条 proxied 连接的共享状态。锁只被转发线程持有（Mutex 存在是因为
/// ObjectData impl 必须 Sync）。
pub(crate) struct Conn {
    pub self_weak: Weak<Mutex<Conn>>,
    pub server_handle: Handle,
    pub client_id: Option<ClientId>,
    pub upstream: CBackend,
    pub upstream_registry: Option<CId>,

    // 对象 ID 双向重映射（s2u：server id -> upstream id；u2s：反向）。
    pub s2u: HashMap<SId, CId>,
    pub u2s: HashMap<CId, SId>,
    /// upstream 协议 id -> server 对象（用于 wl_display.delete_id）。
    pub u2s_proto: HashMap<u32, SId>,

    // upstream global name -> (server 面 global, 接口, 版本)。
    pub globals: HashMap<u32, (GlobalId, &'static Interface, u32)>,
    pub server_global_to_name: HashMap<GlobalId, u32>,

    // capture 簿记。
    pub shm_pools: HashMap<SId, ShmPool>,
    pub buffers: HashMap<SId, BufferKind>,
    pub surfaces: HashMap<SId, SurfaceState>,
    /// dmabuf 参数对象簿记（zwp_linux_buffer_params_v1 的 sender id -> 累积参数）。
    pub dmabuf_params: HashMap<SId, DmaBufParams>,
    /// SurfaceId 分配（连接内递增，供 focused_surface 返回稳定 u64）。
    pub surface_ids: HashMap<SId, SurfaceId>,
    pub next_surface_id: SurfaceId,
    /// fd 转发保活簿记：send_event/send_request 入队延迟发送（dispatch 时才
    /// SCM_RIGHTS 发送 RawFd），原 OwnedFd 在转发函数返回后 drop 关 fd 会导致
    /// dispatch 发送失效 fd。转发时 dup 一份存这里保持活到连接关闭。
    pub fd_keepalive: Mutex<Vec<OwnedFd>>,

    // 注入簿记。
    pub keymap_fd: Option<OwnedFd>,
    pub keymap_size: u32,
    pub pointer_obj: Option<SId>,
    pub keyboard_obj: Option<SId>,
    pub text_input_obj: Option<SId>,
    pub focused_surface: Option<SId>,
    pub next_serial: u32,
    /// 注入指针当前聚焦的 surface（enter/leave 跟踪）。
    pub pointer_focus: Option<SId>,
    /// 注入键盘当前聚焦的 surface。
    pub keyboard_focus: Option<SId>,
    /// 当前按下的修饰键位（wl_keyboard.modifiers 的 mods_depressed）。
    /// 标准 xkb 布局下 ModMask 位（SHIFT=1/CTRL=2/ALT=4/SUPER=8）与 mod index
    /// 位一致；非标准布局可能偏差（Phase 4 用 keymap 解析修正）。
    pub mods_depressed: u32,
    /// text-input-v3 状态机（app 的 zwp_text_input_v3 对象生命周期）。
    /// enable(1)/disable(2) 请求置 pending，commit(7) 时生效。
    pub text_input_pending_enabled: bool,
    pub text_input_enabled: bool,
    pub text_input_commit_serial: u32,

    // 转发线程 drain 的动作队列。
    pub actions: Vec<Action>,
    /// 注入时序队列：(发出时刻, 步骤)。转发线程每轮 poll 后执行到期步骤，
    /// hold 等待不阻塞转发（DESIGN.md 4：注入与真实输入转发同线程串行，
    /// 但时序间隔由时间戳调度而非 sleep）。
    pub pending_steps: std::collections::VecDeque<(std::time::Instant, super::input::InjectStep)>,

    // tap 钩子（录制用）+ 输入闸门。
    pub taps: Vec<Arc<dyn TapSink + Send>>,
    /// true（默认）：正常转发 KWin 真实输入到 app；false：只放行注入。
    pub input_gate_open: bool,

    // 元信息（日志/detect 用；当前转发路径不读取，保留给 Phase 3+）。
    #[allow(dead_code)]
    pub app_id: AppId,
    #[allow(dead_code)]
    pub peer_pid: u32,
    #[allow(dead_code)]
    pub transport: Transport,
    /// 接口 allow/deny 策略（ProxySeat 级配置，setup 时注入）。
    pub policy: super::interfaces::InterfacePolicy,

    /// 任一侧挂断时置 true，转发线程退出。
    pub dead: bool,
}

pub(crate) fn dup_fd(fd: std::os::fd::BorrowedFd<'_>) -> OwnedFd {
    fd.try_clone_to_owned().expect("dup fd")
}

/// client 面错误是否只是「当前没有可读数据」。
pub(crate) fn is_would_block(e: &wayland_backend::client::WaylandError) -> bool {
    matches!(
        e,
        wayland_backend::client::WaylandError::Io(io)
            if io.kind() == std::io::ErrorKind::WouldBlock
    )
}

impl Conn {
    /// 建立双向映射。
    fn link(&mut self, server: SId, upstream: CId) {
        self.u2s_proto
            .insert(upstream.protocol_id(), server.clone());
        self.s2u.insert(server.clone(), upstream.clone());
        self.u2s.insert(upstream, server);
    }

    /// server 侧对象销毁时清理映射与簿记。
    fn unlink_server(&mut self, server: &SId) {
        if let Some(upstream) = self.s2u.remove(server) {
            self.u2s.remove(&upstream);
            self.u2s_proto.remove(&upstream.protocol_id());
        }
        self.shm_pools.remove(server);
        self.buffers.remove(server);
        self.surfaces.remove(server);
        self.dmabuf_params.remove(server);
        self.surface_ids.remove(server);
        if self.pointer_obj.as_ref() == Some(server) {
            self.pointer_obj = None;
        }
        if self.keyboard_obj.as_ref() == Some(server) {
            self.keyboard_obj = None;
        }
        if self.text_input_obj.as_ref() == Some(server) {
            self.text_input_obj = None;
            self.text_input_pending_enabled = false;
            self.text_input_enabled = false;
            self.text_input_commit_serial = 0;
        }
        if self.focused_surface.as_ref() == Some(server) {
            self.focused_surface = None;
        }
        if self.pointer_focus.as_ref() == Some(server) {
            self.pointer_focus = None;
        }
        if self.keyboard_focus.as_ref() == Some(server) {
            self.keyboard_focus = None;
        }
    }

    /// upstream 侧对象销毁时清理映射。
    fn unlink_upstream(&mut self, upstream: &CId) {
        if let Some(server) = self.u2s.remove(upstream) {
            self.s2u.remove(&server);
        }
        self.u2s_proto.remove(&upstream.protocol_id());
    }

    /// server 对象 id -> upstream 对象 id。
    fn map_object_upstream(&self, id: &SId) -> CId {
        if id.is_null() {
            CId::null()
        } else {
            self.s2u.get(id).cloned().unwrap_or_else(CId::null)
        }
    }

    /// fd 转发保活：dup 一份并簿记保持活到连接关闭（send_event/send_request
    /// 入队延迟发送，dispatch 时才 SCM_RIGHTS 发送 RawFd；原 OwnedFd 在转发
    /// 函数返回后 drop 关 fd 会导致 dispatch 发送失效 fd）。
    fn dup_keepalive(&self, fd: &OwnedFd) -> RawFd {
        let dup = dup_fd(fd.as_fd());
        let raw = dup.as_raw_fd();
        self.fd_keepalive.lock().unwrap().push(dup);
        raw
    }

    /// upstream 对象 id -> server 对象 id。
    fn map_object_server(&self, id: &CId) -> SId {
        if id.is_null() {
            SId::null()
        } else {
            self.u2s.get(id).cloned().unwrap_or_else(SId::null)
        }
    }

    /// 转发前记录协议专属状态（capture 簿记）。
    fn track_request(&mut self, role: Role, msg: &Message<SId, OwnedFd>) {
        match role {
            Role::Surface => {
                // wl_surface.attach(buffer, x, y)：记录 attach 的 buffer（shm/dmabuf 都记）。
                if msg.opcode == 1 {
                    if let Some(Argument::Object(buf)) = msg.args.first() {
                        let attached = (!buf.is_null())
                            .then(|| self.buffers.get(buf).and_then(retain_frame))
                            .flatten();
                        let entry = self.surfaces.entry(msg.sender_id.clone()).or_default();
                        entry.attached = attached;
                    }
                }
                // wl_surface.commit：递增 commit 计数。
                if msg.opcode == 6 {
                    let entry = self.surfaces.entry(msg.sender_id.clone()).or_default();
                    entry.commit_count += 1;
                }
            }
            Role::ShmPool => {
                // wl_shm_pool.resize(pool, size)。
                if msg.opcode == 2 {
                    if let Some(Argument::Int(size)) = msg.args.first() {
                        if let Some(pool) = self.shm_pools.get_mut(&msg.sender_id) {
                            pool.size = *size;
                        }
                    }
                }
            }
            // zwp_linux_buffer_params_v1：add(1) 记录 dmabuf plane（拦截 fd），
            // create(2)/create_immed(3) 记录 buffer 几何（w/h/format/flags）。
            // 请求照常转发到 upstream（KWin 创建对应 buffer），proxy 只做簿记。
            Role::DmaBufParams => match msg.opcode {
                // add(fd, plane_idx, offset, stride, modifier_hi, modifier_lo)
                1 => {
                    let mut fd = None;
                    let mut uints = Vec::new();
                    for arg in &msg.args {
                        match arg {
                            Argument::Fd(f) => fd = Some(dup_fd(f.as_fd())),
                            Argument::Uint(v) => uints.push(*v),
                            _ => {}
                        }
                    }
                    // 协议顺序固定：plane_idx / offset / stride / modifier_hi / modifier_lo。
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
                                DmaBufPlane {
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
                2 => {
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
                // create_immed(buffer_id, width, height, format, flags)：
                // 几何记录与 create 相同；buffer 在 track_created 关联。
                3 => {
                    if let Some(params) = self.dmabuf_params.get_mut(&msg.sender_id) {
                        let mut ints = Vec::new();
                        for arg in &msg.args {
                            match arg {
                                Argument::Int(v) => ints.push(*v),
                                Argument::Uint(v) => ints.push(*v as i32),
                                _ => {}
                            }
                        }
                        // create_immed 的 args = [new_id, w, h, format, flags]，
                        // Int/Uint 只有 w/h/format/flags 四个。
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
            // zwp_text_input_v3 状态机：enable(1)/disable(2) 置 pending，
            // commit(7) 时 pending 生效（inject_text 据此决定走 text-input
            // 还是 evdev 键表）。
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

    /// 注册新建对象（带 new_id 的请求）的 capture/注入簿记。
    fn track_created(&mut self, role: Role, new_server: &SId, msg: &Message<SId, OwnedFd>) {
        match role {
            // wl_shm.create_pool(new_id, fd, size)
            Role::ShmPool => {
                let mut fd = None;
                let mut size = 0;
                for arg in &msg.args {
                    match arg {
                        Argument::Fd(f) => fd = Some(dup_fd(f.as_fd())),
                        Argument::Int(v) => size = *v,
                        _ => {}
                    }
                }
                if let Some(fd) = fd {
                    self.shm_pools
                        .insert(new_server.clone(), ShmPool { fd, size });
                }
            }
            // wl_shm_pool.create_buffer(new_id, offset, w, h, stride, format)
            Role::ShmBuffer => {
                // zwp_linux_buffer_params_v1.create_immed(buffer_id, w, h, format, flags)：
                // dmabuf buffer 直接创建（无中间 pool），sender 是 params 对象。
                if let Some(params) = self.dmabuf_params.get(&msg.sender_id) {
                    let mut ints = Vec::new();
                    for arg in &msg.args {
                        match arg {
                            Argument::Int(v) => ints.push(*v),
                            Argument::Uint(v) => ints.push(*v as i32),
                            _ => {}
                        }
                    }
                    // create_immed 的 Int/Uint 参数：width / height / format / flags。
                    if ints.len() >= 4 {
                        if let Some(frame) =
                            params.to_frame(ints[0], ints[1], ints[2] as u32, ints[3] as u32)
                        {
                            self.buffers.insert(
                                new_server.clone(),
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
                            new_server.clone(),
                            BufferKind::Shm {
                                fd: dup_fd(pool.fd.as_fd()),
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
            // zwp_linux_dmabuf_v1.create_params(new_id)：建空 params 簿记。
            Role::DmaBufParams => {
                self.dmabuf_params.insert(new_server.clone(), DmaBufParams::default());
            }
            Role::Pointer => self.pointer_obj = Some(new_server.clone()),
            Role::Keyboard => self.keyboard_obj = Some(new_server.clone()),
            Role::TextInput => self.text_input_obj = Some(new_server.clone()),
            Role::Surface => {
                // 分配稳定的 SurfaceId（focused_surface 返回值用）。
                self.next_surface_id = self.next_surface_id.wrapping_add(1);
                self.surface_ids
                    .insert(new_server.clone(), self.next_surface_id);
                self.surfaces.entry(new_server.clone()).or_default();
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------
// server 面：转发 app 请求到 KWin（upstream）
// ------------------------------------------------------------------

/// server 面对象数据：每条 app 请求经它转发到 upstream。
pub(crate) struct SObj {
    pub conn: Weak<Mutex<Conn>>,
    pub role: Role,
}

/// per-app server backend 的 dispatch 状态（所有状态都在 Conn 里）。
pub(crate) struct ServerState;

impl ObjectData<ServerState> for SObj {
    fn request(
        self: Arc<Self>,
        _handle: &Handle,
        _state: &mut ServerState,
        _client_id: ClientId,
        msg: Message<SId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData<ServerState>>> {
        let conn = self.conn.upgrade()?;
        let mut conn = conn.lock().unwrap();
        forward_request(&mut conn, self.role, msg)
    }

    fn destroyed(
        self: Arc<Self>,
        _handle: &Handle,
        _state: &mut ServerState,
        _client_id: ClientId,
        object_id: SId,
    ) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        // 阶段 1：锁内更新映射并收集上游对象；锁必须在销毁上游孪生对象前
        // 释放——destroy_object 会触发上游侧 destroyed 回调，后者会 lock
        // 同一个 conn（std Mutex 不可重入，再锁就死锁）。
        let (upstream, upstream_backend) = {
            let mut guard = conn.lock().unwrap();
            let upstream = guard.s2u.remove(&object_id);
            if let Some(u) = &upstream {
                guard.u2s.remove(u);
                guard.u2s_proto.remove(&u.protocol_id());
            }
            guard.shm_pools.remove(&object_id);
            guard.buffers.remove(&object_id);
            guard.surfaces.remove(&object_id);
            guard.surface_ids.remove(&object_id);
            (upstream, guard.upstream.clone())
        };
        // 阶段 2：释放锁后销毁上游孪生对象。
        if let Some(upstream) = upstream {
            let _ = upstream_backend.destroy_object(&upstream);
        }
    }
}

/// 转发一条 app 请求到 KWin。请求带 new_id 时返回新对象的 server 面数据。
fn forward_request(
    conn: &mut Conn,
    role: Role,
    msg: Message<SId, OwnedFd>,
) -> Option<Arc<dyn ObjectData<ServerState>>> {
    let info = conn.server_handle.object_info(msg.sender_id.clone()).ok()?;
    let upstream_sender = conn.s2u.get(&msg.sender_id)?.clone();
    let desc = info.interface.requests.get(msg.opcode as usize);

    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [req] {} op={} args={:?}",
            info.interface.name,
            msg.opcode,
            msg.args
                .iter()
                .map(|a| match a {
                    Argument::Int(v) => format!("i{v}"),
                    Argument::Uint(v) => format!("u{v}"),
                    Argument::Fixed(v) => format!("f{v}"),
                    Argument::Str(v) => format!("s{}", v.as_ref().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default()),
                    Argument::Array(v) => format!("arr{}", v.len()),
                    Argument::Object(id) => format!("obj{}", id.protocol_id()),
                    Argument::NewId(id) => format!("new{}", id.protocol_id()),
                    Argument::Fd(_) => "fd".to_string(),
                })
                .collect::<Vec<_>>()
        );
    }

    conn.track_request(role, &msg);

    let has_new_id = msg
        .args
        .iter()
        .any(|a| matches!(a, Argument::NewId(id) if !id.is_null()));

    // 带类型构造器的子接口。wl_registry.bind 是唯一无类型 new_id，由
    // GlobalHandler 路径处理。
    let mut child_spec: Option<(&'static Interface, u32)> = None;
    let mut child_role = Role::Generic;
    if has_new_id {
        let Some(child_iface) = desc.and_then(|d| d.child_interface) else {
            eprintln!(
                "automate proxy: dropping request with untyped new_id: {} op={}",
                info.interface.name, msg.opcode
            );
            return None;
        };
        // wayland-backend 要求子版本与父一致。
        child_spec = Some((child_iface, info.version));
        child_role = role_for_interface(child_iface);
    }

    // 构造上游消息：从 msg 借用 fd（消息保活到 send 完成）。
    let weak = conn.self_weak.clone();
    let mut args: SmallVec<[Argument<CId, RawFd>; 4]> = SmallVec::new();
    for arg in msg.args.iter() {
        args.push(match arg {
            Argument::Int(v) => Argument::Int(*v),
            Argument::Uint(v) => Argument::Uint(*v),
            Argument::Fixed(v) => Argument::Fixed(*v),
            Argument::Str(v) => Argument::Str(v.clone()),
            Argument::Array(v) => Argument::Array(v.clone()),
            Argument::Object(id) => Argument::Object(conn.map_object_upstream(id)),
            Argument::NewId(_) => Argument::NewId(CId::null()),
            Argument::Fd(fd) => Argument::Fd(conn.dup_keepalive(fd)),
        });
    }
    let upstream_msg = Message {
        sender_id: upstream_sender,
        opcode: msg.opcode,
        args,
    };

    let new_data: Option<Arc<dyn wayland_backend::client::ObjectData>> = has_new_id.then(|| {
        Arc::new(UObj {
            conn: weak.clone(),
            role: child_role,
        }) as Arc<dyn wayland_backend::client::ObjectData>
    });

    let new_upstream = match conn
        .upstream
        .send_request(upstream_msg, new_data, child_spec)
    {
        Ok(id) => id,
        Err(e) => {
            eprintln!(
                "automate proxy: failed to forward request {} op={}: {e:?}",
                info.interface.name, msg.opcode
            );
            return None;
        }
    };

    if has_new_id {
        // server backend 已分配 server 侧新对象；从消息里取回（NewId 参数）。
        let server_id = msg.args.iter().find_map(|a| match a {
            Argument::NewId(id) if !id.is_null() => Some(id.clone()),
            _ => None,
        })?;
        conn.link(server_id.clone(), new_upstream);
        conn.track_created(child_role, &server_id, &msg);
        Some(Arc::new(SObj {
            conn: weak,
            role: child_role,
        }))
    } else {
        None
    }
}

// ------------------------------------------------------------------
// upstream 面：转发 KWin 事件到 app
// ------------------------------------------------------------------

/// upstream 面对象数据：每条 KWin 事件经它转发到 app。
pub(crate) struct UObj {
    pub conn: Weak<Mutex<Conn>>,
    pub role: Role,
}

impl wayland_backend::client::ObjectData for UObj {
    fn event(
        self: Arc<Self>,
        _backend: &CBackend,
        msg: Message<CId, OwnedFd>,
    ) -> Option<Arc<dyn wayland_backend::client::ObjectData>> {
        let conn = self.conn.upgrade()?;
        let mut conn = conn.lock().unwrap();
        if self.role == Role::Registry {
            handle_registry_event(&mut conn, msg);
            return None;
        }
        forward_event(&mut conn, self.role, msg)
    }

    fn destroyed(&self, object_id: CId) {
        // try_lock：该回调可能在转发 destruct 请求的内部触发（同线程已持
        // conn 锁：forward_request -> send_request -> upstream destroy -> 这里）。
        // 那种情况下映射清理是冗余的——配对的 SObj::destroyed 已删映射——跳过安全。
        if let Some(conn) = self.conn.upgrade() {
            if let Ok(mut guard) = conn.try_lock() {
                guard.unlink_upstream(&object_id);
            }
        }
    }
}

/// upstream registry 事件不原样转发：server backend 跑自己的 registry，
/// global 名由 server 面分配。我们在 server 面重新广播已知 global，并记录
/// 名字映射供 bind 转发。
fn handle_registry_event(conn: &mut Conn, msg: Message<CId, OwnedFd>) {
    match msg.opcode {
        // wl_registry.global(name, interface, version)
        0 => {
            let (
                Some(Argument::Uint(name)),
                Some(Argument::Str(iface_name)),
                Some(Argument::Uint(version)),
            ) = (msg.args.first(), msg.args.get(1), msg.args.get(2))
            else {
                return;
            };
            let Some(iface_name) = iface_name.as_ref() else {
                return;
            };
            let Ok(name_str) = iface_name.to_str() else {
                return;
            };
            // deny 名单：不转发给 app（app bind 不到）。
            if conn_is_denied(conn, name_str) {
                return;
            }
            let Some(iface) = interfaces::by_name(name_str) else {
                // 未知 vendor 扩展：app 没它也能活。
                return;
            };
            let version = (*version).min(iface.version);
            let global_id = conn.server_handle.create_global::<ServerState>(
                iface,
                version,
                Arc::new(GlobalHandlerObj {
                    conn: conn.self_weak.clone(),
                    upstream_name: *name,
                }),
            );
            conn.globals.insert(*name, (global_id.clone(), iface, version));
            conn.server_global_to_name.insert(global_id, *name);
        }
        // wl_registry.global_remove(name)
        1 => {
            if let Some(Argument::Uint(name)) = msg.args.first() {
                if let Some((global_id, _, _)) = conn.globals.remove(name) {
                    conn.server_global_to_name.remove(&global_id);
                    conn.server_handle.remove_global::<ServerState>(global_id);
                }
            }
        }
        _ => {}
    }
}

/// 转发一条 KWin 事件到 app。
fn forward_event(
    conn: &mut Conn,
    role: Role,
    msg: Message<CId, OwnedFd>,
) -> Option<Arc<dyn wayland_backend::client::ObjectData>> {
    let info = conn.upstream.info(msg.sender_id.clone()).ok()?;
    let desc = info.interface.events.get(msg.opcode as usize);

    if super::proxy_debug_enabled() {
        eprintln!(
            "automate proxy: [ev] {} op={} args={:?}",
            info.interface.name,
            msg.opcode,
            msg.args
                .iter()
                .map(|a| match a {
                    Argument::Int(v) => format!("i{v}"),
                    Argument::Uint(v) => format!("u{v}"),
                    Argument::Fixed(v) => format!("f{v}"),
                    Argument::Str(v) => format!("s{}", v.as_ref().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default()),
                    Argument::Array(v) => format!("arr{}", v.len()),
                    Argument::Object(id) => format!("obj{}", id.protocol_id()),
                    Argument::NewId(id) => format!("new{}", id.protocol_id()),
                    Argument::Fd(_) => "fd".to_string(),
                })
                .collect::<Vec<_>>()
        );
    }

    // 输入闸门（DESIGN.md 3.2）：open=false 时停转发 KWin 真实输入
    // （只放行 inject_* 注入的事件）。注入事件走 conn 自己的对象，不受影响。
    if !conn.input_gate_open && matches!(role, Role::Pointer | Role::Keyboard) {
        return None;
    }

    // 保持合成 serial 领先于已见 compositor serial（Chromium 对过期键盘
    // serial 比 GTK 严格）。
    let first_arg_is_serial = match role {
        Role::Pointer => matches!(msg.opcode, 0 | 1 | 3),
        Role::Keyboard => matches!(msg.opcode, 1..=4),
        _ => false,
    };
    if first_arg_is_serial {
        if let Some(Argument::Uint(serial)) = msg.args.first() {
            conn.next_serial = serial.wrapping_add(1).max(1);
        }
    }

    // tap 钩子（录制）：真实输入转发给 app 之前同步回调 sink（gate 开着
    // 才转发，所以此处已隐含 gate open）。
    if matches!(role, Role::Pointer | Role::Keyboard) {
        emit_taps(conn, role, &msg);
    }

    // wl_display.error(code, object_id, message)：compositor 拒绝了什么——
    // 大声打印，这是 proxied app 的死亡判决。
    if role == Role::Display && msg.opcode == 0 {
        let mut code = 0u32;
        let mut message = String::new();
        for arg in &msg.args {
            match arg {
                Argument::Uint(v) => code = *v,
                Argument::Str(s) => {
                    message = s
                        .as_ref()
                        .map(|c| c.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }
                _ => {}
            }
        }
        eprintln!("automate proxy: wl_display.error code={code} msg={message}");
    }

    let server_display = conn
        .u2s
        .get(&conn.upstream.display_id())
        .cloned()
        .unwrap_or_else(SId::null);

    // wl_display.delete_id：销毁 server 侧孪生对象。
    if role == Role::Display && msg.opcode == 1 {
        if let Some(Argument::Uint(proto_id)) = msg.args.first() {
            if let Some(server_obj) = conn.u2s_proto.remove(proto_id) {
                if let Some(upstream_obj) = conn.s2u.remove(&server_obj) {
                    conn.u2s.remove(&upstream_obj);
                }
                let _ = conn
                    .server_handle
                    .destroy_object::<ServerState>(&server_obj);
            }
        }
        let args: SmallVec<[Argument<SId, RawFd>; 4]> = msg
            .args
            .iter()
            .map(|a| match a {
                Argument::Int(v) => Argument::Int(*v),
                Argument::Uint(v) => Argument::Uint(*v),
                Argument::Fixed(v) => Argument::Fixed(*v),
                Argument::Str(v) => Argument::Str(v.clone()),
                Argument::Array(v) => Argument::Array(v.clone()),
                Argument::Object(id) => Argument::Object(conn.map_object_server(id)),
                Argument::NewId(id) => Argument::NewId(conn.map_object_server(id)),
                Argument::Fd(fd) => Argument::Fd(conn.dup_keepalive(fd)),
            })
            .collect();
        let out = Message {
            sender_id: server_display,
            opcode: msg.opcode,
            args,
        };
        let _ = conn.server_handle.send_event(out);
        return None;
    }

    // 创建对象的事件（如 wl_data_device.data_offer）：先建 server 侧孪生
    // 对象，再把它的 id 放进转发事件。子角色也返回给 client backend，让
    // 它把数据关联到新 upstream 对象（返回 None 会 panic）。
    let mut new_ids: Vec<(CId, SId)> = Vec::new();
    let mut created_role: Option<Role> = None;
    for arg in &msg.args {
        if let Argument::NewId(id) = arg {
            if id.is_null() {
                continue;
            }
            let Some(child_iface) = desc.and_then(|d| d.child_interface) else {
                continue;
            };
            let child_version = info.version.min(child_iface.version);
            let child_role = role_for_interface(child_iface);
            created_role = Some(child_role);
            let Some(client_id) = conn.client_id.clone() else {
                continue;
            };
            let Ok(server_obj) = conn.server_handle.create_object::<ServerState>(
                client_id,
                child_iface,
                child_version,
                Arc::new(SObj {
                    conn: conn.self_weak.clone(),
                    role: child_role,
                }),
            ) else {
                continue;
            };
            conn.link(server_obj.clone(), id.clone());
            new_ids.push((id.clone(), server_obj));
        }
    }

    // zwp_linux_buffer_params_v1.created(buffer)：KWin 创建成功，把 dmabuf
    // 参数簿记（add 拦截的 fd + create 记录的几何）关联到新建的 wl_buffer，
    // capture 经此读回 GPU 帧。
    if role == Role::DmaBufParams && msg.opcode == 0 {
        if let Some((_, server_obj)) = new_ids.first() {
            let params_server = conn.map_object_server(&msg.sender_id);
            if let Some(params) = conn.dmabuf_params.get(&params_server) {
                if let Some(frame) =
                    params.to_frame(params.width, params.height, params.format, params.flags)
                {
                    conn.buffers.insert(
                        server_obj.clone(),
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
        }
    }

    // wl_keyboard.keymap(format, fd, size)：保留 keymap 副本（inject_text 用）。
    if role == Role::Keyboard && msg.opcode == 0 {
        if let Some(Argument::Fd(fd)) = msg.args.get(1) {
            conn.keymap_fd = Some(dup_fd(fd.as_fd()));
        }
        if let Some(Argument::Uint(size)) = msg.args.get(2) {
            conn.keymap_size = *size;
        }
    }
    // wl_keyboard.enter/leave 参数是 (serial, surface, ...)。跟踪 app 实际
    // 收到的 server 侧 surface；用 arg 0（serial）会静默丢焦点，导致键盘
    // 注入在多个 surface 之间猜。
    if role == Role::Keyboard && (msg.opcode == 1 || msg.opcode == 2) {
        if let Some(Argument::Object(surface)) = msg.args.get(1) {
            let server_surface = (!surface.is_null())
                .then(|| conn.u2s.get(surface).cloned())
                .flatten();
            if msg.opcode == 1 {
                conn.focused_surface = server_surface.clone();
                conn.keyboard_focus = server_surface;
            } else if conn.focused_surface.as_ref() == server_surface.as_ref() {
                conn.focused_surface = None;
                conn.keyboard_focus = None;
            }
        }
    }

    let server_sender = conn.map_object_server(&msg.sender_id);
    let mut args: SmallVec<[Argument<SId, RawFd>; 4]> = SmallVec::new();
    for arg in msg.args.iter() {
        args.push(match arg {
            Argument::Int(v) => Argument::Int(*v),
            Argument::Uint(v) => Argument::Uint(*v),
            Argument::Fixed(v) => Argument::Fixed(*v),
            Argument::Str(v) => Argument::Str(v.clone()),
            Argument::Array(v) => Argument::Array(v.clone()),
            Argument::Object(id) => Argument::Object(conn.map_object_server(id)),
            Argument::NewId(id) => Argument::NewId(
                new_ids
                    .iter()
                    .find(|(cid, _)| cid == id)
                    .map(|(_, sid)| sid.clone())
                    .unwrap_or_else(SId::null),
            ),
            Argument::Fd(fd) => Argument::Fd(conn.dup_keepalive(fd)),
        });
    }
    let out = Message {
        sender_id: server_sender,
        opcode: msg.opcode,
        args,
    };
    if let Err(error) = conn.server_handle.send_event(out) {
        eprintln!(
            "automate proxy: failed to forward event {} op={}: {error:?}",
            info.interface.name, msg.opcode
        );
    }

    // wl_callback.done 是 destructor：同时销毁 server 侧 callback。
    if role == Role::Callback && msg.opcode == 0 {
        if let Some(server_obj) = conn.u2s.get(&msg.sender_id).cloned() {
            let _ = conn
                .server_handle
                .destroy_object::<ServerState>(&server_obj);
            conn.unlink_server(&server_obj);
        }
    }

    // 该事件在 upstream 创建了对象时，把新 upstream 对象的数据交给 client backend。
    created_role.map(|r| {
        Arc::new(UObj {
            conn: conn.self_weak.clone(),
            role: r,
        }) as Arc<dyn wayland_backend::client::ObjectData>
    })
}

/// 把 KWin 真实输入转成 TappedEvent 回调所有 tap sink（转发线程内同步调用）。
fn emit_taps(conn: &mut Conn, role: Role, msg: &Message<CId, OwnedFd>) {
    if conn.taps.is_empty() {
        return;
    }
    // 收集事件（先提取再回调，避免 sink 回调期间锁内借用问题）。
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
                    vec![super::types::TappedEvent::Button {
                        btn: *btn,
                        pressed: *state == 1,
                    }]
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
                    vec![super::types::TappedEvent::Key {
                        keycode: *key,
                        pressed: *state == 1,
                    }]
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

/// conn 侧的 deny 判断（InterfacePolicy 存在 Conn 里？——不，policy 是
/// ProxySeat 级配置，setup 时注入 Conn）。简化：Conn 持有 policy 引用。
fn conn_is_denied(conn: &Conn, name: &str) -> bool {
    conn.policy.is_denied(name)
}

// ------------------------------------------------------------------
// Globals bind 转发
// ------------------------------------------------------------------

/// app bind global 时触发：在 upstream 面 bind 同接口，记录映射。
pub(crate) struct GlobalHandlerObj {
    pub conn: Weak<Mutex<Conn>>,
    pub upstream_name: u32,
}

impl GlobalHandler<ServerState> for GlobalHandlerObj {
    fn bind(
        self: Arc<Self>,
        _handle: &Handle,
        _state: &mut ServerState,
        _client_id: ClientId,
        global_id: GlobalId,
        object_id: SId,
    ) -> Arc<dyn ObjectData<ServerState>> {
        let Some(conn) = self.conn.upgrade() else {
            return dead_sobj(&self.conn);
        };
        let mut conn = conn.lock().unwrap();
        let weak = conn.self_weak.clone();
        let Some(&(_, iface, _advertised)) = conn.globals.get(&self.upstream_name) else {
            return dead_sobj(&weak);
        };
        let role = role_for_interface(iface);
        let Some(upstream_registry) = conn.upstream_registry.clone() else {
            return dead_sobj(&weak);
        };
        // 按客户端请求的精确版本 bind upstream（server 对象已按它创建）。
        // 两侧孪生对象同版本，后续双向 child-version 检查才能通过。
        let version = conn
            .server_handle
            .object_info(object_id.clone())
            .map(|i| i.version)
            .unwrap_or(_advertised);

        // wl_registry.bind(name, interface, version, new_id)
        let name_c = match CString::new(iface.name) {
            Ok(n) => n,
            Err(_) => return dead_sobj(&weak),
        };
        let args: SmallVec<[Argument<CId, RawFd>; 4]> = smallvec![
            Argument::Uint(self.upstream_name),
            Argument::Str(Some(Box::new(name_c))),
            Argument::Uint(version),
            Argument::NewId(CId::null()),
        ];
        let msg = Message {
            sender_id: upstream_registry,
            opcode: 0,
            args,
        };
        let data = Arc::new(UObj {
            conn: weak.clone(),
            role,
        });
        let Ok(new_upstream) = conn.upstream.send_request(
            msg,
            Some(data as Arc<dyn wayland_backend::client::ObjectData>),
            Some((iface, version)),
        ) else {
            return dead_sobj(&weak);
        };
        let _ = global_id;
        conn.link(object_id.clone(), new_upstream);
        Arc::new(SObj { conn: weak, role })
    }
}

fn dead_sobj(conn: &Weak<Mutex<Conn>>) -> Arc<dyn ObjectData<ServerState>> {
    Arc::new(SObj {
        conn: conn.clone(),
        role: Role::Generic,
    })
}

// ------------------------------------------------------------------
// 连接建立（setup）+ 转发线程
// ------------------------------------------------------------------

/// insert_client 的 ClientData：标记 conn 死亡（断连时）。
pub(crate) struct ConnClientData {
    pub conn: Weak<Mutex<Conn>>,
}

impl ClientData for ConnClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(
        &self,
        _client_id: ClientId,
        _reason: wayland_backend::server::DisconnectReason,
    ) {
        if let Some(conn) = self.conn.upgrade() {
            conn.lock().unwrap().dead = true;
        }
    }
}

/// 为一 条已接受的 app 流构建代理连接对（双 backend + registry 握手）。
///
/// upstream registry 握手发生在 app 被 server backend accept **之前**：
/// backend 本地应答 `wl_display.sync`（从不经过我们），所以客户端初始
/// roundtrip 会立刻完成——globals 必须在那之前注册好，否则 toolkit 看到
/// 空 registry 会放弃 Wayland（GTK 正是如此）。
pub(crate) fn setup(
    app_stream: std::os::unix::net::UnixStream,
    upstream_stream: std::os::unix::net::UnixStream,
    app_id: AppId,
    peer_pid: u32,
    policy: super::interfaces::InterfacePolicy,
) -> Result<(SBackend<ServerState>, Arc<Mutex<Conn>>)> {
    // 两个方向都必须非阻塞：慢/停止读的对端绝不能把 buffered flush 变成
    // 持锁时的阻塞 sendmsg（那会死锁整个 proxy）。
    app_stream
        .set_nonblocking(true)
        .map_err(|e| ProxyError::Socket(format!("app socket: {e}")))?;
    upstream_stream
        .set_nonblocking(true)
        .map_err(|e| ProxyError::Socket(format!("upstream socket: {e}")))?;

    let upstream =
        CBackend::connect(upstream_stream).map_err(|e| ProxyError::Socket(format!("upstream: {e}")))?;
    let server =
        SBackend::<ServerState>::new().map_err(|e| ProxyError::Socket(format!("server: {e}")))?;
    let handle = server.handle();

    let conn = Arc::new_cyclic(|weak: &Weak<Mutex<Conn>>| {
        Mutex::new(Conn {
            self_weak: weak.clone(),
            server_handle: handle.clone(),
            client_id: None,
            upstream: upstream.clone(),
            upstream_registry: None,
            s2u: HashMap::new(),
            u2s: HashMap::new(),
            u2s_proto: HashMap::new(),
            globals: HashMap::new(),
            server_global_to_name: HashMap::new(),
            shm_pools: HashMap::new(),
            buffers: HashMap::new(),
            surfaces: HashMap::new(),
            dmabuf_params: HashMap::new(),
            surface_ids: HashMap::new(),
            next_surface_id: 0,
            fd_keepalive: Mutex::new(Vec::new()),
            keymap_fd: None,
            keymap_size: 0,
            pointer_obj: None,
            keyboard_obj: None,
            text_input_obj: None,
            focused_surface: None,
            next_serial: 1,
            pointer_focus: None,
            keyboard_focus: None,
            mods_depressed: 0,
            text_input_pending_enabled: false,
            text_input_enabled: false,
            text_input_commit_serial: 0,
            actions: Vec::new(),
            pending_steps: std::collections::VecDeque::new(),
            taps: Vec::new(),
            input_gate_open: true,
            app_id,
            peer_pid,
            transport: Transport::NativeWayland,
            dead: false,
            policy,
        })
    });

    // 创建 upstream registry 并等待 compositor 的 globals。
    let registry_data = Arc::new(UObj {
        conn: Arc::downgrade(&conn),
        role: Role::Registry,
    });
    let mut args: SmallVec<[Argument<CId, RawFd>; 4]> = SmallVec::new();
    args.push(Argument::NewId(CId::null()));
    let msg = Message {
        sender_id: upstream.display_id(),
        opcode: 1,
        args,
    };
    let upstream_registry = upstream
        .send_request(
            msg,
            Some(registry_data as Arc<dyn wayland_backend::client::ObjectData>),
            Some((WlRegistry::interface(), 1)),
        )
        .map_err(|e| ProxyError::Socket(format!("get_registry: {e}")))?;
    conn.lock().unwrap().upstream_registry = Some(upstream_registry);
    upstream
        .flush()
        .map_err(|e| ProxyError::Socket(format!("flush get_registry: {e}")))?;

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        {
            let guard = conn.lock().unwrap();
            if !guard.globals.is_empty() {
                break;
            }
        }
        if std::time::Instant::now() > deadline {
            return Err(ProxyError::Other(
                "the compositor advertised no globals within 3s".into(),
            ));
        }
        if let Some(read) = upstream.prepare_read() {
            match read.read() {
                Ok(_) => {}
                Err(e) if is_would_block(&e) => {}
                Err(_) => {
                    return Err(ProxyError::Socket(
                        "lost the compositor connection during the registry handshake".into(),
                    ));
                }
            }
        }
        let _ = upstream.dispatch_inner_queue();
        std::thread::sleep(Duration::from_millis(5));
    }

    // globals 已注册：accept app。它的首轮 roundtrip 现在能看到完整 registry。
    let mut handle = handle;
    let client_id = handle
        .insert_client(
            app_stream,
            Arc::new(ConnClientData {
                conn: Arc::downgrade(&conn),
            }),
        )
        .map_err(|e| ProxyError::Socket(format!("insert_client: {e}")))?;
    conn.lock().unwrap().client_id = Some(client_id.clone());

    // 映射两个 display 对象。
    let server_display = handle
        .object_for_protocol_id(client_id, WlDisplay::interface(), 1)
        .map_err(|e| ProxyError::Socket(format!("display id: {e}")))?;
    let upstream_display = upstream.display_id();
    conn.lock().unwrap().link(server_display, upstream_display);

    Ok((server, conn))
}

/// 转发线程事件循环：poll server fd + upstream fd + notify pipe。
///
/// - server fd 可读 -> dispatch_all_clients（app 请求 -> upstream）
/// - upstream fd 可读 -> read + dispatch_inner_queue（KWin 事件 -> app）
/// - notify pipe 可读 -> 读空（注入唤醒信号）
/// - 每轮 drain 注入动作（与真实输入转发同线程串行，DESIGN.md 4）
fn run_forward_loop(
    mut server: SBackend<ServerState>,
    conn: &Arc<Mutex<Conn>>,
    stopping: &AtomicBool,
    notify_r: RawFd,
) {
    let dbg = super::proxy_debug_enabled();
    let upstream = conn.lock().unwrap().upstream.clone();
    let server_fd = server.poll_fd().as_raw_fd();
    let upstream_fd = upstream.poll_fd().as_raw_fd();
    let mut pollfds = [
        libc::pollfd {
            fd: server_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: upstream_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: notify_r,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut round: u64 = 0;

    while !stopping.load(Ordering::Acquire) {
        round += 1;
        {
            let guard = conn.lock().unwrap();
            if guard.dead {
                if dbg {
                    eprintln!("automate proxy: forward loop exit: dead (round {round})");
                }
                break;
            }
            if dbg && (!guard.actions.is_empty() || round % 100 == 1) {
                eprintln!(
                    "automate proxy: loop round {round} actions={} stopping={}",
                    guard.actions.len(),
                    stopping.load(Ordering::Acquire)
                );
            }
        }
        let ret = unsafe { libc::poll(pollfds.as_mut_ptr(), 3, 200) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if dbg {
                eprintln!("automate proxy: forward loop exit: poll error {err} (round {round})");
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

        // app -> KWin：dispatch server 面。
        if pollfds[0].revents & libc::POLLIN != 0 {
            let mut state = ServerState;
            if let Err(e) = server.dispatch_all_clients(&mut state) {
                if !stopping.load(Ordering::Acquire) {
                    eprintln!("automate proxy: server dispatch error: {e}");
                }
                conn.lock().unwrap().dead = true;
                break;
            }
        }

        // KWin -> app：read + dispatch upstream 面。
        if pollfds[1].revents & libc::POLLIN != 0 {
            if let Some(guard) = upstream.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(e) if is_would_block(&e) => {}
                    Err(e) => {
                        if !stopping.load(Ordering::Acquire) {
                            eprintln!("automate proxy: upstream read error: {e}");
                        }
                        conn.lock().unwrap().dead = true;
                        break;
                    }
                }
            }
            if let Err(e) = upstream.dispatch_inner_queue() {
                if !stopping.load(Ordering::Acquire) {
                    eprintln!("automate proxy: upstream dispatch error: {e}");
                }
            }
        }

        // drain 注入动作（与真实输入转发同线程串行，避免事件交错）。
        let actions: Vec<Action> = {
            let mut guard = conn.lock().unwrap();
            std::mem::take(&mut guard.actions)
        };
        if dbg && !actions.is_empty() {
            eprintln!("automate proxy: draining {} action(s)", actions.len());
        }
        for action in actions {
            let mut guard = conn.lock().unwrap();
            if guard.dead {
                break;
            }
            super::input::execute_action(&mut guard, action);
        }

        // 执行到期的注入步骤（非阻塞时序调度：hold 等待由时间戳控制，
        // 不 sleep 阻塞转发线程，frame callback / app 请求照常处理）。
        {
            let mut guard = conn.lock().unwrap();
            super::input::drain_steps(&mut guard, std::time::Instant::now());
        }

        // flush 两个方向。
        let _ = server.flush(None);
        let _ = upstream.flush();
    }
    if dbg {
        eprintln!(
            "automate proxy: forward loop exited (round {round}, stopping={})",
            stopping.load(Ordering::Acquire)
        );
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
    /// 为一 条已接受的 app 流建立代理：双 backend + registry 握手 + 转发线程。
    pub(crate) fn new(
        app_stream: std::os::unix::net::UnixStream,
        upstream_stream: std::os::unix::net::UnixStream,
        app_id: AppId,
        peer_pid: u32,
        policy: super::interfaces::InterfacePolicy,
        stopping: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (server, conn) = setup(
            app_stream,
            upstream_stream,
            app_id,
            peer_pid,
            policy,
        )?;

        // notify pipe：读端进转发线程 poll，写端供 inject_* 唤醒。
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: fds 是合法的两元素数组，libc::pipe 写回读/写端 fd。
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(ProxyError::Socket(format!(
                "pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        // 两端都设非阻塞：
        // - 写端：注入调用方绝不能因 pipe 满而阻塞；
        // - 读端：转发线程的「读空循环」在 pipe 空时 read 必须返回 EAGAIN
        //   而不是阻塞等待新数据（否则 poll 唤醒后的读空循环会死锁，
        //   转发线程永久卡死 -> 注入不 drain / 事件转发停摆）。
        // SAFETY: fds[0]/fds[1] 是刚创建的 pipe 端，fcntl 只设置 O_NONBLOCK 位。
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
                run_forward_loop(server, &conn_for_thread, &stopping_for_thread, fds[0]);
                // 转发线程退出：关闭两侧连接（kill client + shutdown upstream fd），
                // 让残留的 backend/线程资源释放。
                // 注意：kill_client 必须在 conn 锁**外**调用——libwayland 的
                // kill_client 会同步触发 ClientData::disconnected 回调，回调里
                // 再次 lock 同一个 Mutex 会死锁（std Mutex 不可重入）。
                let (server_handle, client_id) = {
                    let mut conn = conn_for_thread.lock().unwrap();
                    conn.dead = true;
                    // SAFETY: upstream fd 属于仍在存活的 backend；shutdown 不转移所有权。
                    let _ = unsafe {
                        libc::shutdown(conn.upstream.poll_fd().as_raw_fd(), libc::SHUT_RDWR)
                    };
                    (conn.server_handle.clone(), conn.client_id.clone())
                };
                if let Some(client_id) = client_id {
                    server_handle.kill_client(
                        client_id,
                        wayland_backend::server::DisconnectReason::ConnectionClosed,
                    );
                }
                // SAFETY: fds[0]/fds[1] 是本函数创建的 pipe fd，转发线程退出后关闭。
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

    /// 对端真实 pid（SO_PEERCRED 拿到的应用本身，与 bwrap spawn 链无关）。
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

    /// 注入按钮按下/抬起（btn 为 Linux input 码，如 BTN_LEFT）。
    pub fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<()> {
        self.enqueue(Action::Button { x, y, btn, pressed })
    }

    /// 注入一次点击（count 次按下/抬起循环）。
    pub fn inject_click(&self, x: f64, y: f64, btn: u32, count: u32) -> Result<()> {
        self.enqueue(Action::Click { x, y, btn, count })
    }

    /// 注入按键（KeyCombo；keysym -> keycode 由 proxy 内部映射）。
    pub fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<()> {
        self.enqueue(Action::Key {
            combo: combo.clone(),
            pressed,
        })
    }

    /// 注入文本（逐字符合成按键；特殊键走专用 keycode）。
    pub fn inject_text(&self, text: &str) -> Result<()> {
        self.enqueue(Action::Text(text.to_string()))
    }

    /// 注入滚动（离散格数，正 = 右/下）。
    pub fn inject_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.enqueue(Action::Scroll { dx, dy })
    }

    /// 抓当前帧（RGB，surface-local 尺寸；DESIGN.md 3.2 / 6）。
    ///
    /// 选最大 attached buffer（shm/dmabuf 同权）为 primary surface；应用
    /// 用 wl_shm 或 dmabuf 渲染都有内容，两者都不可读时才返回 NoShmFrame。
    pub fn capture_frame(&self) -> Result<super::types::CapturedFrame> {
        // 锁内：选 primary surface + dup fd + 元数据（读帧不持锁，避免阻塞转发）。
        let frame = {
            let conn = self.inner.lock().unwrap();
            super::capture::primary_frame(&conn)
        };
        let Some(frame) = frame else {
            return Err(ProxyError::NoShmFrame);
        };
        super::capture::read_frame(&frame)
    }

    /// 注册输入 tap：app 收到的真实输入（转发前）回调 sink（DESIGN.md 3.2）。
    /// 可注册多个 sink；sink 应轻量（转发线程内同步调用）。
    pub fn set_tap(&self, sink: Box<dyn TapSink + Send>) {
        self.inner.lock().unwrap().taps.push(Arc::from(sink));
    }

    /// 输入闸门（DESIGN.md 3.2 / 7.5）：
    /// open=true（默认）：正常转发 KWin 真实输入到 app。
    /// open=false：关闭真实输入转发，只放行 inject_* 注入的事件。
    pub fn set_input_gate(&self, open: bool) {
        self.inner.lock().unwrap().input_gate_open = open;
    }

    /// 当前 focused surface（应用通过 wl_seat 聚焦的；无焦点返回 None）。
    pub fn focused_surface(&self) -> Option<SurfaceId> {
        let conn = self.inner.lock().unwrap();
        let sid = conn.focused_surface.as_ref()?;
        conn.surface_ids.get(sid).copied()
    }

    /// 关闭该连接：标记 dead + kill client + shutdown upstream fd，唤醒转发
    /// 线程退出。ProxySeat::shutdown 逐连接调用；幂等。
    ///
    /// 注意：kill_client 必须在 conn 锁**外**调用——libwayland 的 kill_client
    /// 会同步触发 ClientData::disconnected 回调，回调里再次 lock 同一个
    /// Mutex 会死锁（std Mutex 不可重入）。
    pub(crate) fn close(&self) {
        let (server_handle, client_id) = {
            let mut conn = self.inner.lock().unwrap();
            conn.dead = true;
            // SAFETY: upstream fd 属于仍存活的 backend；shutdown 不转移所有权。
            let _ = unsafe {
                libc::shutdown(conn.upstream.poll_fd().as_raw_fd(), libc::SHUT_RDWR)
            };
            (conn.server_handle.clone(), conn.client_id.clone())
        };
        if let Some(client_id) = client_id {
            server_handle.kill_client(
                client_id,
                wayland_backend::server::DisconnectReason::ConnectionClosed,
            );
        }
        // 唤醒转发线程。
        // SAFETY: notify_w 是本连接创建的 pipe 写端；单次 1 字节写入。
        let _ = unsafe { libc::write(self.notify_w, b"x".as_ptr().cast(), 1) };
    }

    /// 等待转发线程退出（shutdown 用）。幂等。
    pub(crate) fn join_thread(&self) {
        if let Some(handle) = self.join.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}
