# 嵌套合成器方向工作报告（agent-6）

> 分支：`nested-compositor`（worktree `<test>/.smithay-wt`，基于 smithay 0.7 嵌套合成器）
> 日期：2026-12-13
> 任务来源：主人 2026-12-13 睡前指示（automate TODO「新方向：嵌套合成器」section）
> 验收目标：截图 / bevy 模拟键盘鼠标操作；优先功能完整，允许漏细节保证 bevy 测试通过；通不过的场景写 TODO。

## 0. 验收结果总览 🎯

| 验收点 | 结果 | 证据 |
| --- | --- | --- |
| wp_presentation 集成 | ✅ PASS | wp-pres-test 客户端：global 广告 + bind + clock_id=1 事件送达 |
| 截图 readback（test-client） | ✅ PASS | `/tmp/verify2.png`、`/tmp/tc24.png`：2560x1545 RGBA PNG，测试图案正确 |
| 按键注入（test-client） | ✅ PASS | k space→raw=57、t hi→raw=35+23、click→BUTTON 272@(240,160) |
| bevy 键鼠（BEVY_NO_RENDER） | ✅ PASS | KEY Space/KeyH/KeyI + BUTTON 272 Left + FOCUSED，216 条事件 |
| bevy 渲染画面 | ⏸️ TODO | 三个深层问题未解（见 §6），记入 TODO.md |

## 1. wp_presentation 集成 ✅

### 实现

- `src/state.rs`：`AutomateState` 加 `presentation_state: PresentationState` 字段；
  常量 `PRESENTATION_CLK_ID = libc::CLOCK_MONOTONIC as u32`（= 1，与 smithay
  默认 clock id 一致）；`PresentationState::new::<AutomateState>(&dh, PRESENTATION_CLK_ID)`。
- `src/handlers/mod.rs`：`delegate_presentation!(AutomateState)`——smithay 的
  presentation 协议分发宏，广告 `wp_presentation` global 并处理 client bind。
- `src/winit.rs` `render_frame`：每帧 submit 之后发 presentation feedback：
  - `OutputPresentationFeedback::new(&output)`；
  - 对每个 window 的 surface 调 `take_presentation_feedback_surface_tree`
    （含 popup 子 surface）收集 feedback 请求；
  - `Refresh::fixed(60_000)`（60 Hz）+ `monotonic_now()`（CLOCK_MONOTONIC，与
    clock id 匹配）+ `feedback.presented(time, refresh, seq, Kind::Vsync)`。

### 验证（wp-pres-test，workspace member `<test>/.smithay-wt/wp-pres-test/`）

独立 wayland-client 0.31 + wayland-protocols 0.32 客户端，跑在 automate 上：

```
global wp_presentation present: true
bind ok
clock_id event: 1
```

PASS ✅。注意：这个验证只证明协议层集成正确；bevy/wgpu 在 NVIDIA 驱动下
不消费这个 global 的原因见 §6。

## 2. 截图 readback ✅

### 实现

- `src/control/device.rs`：`Injection` 去 `Copy` 改 `Clone`（含 `Sender` 不能 Copy），
  新增 `Injection::Screenshot { path: PathBuf, reply: Sender<String> }`。
- `src/control/mod.rs`：
  - control plane 命令 `screenshot <path>` / `capture <path>`：mpsc channel 同步
    等待 render_frame 的 reply（`recv_timeout` 10s）；
  - `apply_injections` 的 Screenshot 分支：backend/output 未就绪直接回
    `err screenshot: renderer not ready`；就绪则 push 进 `state.pending_screenshots`
    + `dirty = true` + `request_redraw()`；
  - `take_screenshots(requests, renderer, framebuffer, size)`：在 render_frame
    的 **submit 之前**执行（BACK buffer 内容 swap 后失效）——
    `ExportMem::copy_framebuffer(framebuffer, region, Fourcc::Abgr8888)` →
    `map_texture` 读 PBO → RGBA 字节流 → **行序翻转**（GL 读出底→顶，
    `GlesMapping::flipped = true`）→ 写 PNG → `reply.send`；
  - `write_screenshot_png`：png 0.18，`Encoder::new(BufWriter, w, h)` +
    `ColorType::Rgba` + `BitDepth::Eight` + `write_image_data` + `finish`；
    处理后 `std::mem::take(requests)` 清空队列（**修 bug：不清空会每帧重复
    readback + truncate 重写 PNG，最终文件 0 字节**）。
- `src/winit.rs` `render_frame`：submit 前调 `take_screenshots`。
- `Cargo.toml`：`png = "0.18"`。

### 验收证据

```
$ file /tmp/verify2.png
/tmp/verify2.png: PNG image data, 2560 x 1545, 8-bit/color RGBA, non-interlaced
```

内容为 test-client 测试图案（`/tmp/tc24.png` 目视确认）：左上角 480x320 窗口 =
深蓝底 + 移动斜纹动画 + 左下角绿色帧计数条，位置 (0,0) 正确，**方向没有上下翻转** ✅。

control plane 响应：`ok screenshot saved to /tmp/verify2.png (2560x1545)` ✅。

### 关键设计点：为什么 submit 阻塞不影响截图

readback / 写 PNG / reply 全部在 `submit` **之前**完成。即使后续 submit 阻塞
或失败（§5.3），截图结果已经落盘、reply 已经发出。这是截图验收能在 submit
问题存在的情况下通过的原因。

## 3. 按键注入 ✅（keycode 域修复）

### 根因：evdev / xkbcommon keycode 域错位

- smithay 0.7 的 `Keycode` 是 **xkbcommon xkb keycode**（= evdev 码 + 8）；
- smithay 发 `wl_keyboard.key` 事件时做 `raw_code().raw() - 8`
  （`smithay-0.7.0/src/wayland/seat/keyboard.rs:219`）；
- winit 后端的 `key_code()` 返回 `(evdev + 8).into()`
  （`smithay-0.7.0/src/backend/winit/input.rs:69`）；
- 而 control plane 的 `parse_key`（clicker 的 kwin-mouse-loc::device::parse）
  返回 **evdev 码**。直接传导致错位：注入 space(57) 客户端收到 raw=49(KEY_N)。

### 修复

- `src/control/mod.rs` `apply_injections`：`Keycode::new(code + 8)`（evdev → xkb）；
- `src/input.rs`：人手输入路径用 `u32::from(event.key_code()) - 8` 转回 evdev 域
  （Alt 检测 56|102 与 `tap_key` 统一 evdev 域）。

### 验收证据（test-client）

```
KEY press raw=57 utf8=Some(" ")     ← k space
KEY press raw=35 utf8=Some("h")     ← t hi
KEY press raw=23 utf8=Some("i")     ← t hi
CLICK button=272 at (240.0, 160.0)  ← click 240 160（BTN_LEFT = 0x110）
release button=272 at (240.0, 160.0)
```

k / click / t 三命令全部正确 ✅。

### 注入焦点：单窗口 fallback（bevy NO_RENDER 必需）

注入的 Key/Motion 需要 keyboard/pointer focus。人手路径有 click-to-focus，
注入路径按指针当前位置 `surface_under` 补设 focus。但 **bevy NO_RENDER 窗口
不 commit buffer → bbox 为 0 → `surface_under` 落空**（`under_some=false`），
注入全部被丢弃。

修复（`src/control/mod.rs` `inject_target`）：`surface_under` 落空且 space 里
**只有一个 toplevel** 时，fallback 到唯一窗口（位置用注入坐标）；多窗口不
fallback（避免误路由）。修复后 bevy 收到全部按键 ✅。

## 4. bevy client 验收（BEVY_NO_RENDER）✅

### bevy-input-client 的 NO_RENDER 修通链路

`<test>/bevy-input-client/src/main.rs` 的 `BEVY_NO_RENDER=1` 分支（只收输入
不渲染，避开渲染问题验收键鼠），修了四个连环问题：

1. **Shader asset panic**（`Cannot allocate an Asset Handle of type Shader`）：
   根因不是 init_asset 时机——backtrace 显示 `bevy_core_pipeline` 的 plugin
   **build 阶段**就 `AssetServer::load::<Shader>`，而 `CorePipelinePlugin` 是独立
   插件，`disable::<RenderPlugin>()` 管不到它。修复：**disable 整条渲染插件链**
   （RenderPlugin / PipelinedRenderingPlugin / CorePipelinePlugin /
   PostProcessPlugin / AntiAliasPlugin / ImagePlugin / MeshPlugin / CameraPlugin /
   LightPlugin / SpritePlugin / SpriteRenderPlugin / TextPlugin / UiPlugin /
   UiRenderPlugin / PbrPlugin / AnimationPlugin / GizmoPlugin / GizmoRenderPlugin）。
2. **UiScale 资源缺失**（ui_widgets 的 `update_ime_position` /
   `text_input_autoscroll_system` 的 `Res<UiScale>` 参数校验失败）：UiPlugin
   disable 后资源没了。修复：`app.init_resource::<bevy::ui::UiScale>()`。
   （注意 plugin group 不能 `disable::<UiWidgetsPlugins>()`——disable 只收
   具体 Plugin，group 类型不实现 Plugin trait。）
3. **Assets<Image> / Assets<TextureAtlasLayout> 缺失**（bevy_winit 的
   `update_cursors` 系统）：ImagePlugin disable 后资源没了。修复：
   `app.init_asset::<bevy::image::Image>()` +
   `app.init_asset::<bevy::image::prelude::TextureAtlasLayout>()`
   （`texture_atlas` module 是 private，走 prelude 路径）。
4. **automate 侧注入 fallback**（§3）：bevy NO_RENDER 窗口 bbox=0，
   `surface_under` 落空，单窗口 fallback 修复。

### 验收证据

```
[9120] KEY key=63 key_name=Space state=pressed
[9120] FOCUSED
[9144] KEY key=63 key_name=Space state=released
[9144] KEY key=27 key_name=KeyH state=pressed
[9169] KEY key=28 key_name=KeyI state=pressed
[9195] BUTTON button=272 name=Left state=pressed
[9195] BUTTON button=272 name=Left state=released
```

k space / t hi / click 640 360 三命令在 bevy client 上全部收到正确事件
（216 条，c 循环执行期间）✅。

## 5. 排查与修复记录（渲染循环的三个坑）

### 5.1 渲染循环首帧后停摆 ✅ 已修

**症状**：render_frame 只跑首帧，之后 request_redraw 不产生 RedrawRequested，
client 的 frame callback 循环断。

**根因**（两层）：
1. smithay 的 `WinitEventLoop` 作为 calloop EventSource 注册的是 **winit 所连
   KWin 的 wl_display fd**——client commit 到 automate 自己的 socket 不会唤醒
   那个 fd，事件循环感知不到新工作；
2. winit 0.30 的 `frame_callback_state() == Requested` 时**跳过 RedrawRequested**
   （`winit-0.30.13/src/platform_impl/linux/wayland/event_loop/mod.rs:470` 附近），
   嵌套窗口的 frame callback 依赖 KWin 调度，不可靠。

**修复**（`src/winit.rs`）：8ms Timer 主动 `dispatch_new_events` pump winit 事件
（`state.winit_event_loop: Option<WinitEventLoop>` 字段，take/put 避免 borrow
冲突）。Timer 直驱渲染的条件经过反复调整，最终版：**只在
`pending_screenshots` 非空时渲染一帧**（见 5.3 的 submit 问题）；client commit
驱动的持续渲染暂不走 Timer 直驱（记 TODO）。

### 5.2 keycode 域错位 ✅ 已修（见 §3）

### 5.3 第二帧 submit 阻塞 / EGL ContextLost ⏸️ workaround + TODO

**症状**：rf#1（首帧）submit 正常；rf#2 起 `eglSwapBuffers` 在
`ppoll(fd=25, POLLIN, 无超时)` 上永久阻塞（strace 实证）。fd=25 是 socket，
疑似 NVIDIA 驱动等待 KWin 的 buffer release；而主线程阻塞在 ppoll →
calloop 事件循环停摆 → KWin 的回复没人读 → 自我死锁。

**实验排除**：`AUTOMATE_NO_FULLSCREEN=1`（跳过全屏请求，无 resize）下 rf#2
仍然阻塞（size 相同）——**不是 resize 触发**，是第二帧 swap 的普遍问题。

**workaround**（已实装）：
- Timer 直驱只在 `pending_screenshots` 非空时渲染——rf#1 后不自动触发 rf#2，
  主线程保持事件循环；screenshot 请求时渲染一帧，readback/写 PNG/reply 都在
  submit 之前完成，截图不受 submit 影响；
- submit 失败（`ContextLost(EGLCreateSurface(BadAlloc))`，清理日志时 unwrap
  曾导致合成器 panic 崩溃）改为 `tracing::error!` 记日志跳过本帧，不 panic——
  事件循环 / control plane / 注入验收继续工作。

**根治线索**（TODO）：见 §6.1。

## 6. 通不过的场景 / 取舍（TODO 候选）⚠️

### 6.1 submit 阻塞 / EGL ContextLost 根因（高优先级 TODO）

- 现象：第二帧起 `eglSwapBuffers` 阻塞（ppoll 等 KWin buffer release，主线程
  阻塞导致事件循环停摆的自我死锁），或返回
  `ContextLost(EGLCreateSurface(BadAlloc))`。
- 排查线索：strace 显示 ppoll(fd=socket) 无超时；rf#1 正常 rf#2 阻塞；
  与 resize 无关（NO_FULLSCREEN 实验）；NVIDIA 620.85.02 驱动 + KWin 6.8 的
  呈现流水线交互。
- 候选方向：submit 放独立线程（EGL context 线程亲和性复杂）；
  `EGL_EXT_swap_buffers_with_damage`；wl_surface.commit 直接提交绕过 EGL swap；
  限制 swapchain 深度。
- 影响：client commit 驱动的**持续渲染**目前不可用（画面停在首帧）；
  截图 / 按键验收不受影响（readback 在 submit 前）。

### 6.2 bevy 渲染画面验收（加分项 TODO）

三个深层问题，任一不解 bevy 渲染画面都跑不起来：

1. **vulkan 后端 present_modes 为空**：bevy 在 RTX 5090 宿主机默认选 vulkan，
   `vkGetPhysicalDeviceSurfacePresentModesKHR`（NVIDIA 驱动）返回
   `Options: []` → wgpu-hal 的 present mode 断言 panic。已排除 wp_presentation
   缺失（§1 集成验证 PASS；wgpu-hal gles 后端的 present_modes 固定 [Fifo]，
   `wgpu-hal-patch/src/gles/adapter.rs:1333`，不会空）。
2. **gles 后端 wl_display 不一致**：`WGPU_BACKEND=opengl` 强制 gles 后
   presentable=true 不 panic，但撞 `Proxy and queue point to different
   wl_displays` abort——bevy 0.20 `initialize_renderer` 时窗口未创建
   （display_handle=None），wgpu 的 EGL fallback 自连与 winit 连接不一致。
3. **§6.1 的 submit 阻塞**（嵌套合成器侧）。

### 6.3 其他取舍

- `c` 命令是无限循环执行（clicker DSL 语义），每连接 stop 标志独立，停不住
  别的连接的循环；验收后须杀进程。未改动这个语义。
- bevy NO_RENDER 模式 disable 了整条渲染插件链 + 手动补资源——如果 bevy 升级
  插件结构变化，这段要跟着修。
- wp-pres-test 是 workspace member（验证工具），保留在仓库里；如果不想带进
  主线可以移出 workspace。

## 7. 源码改动摘要（nested-compositor 分支）

| 文件 | 改动 |
| --- | --- |
| `src/state.rs` | `presentation_state: PresentationState` 字段 + `PRESENTATION_CLK_ID` 常量 + `pending_screenshots: Vec<(PathBuf, Sender<String>)>` |
| `src/handlers/mod.rs` | `delegate_presentation!(AutomateState)` |
| `src/winit.rs` | render_frame：presentation feedback（submit 后）+ screenshot readback（submit 前）+ submit 错误处理；8ms Timer pump 改造（`winit_event_loop: Option<WinitEventLoop>` 字段）；`AUTOMATE_NO_FULLSCREEN` 开关 |
| `src/control/device.rs` | `Injection` 去 Copy 改 Clone；`Injection::Screenshot { path, reply }` |
| `src/control/mod.rs` | `screenshot`/`capture` 命令（mpsc 同步等 reply）；`apply_injections` Screenshot 分支；`take_screenshots`（ExportMem readback + 行翻转 + mem::take 清空）；`write_screenshot_png`（png 0.18）；`inject_target` 单窗口 fallback；keycode +8 域转换 |
| `src/input.rs` | `key_code() - 8` 转回 evdev 域（Alt 检测与 tap_key 统一） |
| `src/handlers/compositor.rs` | 诊断日志调整（commit 计数回 debug 级） |
| `Cargo.toml` | `png = "0.18"` |
| `test-client/src/main.rs` | 验证用（draw/frame callback 日志，见 §8 清理） |
| `wp-pres-test/` | 新增：wp_presentation 验证客户端（workspace member） |

## 8. 清理清单 🧹

已删除的诊断日志（验收排查期间的 eprintln）：
- `src/winit.rs`：`render_frame called`、`rf#` 全序列（got output/got size/bound/
  rendered/pre-submit/submitted）、`send_frame` 窗口数、`surface frame_callbacks`
  检查块、`after send_frame` 检查块、`flush_clients ok`、`winit event #N`；
- `src/control/mod.rs`：`apply_injections: N items`、`key inject`、
  `screenshot: queued/not ready`、`write_screenshot_png` 三处；
- `src/handlers/compositor.rs`：`commit #N` eprintln（回 `% 200` tracing::debug）。

保留的日志：`flush_clients error`、`submit failed`（tracing::error）、
`winit Resized`（分支原有）、`[fix1]` tracing 系列（分支原有）。

待清理（可选）：`test-client/src/main.rs` 的 `[dbg] test-client draw/frame
callback` eprintln（验证工具的诊断日志，不影响功能）。

临时文件：`/tmp/automate-tc*.log`、`/tmp/automate-bevy-*.log`、
`/tmp/strace-tc20.log`、`/tmp/verify*.png`、`/tmp/tc2*.png` 等（验证证据已
摘录进本报告，文件可删）。`wp-pres-test/` 保留作验证工具。

## 9. 环境信息 + 复现步骤 🖥️

- 宿主机：RTX 5090 + NVIDIA 620.85.02 + KWin 6.8（外层 Wayland
  `WAYLAND_DISPLAY=wayland-1`）；
- automate：smithay 0.7 嵌套合成器， GLES 后端；
- 复现截图验收：

```bash
cd <test>/.smithay-wt
CARGO_HOME=<test>/.cargo-home cargo build
AUTOMATE_NO_FULLSCREEN=1 RUST_LOG=info ./target/debug/automate \
  ./target/debug/automate-test-client &
# 从日志读 control plane 端口，然后：
# screenshot /tmp/out.png → ok screenshot saved (2560x1545)
# k space / click 240 160 / t hi / c → test-client 收 KEY/BUTTON
```

- 复现 bevy 键鼠验收：

```bash
AUTOMATE_NO_FULLSCREEN=1 BEVY_NO_RENDER=1 RUST_LOG=info ./target/debug/automate \
  <test>/bevy-input-client/target/debug/bevy-input-client &
# click 640 360 / k space / t hi / c → bevy 收 KEY Space/KeyH/KeyI + BUTTON 272
```

- `AUTOMATE_NO_FULLSCREEN=1` 跳过 borderless 全屏请求（避免 KWin 的窗口尺寸
  调整干扰排查；submit 问题与之无关，见 §5.3）。