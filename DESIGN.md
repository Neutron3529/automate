# automate DESIGN.md —— 接口设计文档

> 本文档是 M6 proxy 重构的设计契约。automate 从「smithay 嵌套 compositor」转向「应用级 MITM Wayland proxy」（参考 agent-seat-linux 机制，自研实现）。后续实施以本文档为准；总体计划与主人裁定见 M6 里程碑任务树。
>
> 构建状态：smithay 旧实现已存档于 `smithay` 分支（commit `4face92`），master 分支为 proxy 重构开发线。

---

## 1. 架构总览

### 1.1 双路全开 MITM 代理

automate 是一个**应用级 Wayland 代理**，不再是合成器：

- proxy 创建**私有 Wayland socket**（proxy seat），目标应用连入。
- proxy 对应用**扮演 compositor**（`wayland_backend::server` 面），对真实 KWin**扮演客户端**（`wayland_backend::client` 面）。
- 双向转发每条 Wayland 消息 + **对象 ID 双向重映射**（`s2u` / `u2s` 两张 HashMap）。
- **Role 记账**：按接口名给对象打标签（Surface / Pointer / Keyboard / ShmPool / ShmBuffer / Seat / TextInput / Callback / Registry），在通用转发之上做协议专属簿记。
- **注入**：合成 `wl_pointer` / `wl_keyboard` 事件**直发应用连接的输入对象**，绕过 KWin 焦点路由。
- **capture**：读应用的 `wl_shm` buffer 像素（mmap pool fd）。

**双路全开**（主人裁定）：启动时 proxy seat 与 bridge X server 同时运行，目标应用 env 同时设 `WAYLAND_DISPLAY` + `DISPLAY`，让应用自己选路；运行后 `detect.rs` 观测应用实际连了哪条路，再清理闲置那条。

```
                       automate (proxy 进程)
  ┌──────────────────────────────────────────────────────┐
  │  ProxySeat (私有 Wayland socket: WAYLAND_DISPLAY)     │
  │    │                                                 │
  │    │  目标应用(Wayland 路)直连 ────────┐              │
  │    │                                  ▼              │
  │    │                         双 backend 转发          │
  │    │                         + 对象 ID 重映射         │
  │    │                         + Role 记账              │
  │    │                                  │              │
  │  bridge X server ◄──(X11 路应用连它)──┤              │
  │  (独立 Xwayland,                │      │              │
  │   DISPLAY=:N, 无 -auth)         │      │              │
  │    │  bridge 自身是 proxy seat   │      │              │
  │    │  的 Wayland 客户端 ────────┘      │              │
  │    ▼                                   ▼              │
  │  upstream Wayland client ──────────► 真实 KWin        │
  └──────────────────────────────────────────────────────┘
```

- **Wayland 路**：目标应用 → `WAYLAND_DISPLAY`(proxy seat) → proxy → KWin。
- **X11 路**：目标应用 → `DISPLAY=:N`(bridge X server) → bridge 的 Wayland 连接 → proxy seat → KWin。
- 两条路最终都经 proxy 到 KWin，proxy 对两条路都能 capture / 注入。

### 1.2 为什么 bridge 必须独立起（不复用 KWin XWayland）

KWin 的 XWayland（`:0`）是 `kwin_wayland` 拉起的 rootless 进程，本质是 **KWin 的 Wayland 客户端**；X11 应用连它 → 画面 Xwayland→KWin 直通，**完全绕过 proxy** → proxy 对该应用失控。bridge 必须是「proxy seat 的客户端」（`WAYLAND_DISPLAY=proxy socket`），proxy 才能 MITM 到它。两者 Wayland 连接不同、平行，复用不了。

成本：Wayland 场景 bridge 短时开启即关（探测后 kill，省内存）；X11 场景（游戏，核心）bridge 必须常驻。

---

## 2. 模块划分与复用边界

```
automate/src/
├── proxy/              # pub mod proxy —— 可复用 MITM 代理（目标：可整体提成公共 crate）
│   ├── mod.rs          # ProxySeat：私有 socket listener + app 连接管理 + on_new_connection
│   ├── conn.rs         # AppConn：单连接转发器（双 backend 派发 + ID 重映射 + Role 记账 + 输入闸门 + tap）
│   ├── interfaces.rs   # InterfacePolicy：接口 allow/deny 策略（过滤特权 global）
│   ├── input.rs        # 注入：合成 wl_pointer/wl_keyboard 直发 app 连接
│   ├── capture.rs      # wl_shm capture：mmap pool fd 读像素
│   ├── x11_bridge.rs   # X11Bridge：独立 Xwayland 进程（无 -auth + socket 路径管理 + kill）
│   ├── probe.rs        # upstream 输出探测：wl_output.mode 物理分辨率 + zxdg_output logical_size 算本机 DPI（bridge -geometry/-dpi 参数来源）
│   └── types.rs        # 公共类型：Transport / CapturedFrame / AppId / SurfaceId / KeyCombo / ProxyError
├── seat.rs             # AutomateSeat + ControlledApp + LaunchCmd/LaunchOpts（集成层编排）
├── consts.rs           # 必须硬编码的语义常量集中处
├── debug.rs            # debug env 统一访问入口（feature gate 隔离，默认关时读取代码不编译进二进制，见 8.9）
├── env.rs              # 环境变量注入策略（A 类 set_if_unset + B 类 env_force）
├── detect.rs           # transport 动态观测（SO_PEERCRED + 进程树穿透 + 延迟再确认 + 清理）
├── record.rs           # 结构化录制/回放（JSON + arm/mark/stop + 输入闸门 + 导出）
├── control/            # TCP 控制平面 + clicker DSL（AutoDevice/InjectionQueue + rec 指令）
│   ├── mod.rs
│   └── device.rs
├── launcher.rs         # bwrap spawn + subreaper + 退出回收（环境变量逻辑委托 env.rs）
└── main.rs             # 编排
```

### 复用边界约定（重要）

`proxy/` 模块是**可复用边界**：

- 只依赖 `wayland-client` / `wayland-backend` / `wayland-protocols` / `libc` / `image` / `smallvec`。
- 公共类型全部自含于 `proxy/types.rs`，**不引用任何 automate 专属类型**（`Recorder` / `Injection` / `AutoDevice` / `consts` 都留在集成层）。
- proxy 对集成层只暴露：连接事件回调（`on_new_connection`）、注入 API、capture API、tap 钩子、输入闸门。
- 集成层（`seat.rs` 等）负责把 proxy 接到 automate 的 control / record / launcher。
- 日后提取公共 crate：`cargo new automate-proxy`，把 `proxy/` 整体搬走 + 补 `Cargo.toml` 即可，无需改 proxy 内部代码。
- debug 相关读取随模块自含：proxy 的 `proxy_debug_enabled()`（AUTOMATE_PROXY_DEBUG，feature gate）在 `proxy/mod.rs` 内自含，提取公共 crate 时随模块带走；其余 debug env 集中在集成层 `automate/src/debug.rs`（不属 proxy 复用边界）。

---

## 3. 接口定义（签名级 + 功能约定）

### 3.1 `proxy/mod.rs` —— 私有 seat 入口

```rust
/// seat 启动配置。所有路径/名称默认动态获取，调用方可覆盖。
pub struct SeatConfig {
    /// 私有 WAYLAND_DISPLAY 名（如 "automate-seat"）。缺省动态生成（含 pid/随机后缀避免冲突）。
    pub socket_name: Option<String>,
    /// socket 所在目录。缺省读 XDG_RUNTIME_DIR；回退 <fakehome>（consts::FAKEHOME）。
    pub runtime_dir: Option<PathBuf>,
    /// 上游真实 KWin 的 WAYLAND_DISPLAY。缺省继承当前进程 env（wayland-1）。
    pub upstream_display: Option<String>,
    /// 接口 allow/deny 策略。缺省用 default_policy()（deny 特权 global，见 3.3）。
    pub interface_policy: InterfacePolicy,
}

pub struct ProxySeat { /* Arc<Inner>，线程安全，可跨线程 clone 句柄 */ }

impl ProxySeat {
    /// 绑定私有 socket、启动 upstream 到真实 KWin 的连接、spawn listener 线程。
    pub fn start(cfg: SeatConfig) -> Result<ProxySeat, ProxyError>;

    pub fn socket_name(&self) -> &str;
    pub fn socket_path(&self) -> PathBuf;

    /// 当前已连接的应用列表（app 连入 proxy seat 后登记）。
    pub fn connected_apps(&self) -> Vec<AppId>;

    /// 注册「新连接」回调：应用（或 bridge）连入 proxy seat 时触发。
    /// 回调参数 = 对端真实 pid（SO_PEERCRED，见 7.2）+ 新建的 AppId。
    /// transport 动态观测（detect.rs）靠它拿对端真实 pid。可多次注册（内部 Vec）。
    pub fn on_new_connection(&self, cb: Box<dyn Fn(u32 /*peer_pid*/, AppId) + Send + Sync>);

    /// 关闭 seat：断开所有 app 连接、停 listener、清 socket 文件。幂等。
    pub fn shutdown(&self);
}
```

**功能约定**：
- `start` 后 listener 线程 accept 每条新连接 → 为每条连接建一个 `AppConn`（双 backend 转发器）→ 触发所有 `on_new_connection` 回调（带 SO_PEERCRED 对端 pid）。
- proxy seat 是「per-app-connection」模型：每条 app 连接独立一个 `AppConn`，各自独立转发 + 记账。
- 线程安全：`ProxySeat` 内部 `Arc<Mutex<..>>` / channel，可跨线程调用。

### 3.2 `proxy/conn.rs` —— 单应用连接句柄

```rust
pub struct AppConn { /* Arc<ConnInner>，线程安全 */ }

impl AppConn {
    pub fn app_id(&self) -> AppId;
    /// 对端真实 pid（SO_PEERCRED 拿到的，即应用本身，与 bwrap spawn 链无关）。
    pub fn pid(&self) -> u32;
    /// 该连接走的 transport（直连 proxy = NativeWayland；经 bridge = Xwayland）。
    pub fn transport(&self) -> Transport;

    // —— 注入（坐标 = surface-local，见 6）——
    // 内部入队 → 转发线程 drain → 合成 wl_pointer/wl_keyboard 事件直发 app 连接的输入对象。
    // 任意线程可调；绕过 KWin 焦点路由。
    pub fn inject_motion(&self, x: f64, y: f64) -> Result<(), ProxyError>;
    pub fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ProxyError>;
    pub fn inject_click(&self, x: f64, y: f64, btn: u32, count: u32) -> Result<(), ProxyError>;
    pub fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<(), ProxyError>;
    pub fn inject_text(&self, text: &str) -> Result<(), ProxyError>;
    pub fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ProxyError>;

    // —— capture ——
    /// 抓当前帧（RGB，surface-local 尺寸）。选最大 attached shm buffer 为 primary surface。
    /// 仅当应用用 wl_shm 渲染时有内容；GPU/dmabuf 应用返回 Err(NoShmFrame)。
    pub fn capture_frame(&self) -> Result<CapturedFrame, ProxyError>;

    // —— 录制 tap 钩子 ——
    /// 注册输入 tap：app 收到的真实输入（KWin → proxy → app 转发前）回调 sink。
    /// 录制（record.rs）靠它捕获人工操作。可注册多个 sink。
    pub fn set_tap(&self, sink: Box<dyn TapSink + Send>);

    // —— 输入闸门（回放过滤人工操作，主人裁定）——
    /// open=true（默认）：正常转发 KWin 真实输入到 app。
    /// open=false：关闭真实输入转发，只放行 inject_* 注入的事件。
    /// 回放前 set_input_gate(false) → 真人动鼠标不干扰应用；回放毕 set_input_gate(true) 恢复。
    pub fn set_input_gate(&self, open: bool);

    /// 当前 focused surface（应用通过 wl_seat 聚焦的）。无焦点返回 None。
    pub fn focused_surface(&self) -> Option<SurfaceId>;
}
```

**功能约定**：
- 注入与转发都在该连接的**转发线程**内串行执行（避免并发交错）；`inject_*` 从任意线程调用时入队，转发线程 drain。
- `set_input_gate(false)` 只拦「KWin → app」方向的真实输入；「inject_* → app」的注入不受影响。
- `set_tap` 在转发线程内、事件发给 app **之前**同步调用 sink（tap sink 应轻量，避免阻塞转发）。

### 3.3 `proxy/interfaces.rs` —— 接口策略

```rust
/// 接口 allow/deny 策略。proxy 对 app 暴露 global 时按此过滤。
pub struct InterfacePolicy {
    /// deny 名单里的 global 不转发给 app（app  bind 不到）。
    pub deny: Vec<String>,
}

impl InterfacePolicy {
    /// 默认策略：deny 名单清空（Phase 7 起全部 allow，主人拍板）。
    /// deny 机制保留（`deny` 字段 + `is_denied`），需要时可再配置。
    pub fn default_policy() -> Self;
    /// 某接口名是否被 deny。
    pub fn is_denied(&self, interface: &str) -> bool;
}
```

**功能约定**：deny 名单里的 global，proxy 在 registry 转发时**不把它交给 app**（app 永远 bind 不到）。**Phase 7 起 deny 名单清空（全部 allow）**：app/Xwayland 拿到完整 global 集合，减少「app 依赖某 global 被 deny」的隐性 BUG。

**历史取舍演进**：
- `zwp_linux_dmabuf_v1`：Phase 6 起 allow（GPU 渲染应用必须能 bind dmabuf 工厂，capture 已支持 dmabuf buffer 读回，见 3.6）。
- `zwp_text_input_manager_v3`：Phase 3 起 allow（inject_text 走 commit_string 路径）。
- `ext_session_lock_manager_v1` / `ext_foreign_toplevel_list_v1` / `xdg_activation_v1`：Phase 7 起 allow（registry! 表补全转发，staging 协议）。

**依赖版本限制（Phase 7）**：`zwp_input_method_manager_v2` / `ext_foreign_toplevel_manager_v1` **不在 wayland-protocols 0.32.13**（crates.io 确认 0.32.13 为最新版），registry! 表无法补全它们的转发——app bind 不到（by_name 静默跳过），效果等同旧 deny。属依赖版本限制而非策略取舍；input_method 仅有 zv1（unstable feature）。

### 3.4 `proxy/types.rs` —— 公共类型

```rust
/// 应用连接的传输方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport { NativeWayland, Xwayland }

/// 捕获帧（RGB8，surface-local 像素）。
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,          // width*height*3，行主序
    pub stride: u32,           // shm buffer stride（可能 > width*3，含 padding）
}

pub type AppId = u64;       // proxy 内部连接 id
pub type SurfaceId = u64;   // proxy 内部 surface id

/// 键组合（如 ctrl+shift+a）。proxy 内部负责 keysym → keycode 映射（依赖转发的 keymap）。
#[derive(Debug, Clone)]
pub struct KeyCombo { pub modifiers: ModMask, pub key: String /* keysym 名或字符 */ }

pub trait TapSink: Send + Sync {
    /// app 收到真实输入前回调。坐标 = surface-local。
    fn on_input(&self, ev: &TappedEvent);
}
#[derive(Debug, Clone)]
pub enum TappedEvent {
    Motion { x: f64, y: f64 },
    Button { btn: u32, pressed: bool },
    Key { keycode: u32, pressed: bool },
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("socket: {0}")] Socket(String),
    #[error("connection closed")] ConnectionClosed,
    #[error("no focused surface")] NoFocus,
    #[error("no shm frame (app renders via dmabuf/gpu?)")] NoShmFrame,
    #[error("app not bound input objects yet")] NotReady,
    #[error("x11 bridge: {0}")] X11Bridge(String),
    #[error("{0}")] Other(String),
}
pub type Result<T> = std::result::Result<T, ProxyError>;
```

### 3.5 `proxy/x11_bridge.rs` —— XWayland bridge

```rust
/// 独立 Xwayland 进程管理（无认证 + socket 路径管理 + kill）。
pub struct X11Bridge {
    child: Option<Child>,
    display_number: u32,        // -displayfd 回写的 :N
    socket_path: PathBuf,       // bridge X server 监听的 socket 路径
    // ... xauth/cookie 无（无认证）
}

impl X11Bridge {
    /// 起一个独立 Xwayland：
    ///   - WAYLAND_DISPLAY=<proxy socket>（bridge 自身是 proxy seat 客户端）
    ///   - 无 -auth（无认证，主人裁定）
    ///   - socket 路径见 8.8（fakehome + symlink 方案）
    ///   - -displayfd 回写 display 号
    ///   - -terminate 10（proxy seat 断开后 Xwayland 自退）
    ///   - -geometry <物理分辨率> + -dpi <本机 DPI>（2026-12-10 分辨率修复，
    ///     见 8.10 / probe.rs：rootful Xwayland 的 screen 尺寸是 fixed output，
    ///     缺省 640x480 会让 X11 应用分辨率过低；不用 -fullscreen，viewport
    ///     缩放不改 X server 报告的分辨率且会让画面模糊）
    pub fn spawn(proxy: &ProxySeat, socket_dir: &Path, geom: (u32, u32), dpi: u32) -> Result<X11Bridge, ProxyError>;

    pub fn display_number(&self) -> u32;
    pub fn display(&self) -> String;          // ":N"
    pub fn socket_path(&self) -> &Path;

    /// kill bridge 进程 + 清 socket/lock 文件。幂等（Wayland 场景清理用）。
    pub fn kill(&mut self);
}
```

**功能约定**：bridge 是「proxy seat 的 X11 客户端」——它自己用 `WAYLAND_DISPLAY=proxy socket` 连 proxy seat，作为 proxy 的一个普通 app 连接；X11 应用再连 bridge 的 `DISPLAY=:N`。`kill` 后 bridge 到 proxy seat 的连接断开，proxy 侧对应的 `AppConn` 随之清理。

**WM 替身线程（Phase 4 实测突破，见 §8.4）**：Xwayland rootless 模式**实测需要 WM 支持**——X server 创建窗口时 redirectDraw 默认 RedirectDrawNone，Xwayland rootless 要求 toplevel 窗口 redirectDraw == RedirectDrawManual 才创建 Wayland surface；KWin XWayland 由 KWin 调 XCompositeRedirectWindow 设置，但 **bridge 无 WM → X11 窗口不映射到 KWin 桌面**（无 toplevel surface、capture 无帧、pointer 注入不通）。解法：x11_bridge 内置 **WM 替身线程**（手写 X 协议客户端）：ConnectAttachment 握手 + X_QueryExtension("Composite") 拿 major opcode + 初始 RedirectSubwindows(root) + **CreateNotify 监听 → XCompositeRedirectWindow**（赶在 map 前设 redirectDrawManual）+ **MapNotify 监听 → XSetInputFocus**（无 WM 时 X server 焦点默认 PointerRoot/None，X app 收不到键盘）。踩坑记录：X 协议请求 length = 请求总长 / 4（含开头 4 bytes），填错少 1 会读错位 → BadLength。注入坐标语义 = surface-local/窗口 local（0,0 在窗口左上角），Xwayland 收到 pointer enter 后加窗口偏移。

### 3.6 `seat.rs` —— 集成层编排

```rust
pub struct AutomateSeat {
    proxy: ProxySeat,
    bridge: Option<X11Bridge>,          // 双路全开：启动即建
    apps: Mutex<HashMap<AppId, ControlledApp>>,
    // ...
}

impl AutomateSeat {
    /// 建 proxy seat + bridge（双路全开）。
    pub fn new(cfg: SeatConfig) -> Result<AutomateSeat, ProxyError>;

    /// launch 编排（见 7.1 时序）：
    ///   1. detect 前置：无（双路全开不需要预先判 transport）
    ///   2. env.rs 注入（A 类 gaming 默认 + B 类双路路由 WAYLAND_DISPLAY+DISPLAY+HOME）
    ///   3. launcher::spawn_target(bwrap) → 返回 bwrap 主进程 pid（B1）
    ///   4. detect::observe_transport(B1, proxy, bridge) → ObservedTransport（含延迟再确认）
    ///   5. detect::cleanup_unused_route（Wayland kill bridge / X11 保留 / Both 保留）
    ///   6. 绑定 AppConn → ControlledApp
    pub fn launch(&self, cmd: LaunchCmd, opts: LaunchOpts) -> Result<ControlledApp, ProxyError>;

    pub fn shutdown(&self);
}

pub struct LaunchCmd { pub program: OsString, pub args: Vec<OsString> }
pub struct LaunchOpts {
    pub record_path: Option<PathBuf>,    // --record：launch 即开始录制（等价 rec arm）
    // 注：无 transport 字段——双路全开不需要预先指定 transport（主人裁定）
}

pub struct ControlledApp {
    conn: AppConn,
    child: Child,
    bwrap_pid: u32,                      // bwrap 主进程 pid（detect 进程树穿透用）
    transport: Transport,                // 观测后的实际 transport
}

impl ControlledApp {
    pub fn click(&self, x: f64, y: f64, button: PointerButton, count: u32) -> Result<(), ProxyError>;
    pub fn press_key(&self, combo: &str) -> Result<(), ProxyError>;
    pub fn type_text(&self, text: &str) -> Result<(), ProxyError>;
    pub fn scroll(&self, dx: i32, dy: i32) -> Result<(), ProxyError>;
    pub fn capture(&self) -> Result<CapturedFrame, ProxyError>;
    /// 录制：把 record::Recorder 接到 conn 的 tap。
    pub fn attach_recorder(&self, rec: Arc<Mutex<Recorder>>);
    /// 回放过滤人工操作：转发到 conn.set_input_gate。
    pub fn set_input_gate(&self, open: bool);
    pub fn transport(&self) -> Transport;
    pub fn pid(&self) -> u32;            // 应用真身 pid（SO_PEERCRED），非 bwrap pid
    pub fn stop(&mut self);              // kill 应用进程树 + 清理
}
```

### 3.7 `consts.rs` —— 硬编码常量集中处

主人裁定：**非必要不硬编码**，动态数据一律运行时获取；以下是**必须硬编码**的语义常量，集中此处方便日改：

```rust
/// 沙箱/游戏配置 HOME（替换真实家目录；gaming 同款 --bind <fakehome> <realhome>）。
pub const FAKEHOME: &str = "<fakehome>";
/// 真实家目录（动态读 HOME 失败时的兜底；仅 fallback 用）。
pub const REAL_HOME: &str = "<realhome>";
/// bridge X server socket 目录（沙箱可见；见 8.8 X socket 发现机制）。
pub const X11_SOCKET_DIR: &str = "<fakehome>/automate/x11";

/// —— 动态获取（不进 consts）——
/// 当前用户 HOME：env::var("HOME") 或 getpwuid。
/// XDG_RUNTIME_DIR：env::var("XDG_RUNTIME_DIR")，回退 /run/user/<uid>。
/// display 号：Xwayland -displayfd 自动分配。
/// proxy socket 名：动态生成（pid + 随机后缀）。
```

### 3.8 `env.rs` —— 环境变量注入策略

主人裁定：**非必要不修改**；A/B 两类严格区分；单独成文件方便日改；**LIBGL_ALWAYS_SOFTWARE 完全不碰**（需要者执行程序前自行 export）。

```rust
/// A 类：已定义则不改（gaming env() 同款语义）。
fn env_if_unset(key: &str, value: &str);
/// B 类：必须覆盖原值。
fn env_force(key: &str, value: &str);

/// A 类：gaming 基础环境变量清单（参考 gaming/src/main.rs，已定义不覆盖）：
///   __NV_PRIME_RENDER_OFFLOAD=1
///   __VK_LAYER_NV_optimus=NVIDIA_only
///   __GLX_VENDOR_LIBRARY_NAME=nvidia
///   PROTON_ENABLE_WAYLAND=1
///   WINEDLLOVERRIDES=winhttp,version=n,b
///   DXVK_FRAME_RATE=60
///   PROTON_ENABLE_NVAPI=1
///   PROTON_USE_STEAM_LINUX_RUNTIME=0
///   DXVK_HUD=fps,opacity=0.04,scale=3
///   DXVK_HDR=1
///   PROTON_ENABLE_HDR=1
///   PROTON_USE_WOW64=1
///   PROTON_USE_NTSYNC=1
///   PROTON_NO_WM_DECORATION=1
/// 注：gaming env 默认注入（env_if_unset 语义：用户直接设 env 可覆盖默认值）。
pub fn inject_gaming_defaults(args: &[OsString]);

/// B 类：强制路由（双路全开，WAYLAND_DISPLAY + DISPLAY 都设）：
///   WAYLAND_DISPLAY=<proxy socket 名>
///   DISPLAY=:<bridge display 号>
///   HOME=consts::FAKEHOME
///   DOTNET_ROOT=C:\Program Files\dotnet（仅当 args 命中 wine/proton，gaming 同款条件）
pub fn route_display(wayland_display: &str, xdisplay: u32, args: &[OsString]);
```

**A/B 区分铁律**：A 类是「锦上添花的默认值」（GPU offload、DXVK 调优等），用户/Steam 已设的不碰；B 类是「proxy 路由必需」（WAYLAND_DISPLAY/DISPLAY 指向 proxy/bridge），必须覆盖，否则应用会连到主人的真实 KWin（`wayland-1`/`:0`）绕过 proxy。

### 3.9 `detect.rs` —— transport 动态观测

主人裁定：**不做静态探测**（不猜程序名、不维护 wrapper 表）；双路全开 + 运行后观测 + 延迟再确认。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedTransport { Wayland, X11, Both, Unknown }

/// 观测目标应用实际走了哪条路。pid 问题解法（见 7.2）：
///   automate spawn 返回的是 bwrap 主进程 pid(B1)，非真身；进程链：
///   automate → bwrap(B1) → fork+exec(gaming) → gaming spawn bwrap(B2) → fork+exec(真身)
///
/// 【技术修正（实测坐实）】unix 连接 socket（connected 端）在 /proc/net/unix 里
///   没有 Path 列，只有 listener/bound socket 才有路径。故「观测 app fd → inode
///   对照得 socket 路径 → 判断连了哪条路」对连接 socket 行不通。X11 路观测改用下面策略。
///
/// 流程：
///   1. Wayland 路（主力，可靠）：订阅 proxy.on_new_connection，SO_PEERCRED 拿对端
///      真实 pid（与 bwrap spawn 链无关）；进程树穿透 B1（递归 /proc/<pid>/task/<pid>/
///      children 收集全部子孙 pid），peer_pid ∈ 子孙集合 → Wayland 路命中。
///   2. X11 路（辅助，近似判断）：app 连接 socket 无路径，无法靠路径判。改观测 bridge
///      X server 进程（/proc/<bridge-pid>/fd）：bridge 接受的 X11 客户端连接是「无路径」
///      连接 socket（St=03）。双路全开场景（只启动目标 app）bridge 的 X11 客户端唯一
///      来源就是目标 app → bridge 出现新 X11 连接 + app 进程树存活 → X11 路命中。
///      （精确连接对匹配需 netlink sock_diag 等，/proc/net/unix 无 pair 字段；先用近似。）
///   3. 延迟再确认（主人裁定）：首次命中某条路后等 recheck_delay（默认 5s）再查一遍
///      是否双路混用（应用可能双路 / 启动期渐进切换）→ Both。
///   4. 超时仍无命中 → Unknown。
pub fn observe_transport(
    bwrap_pid: u32,
    proxy: &ProxySeat,
    bridge: &X11Bridge,
    recheck_delay: Duration,
) -> ObservedTransport;

/// 事后清理（不对称，主人裁定）：
///   Wayland → bridge.kill()（关闲置 X11 路，短时开启即关省内存）
///   X11     → 保留 bridge + proxy（应用的 X11 路依赖它们，关不得；本就无额外浪费）
///   Both / Unknown → 保留双路（保守，不误杀）
pub fn cleanup_unused_route(observed: ObservedTransport, bridge: &mut Option<X11Bridge>);
```

**功能约定**：
- `observe_transport` 是阻塞调用（内部轮询 + 延迟再确认），应在 launch 编排的独立线程跑，不卡主线程。
- 进程树穿透用 `/proc/<pid>/task/<pid>/children`（内核接口，列出直接子进程 pid），递归收集。
- 【实测结论】`/proc/net/unix` 格式：`Num RefCount Protocol Flags Type St Inode Path`；inode 第 7 列、Path 第 8 列（abstract socket 以 `@` 开头）。**关键：连接 socket（connected 端）没有 Path 列**，只有 listener/bound socket 才有路径。故 X11 路无法靠「app fd 连的路径」判断，改用 SO_PEERCRED（Wayland 路）+ 观测 bridge X server 已接受连接（X11 路，见流程第 2 步）。

### 3.10 `record.rs` —— 结构化录制/回放

主人裁定：**除图形界面外全做，不兼容旧 M/B-K 格式**（根本没正式录过）。

```rust
/// 结构化录制（JSON/serde 序列化）。取代旧 M/B/K 平铺行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub version: u32,                    // 格式版本（当前 2；v1 不再支持）
    pub events: Vec<RecordEvent>,        // 事件流（时间序）
    pub pacing: f32,                     // 全局间隔倍率（1.0 = 原速）
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RecordEvent {
    /// 鼠标移动。interp=true 表示回放时在此事件与下一事件间做平滑插值（主人裁定②）。
    Motion { x: f64, y: f64, delta_ms: u64, interp: bool },
    /// 按钮按下/抬起。pos = 点击发生时的鼠标位置（v2，主人 BUG 2：录制端记录，
    /// 回放先 motion 到 pos 再注入 button；serde default 兼容无坐标 Button，
    /// None 时回放用最近 Motion 光标坐标）。
    Button { btn: u32, pressed: bool, delta_ms: u64, pos: Option<[f64; 2]> },
    Key { combo: KeyCombo, pressed: bool, delta_ms: u64 },
    /// 循环段开始标记（v2，主人 BUG 4；与 LoopEnd 配对）：[LoopStart 之后,
    /// LoopEnd 之前) 的段重复 count 次（原段算 1 次）；渲染时两者之间的事件
    /// 显示层级；GUI「包裹选区为循环」默认在选区首尾插这两个标记。
    LoopStart { count: usize },
    /// 循环段结束标记（与 LoopStart 配对；回放展开消费，不进输出）。
    LoopEnd,
    /// 间隔调整标记：把后续事件间隔乘以 factor（主人裁定②「减少点击间隔」）。
    ScaleGap { factor: f32 },
    /// 插值运动指令（主人需求 2026-12-21 ③：裁剪把两个点击事件之间的 motion
    /// 合并成此指令）：起点 (x0,y0) → 终点 (x1,y1)，在 duration_ms 内线性
    /// 插值发出 motion 事件；duration_ms 即该指令的持续时间。
    InterpMotion { x0: f64, y0: f64, x1: f64, y1: f64, duration_ms: u64 },
    /// 起终点标记（rec mark start/end 插入；回放忽略，编辑/裁剪用）。
    Mark { start: bool, delta_ms: u64 },
}

/// 录制控制指令（控制平面 rec 指令映射；主人裁定①起终点）。
pub enum RecCommand {
    /// 进入待录：从第一个真实动作（click/key）才开始记录，忽略开头纯 motion
    /// （解决「开头那个移动鼠标不想录」）。
    Arm,
    /// 手动打起点/终点标记（在事件流插入标记点）。
    MarkStart,
    MarkEnd,
    /// 结束录制，落盘 JSON。
    Stop,
}

pub struct Recorder {
    state: RecState,                     // Idle / Arming / Recording
    recording: Option<Recording>,
    path: Option<PathBuf>,
    // ...
}

impl Recorder {
    /// tap 回调（接到 AppConn::set_tap）：按 state 决定是否记录 + 起终点过滤。
    pub fn on_tap(&mut self, ev: &TappedEvent);
    pub fn apply(&mut self, cmd: RecCommand);
    /// 落盘 JSON。
    pub fn save(&self, path: &Path) -> Result<(), std::io::Error>;
    /// 结构化导出（主人裁定④：留接口供日后图形界面，现在不实现 UI）。
    pub fn export_json(&self) -> String;
}

/// 回放：解析 Recording → 循环展开 + 间隔调整 + motion 插值 → 按时间序注入。
/// 回放前调 ControlledApp::set_input_gate(false) 过滤人工操作（主人裁定③）。
pub fn replay(rec: &Recording, app: &ControlledApp) -> Result<(), ReplayError>;
pub fn parse_recording(path: &Path) -> Result<Recording, ReplayError>;
```

**起终点语义（主人裁定①）**：
- `rec arm` 后进入 `Arming` 态：纯 `Motion` 事件**不记录**（忽略开头移动鼠标），直到第一个 `Button`/`Key` 事件才转 `Recording` 态并开始记录（含触发它的那个动作）。
- `rec mark` 可在 `Recording` 态插入 `MarkStart`/`MarkEnd` 标记点（回放/编辑时可据此裁剪）。
- `rec stop` 结束并落盘。

**回放输入闸门（主人裁定③）**：`replay` 开始前置 `set_input_gate(false)`（关闭 KWin 真实输入转发），回放注入的事件不受影响；毕后置 `true` 恢复。这样真人同时动鼠标不会干扰应用判断。

### 3.11 `control/` —— 控制平面（复用，改后端）

保留现有 TCP 控制平面 + clicker DSL 结构，改动点：

```rust
// control/device.rs：AutoDevice/InjectionQueue/Injection 保留；
// 消费端从「smithay seat handle（仅主线程）」改为「ControlledApp 注入 API」。
// Injection 映射：Motion{loc} → conn.inject_motion；Button{btn,pressed} → conn.inject_button；
//                 Key{code,pressed} → conn.inject_key（keycode → KeyCombo）。
// proxy 句柄线程安全，注入不再受「仅主线程」约束，但保留 InjectionQueue 维持 DSL 执行模型。

// control/mod.rs：新增 rec 指令（接 record::RecCommand）：
//   rec arm / rec mark start / rec mark end / rec stop / rec replay <path> / rec export
// 现有 clicker DSL（click/move/key/sleep/interval/label/...）保留。
```

### 3.12 `launcher.rs` —— bwrap spawn（复用，委托 env）

保留现有 bwrap + subreaper + 退出回收；改动点：

```rust
/// spawn_target 保留（bwrap --dev-bind / / + --bind FAKEHOME REAL_HOME + --ro-bind /game /game
/// + uid/gid + process_group + stdio inherit + subreaper + 退出回收）。
/// 改动：环境变量注入逻辑委托 env.rs（inject_gaming_defaults + route_display），本文件只调用。
/// 返回值仍是 bwrap 主进程 pid（detect.rs 进程树穿透的根）。
pub fn spawn_target(
    args: &[OsString],
    loop_signal: LoopSignal,
    wayland_display: &str,      // proxy socket 名
    xdisplay: u32,              // bridge display 号
) -> std::io::Result<u32>;
```

---

## 4. 线程模型约定

| 组件 | 线程 | 说明 |
|---|---|---|
| ProxySeat listener | 独立线程 | accept 新连接 → 建 AppConn → 触发 on_new_connection |
| 每条 AppConn 转发 | 独立转发线程 | 双 backend 消息派发 + Role 记账 + inject 队列 drain + tap 调用 + 聚焦过滤（阶段 3：unfocus 默认过滤 / focus 默认不过滤，可配置）+ 聚焦 rec 命令生成（FocusRecorder 回调） |
| 注入调用方 | 任意线程 | inject_* 入队（Mutex/channel），转发线程 drain |
| detect 观测 | 独立线程 | observe_transport 阻塞轮询 + 延迟再确认，不卡主线程 |
| 控制平面 | 现有 TCP 线程 | 收指令 → push Injection / 调 rec 指令 / play 批量指令提交（解析即交子线程，非阻塞）/ focus 聚焦控制 + 过滤策略（阶段 3） |
| 指令处理子线程 | 独立线程（automate-play） | 批量指令循环展开 / sleep / 按时间序调度 / 模拟命令注入（conn.inject_*）+ rec 录制保存（阶段 2，见 automate/src/control/batch.rs）+ 聚焦命令响应（阶段 3：回放期间保持窗口聚焦，unfocus 恢复聚焦）；子线程 CPU 吃满 / sleep 不影响转发线程 |
| 主线程 | calloop / 编排 | launch 编排、事件循环、退出回收 |

**铁律**：
- `AppConn` / `ProxySeat` 句柄线程安全（内部 Arc + Mutex/channel），可跨线程调用。
- tap sink 在转发线程内同步调用，sink 实现应轻量（record::Recorder 内部加锁，避免阻塞转发）。
- 注入与真实输入转发在同一转发线程内串行，避免事件交错。
- 指令处理子线程（阶段 2）独立于转发线程：批量指令（play）的循环展开/sleep/调度都在子线程做，每个事件经 conn.inject_* 入队 Action 由转发线程 drain（模拟命令链路同 clicker DSL 注入）；无限循环（loop=0）靠全局 play_stop 标志退出（stop 命令，50ms 内响应）。
- 聚焦过滤（阶段 3，见 automate/src/proxy/focus.rs）：unfocus（wl_pointer.leave / wl_keyboard.leave）默认过滤、focus（enter）默认不过滤，`focus filter <default|none|all|focus|unfocus>` 命令可配置；过滤只影响「转发给 app」，proxy 内部状态跟踪（FocusState）照常更新；聚焦 rec 命令（FocusCommand）由 FocusRecorder 生成交指令处理子线程（不放入录制 json），回放期间 worker 保持窗口聚焦（unfocus 恢复聚焦，游戏后台不暂停）；input gate（回放过滤键鼠 motion/button/key）与聚焦过滤（enter/leave）独立协调：gate 关闭时 enter/leave 也被 gate 拦截（聚焦过滤在 gate 之后判断），注入合成事件（inject_focus）不受 gate 影响。

---

## 5. 错误处理约定

- proxy 层错误统一 `ProxyError`（见 3.4），`Result<T> = std::result::Result<T, ProxyError>`。
- 注入失败（app 未 bind 输入对象 / 连接断开）→ `ProxyError::NotReady` / `ConnectionClosed`，调用方可重试或放弃。
- capture 无 shm frame（GPU/dmabuf 应用）→ `ProxyError::NoShmFrame`，不 panic。
- bridge spawn/kill 失败 → `ProxyError::X11Bridge`，launch 编排可降级为「仅 Wayland 路」（bridge 起不来则 X11 应用无法走，记日志警告）。
- detect 观测超时 → `ObservedTransport::Unknown`，cleanup 保守保留双路。
- 集成层（seat/control/record）错误用 `Box<dyn Error>` 或各自 Error 类型，不泄漏 ProxyError 细节到控制平面协议（控制平面返回字符串错误给 TCP 客户端）。

---

## 6. 坐标语义约定

**统一 surface-local / frame-local**（主人裁定）：

- **注入坐标** = 应用目标 surface 的局部像素坐标（不是桌面全局坐标，不是屏幕坐标）。
- **capture 帧坐标** = surface-local（capture_frame 返回的 rgb 就是该 surface 的像素）。
- **录制坐标** = tap 捕获的 surface-local 坐标（app 收到的真实输入坐标）。
- **回放坐标** = 录制时的 surface-local 坐标，直接注入。
- 四者同坐标系 → **录制/回放 round-trip 一致**（录什么坐标就回放什么坐标）。

**clicker DSL 坐标转换**：现有 clicker DSL 用「嵌套空间逻辑像素」（旧 smithay 嵌套 compositor 的坐标）。proxy 化后改为 surface-local：
- 控制平面收到 clicker 指令的 (x, y) → 视为「目标应用 surface 的局部坐标」直接注入。
- 若日后需要「桌面全局坐标 → surface-local」转换，在控制平面层做（需要 surface 在桌面的位置，但 proxy 拿不到 KWin 侧的 surface 位置——这是 proxy 架构的已知限制，见 9）。

---

## 7. 协作时序

### 7.1 启动（双路全开）

```
main
  → AutomateSeat::new(SeatConfig)
      → ProxySeat::start（bind proxy socket，spawn listener，连 upstream KWin）
      → X11Bridge::spawn（独立 Xwayland，WAYLAND_DISPLAY=proxy socket，无 -auth，socket 见 8.8）
  → seat.launch(LaunchCmd, LaunchOpts)
      → env::inject_gaming_defaults（A 类，默认注入）
      → env::route_display（B 类：WAYLAND_DISPLAY + DISPLAY + HOME）
      → launcher::spawn_target（bwrap，返回 bwrap pid B1）
      → detect::observe_transport(B1, proxy, bridge, 5s)   [独立线程]
      → detect::cleanup_unused_route（Wayland kill bridge / X11 保留 / Both 保留）
      → 绑定 AppConn → ControlledApp
  → 控制平面 ready（TCP listen + 端口落盘）
```

### 7.2 transport 动态观测（pid 问题解法）

**pid 问题**（已实测确认）：automate spawn 返回 bwrap 主进程 pid(B1)，非真身。进程链：
```
automate → bwrap(B1) → fork+exec(gaming) → gaming spawn bwrap(B2) → fork+exec(真身 glxgears 等)
```
只盯 B1 的 `/proc/<pid>/fd` 看到的是 bwrap，不是真身。

**解法（双管齐下）**：
1. **proxy 侧 SO_PEERCRED（Wayland 路，主力）**：应用直连 proxy socket 时，proxy `getsockopt(SO_PEERCRED)` 拿到**实际发起连接进程的 pid**（真身，与 bwrap spawn 链无关）。`on_new_connection(peer_pid, app_id)` 回调暴露它。`peer_pid` ∈ 目标进程树 → Wayland 路。
2. **进程树穿透（X11 路，辅助）**：X11 路应用连的是 bridge（不是 proxy），proxy 侧看不到。递归 `/proc/B1/task/B1/children` 收集 B1 全部子孙 pid，逐个观测 `/proc/<pid>/fd`（readlink `socket:[inode]` → `/proc/net/unix` 对照路径），命中 bridge X socket 路径 → 该子孙走 X11 路。

**延迟再确认（主人裁定）**：首次命中某条路后**不立刻清理**，等 `recheck_delay`（默认 5s）再查一遍是否双路混用（应用可能双路 / 启动期渐进切换）→ `Both`。

### 7.3 注入（clicker DSL）

```
TCP 收 "click x y"
  → control::AutoDevice::click(x, y)
  → InjectionQueue.push(Injection::Motion) + push(Injection::Button pressed/released)
  → pipe 唤醒消费线程
  → 消费线程 drain → ControlledApp::inject_motion / inject_button
  → AppConn 转发线程合成 wl_pointer 事件直发 app 连接的 pointer 对象（绕过 KWin 焦点）
  → app 收到
```

**命令执行语义（2026-12-11 修复）**：clicker DSL 原设计是「命令入队 `Session.main` + `c`/`C` 触发 execute 循环执行」（clicker 循环脚本语义）。但 rec-gui 是短连接模式（每条命令独立 TCP 连接）、Session 每连接新建，命令只入队不执行的话连接一关 Session 就 drop、命令入队即丢。**修复**：`Session::push_and_run`（push + 立即执行单条），click/cr/m/k/t/s 六个动作命令改用——GUI 单条交互语义下命令立即生效；`c`/`C` 保留 clicker 循环语义（执行整个队列）。**已知问题**：`C` 执行非空队列时 execute 无限循环 + `click_key` 内 sleep → handle_client 卡死读不了 stop（见 TODO.md 2.1）。

### 7.4 录制

```
rec arm  → Recorder 进 Arming 态（纯 Motion 不记录）
app 收到真实输入（KWin → proxy 转发前）
  → AppConn tap 钩子 → Recorder::on_tap(TappedEvent)
  → Arming 态遇到第一个 Button/Key → 转 Recording 态，开始记录
  → Recording 态：每个 TappedEvent 写入 Recording.events（surface-local 坐标 + delta_ms（与上一事件的时间增量，见 3.10））
rec mark → 插入 MarkStart/MarkEnd 标记
rec stop → Recorder::save(JSON)
```

### 7.5 回放

```
rec replay <path>
  → parse_recording(path) → Recording（循环展开 + ScaleGap 间隔调整 + Motion interp 插值）
  → ControlledApp::set_input_gate(false)   [过滤人工操作：关闭 KWin 真实输入转发]
  → 按时间序（× pacing）逐事件注入：Motion→inject_motion / Button→inject_button / Key→inject_key
  → ControlledApp::set_input_gate(true)    [恢复真实输入转发]
```

### 7.6 capture

```
TCP 收 "screenshot <path>"
  → ControlledApp::capture()
  → AppConn::capture_frame（选最大 attached shm buffer → mmap pool fd → 读 RGB）
  → CapturedFrame { width, height, rgb }
  → 编码 PNG（image crate，features=["png"]）→ 存 path
```

---

## 8. 关键设计决策（主人裁定汇总）

### 8.1 透明 proxy 原则
proxy 只转发 Wayland/X11 消息，**不修改被代理应用的显示行为**（尺寸/位置/全屏/装饰）。不传 `-fullscreen`。全屏由应用自身请求 + KWin 处理。「盖任务栏」由应用自己发全屏请求 → proxy 透明转发 → KWin 实现。

### 8.2 环境变量注入策略
A 类 `set_if_unset`（gaming 默认，已定义不覆盖）+ B 类 `env_force`（WAYLAND_DISPLAY/DISPLAY/HOME 必须路由）；集中在 `env.rs`；**LIBGL_ALWAYS_SOFTWARE 完全不碰**。

### 8.3 X11 无认证
bridge 不带 `-auth`、不生成 cookie、不新增认证文件；X11 客户端直连，XAUTHORITY 无关。理由：KWin cookie 绑定 `:0`，bridge 是独立 X server 必须用别的 display 号，KWin cookie 过不了校验；无认证最简、与 smithay 一致（本机 X0~X16 已验证）、安全靠 bwrap 隔离 + socket 目录权限。

### 8.4 bridge 独立起，不复用 KWin XWayland
见 1.2。KWin XWayland 是 KWin 客户端，X11 应用连它绕过 proxy；bridge 必须是 proxy seat 客户端。

**Phase 4 实测补充：rootless 需要 WM 支持**。Xwayland `-rootless` 模式的 "requires wm support" 是硬要求：toplevel 窗口 redirectDraw 必须 RedirectDrawManual，Xwayland 才创建 Wayland surface（KWin XWayland 由 KWin 调 XCompositeRedirectWindow 设置）。bridge 无 WM，故 x11_bridge 内置 WM 替身线程（手写 X 协议：ConnectAttachment + Composite + CreateNotify→XCompositeRedirectWindow + MapNotify→XSetInputFocus），否则 X11 窗口不映射到 KWin 桌面、capture 无帧、注入不通。详见 §3.5。

### 8.5 transport 双路全开 + 动态观测
见 3.9 / 7.2。不做静态探测；双路全开 + 应用自己选路 + SO_PEERCRED/进程树穿透观测 + 延迟再确认 + 不对称清理。

### 8.6 结构化录制
见 3.10。JSON 格式（不兼容 M/B-K）+ arm/mark/stop 起终点 + 循环/间隔/插值编辑 + 回放输入闸门过滤人工操作 + export_json 留接口（图形界面日后做）。

### 8.7 硬编码集中 consts.rs
见 3.7。动态数据运行时获取；必须硬编码的语义常量（FAKEHOME/REAL_HOME/X11_SOCKET_DIR）集中 consts.rs。

### 8.8 X socket 发现机制（实测结论，方案 B 已落地）

**实测发现**：automate bwrap 用 `--dev-bind / /`，沙箱内 `/tmp/.X11-unix` **可见**（实测 `bwrap --dev-bind / / ls /tmp/.X11-unix/` 能看到 X0/X1/...）。X 客户端默认找 `/tmp/.X11-unix/X<N>`，**该默认路径在沙箱内可达**。

**两个方案**：
- **方案 A（X11 约定路径，最简）**：bridge X server socket 直接放 `/tmp/.X11-unix/X<N>`（Xwayland 默认行为或 `-listenfd` 指定）。沙箱内程序按默认路径即可找到，**无需 symlink**。缺点：`/tmp/.X11-unix` 是系统共享目录（1777），socket 可能与其他 X server 冲突/被清理。
- **方案 B（fakehome + symlink，主人原意）**：socket 放 `consts::X11_SOCKET_DIR`（`<fakehome>/automate/x11/X<N>`，0700 可控），再 symlink `/tmp/.X11-unix/X<N>` → fakehome socket。满足「放 fakehome、避开 /tmp 共享目录」，但需管理 symlink 创建/清理。

**两方案都满足「沙箱内程序能找到 socket」**（实测 /tmp/.X11-unix 沙箱内可见）。方案 A 最简，方案 B 更可控。**Phase 4 已落地方案 B**（主人此前裁定 fakehome 可控；agent-3 实现：socket 实体放 X11_SOCKET_DIR + symlink /tmp/.X11-unix/X<N>，kill 清 symlink+lock 幂等，x11_bridge_smoke 验证）。bridge socket 权限 0700 + 目录归 <user>，安全靠 bwrap 隔离收敛。

### 8.9 debug 代码 feature gate 隔离（主人指令）

**目标**：debug 环境变量驱动的代码用 Cargo feature `debug` 隔离——默认关（release 二进制不含这些读取路径与 env 名字符串），`cargo build --features debug` / `cargo test --features debug` 时开启（debug/test 场景）。

**实现**：所有 debug env 读取集中在 `automate/src/debug.rs`（feature 关时对应函数直接返回默认值，读取代码不编译进二进制）；proxy 内部开关 `AUTOMATE_PROXY_DEBUG` 在 `proxy/mod.rs` 的 `proxy_debug_enabled()` 自含（不破坏 proxy 复用边界，见 2）。`AUTOMATE_BUILD_TIME` 是编译期 env，由 build.rs 读 `CARGO_FEATURE_DEBUG` 决定是否注入（关时不注入，`debug::BUILD_TIME` 兜底 "unknown"）。

**被隔离的 env 清单与 feature 关时默认行为**：

| env | 用途 | feature 关（默认）行为 |
| --- | --- | --- |
| AUTOMATE_LOG_FILE | 日志落盘（Steam 启动场景 stderr 被吞） | 不落盘，日志走 stderr |
| AUTOMATE_NO_BWRAP | 跳过 bwrap 沙箱直接起目标 | 永远走 bwrap 沙箱 |
| AUTOMATE_EXIT_GRACE | 目标退出后整组 SIGKILL 前 grace 秒数 | 恒 3 |
| AUTOMATE_PORT_DIR | 控制平面端口落盘目录覆盖 | 落默认 PORT_FILE_DIR（<fakehome>/automate） |
| AUTOMATE_PROXY_DEBUG | proxy 转发/注入/桥接调试日志 | 不产生（proxy_debug_enabled 恒 false） |
| AUTOMATE_BUILD_TIME | 构建时间戳（编译期 env，build.rs 注入） | 启动日志/info.json 打印 "unknown" |

**已移除/不在编译范围的 env**：AUTOMATE_GAMING_ENV（517ef6c 移除，gaming env 默认注入）；AUTOMATE_DESKTOP / AUTOMATE_HUG / AUTOMATE_BORDERS / AUTOMATE_DEBUG_CLEAR 仅存在于 smithay 分支残留的 `src/winit.rs`（lib.rs 未导出，不在编译范围），无需 feature gate。

**验证**：`cargo build`（默认关）后 `strings target/debug/automate | grep AUTOMATE_` 不含被隔离 env 名；`cargo build --features debug` 后含；回归（lib 9 单测 + proxy/record/x11_bridge/seat/control smoke）在两种 build 下全绿。

### 8.10 bridge Xwayland rootful 模式裁定 + rootless 远期目标（主人裁定）

**当前裁定（rootful）**：bridge Xwayland 不带 `-rootless`、带 `-fullscreen` 启动（x11_bridge.rs spawn）。rootful 模式下 Xwayland 自身创建 root window 的全屏 Wayland surface（xdg_toplevel），X 窗口在 root window 内由 X server 合成渲染，**Xwayland 自身即 WM**——不需要外部 XWM，也不需要 Composite redirect。参考 agent-seat-linux 架构：X11 应用启动独立私有 rootful Xwayland 当兼容层。验证：glxgears 齿轮弹出可见（截图）、FPS≈282（vsync 节奏）、xmessage 注入链路通、capture 读回非全黑、五 smoke + lib 单测全绿。

**rootless 为什么是远期目标**（排查结论，证据链完整）：

1. rootless 模式 `ensure_surface_for_window`（xwayland-window.c）要求 `window->redirectDraw == RedirectDrawManual` 才为 X 窗口创建 per-window Wayland surface，否则 return NULL 不创建；
2. redirectDraw 要靠 Composite 扩展的 `XCompositeRedirectWindow` / `RedirectSubwindows` 设置；
3. **Xwayland 拒绝普通 X 客户端做 redirect**：compext.c 的 `VERIFY_WINDOW(..., DixSetAttrAccess|DixManageAccess|DixBlendAccess)` 权限检查 → 一律 BadAccess（code=10）。实验验证：新建窗口、别人的窗口、root、抢 SubstructureRedirect 之后、:0 KWin XWayland 上同样 BadAccess；
4. redirect 权限只跟 **-wm client 身份**绑定（Xwayland 启动参数 `-wm <fd>` 指定的连接，KWin XWayland 靠这个让 KWin 当 WM 做 redirect）；
5. 原「WM 替身」设计（bridge 内外部客户端发 redirect）从根本上被 Xwayland 权限拒绝 → rootless 缺 WM 时 X 窗口永远不显示（redirectDraw 停在 None，Xwayland 不发 xdg_surface/xdg_toplevel 请求）。

**rootless -wm client 方案（远期优化方向）**：Xwayland 带 `-wm <fd>` 启动 + WM client 线程经 socketpair 连接做 `RedirectSubwindows(root)`，实验验证有 redirect 权限（普通客户端 BadAccess，-wm client 成功）。**但存在深层坑未解**：-wm client 连接存在时，后续 X 客户端（xmessage 等）连接/窗口创建异常——xmessage 能连上（有 socket fd）但卡在 `poll_schedule_timeout`、窗口不创建（root 子窗口=0）；第二个连接 XOpenDisplay 握手超时；对比无 -wm 时 xmessage 窗口正常创建；WM client 做完 redirect 后断开连接再放行 xmessage 仍超时。疑似 Xwayland 内部问题（AddClientOnOpenFD 的 -wm client 进入事件循环后影响后续连接处理），strace 被 Yama `ptrace_scope=1` 限制无法看堆栈，根因未定位。做 rootless 前须先解此坑。

**rootless 调研补充（2026-12-11，源码级分析，Xwayland 24.1.15）**：
1. **WM 识别机制确认**：Xwayland 不直接认 `-wm <fd>` 为 WM——`xwl_change_window_attributes`（xwayland-window.c）在 root window 被设 `CWEventMask` 且 `wOtherClients` 含 `SubstructureRedirectMask|ResizeRedirectMask` 时，把该 client 记为 `xwl_screen->wm_client_id`。即 WM 必须对 root 做 `XSelectInput(root, SubstructureRedirectMask)` 才被识别。
2. **`wm_client_id` 无清除逻辑**：全源码只有赋值（window.c:1865）与比较（screen.c:214 / window.c:1937 / server_grab），WM client 断开后 `wm_client_id` 残留指向死 client index——Xwayland 认为「有 WM」但 WM 已死。
3. **根因假设（高置信，未 100% 定位）**：两条路径叠加——(a) 活 WM client 存在时后续客户端异常：`AddClientOnOpenFD(wm_fd)`（os/connection.c）经 `_XSERVTransReopenCOTSServer` + `AllocNewConnection` 把 wm fd 注册进 Xwayland client 连接，疑似其进入事件循环后影响后续连接处理（DESIGN.md 原猜测，源码层面未见明显冲突点，需调试确认）；(b) WM client 断开后残留：`wm_client_id` 指向死 client，MapRequest 等 WM 交互事件发给死 fd → 窗口映射卡住（xmessage 卡 poll、root 子窗口=0）。
4. **修复方向**：① WM client **保持连接不断开** + 完整 WM 事件循环（处理 MapRequest → XMapWindow 真映射），让 `wm_client_id` 始终指向活 client；② 断开前清 root 的 SubstructureRedirect mask（但 `wm_client_id` 字段残留无清除，治标不治本）；③ 上游报 issue（WM client 断开应清 `wm_client_id`）；④ 试更新版本 Xwayland 看是否已修。
5. **结论**：rootless 当前**不能正常运行**（坑未解），rootful 是可用方案（-geometry 物理 + -dpi + -fullscreen + 放置 WM client）。做 rootless 前须先按方向 ① 实现完整 WM 循环验证，或等上游修复。

**rootful 附带发现（WM 替身坏请求干扰）**：rootless 时代的 WM 替身线程（redirectDraw 管理 + 焦点管理）发出的 `XCompositeRedirectWindow`（BadAccess）/ `XSetInputFocus`（BadLength）坏请求会干扰 X server 请求处理——rootful 模式 X server 合成正常（XGetImage 读 root window / X 窗口均有内容）但 Xwayland 提交给 surface 的 buffer 内容全黑（capture 读回全黑）。禁用 WM 替身线程后齿轮正常显示。rootful 模式已移除 WM 替身线程（spawn 不再 spawn_focus_manager，wm_ready 直接 true，focus_stop/focus_thread=None；spawn_focus_manager / focus_manager_loop 保留为 `#[allow(dead_code)]` 作 rootless 远期参考）。

**rootful 分辨率修复（2026-12-10，主人裁定，已落地）**：原「rootful 局限」——root window 默认 640x480（`-fullscreen` 只设 fullscreen 标志，Xwayland 用 viewport 把 640x480 的 root window surface 缩放到 output 逻辑尺寸显示，但 **X server 报告的 screen 尺寸仍是 640x480**，fixed output 模式下 `apply_output_change` 不会用 wl_output/zxdg_output 事件更新 screen 尺寸，见 Xwayland 24.1.15 源码 `xwl_screen_init_randr_fixed` / `apply_output_change`）。后果：X11 应用（wine/PvZ）看到 640x480 屏幕，分辨率过低（PvZ 黑屏/异常诱因之一），且 viewport 缩放会让画面模糊。

**修复**（x11_bridge.rs + probe.rs）：
1. **去掉 `-fullscreen`**（主人裁定：fullscreen 不改 X server 报告的分辨率，viewport 缩放会让游戏模糊）；
2. **`-geometry <物理分辨率>`**：rootful Xwayland 的 screen 尺寸由 -geometry 决定（fixed output），直接设物理分辨率（如 2560x1600），X11 应用看到正确屏幕尺寸；
3. **`-dpi <本机 DPI>`**：X server 报告本机 DPI（96 * 缩放比例，如 125% → 120），游戏可自行正确应用 DPI；
4. **不响应 wayland 的逻辑缩放**（主人裁定：在 Xwayland 里响应 wayland DPI 会让画面模糊）；
5. **尺寸/DPI 来源 = `probe.rs` 探测 upstream**：连 upstream compositor socket，收 wl_output.mode（物理分辨率，-geometry 用）+ zxdg_output_v1.logical_size（逻辑分辨率，算 DPI = round(96 * 物理宽 / 逻辑宽)）。探测失败 fallback 640x480/96（与 Xwayland 缺省一致，行为不回退）。

**验证**（x11_bridge_smoke 阶段 2.5 + x_query_screen_info）：bridge 屏幕 Setup 响应 root = 2560x1600 px、mm=542x339 → DPI = 2560*25.4/542 = 120.0；capture 读回 2560x1600（原 640x480）；X11 注入链路通；五 smoke + lib 单测全绿。

**远期**：rootless -wm client 方案解坑后回归 rootless（per-window surface，窗口语义更自然），届时 -geometry/-dpi 可随 rootless 语义调整。

### 8.11 X11 relay 方案调研（主人想法，2026-12-11，原型验证）

**主人想法**：automate **不启动 Xwayland**，只转发 X11 协议到外部 Xwayland——最开始不启动 wayland/xwayland，先接收程序指令；程序宣称自己是 X11 程序（连 automate 监听的 X socket）时转发 X11 协议到外部 Xwayland；宣称是 Wayland 程序时转发 Wayland 协议。

**Wayland 路现状（天然满足延迟）**：现有 proxy 路已是「程序连入 proxy seat 时才连 upstream KWin」（conn.rs 的 upstream_stream 在 AppConn 建立时创建），ProxySeat::start 只检查 upstream socket 存在不立即连接——延迟启动天然成立，无需改。

**X11 路原型**（`tools/x11_relay/`，原 `src/bin/x11_relay.rs`，2026-12-11；主人问题 2「workspace 与 bin 分开」迁到独立 crate）：
- 监听 abstract X socket（`@/tmp/.X11-unix/X<N>`；Rust std 的 UnixListener::bind 拒绝 interior null byte 不支持 abstract，用 libc 直接 bind + `from_raw_fd` 包装）；
- 程序经 `DISPLAY=:N` 连入（Xlib 文件 socket 不存在时 fallback abstract socket，实测 KWin Xwayland 用 abstract `@/tmp/.X11-unix/X0` 且沙箱可连）；
- 握手 MITM：消费程序的 Xconnect 请求（不转发），relay 自己构造带 cookie 的 Xconnect 连上游 Xwayland，把上游 ConnectionSetup 响应转回程序；之后 A<->B 字节透明代理（X11 协议主体纯转发）；
- 验证结果：**转发机制工作**（程序连接被 relay 消费、上游响应可达可解析）；但 KWin Xwayland 带 `-auth` 认证，拒绝 relay 的授权字段（上游 reason = "Authorization required, but no authorization protocol specified"）——授权字段格式 / cookie 来源待调试（XAUTHORITY 文件格式非标准，常规解析对不上 display/name/data 字段边界）；**窗口显示截图验证被认证阻塞，未做成**。

**结论**：
- 架构方向**可行**：转发机制验证通过；Wayland 路天然延迟；X11 路握手 MITM 框架已实现（消费程序 Xconnect + 发带 cookie Xconnect + 转 ConnectionSetup + 字节透明代理）。
- 收益：避开 rootless/rootful 的 WM/redirect/geometry 坑（KWin Xwayland 自带 WM、正常屏幕尺寸/DPI）；延迟启动省开销；「程序连哪个 socket」即「宣称类型」，判定自然可靠（WAYLAND_DISPLAY vs DISPLAY 环境变量决定）。
- 代价 / 风险：
  1. X11 路 MITM 能力（注入/录制/capture）在纯字节转发下**不保留**——relay 不解析 X 协议主体，需另设计（如 relay 做最小 X 协议解析 MITM，或保留独立注入通道）；
  2. 转发到**有认证** Xwayland（KWin 的）需认证握手处理：授权字段格式调试 + cookie 来源（XAUTHORITY 解析非标准格式难题）；
  3. 「automate 不启动 xwayland」要求 Xwayland **外部提供**：无认证 Xwayland 需主人/系统启动；KWin Xwayland 有认证（拒绝 relay 授权字段）。
- 建议：X11 路 relay 方案若要落地，先解决认证（无认证 Xwayland 外部提供 / 或调试授权字段格式 + 正确读 cookie）；否则保留现有 bridge Xwayland rootful 方案（已验证可用，见 8.10）作为 X11 路。Wayland 路现状已满足延迟转发，无需改。

**认证调试发现（2026-12-11 续）**：
- 程序（Xlib）无 cookie 连 relay 时 Xconnect 授权字段全 0（name_len/data_len/auth_name_len/auth_data_len = 0，relay 调试打印确认）；
- KWin Xwayland 拒绝 relay 带 cookie 的 Xconnect，reason = "Authorization required, but no authorization protocol specified"（上游响应可解析）——relay 授权字段格式未被上游识别，待调试；
- XAUTHORITY（<runtime>/xauth_*）格式**非标准**：常规 Xauthority 解析（family/addr-len/address/display/name-len/name/data-len/data 大端）对不上字段边界（display 字段值异常、条目长度不规则），cookie 值肉眼可从 hex 读出（MIT-MAGIC-COOKIE-1 后 16 字节，重复 4 次）但用它连上游仍被拒；「直接读取 XAUTHORITY 利用相同 Xwayland」路线待格式破解或主人提供 cookie。

**X 协议解析（主人指令 2026-12-11：解析系统到程序方向为主，程序到系统方向只需要截图）**：
- `tools/x11_relay/src/x11_proto.rs`：X core 协议头解析器——请求头（opcode+data+length units）/ 响应头（type=0+sequence+length units）/ 事件（总长 32）/ 错误（总长 32）/ GetImage 请求 opcode 73（x11rb-protocol xproto::GET_IMAGE_REQUEST）/ GetImage 响应像素段（头 16 bytes 后）；6 个单元测试全过。
- relay 代理循环集成（`tools/x11_relay/src/main.rs`）：程序→上游方向按请求头 length 算整块转发 + 识别 GetImage（opcode 73）记录 capture（width/height 从请求解析）；上游→程序方向按 type（0=Reply/1=Event/2=Error）算整块转发 + capture armed 时收集 GetImage 响应像素存 PPM（depth 32 RGBA→RGB；非 32 存 raw + 警告）。
- 验证限制：认证阻塞（上游拒绝 relay 授权字段）导致 capture 端到端验证未做成；解析器单元测试全过，集成代码编译过。认证解决后可直接验证截图。

**认证格式研究结论（2026-12-11 续，源码 + 五轮实验穷举）**：
- 源码确认（xserver os/connection.c xConnClientPrefix 注释 + os/auth.c）：server 解析 Xconnect 前缀 = byteOrder(1)+pad(1)+majorVersion(CARD16)+minorVersion(CARD16)+nbytesAuthProto(CARD16)+nbytesAuthString(CARD16) = 10 bytes（无 name-length/data-length 字段）；CheckAuthorization 匹配 protocols[0] = name_length 18 + "MIT-MAGIC-COOKIE-1"（不含 \0）。
- 五轮实验穷举（reason 链）：12 bytes 标准格式 → name-length 误读为 nbytesAuthProto=0 → "no authorization protocol"；加 hostname → minor 误读 ≠0 → "Protocol version mismatch"；10 bytes 前缀+units → "not supported"；10 bytes+bytes 单位 → 阻塞（server 读 units×4 字节等不够）；units=18/16 填 72/64 字节 → 不阻塞但仍 "not supported"（server 传 name_length = units×4 = 72 ≠ 18）。
- 未解：Xlib 客户端实际怎么构造让 name_length=18 匹配（Xtrans/libX11 源码 gitlab/github 均需认证拿不到；strace 被 Yama 挡）。**需要 Xtrans/Xlib 源码或抓包 Xlib 实际 Xconnect 字节**才能精确定位 relay 授权字段格式。
- 结论：relay 认证 MITM 框架已实现（握手消费 + 上游连接 + ConnectionSetup 转发 + 字节透明代理），授权字段格式待上述源码/抓包解决。

### 8.12 Wayland 原生程序验证 + PROTON Wayland 调查（2026-12-11，主人指令）

**Wayland 原生 gears 验证**：
- `es2gears_wayland` **直连 KWin（wayland-1）渲染成功**（截图三齿轮窗口显示，EGL/wgpu 软件路径可用，无需 /dev/dri）✅
- 经 automate 包装（bwrap 沙箱 + proxy seat）**失败**：`EGLUT: failed to initialize native display` + ConnectionClosed。根因假设 = DSH 沙箱嵌套限制：automate launcher 的 bwrap `--dev-bind / /` 不递归绑定 <test>（DSH 沙箱的独立 mount）→ bwrap 里 proxy socket（<test>/xdg-runtime/automate-seat-*）不可达 → EGL 初始化失败。**主人环境（<test> 是普通目录，bwrap 可达）需重测验证 automate Wayland 路对真实 Wayland 程序的支持**。
- 同环境限制下 seat_smoke（test-client 经 automate）也失败（ConnectionClosed/NoCompositor），无法在沙箱内区分「bwrap 嵌套限制」vs「proxy 转发 bug」。

**PROTON_ENABLE_WAYLAND=1 调查方向**（主人怀疑 automate Wayland 路支持有问题）：
- proxy Wayland 路 = server backend 跑自己 registry + 双向透明转发 + 对象簿记（SObj/CObj + globals 映射）；xdg configure/toplevel/surface 透明转发不特殊处理；dmabuf create_params 簿记 + feedback 事件透明转发（前会话 agent-11 审查无 bug）。
- 前会话症状（PROTON_ENABLE_WAYLAND=1）：黑屏 2048x1280 + 连接 ~10s 死（forward loop exit dead round 6/15/86）+ proton stderr 无日志；移除注入走 X11/bridge 已验证成功（主人重测成功）= 实用解法已落地。
- 假设方向：① proton Wayland 路对 proxy 转发的请求序列敏感（dmabuf feedback tranche / xdg configure 时序）② 连接死根因待定位（strace 被 Yama 挡）③ 也可能 proton Wayland 路本身实验性问题（前会话结论）。
- 调查限制：当前沙箱无法跑 proton/PvZ（无 GPU + 无 Steam 环境），深度定位需主人环境 + `AUTOMATE_PROXY_DEBUG=1` 日志（需 --features debug 构建）。

**关键发现（2026-12-11 续，主人截图 bwrap 验证 + proxy seat 直连实验）**：
- 主人宿主验证：`gaming es2gears_wayland`（bwrap 包装）**运行正常**（三齿轮窗口）= bwrap 不破坏 Wayland 程序，排除 bwrap 挂载假设。
- 本喵 DSH 沙箱绕过 bwrap 直连 proxy seat（`proxy_seat_smoke` 起 seat + es2gears_wayland 连入）：**EGLUT 失败**（failed to initialize EGL display）= **proxy 转发对真实 EGL 应用有问题**（非 bwrap 环境限制），主人怀疑方向确认。
- proxy debug（AUTOMATE_PROXY_DEBUG=1）[req] 序列：es2gears EGL 初始化发 `zwp_linux_dmabuf_v1 op=2/op=0` + `zwp_linux_dmabuf_feedback_v1 op=0` + `wp_presentation op=0` 多轮重复（14 条）后 `forward loop exit: dead (round 28)`。
- 假设方向（待深度定位）：① dmabuf feedback 事件转发（tranche 数组 / fd 传递）对 EGL 应用有 bug（es2gears 期望 feedback tranche 但 proxy 转发错/缺）② dmabuf create_params（op=2）簿记/转发错 ③ wp_presentation op=0 转发错 ④ 连接死（round 28）因果待定位（es2gears 先退出 vs proxy 先死）。
- 深度定位需：EGL wayland 初始化序列分析 + dmabuf 协议 op 语义（wayland-protocols zwp_linux_dmabuf_v1/feedback_v1 请求 op 表）+ proxy conn.rs 转发代码审查；test-client（自定义 Wayland 客户端）经 proxy 正常（前会话 seat_smoke 全绿）= bug 在 EGL/dmabuf 特有路径而非通用转发。

**fd 保活修复（2026-12-11，conn.rs）**：wayland-backend 的 send_event/send_request 入队延迟发送（dispatch 时才 SCM_RIGHTS 发送 RawFd），proxy 转发 fd 用 `as_raw_fd()` 不 dup 导致原 OwnedFd 在转发函数返回后 drop 关 fd、dispatch 发送失效 fd。修复：conn.rs 加 `fd_keepalive: Mutex<Vec<OwnedFd>>` 簿记 + `dup_keepalive()` helper，三处 fd 转发（server 面请求 + 两处事件转发）改 dup + 簿记保活。**修复正确但 EGLUT 根因仍在**（修复后 es2gears 仍 EGLUT 失败）。

**EGLUT 根因进展（2026-12-11 续）**：proxy debug [ev] 序列显示 feedback 事件 op 码与 wayland-protocols xml 事件表**对不上**（xml：op0=format/op1=modifier/op2=created/op3=failed/op4=done/op5=format_table/op6=main_device/op7-10=tranche_*；日志 op1 带 fd + u18032、op2 arr8、op4 arr8、op5 arr236、op6 u0、op3 done 语义错位）。es2gears 的 [req] 模式 = 反复 `get_default_feedback(op2 new_id)` → `feedback op0`（destroy/重试）多轮后放弃 = EGL dmabuf 初始化读 feedback 事件失败重试。根因假设：proxy 对 feedback 事件（带 fd 的 tranche/format 数组）的转发语义错（op 码/数组/fd 映射），待对照 xml arg 表 + wayland-backend 接口定义深挖。

**根因假设链补充（2026-12-11 续 2）**：conn.rs:902 proxy advertise global 版本 = `min(KWin_adv, iface_ver)`，bind 协商版本 = advertised。Wayland 版本裁剪语义下被跳过的事件（since > 协商版本）字节流里**不出现**（不占位），proxy 按 0.32 全序解析 KWin 字节流时把后续事件字节错位解析成前序事件 → opcode/args 错 → 转发给 es2gears 错 → 重试失败。验证方向：打印 proxy advertise/bind 协商版本 vs KWin advertise 版本；修复方向：版本协商对齐（advertise 版本 = bind 协商版本）或者 feedback 等复杂事件字节透明转发。

**验证非确定性观察（2026-12-11 续 3）**：es2gears_wayland 连 proxy seat 行为**非确定性**——一次跑（proxy_seat_fix.log）es2gears 走到 bind wl_shm 阶段（proxy 转发 wl_shm format/wp_presentation 事件后 forward loop dead round 47）；多次跑（dbg2/3/4）es2gears 在 bind global **之前**就 EGLUT 失败（proxy 0 条转发消息）。EGLUT: failed to initialize EGL display 发生在 EGL wayland 平台初始化（eglGetPlatformDisplay/eglInitialize 阶段，bind global 前），与 proxy 转发语义无关的可能性存在；但 fix.log 那次 es2gears 走得更远说明 proxy 转发对部分路径工作。深度定位需要稳定验证环境（es2gears 非确定性 + test-client 编译依赖失败）或者主人环境复现 + `AUTOMATE_PROXY_DEBUG=1` 日志对照。

**宿主复现根因定位（2026-12-11 续 4，主人跑 repro_wayland.sh 5 轮）**：
- 宿主环境 es2gears_wayland 经 proxy seat **5 轮全部段错误**（SIGSEGV 核心已转储，非沙箱的 EGLUT）+ proxy 转发消息数恒 136 + 任务栏窗口图标一闪（es2gears 创建窗口后崩）。
- **gdb core dump 崩栈**：`libdecor_frame_commit`（libdecor-0.so.0）← libffi 回调 ← libwayland-client `wl_display_dispatch_queue_pending` ← libdecor-gtk 插件 = es2gears 经 libdecor（xdg-decoration/装饰协议）处理窗口装饰时解析 proxy 转发的事件错 → 段错误。
- **op 码错位实锤**：崩溃点日志 `xdg_toplevel op=2 args=[i2048,i1208]`——xdg_toplevel 事件只有 op0=configure / op1=configure_bounds，op=2 不存在 = proxy 转发的事件 op 码和 xdg-shell xml 事件序错位；feedback 事件 op 码同样与 linux-dmabuf xml 表错位（op2/op4 带数组 vs xml 无 args）。
- 根因 = proxy 转发的事件 op 码/序与 es2gears/libdecor 解析序不一致（版本协商/序错位假设强化：proxy bind upstream 版本链 object_info.version vs es2gears bind 版本，或 wayland-protocols 0.32 接口定义与 KWin 6.8.3 内嵌序不一致）。
- 修复方向（待决策）：① 升级 wayland-protocols 依赖到与 KWin 6.8.3 匹配版本 ② xdg-shell/dmabuf 等复杂接口版本协商对齐（proxy bind 版本 = app bind 版本全链一致）③ 复杂接口字节透明转发（难，需对象映射）。
- 对照：es2gears_wayland **直连 KWin 不崩**（libdecor 正常三齿轮渲染）= proxy 转发是唯一差异变量。

### 8.13 自写 wayland 支持重写（主人裁定 2026-12-11，进行中）

**根因结论（es2gears 经 proxy 段错误，已实锤）**：
- 旧实现用 wayland-backend 内置 `wl_display.sync` → 立即应答 `done(0)`，破坏 roundtrip 时序承诺（协议规定 done 发出时 client 之前的请求已处理完 + 相关事件已发送）。
- es2gears/libdecor 强依赖该承诺：initial commit 后 sync 等 configure，收到假 `done(0)` 时 KWin 还没处理 commit、configure 事件没到 → libdecor frame 状态机错乱 → `libdecor_frame_commit` 调到垃圾指针（rip=0x20）→ SIGSEGV。
- **证据链**（链式对照实验，es2gears → wl-proxy → automate → KWin）：① 直连 KWin 不崩；② 经旧 proxy 崩（WAYLAND_DEBUG 见 `done(0)`）；③ 经 wl-proxy（转发 sync 真实 roundtrip）不崩（done 带真实 serial）；④ 经 wl-proxy + 手动改本地应答 `done(0)`（`WL_LOCAL_SYNC=1` 开关）崩——**唯一变量 = sync 是否真实 roundtrip**。
- 旧假设（8.12「wayland-protocols 0.32 与 KWin 6.8.3 版本事件序错位」）**排除**：`xdg_toplevel op=2` 是 xdg-shell v7 的 configure_bounds（合法事件），KWin/libdecor/proxy 三方都用 v7 表，op 码一致；dmabuf feedback 序列（format_table+tranche+done）也正常。真因是 sync 时序，非 op 码错位。

**主人决策**：参考 wl_proxy 架构**自写整个 wayland 支持**（不引入 wl-proxy crate / 不 patch wayland-backend），理由：防日后上游供应链攻击 + 尽可能少第三方依赖。约束：xml 读宿主机（`/usr/share/wayland/wayland.xml` + `/usr/share/wayland-protocols/**/*.xml`）、自写生成器、接口升级重新编译即同步、删不再需要的 crate（wayland-client/backend/protocols）、smallvec 换 Vec/VecDeque。

**架构（自写模块，automate/src/proxy/）**：
- `build.rs`：自写 xml 解析器（零第三方），从宿主机 xml 生成接口定义表（OUT_DIR/wayland_interfaces.rs，177 接口）。
- `interface.rs`：include! 生成表 + 查找（by_name/request_def/event_def/arg_child）。ArgType 带 child（`Object(&str)`/`NewId(&str)`）。
- `wire.rs`：消息编解码（8 字节头 sender_id(u32)+opcode(u16)+length(u16)；length=含头总长、不含 fd；**fd 不占 wire 字节**经 SCM_RIGHTS 按序传递）+ recv_raw/send_raw（SCM_RIGHTS）+ parse_message/write_message。
- `object.rs`：对象模型（ObjectTable：server/upstream 对象表 + protocol_id 双向映射 s2u/u2s + id 分配）+ Role 标签（role_for_interface）。
- `bookkeeping.rs`：capture/注入簿记结构（ShmPool/DmaBufPlane/DmaBufParams/BufferKind/ShmFrame/DmaBufFrame/AttachedFrame/SurfaceState/Action + dup_fd/retain_frame，从旧 conn.rs 迁移）。
- `conn.rs`：核心转发（Conn 结构 + setup 双 socket + upstream registry 握手 + 转发循环 poll 双 fd + 请求转发 app→KWin + 事件转发 KWin→app + **sync 拦截** + global 广播 + bind + 簿记 track_request/track_created/emit_taps + AppConn 对外句柄）。旧 conn.rs 备份 `/tmp/conn_old.rs.bak`。
- 周边（**待迁移**）：`input.rs`（注入执行 + keycode）、`interfaces.rs`（InterfacePolicy）、`probe.rs`（transport 观测）、`capture.rs`（读回）、`types.rs`（保留）、`mod.rs`（ProxySeat/accept loop 接入）。

**sync 拦截机制（根因修复，conn.rs `forward_display_request` opcode 0）**：
- app 发 `wl_display.sync(new_id callback)` → proxy **不本地应答**，而是：登记 app callback 对象 + KWin 面分配 callback id + 建对象 + link 映射 + 转发 sync 到 KWin（upstream_display id=1）。
- KWin 真实处理完回 `wl_callback.done(serial)` → 事件转发（forward_kwin_event）经 u2s 映射回 app callback id + 转发给 app（callback.done 后 unlink_server 销毁孪生对象）。
- app 收到真实 `done(serial)` = 真实 roundtrip（wl-proxy 式）。

**关键设计点**：
- new_id 语义：client 分配。app 请求 new_id（app 分配 server 面 id）→ proxy 转发 KWin 时分配 KWin 面 id + link；KWin 事件 new_id（KWin 分配）→ proxy 转发 app 时分配 server 面 id + link。
- global 广播：upstream registry 握手收 KWin globals（record_upstream_global 裁剪版本 min(kwin, iface) + 分配 app 面 name）；app get_registry 时 broadcast_globals；运行期新 global 补广播（broadcast_one_global）、global_remove 转发（remove_one_global）。
- fd 处理：转发时 dup fd（bookkeeping::dup_fd）+ SCM_RIGHTS 发送；capture 簿记 dup 保留（app 销毁 buffer 后仍可读）。
- 对象 id：u32 protocol_id（NULL_ID=0）；ObjectTable 管理分配/映射/销毁。
- socket 生命周期：conn 只持 raw fd；UnixStream 本体由 AppConn 移入转发线程闭包持有，线程退出 drop 关 fd。

**已完成（2026-12-11 全部落地）**：build.rs 生成器（177 接口 + wl_registry.bind wire 修正）/ interface.rs / wire.rs / object.rs / bookkeeping.rs / conn.rs（核心转发 + sync 拦截 + AppConn）/ input.rs 迁移 / interfaces.rs 去 wayland / probe.rs 自写迁移 / capture.rs 适配 / mod.rs 接入。**编译零错误零警告 + cargo test 27 个全过（lib 21 + x11_relay 6）**。

**es2gears 验收通过（2026-12-11）**：经新 proxy 5 轮稳定（EGLUT 错误=0 / Broken pipe=0 / 转发消息数恒定 424 / 截图三齿轮 + libdecor 装饰正常）。sync 拦截实锤生效：`wl_callback.done` 带真实 serial（如 435821）而非旧实现的假 `done(0)`。验收环境：DSH 沙箱 <runtime> 只读 + 无 /dev/dri，用可写 XDG_RUNTIME_DIR（<test>/.dri_round_*）+ symlink wayland-1 跑通（es2gears 软件渲染可行）；主人环境可直接 `bash <test>/repro_wayland.sh` 复验。

**验收期修复（es2gears 跑通过程中新发现并修复的 9 个坑，详见 PITFALLS.md「自写 wayland 重写」）**：
1. **Mutex 重入死锁**：run_forward_loop 的 pollfds 数组字面量里两次 `conn.lock().unwrap()`，MutexGuard 临时值生命周期延长到整个数组表达式结束 → 第二次 lock 同线程重入死锁（转发线程卡 futex，es2gears 收不到任何响应）。修复：一次 lock 取出双 fd 再构造数组。
2. **display 对象未登记**：app/KWin 两侧 display 对象（wayland 约定 id=1）没登记进对象表 → app 第一条消息（get_registry，sender=display）被 drain 当「未知对象」整条跳过 → proxy 不广播 globals、es2gears 卡死。修复：setup 时两侧 `add_server/add_upstream(1, wl_display, 1)`。
3. **client id 分配起点撞 display**：ObjectTable 的 next_server_id/next_upstream_id 从 1 起，proxy 给 KWin 分配 registry id=1 撞 display 约定 id → KWin 报 invalid arguments（error 消息被 handshake 解析当 registry 事件 → malformed）。修复：分配起点改 2。
4. **wl_registry.bind wire 格式**：宿主机 wayland.xml 1.26 的 bind 定义只列 2 args（name/id），但 wire 实际是 4 args（name/interface/version/new_id，wayland-scanner 1.26 生成的 marshal 同行为）→ 生成表按 2 args 解析 client 的 bind 消息错位（把 interface 字符串长度当 new_id）→ es2gears bind 错乱卡 sync 循环。修复：build.rs `fix_registry_bind_wire` 强制 4 args。
5. **wl_fixes.destroy_registry 拦截**：proxy 侧 registry 对象无 KWin 孪生（get_registry 由 proxy 自己应答），es2gears/mesa EGL 清理时发 destroy_registry(registry) → Object 映射为 NULL → 转发 destroy_registry(NULL) 让 KWin 断连（Broken pipe）。修复：proxy 侧消化（忽略不转发，清理语义无功能影响）。
6. **wl_display.delete_id/error 的 object_id 显式映射**：这两个事件的 object_id 是 Uint 参数（KWin 侧 id），通用 object 映射只覆盖 Object/NewId 变体、不覆盖 Uint → 原样转发 KWin 侧 id → client 收到后误销毁自己同名 id 的对象（buffer/callback）→ **es2gears 渲染卡在第 3 帧（画面卡死，消息数恒定 424）**。修复：forward_kwin_event 对 wl_display op=0/1 显式把 args[0] 映射成 server 侧 id。
7. **display id 双向映射（link(1,1)）**：KWin 的 wl_display 事件（delete_id/error）sender=1（display 约定 id），但 to_server(1) 无映射得 0 → client 收到 sender=0 被 libwayland 当 unknown 对象 discarded（delete_id 全丢 → client id 回收状态错乱）。修复：setup 时 `objects.link(1, 1)`（server display ↔ KWin display，两侧约定一致）。
8. **delete_id(0) 跳过**：wl_fixes.destroy_registry 拦截后 KWin 仍会发 delete_id(kwin_cb)（KWin 自删 callback），但 proxy 在 done 后已 unlink_server 清了映射 → to_server=0 → 转发 delete_id(0) → libwayland 报 `received delete_id for unknown id (0)`（无「全局 delete_id」语义）。修复：delete_id 映射为 NULL 时跳过整条事件（error 的 object_id=0 是合法全局错误，保留）。
9. **sendmsg 短写丢消息体**：`send_with_fds` 只检查 `n < 0` 没处理短写——proxy 的 app_fd 非阻塞、对端不读时 sendmsg 可能只发部分字节（strace 实锤：es2gears 收到 8 字节的 wl_callback.done 头、serial body 丢失 → libwayland 静默丢弃 → frame done 丢失）。修复：wire.rs 循环重发剩余字节（fd 控制消息 SCM_RIGHTS 只在第一次发送，不可重复）。

**画面卡死排查（主人反馈第 3 轮截图画面卡死）**：es2gears 消息数恒定 424（直连 17878）= 渲染卡在第 3 帧。用 `WAYLAND_DEBUG=1` 跑 es2gears 经 proxy 看 client 自身视角：大量 `discarded [unknown]#0.[event 1]`（sender=0 消息被丢）→ 定位到 delete_id 的 sender/object_id 映射缺失（坑 6/7）。修复后 discarded=0，但**动画流畅仍不稳定**（见下方聚焦/节流卡点）。**注：渲染期 wl_callback.done 的 serial 是 5 亿级大数，KWin 直连时同样如此（KWin 内部计数器），非污染**。

**聚焦/节流卡点（2026-12-11 主人裁定记 TODO，优先级 rec-gui 之后、x11 之前）**：delete_id/短写修复后 es2gears 动画流畅仍不稳定（消息数 424=卡住 / 2万+=流畅）。**根因链**：es2gears 动画依赖 frame callback → KWin 对未聚焦窗口节流 frame callback → **KWin 直连时稳定激活 es2gears 窗口（keyboard.enter 启动后 0.42 秒到达，5 次全中），经 proxy 时不稳定激活**（有时 0.21 秒到达、有时 5 秒都不到）→ 未聚焦 → 节流 → 动画卡住。主人实验：ctrl+enter（输入活动）动画恢复，停止输入又卡。**已排除**：xdg 流程完整（configure/ack_configure/set_window_geometry/commit 都正常转发）、input_gate 默认打开。**待解**：KWin 为什么经 proxy 不稳定激活窗口（focus stealing prevention / 窗口映射时序 / client pid 识别都解释不通）。**候选方案**：A. plasma 协议 `org_kde_plasma_window.set_state(active)` 主动激活（改透明语义，get_window deprecated）；B. 深挖 KWin 根源；C. 调整验收标准。详见 TODO.md 条目 2.5。

**验证方法**：
- `bash <test>/repro_wayland.sh`（5 轮 es2gears 经 proxy_seat_smoke + 截图；成功=无 EGLUT 错误+截图三齿轮）。注意：DSH 沙箱 <runtime> 只读时脚本建不了 seat socket，需可写 XDG_RUNTIME_DIR + symlink wayland-1（本次验收即此法，5 轮全过）。
- es2gears `WAYLAND_DEBUG=1` 对比直连 vs 经 proxy 的事件流（看 done serial 真/假）。
- `cargo test`（wire/object/interface/probe/input 单元测试 + record_smoke）。
- `CARGO_HOME=<test>/.cargo-home`（<fakehome>/.cargo 只读，已复制缓存）。
- 环境：KWin 6.8.3（WAYLAND_DISPLAY=wayland-1）+ /dev/dri 可用 + XDG_RUNTIME_DIR=<runtime> 可写 + libdecor 0.2.5（xdg-shell v7）。

---

### 8.14 关闭 x11 走纯 wayland 路 + PROTON_ENABLE_WAYLAND（主人裁定 2026-12-11）

**背景**：主人反馈 automate 打开 es2gears 时会多一个全屏黑屏（之前没有）。排查定位：黑屏 = Xwayland bridge 的 root window surface（rootful + `-fullscreen` 模式，f330e3c 加回 -fullscreen 引入）；双路全开「启动即建」bridge 所以纯 wayland 应用也触发。同时发现**录制 tap 和注入只支持 wayland 路**——第二次启动 PvZ 跑在 Xwayland（transport=X11）时录制/注入全落空（type 命令游戏没反应、recording.json 空）。

**主人裁定**：x11 是远期目标，先关掉走纯 wayland 路。

**改动**（commit 7b4ba8f + 8167f3d）：
1. **Cargo.toml**：`default = ["x11"]` → `default = []`（x11 默认关，需要时 `--features x11` 显式开启）。
2. **PROTON_ENABLE_WAYLAND=1 注入**（env.rs GAMING_DEFAULTS）：让 proton/wine 走 wayland 路（不依赖 Xwayland bridge）。1667166（12-10）曾移除——当时是旧架构（wayland-backend）proton wayland 路对 PvZ 崩溃；自写重写后新架构重新启用。**需主人环境实测**确认新架构下 proton wayland 路稳定。
3. **dead code 清理**：关 x11 后 detect.rs/seat.rs 的 import/常量加 `cfg(feature = "x11")` gate，bridge/recheck_delay 字段加 `allow(dead_code)`——0 warning。
4. **observe_transport_threaded 的 not(x11) 分支修复**：原来立即返回 Unknown 不等待应用连接，导致 launch 的 after 快照为空、bind_app_conn 拿不到直连 → ConnectionClosed → launch 失败（es2gears wayland-only 起不来）。改为轮询等待 connected_apps 出现新连接（相对 baseline 快照）即 Wayland 命中，超时 10s 返回 Unknown。

**沙箱验证**：wayland-only es2gears 正常启动到 control plane ready（observe 等待到新连接 → Wayland → app bound → ready）；不启动 Xwayland bridge（无黑屏）；cargo test --lib 21 全过；0 warning。

**遗留**：proton wayland 路稳定性需主人环境实测（PvZ/wine 游戏）；录制 tap/注入的 X11 路支持是远期目标（跟 rootless 一起）。

---

### 8.15 es2gears EGLUT 失败根因修复：server 事件 new_id 透传（2026-12-11，对比 wl-proxy）

**现象**：es2gears_wayland 经 automate 的自写 proxy 报 `EGLUT: failed to create surface` 退出；直连 KWin / 经 wl-proxy 0.1.5 都正常渲染。

**根因定位**（子代理对比 wl-proxy 0.1.5 + strace + WAYLAND_DEBUG 证据链）：automate 的 `forward_kwin_event` NewId 分支把 KWin 分配的 server 侧 new_id（高位 `0xff000000+`）用 `alloc_server_id` **替换**成自己分配的 id（`0x8000_0000` 起）。es2gears 的 libwayland 对替换后的「中间值」语义混乱（既非 client 分配的低位、也非 KWin 分配的高位），mesa 的 dmabuf buffer 状态机错乱 → `eglCreateWindowSurface` 收到 created 事件仍判 EGLUT 失败（strace 实锤：es2gears `recvmsg` 收到 12 字节 created 后仍写 "EGLUT: failed to create surface"）。

**wl-proxy 的做法**（object.rs `set_server_id` / `set_client_id`）：server id >= `MIN_SERVER_ID=0xff000000`、client id < `0xff000000`，两个 id 空间天然分离；KWin 事件的 new_id **直接透传**给 client，不重新分配。

**修复**：
- `conn.rs` `forward_kwin_event` NewId 分支：KWin 的 server id（>= `MIN_SERVER_ID`）直接透传给 app（恒等映射 `link(id, id)`），不 `alloc_server_id` 替换。
- `mod.rs` 新增 `MIN_SERVER_ID = 0xff000000` 常量（对齐 wl-proxy）。
- `object.rs` `next_server_id` 起点对齐 `0xff000000`（`alloc_server_id` 仅作回退）。

**验证**：es2gears 经 automate 渲染成功（spectacle 截图确认 KWin 桌面三齿轮窗口显示，1431 帧 / 286 FPS，EGLUT=0 连跑 3 次）；cargo test --lib 21 全过；0 warning。

**中途误判记录**：曾怀疑 id 空间冲突（server id 从 2 起撞 client 的 sync callback#3）/ wl_display op 码错位 / dmabuf feedback op 码错位——均排除（wayland.xml 1.26 的 wl_display 无 destroy、feedback op 码与 stable xml 匹配）。真正根因是 new_id 替换破坏 id 语义。

### 8.16 分辨率自动连接规则 + capture 多连接截图命令（主人裁定 2026-12-12）

**根因**（PvZ 实测，automate-stderr.log）：bind_app_conn 取 `after.first()` 绑错连接——wine/Proton 启动目标游戏建立多条 wayland 连接，先建立的短生命周期辅助连接（zenity 修复工具对话框）可能已死（forward loop exit: dead），长生命周期主游戏连接后建立。阶段 A（0bcb825）的辅助工具黑名单（AUXILIARY_APP_IDS + select_primary_app）被主人否决（zenity 等辅助工具无法穷举）。

**主人裁定方案**：
- **分辨率自动连接规则**：on_new_connection 回调（每开新 fd）spawn 延迟 5 秒线程，比较新连接分辨率（area）与当前绑定连接，大于则更新绑定到分辨率最大的连接。**不轮询**（capture 命令兜底）。失效条件：capture_select 手工选定 / 注入成功（连接活着 = 绑定有效）后置 `auto_rule_disabled`，自动规则跳过。
- **capture 命令**（新增，多连接）：`capture_10 [path]` 截分辨率最大的 10 个连接；`capture_all [path]` 截全部；`capture_select <pid>.<fd>` 手工选定绑定 + 清理运行文件夹 `$pid.*.png` + `$pid.*.err` + 失效标志。截图保存 `$pid.$fd.png`（pid = SO_PEERCRED 真身，fd = app_fd）到运行文件夹（缺省 <fakehome>/automate/）。
- **pooling 压缩**（average pooling）：截图分辨率大于屏幕分辨率（ProbeInfo phys_width/phys_height，probe.rs 探测）时，m*n 像素块平均（m/n = 各方向 ceil(截图/屏幕)，向上取整；不是 sample pooling——会失真）。无法 pooling（块大小 <= 1，截图 <= 屏幕）写 `$pid.$fd.err`（记录截图分辨率）不生成 png；probe 不可用（screen_size = None）跳过 pooling 判断直接保存原图。
- **PNG 编码**：引入 png crate（0.18，最小依赖，RGB 行主序编码）。
- **bind_app_conn 改造**：移除黑名单（AUXILIARY_APP_IDS / is_auxiliary_app_id / select_primary_app），初始绑定 `after.first()`（xdg_app_id 记录保留作元信息），分辨率自动规则后续更新绑定。

**实现要点**：
- `AppConn::resolution()`（surfaces attached buffer 最大 area，primary_frame 同款选面逻辑）+ `AppConn::app_fd()`（截图文件名/定位用）。
- `ProxySeat` 加 `Clone`（Inner 全 Arc 共享）+ `screen_size` 字段（AutomateSeat::new 探测写入，capture 命令读取）。
- `AppInner.conn` 改 `Mutex<Arc<AppConn>>`（自动规则/ capture_select 替换绑定）+ `auto_rule_disabled: AtomicBool` + `proxy` 句柄；`ControlledApp` 注入/capture 成功后置失效标志（click/press_key/type_text/scroll/capture + apply_injection）。
- `automate/src/control/capture.rs`：排序（select_top_connections）/ 块大小（pooling_block_size）/ average pooling / save_png / save_err / cleanup_captures（纯函数 + 单元测试）。
- 屏幕分辨率探测统一（x11 + wayland-only 都探测；失败 fallback：x11 bridge 640x480/96，pooling 跳过判断）。

**附带修复（既有 bug，自写 wire 层重写 4e3e33b 引入）**：
- `probe.rs` `get_xdg_output` 请求 **opcode 0→1**（生成表 zxdg_output_manager_v1：destroy=0 / get_xdg_output=1；曾误写 0 = destroy，KWin 销毁 manager）+ **参数顺序 [NewId, Object]**（xml 声明 id 在前 output 在后；曾按 get_output 习惯发 [Object, NewId]，KWin 报 invalid arguments）。两个错误叠加导致 probe 一直收不到 zxdg_output.logical_size → probe 一直失败（bridge geometry 一直 fallback 640x480 + pooling 判断不可用）。修复后实测 probe 成功（2560x1600 @ 120dpi）。
- `control/mod.rs` handle_client 多行响应合并单次 write（减少 TCP 分包窗口）。
- `control_smoke.rs` send/send_all 带 50ms 读超时续读残留行（ee46c2c 的 push_and_run 动作命令 2 行响应：ok + 执行结果；长连接下只读 1 行残留串台，实测 cr 100 100 读到上条 click 的响应 panic）+ capture 命令验证段。

**验证**：control_smoke 全链路（launch/注入/DSL/rec/play/capture）3 连跑全过；cargo build --release --features debug 0 warning；cargo test --lib 81 全过（新增 capture/pooling/should_rebind 等 12 个测试）；cargo check --features debug,x11 通过。

---

## 9. 待确认项（实施中落实）

1. **X socket 发现机制选 A 还是 B**（8.8）：方案 A（/tmp/.X11-unix 约定路径，最简）vs 方案 B（fakehome + symlink，主人原意）。实测两者沙箱内都可达，待主人定。
2. **SO_PEERCRED 边界**：abstract socket（`@` 开头）连接的 peer pid 获取；bridge X server 作为 proxy 客户端时的 peer pid（是 bridge 进程 pid，非 X11 应用 pid——X11 路靠进程树穿透而非 SO_PEERCRED）。
3. **进程树穿透竞态**：子孙进程动态 fork/exec 时 `/proc/<pid>/task/<pid>/children` 的时机；真身可能延迟出现（游戏启动慢），观测需轮询足够久。
4. **toolkit 优先级偏好**：双路全开时 GTK/SDL 等可能偏好某条路（通常偏 Wayland），应用选路可能非「最该用」的——这是「让应用自己选」的透明行为，主人已接受，但 PvZ（wine/ddraw）实测可能仍需 X11 路，Phase 4 验证。
5. **capture 对 GPU/dmabuf 应用**：~~`zwp_linux_dmabuf_v1` 被 deny 逼 app 走 shm~~（Phase 6 起 dmabuf allow，capture 已支持 dmabuf buffer 读回，见 3.6）。遗留：dmabuf capture 依赖 modifier 布局假设（vendor NONE/NVIDIA linear 可读，其他 vendor 报错）；Xwayland 经 bridge 的 GLX 画面（glxgears）capture 全黑（GLX 渲染 pixmap 没同步到窗口 surface，独立问题）。
6. **clicker DSL 坐标转换**：proxy 拿不到 KWin 侧 surface 桌面位置，无法做「桌面全局 → surface-local」转换；clicker 指令坐标直接视为 surface-local（见 6）。若日后需要全局坐标，需额外机制（如 KWin 侧查询，超出 proxy 架构）。
7. **bridge 起不来的降级**：X11Bridge::spawn 失败时 launch 降级为「仅 Wayland 路」（记日志警告），X11 应用无法走 bridge。

---

## 10. 实施阶段对照（见 M6 任务树）

| Phase | 任务 | 验收 |
|---|---|---|
| 0 | git-repo | git init + smithay 分支存档（已完成，commit 4face92） |
| 1 | design-md | 本文档（已完成） |
| 2 | support-modules + proxy-core | consts/env + proxy 骨架；test-client（Wayland）窗口现 KWin 桌面 / click 注入变色 / 转发无 panic（**止损点**） |
| 3 | proxy-input-capture + structured-record | 注入 + capture + tap；结构化录制 round-trip + 回放输入闸门 |
| 4 | proxy-x11-bridge + dynamic-observe | xterm/glxgears（X11）+ test-client（Wayland）双路；detect 观测 + 延迟再确认 + 清理；PvZ ddraw 链 |
| 5 | migrate-control | control DSL 改接 + rec 指令 + launcher 调 env + bwrap 沙箱内验证 |
| 6 | accept | A1~A6 映射 proxy 形态 + PvZ 卡顿对照（原生基线） |
