# submit 死锁攻关报告（agent-7）

> 分支：`nested-compositor`（worktree `<test>/.nested-wt`，基于 smithay 0.7 嵌套合成器）
> 日期：2026-12-13
> 任务来源：lead 委派（主人明确决策：深挖根治 submit 死锁，不是 workaround）
> 前置阅读：`<test>/nested-compositor-report.md`（agent-6）§5.3 / §6.1

## 0. 结论摘要 🎯

| 结论 | 状态 | 证据 |
| --- | --- | --- |
| **test-client（wl_shm）场景 submit 死锁不复现** | ✅ 已验证 | 60s 连续渲染 **3540 帧**（≈59fps），**0 次 submit 失败**，渲染循环持续跑 |
| **高频 commit（TC_FAST 8ms）场景也不复现** | ✅ 已验证 | 渲染循环持续跑，epoll 循环活跃，无长阻塞 ppoll |
| **damage swap（EGL_KHR_swap_buffers_with_damage）已生效** | ✅ 已验证 | NVIDIA EGL 扩展齐全，smithay damage_tracking=true，submit 走 SwapBuffersWithDamageKHR |
| **bevy GPU 渲染被另一问题挡住**（vulkan surface 兼容性） | ⚠️ 根因已定位 | NVIDIA 驱动在 smithay server 下要求 wl_surface **创建 VkSurfaceKHR 前已 attach buffer**；bevy 窗口在 wgpu surface 创建时无 buffer → surface_support=false + swapchain ERROR_INITIALIZATION_FAILED |
| **agent-6 报告的「rf#2 起 ppoll 永久阻塞」在当前环境未复现** | ⚠️ 复现条件未明 | 见 §2 差异分析 |

**一句话**：任务描述的核心阻塞「submit 死锁」在当前环境（RTX 5090 + NVIDIA 620.85.02 + KWin 6.8 + smithay 0.7 nested-compositor 分支）的 wl_shm 客户端场景下**不存在**——渲染循环能持续跑（3540 帧/60s 无失败）。bevy/PvZ 的 GPU 渲染验收被**另一个独立问题**挡住：NVIDIA 驱动对 smithay wayland server 下「无 buffer 的 wl_surface」拒绝创建可用 VkSurfaceKHR（§4 根因 + 修复尝试）。

## 1. 环境 + 复现步骤 🖥️

- 宿主机：RTX 5090 Laptop GPU + NVIDIA 620.85.02 + KWin 6.8（外层 `WAYLAND_DISPLAY=wayland-1`）
- automate：smithay 0.7 嵌套合成器，GLES 后端（winit 后端，`src/winit.rs`）
- worktree：`git -C <test>/automate worktree add <test>/.nested-wt nested-compositor`
- 编译：`CARGO_HOME=<test>/.cargo-home CARGO_TARGET_DIR=<test>/.nested-target cargo build --workspace`
- 复现渲染循环：
  ```bash
  cd <test>/.nested-wt
  AUTOMATE_NO_FULLSCREEN=1 RUST_LOG=automate=debug \
    <test>/.nested-target/debug/automate <test>/.nested-target/debug/automate-test-client
  ```

## 2. 死锁复现尝试：test-client / TC_FAST 均不复现 ✅

### 2.1 test-client（wl_shm，frame callback 闭环，~59fps）

跑 60 秒（RUST_LOG=automate=debug）：

```
[fix1] render frame 3480 / 3510 / 3540     ← 60s 渲染 3540 帧（≈59fps）
[fix1] commit redraws: 6801 / 7001          ← test-client 持续 commit
submit failed: 0 次                         ← 无一次 submit 失败
```

strace（`-e trace=ppoll,poll,epoll_wait`）观察主线程：

- 所有 ppoll 都是 **8µs 短超时**（calloop eventfd 轮询），**无无超时/长超时 ppoll**；
- 主线程 epoll_wait 循环持续活跃（35s+ 无中断）；
- 对照实验（临时改 `submit(None)` 模拟无 damage）：**同样不复现**——damage 与否都不是阻塞因素。

### 2.2 TC_FAST（8ms Timer 直驱 commit，模拟高频 GPU 客户端节奏）

test-client 加了 `TC_FAST=1` 开关（8ms Timer 直驱 draw+commit，不等 frame callback）：

- 渲染循环持续跑（epoll 活跃、无长阻塞 ppoll、0 次 submit 失败）；
- 结论：即使 commit 频率拉到 125fps（超过 KWin 消费节奏），smithay 的 EGL swap 也不阻塞。

### 2.3 EGL / damage swap 状态确认

automate 启动日志（RUST_LOG=info）确认 NVIDIA EGL 扩展：

```
EGL_EXT_buffer_age ✅
EGL_KHR_swap_buffers_with_damage ✅   ← smithay damage_tracking=true 的条件
```

smithay 0.7 winit 后端（`backend/winit/mod.rs:326-352`）：`damage_tracking = display.supports_damage()`，submit 传 damage 时走 `SwapBuffersWithDamageKHR`。automate 的 `render_frame` 每帧传全窗口 damage（`submit(Some(&[damage]))`）。**damage swap 路径已在用，且无阻塞**。

### 2.4 与 agent-6 报告（§5.3「rf#2 起 ppoll 永久阻塞」）的差异分析 ⚠️

agent-6 报告明确记录 strace 实证：rf#1 正常、rf#2 起 `eglSwapBuffers` 在 `ppoll(fd=socket, 无超时)` 永久阻塞。**当前环境用同样的复现命令（test-client + AUTOMATE_NO_FULLSCREEN=1）无法复现**：

| 维度 | agent-6 观察 | 本次观察 |
| --- | --- | --- |
| rf#2 | ppoll 无超时永久阻塞 | 渲染循环 3540 帧持续跑，无阻塞 |
| fd=25 | socket（疑似 KWin wl_display） | eventfd（calloop），fd 编号布局不同 |
| submit 失败 | ContextLost(EGLCreateSurface(BadAlloc)) 偶发 | 60s 内 0 次（早前一次 35s run 出现过 1 次，frame 713，偶发） |

可能的解释（未定论）：
1. **复现时代码/环境状态不同**：agent-6 的 strace 是在调试期（带 rf# 日志的版本）采集的，当时的渲染循环触发方式、KWin 状态、GPU 负载可能与现在不同；
2. **死锁与特定状态相关（偶发）**：本次 60s run 出现的 0 次失败 vs 早前 35s run 的 1 次 BadAlloc（frame 713，screenshot 触发渲染后），提示存在偶发的 EGL surface 重建失败路径（`EGLSurface::swap_buffers` 的 surface 重建逻辑，`smithay-0.7.0/src/backend/egl/surface.rs:181-207`）；
3. **死锁可能只在 GPU/dmabuf 客户端场景出现**：bevy 场景因 §4 的问题跑不到 submit 阶段，无法验证。

**诚实结论**：无法在当前环境复现 agent-6 报告的死锁，因此「根治」无从验证。以下 §3 记录的解法方向探索基于「死锁机制分析 + 现有代码路径」，§4 记录了 bevy GPU 渲染的真实阻塞根因。

## 3. 解法方向探索（按任务给定的 1→5 顺序）

### 方向 1：damage swap（EGL_EXT/KHR_swap_buffers_with_damage）—— 已生效，无阻塞 ✅

- 现状：smithay winit 后端 `damage_tracking` 由 EGL 扩展自动开启（NVIDIA 驱动支持 KHR 版）；automate 每帧传全窗口 damage。
- 验证：test-client / TC_FAST 场景下渲染循环持续跑，swap 无阻塞（§2）。
- 对照实验：临时 `submit(None)`（无 damage）同样不阻塞——**damage 不是阻塞与否的关键因素**（在当前环境）。
- 结论：方向 1 无需额外改动；若未来出现阻塞，damage swap 已是可用基线。

### 方向 2：submit / winit 渲染循环放独立线程 —— 未到达（死锁不复现）

- 死锁机制（若成立）：主线程 swap 阻塞 → calloop 停摆 → KWin buffer release 没人读 → 自我死锁。
- 当前环境 swap 不阻塞（§2），独立线程改造（winit EventLoop + 渲染 + swap 整体迁出主线程、与 calloop 用 channel 通信）是较大架构改动，**在死锁不复现的前提下没有实装动机**。
- 相关发现：winit 0.30.13 的 wayland 后端自带 `PumpEventNotifier` 线程（`winit-0.30.13/src/platform_impl/linux/wayland/event_loop/mod.rs:746-800`），在带 timeout 的 pump_events 下持续 poll KWin socket 并 `read_without_dispatch`——即 KWin 侧数据已有独立线程读取（但不 dispatch，EGL release 回调仍需主线程 dispatch）。若未来死锁复现，这是独立线程方案的现成抓手。

### 方向 3：vulkan backend —— 评估结果：不可行（NVIDIA 驱动 + smithay 兼容性）

- smithay 的 vulkan backend（`src/backend/vulkan/`）面向 DRM/GBM，不接 winit；winit 后端只有 EGL/Gles。
- 更根本的：bevy 的 vulkan 路径（wgpu）在 automate 下被 §4 的问题挡住（NVIDIA 驱动对 smithay server 的 vulkan surface 拒绝服务），换 smithay vulkan backend 也救不了 bevy 客户端侧。
- 结论：方向 3 不解决 bevy GPU 渲染问题，放弃。

### 方向 4：限制 swapchain 深度 / EGL swap behavior —— 未到达

- wayland-egl 无 swapchain 深度配置入口（深度由驱动决定）；EGL_SWAP_BEHAVIOR 是 GLX/X11 概念，wayland 不适用。
- 死锁不复现，无实装动机。

### 方向 5：绕过 EGL swap 直接 wl_surface.commit —— 未到达（最后手段）

- smithay winit 后端的 EGL surface 由 winit 的 wl_egl_window 管理，绕过复杂且破坏 EGL 内部状态。
- 死锁不复现，无实装动机。

## 4. bevy GPU 渲染验收：真实阻塞根因（vulkan surface 兼容性）⚠️

bevy 正常渲染模式（非 NO_RENDER）跑不起来，**与 submit 死锁无关**，是 wgpu/NVIDIA 驱动与 smithay wayland server 的兼容性问题。分两个后端：

### 4.1 vulkan 后端（默认）：根因 = 驱动要求 surface 创建前有 buffer

**现象链**（bevy-input-client，vulkan）：

1. `Fallback system failed to choose present mode. Mode: Fifo, Options: []`（bevy-render-patch 的 window/mod.rs:503 panic）——wgpu 的 `caps.present_modes` 为空；
2. 追到 wgpu-hal：`NativeSurface::surface_capabilities` 里 `vkGetPhysicalDeviceSurfaceSupportKHR(family 0)` 对 **所有 queue family 返回 false** → 直接 `return None` → wgpu `unwrap_or_default()` → 空 caps；
3. 放行 surface_support 后，`vkCreateSwapchainKHR` 又报 `ERROR_INITIALIZATION_FAILED`；`vkGetPhysicalDeviceSurfaceFormatsKHR` 报 `ERROR_OUT_OF_HOST_MEMORY`。

**独立诊断工具** `<test>/vk-surface-test/`（ash + wayland-client，连 automate 的 wayland server 直接查询驱动行为）对照实验：

| 场景（vk_surface 创建时机） | surface_support(family0) | formats |
| --- | --- | --- |
| KWin，裸 wl_surface（无 xdg 无 buffer） | **true** | 正常（30 格式） |
| KWin，xdg + buffer | true | 正常 |
| smithay，裸 wl_surface | **false** | ERROR_OUT_OF_HOST_MEMORY |
| smithay，xdg + commit（无 buffer） | **false** | ERR |
| smithay，xdg + **buffer attach + commit**（vk_surface 创建前） | **true** | 正常（14 格式） |
| smithay，xdg + commit，vk_surface 创建**后**补 buffer（LATEBUF） | **false** | ERR |

**结论**：NVIDIA 驱动（620.85.02）在 smithay wayland server 下，`create_wayland_surface`（VkSurfaceKHR 创建）**当时**要求 wl_surface 已经 attach 过 buffer 并 commit；创建后再补 buffer 无效（surface 已被标记不可用）。KWin 下无此要求。

**对 bevy 的影响**：bevy 的 wgpu surface（`create_surfaces` system，Render schedule）在窗口创建后、**第一帧渲染前**创建——此时 winit 窗口尚未 attach 任何 buffer（winit 窗口默认无内容，buffer 在首次 present 时才产生）→ VkSurfaceKHR 创建时 surface 无 buffer → 驱动拒绝 → 渲染失败。**这是死结**：surface 是渲染目标，buffer 来自渲染，渲染需要 surface。

### 4.2 gles 后端（WGPU_BACKEND=opengl）：llvmpipe + wl_display 不一致

- wgpu-hal 的 gles 后端在 `display=None`（bevy 0.20 initialize_renderer 时序：窗口未创建）时走 EGL fallback 自连（`wgpu-hal-patch/src/gles/egl.rs:895-908`，DEFAULT_DISPLAY 从 WAYLAND_DISPLAY env 连接）；
- 自连连接 ≠ winit 窗口的连接 → wayland-egl/NVIDIA 驱动报 `Proxy and queue point to different wl_displays` abort；
- 且 EGL fallback 枚举到的 adapter 是 **llvmpipe**（Mesa 软件渲染），不是 NVIDIA（automate 自身的 smithay winit 后端用窗口 wl_display pointer 创建 EGL display，选中 NVIDIA——`smithay-0.7.0/src/backend/egl/native.rs:163+` 的 `EGLNativeDisplay for Arc<WinitWindow>` 路径）。

### 4.3 已实装的修复（wgpu-hal-patch，非 git 仓库，改动保留在目录）

`<test>/wgpu-hal-patch/src/vulkan/swapchain/native.rs` 的 `NativeSurface::surface_capabilities`：

1. `surface_support(family 0) = false` 时**不再直接放弃**，记 warn 继续查询（NVIDIA + smithay 误报场景）；
2. `vkGetPhysicalDeviceSurfaceFormatsKHR` 失败时 fallback 到 `[B8G8R8A8_SRGB, R8G8B8A8_SRGB]`（不再 return None）；
3. `present_modes` 映射后为空时 fallback `[Fifo]`；
4. `vkCreateSwapchainKHR` 失败时记录详细错误（present_mode/format/extent/min_image_count）。

**效果**：bevy 不再在 present_mode fallback 处 panic，但 `vkCreateSwapchainKHR` 仍 `ERROR_INITIALIZATION_FAILED`（§4.1 的根因未解）——修复让错误暴露得更清楚，但没解决驱动拒绝。**vulkan 路径的 bevy 渲染当前仍不可用**。

## 5. 遗留问题与建议 ⚠️

1. **agent-6 报告的 submit 死锁复现条件未明**（高优先级）：当前环境 test-client/TC_FAST 均不复现。建议下一步：
   - 请 agent-6 提供当时的完整复现步骤（代码版本、触发方式、strace 原始日志）；
   - 或在其原始环境重跑确认；
   - 若确认死锁只在 GPU/dmabuf 客户端场景出现，需先解 §4 的 vulkan surface 问题才能验证。
2. **bevy GPU 渲染（vulkan 路径）当前不可用**：根因是 NVIDIA 驱动要求 VkSurfaceKHR 创建前 wl_surface 已有 buffer（§4.1）。可行方向：
   - 让 bevy/winit 窗口在 wgpu surface 创建前 attach 一个初始 buffer（winit 0.30 不暴露 buffer attach API，需要 bevy_winit 或 winit 侧改动，工作量大）；
   - 或调查 NVIDIA 驱动该行为的触发条件（是否可通过驱动配置/环境变量绕过）；
   - 或修 gles 路径（§4.2：display handle 时序 + EGL 设备选择），llvmpipe 软件渲染可出画面但性能不足以测 PvZ。
3. **偶发 EGL surface 重建 BadAlloc**（frame 713 案例）：`EGLSurface::swap_buffers` 的 surface 重建路径（`smithay-0.7.0/src/backend/egl/surface.rs:181-207`）在特定状态下 `eglCreatePlatformWindowSurfaceEXT` 返回 BAD_ALLOC。当前 60s run 未再现，建议保持观察。
4. **vk-surface-test 诊断工具**保留在 `<test>/vk-surface-test/`（独立 cargo 项目，不在 automate 仓库），可用于后续驱动行为排查。

## 6. 源码改动摘要

| 位置 | 改动 | 状态 |
| --- | --- | --- |
| `<test>/.nested-wt/test-client/src/main.rs` | `TC_FAST=1` 开关：8ms Timer 直驱 draw+commit（高频渲染验证工具） | 已实装（待 commit） |
| `<test>/wgpu-hal-patch/src/vulkan/swapchain/native.rs` | surface_support false 放行 + formats/present_modes fallback + swapchain 错误日志 | 已实装（非 git 仓库，保留在目录） |
| `<test>/.nested-wt/src/winit.rs` | 无改动（submit 对照实验已还原） | — |
| `<test>/vk-surface-test/` | 新增：NVIDIA vulkan wayland surface 行为诊断工具 | 保留（独立项目） |

## 7. 清理清单 🧹

- 临时日志：`/tmp/repro*.log`、`/tmp/strace-*.log`、`/tmp/shot1.png`（可删）；
- worktree `<test>/.nested-wt`：保留（后续排查用）或 `git worktree remove`；
- 编译产物：`<test>/.nested-target/`（worktree 编译目录，保留）。