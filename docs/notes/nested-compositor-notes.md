# 嵌套合成器方向探索笔记（备用）

> lead 记录 2026-12-13 01:14，主人睡前指示：agent-5 结束后探索此方向。
> 主人原话方向来源：monochromatic-nested-wayland-session / cua-driver 的
> 「合成器内部完全掌控输入路由」（focus-FREE per-surface KEYBOARD injection、多指针注入）。

## 核心思路

automate 当前的 **proxy 架构**（M6，master 分支）是「应用级 MITM Wayland proxy」：
对应用扮演 compositor、对 KWin 扮演客户端。已知痛点：
1. **多 fd 路由**：目标程序（wine/proton 游戏）多连接多 surface，auto-rule 按面积
   选连接容易绑错（wine console 窗口面积 > 游戏主窗口 → 按键发给 console）。
2. **focus 问题**：KWin 的焦点/节流策略影响输入路由和 frame callback（es2gears 动画
   卡住同根因）。
3. **截图问题**：NVIDIA 桌面 GPU 的 dmabuf 是 BLOCK_LINEAR_2D 专有 tiled/压缩布局，
   CPU 直接读不了（agent-3/4 调研结论：无公开规范，解码不可行）。

**嵌套合成器方向**：automate 自己 host 目标程序（像 monochromatic-nested-wayland-session
那样），合成器完全掌控输入路由 + 截图 readback，绕开 KWin 的焦点策略和 NVIDIA dmabuf
解码难题。

## 关键参考

### 1. automate 自己的 smithay 分支（早期嵌套合成器，M0~M4）
- commit `4face92`，完整实现：handlers/compositor.rs、handlers/dmabuf.rs、
  handlers/xdg_shell.rs、grabs/（move/resize）、input.rs、winit.rs、state.rs、record.rs。
- 依赖：smithay 0.7（wayland_frontend + desktop + backend_winit + renderer_gl +
  xwayland + backend_egl + use_system_lib）+ winit 0.30。
- input.rs：smithay seat.get_keyboard()/get_pointer() 处理输入，click-to-focus。
- **这是 automate 曾经的架构，回头借鉴成本最低**。

### 2. monochromatic-nested-wayland-session（Rust crate，LGPL-3.0）
- crates.io: monochromatic-nested-wayland-session 0.6.3（~10094 行 Rust，131 文件）。
- 仓库：github.com/Aquaticats/Monochromatic。
- 功能（正中需求）：
  - 最小单应用嵌套 Wayland 合成器（基于 Smithay），host 一个 client 全屏（GPU dmabuf）。
  - **截图**：`screenshot PATH` 命令，composites latest committed frame → readback
    offscreen texture（ExportMem::copy_framebuffer + map_texture）→ PNG。**CPU 可读，
    不受 NVIDIA tiled dmabuf 影响**（合成器自己渲染）。
  - **输入注入**：通过 compositor 自己的 seat 合成（`click`/`key`/`type`/`move`/
    `button`/`scroll`/`wheel`/`drag`），**events reach only the hosted client,
    never the host session, no /dev/uinput**——合成器内部完全掌控输入路由。
  - **Unix socket 控制 API**：newline-delimited text，每命令一行 ok/err 响应。
  - **headless 模式**：surfaceless EGL on DRM render node（`--gpu auto|software|NODE`），
    无父显示（CI/SSH 可用）。
  - 多窗口、焦点管理、60fps 录制、私有 session bus 等。
- 注意：README 标注 "EXTREMELY UNSTABLE AND UNFINISHED DO NOT USE"（还不稳定）。

## 验收目标（主人指示）

- 新方向验收：**截图 / bevy 模拟键盘鼠标操作**。
- 优先「功能完整」，允许漏掉部分细节保证 bevy 测试通过。
- 通不过的场景 / 非最优取舍要写到 TODO.md。

## 待探索的问题（agent-5 结束后）

1. automate 转嵌套合成器：是复用 smithay 分支的代码基础，还是直接集成
   monochromatic-nested-wayland-session（LGPL-3.0，注意许可兼容性）？
2. 嵌套合成器 host 游戏后，画面显示在哪里（嵌套窗口 winit / headless）？
   wine/proton 游戏经嵌套合成器跑是否可行（Proton 对嵌套 compositor 的兼容性）？
3. 按键注入：嵌套合成器的 seat 直接路由到目标 surface（focus-FREE），解决多 fd
   路由 + focus 问题——但 wine 的输入转发链路（wayland → wine → Windows 消息 /
   DirectInput）是否 still 是瓶颈？（主人拿去的按键问题简述里的疑点 2/4）
4. proxy 架构的现有功能（control plane、rec/play、capture 命令语义）如何迁移到
   嵌套合成器架构？

## 探索进展（lead 2026-12-13 01:30 更新）

### 已验证
- ✅ **smithay 分支能编译**（git worktree <test>/.smithay-wt，smithay 0.7 依赖可用，dev profile 2m22s 编译成功）
- ✅ **嵌套合成器能 host bevy client**：smithay 分支 automate + bevy 测试版，
  toplevel mapped + RESIZED w=1280 h=720（嵌套合成器成功接管 bevy 窗口）
- ✅ **wayland-proxy 分支已留档**（commit 6e9e20a，proxy 架构代码 + TODO.md，测试 86 过）

### 阻塞问题：bevy present mode 协商 panic
- 现象：bevy 经嵌套合成器跑，渲染崩溃 `Fallback system failed to choose
  present mode. Mode: Fifo, Options: []`（bevy-render-patch window/mod.rs:503）。
- 根因：smithay 分支的 automate **没实现 wp_presentation**（automate 源码 grep
  presentation 无结果），wgpu 拿到的 surface capabilities `present_modes` 为空
  → bevy fallback 系统选不到 present mode → panic。
- smithay 0.7 库**有** presentation 模块（smithay-0.7.0/src/wayland/presentation/
  mod.rs）：`PresentationState::new(display, clk_id)` 创建 wp_presentation global、
  `PresentationFeedbackState` 处理 feedback Dispatch、`PresentationFeedbackCachedState`
  cached state。automate smithay 分支要集成它。

### smithay 分支现状
- 有完整嵌套合成器 + TCP 控制平面（click/cr/m/k/t/s/i/l/g/p/c/C/rec/replay/stop）
- **没有截图功能**（control 平面无 screenshot/capture 命令，无 readback 代码）
- 渲染：GlesRenderer（EGL/GLES）+ winit 后端 + dirty-flag 渲染节流（render_frame）
- 文件：main.rs(174) / state.rs(544) / input.rs(273) / handlers/ / grabs/ /
  control/ / launcher.rs / winit.rs / record.rs

### 实现方案（待子代理/lead 执行）
1. **wp_presentation 集成**（解决 bevy present mode panic）：
   - state.rs 加 PresentationState 字段，new 里 PresentationState::new(display, clk_id)
   - handlers 实现 wp_presentation_feedback Dispatch（PresentationFeedbackState）
   - surface commit 时处理 presentation feedback（通知 client 帧已呈现，配合
     winit 后端的 present 时机）
2. **截图功能**：嵌套合成器渲染一帧到 GlesRenderer，readback（glReadPixels /
   smithay ExportMem / map_texture）读回 CPU，保存 png。control 平面加
   screenshot/capture 命令。参考 monochromatic 的 "ExportMem::copy_framebuffer
   + map_texture"。
3. **按键注入验证**：click/k/t 命令在嵌套合成器下工作（smithay seat 路由到
   目标 surface）。
4. **验收**：bevy client 经嵌套合成器跑，截图（测试图案正确）+ 按键注入
   （bevy 打印 KEY 事件）。

### worktree
- <test>/.smithay-wt（smithay 分支 worktree，已编译 dev profile）
- 新分支建议从 smithay 创建（如 nested-compositor），保留 smithay 分支原样

## 留档要求（主人指示）

- 当前 proxy 架构代码（含 agent-5 截图改动）+ TODO.md 留档到 **wayland-proxy 分支**
  （因为要又一次修改方向）。
- git 身份：`git -c user.name=qwen4-35b-a3b.medium -c user.email=basalt@dsh.meow commit`。