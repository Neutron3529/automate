# 嵌套合成器修复报告（agent-7，2026-12-13）

任务：继续嵌套合成器方向，修复一切 BUG，保证 bevy client 在 proton（wine/xwayland）与
wayland（原生）双环境可用。

分支：`nested-compositor`（worktree `<test>/.nested-wt`，基线 307e6ca）。
smithay 补丁：vendored 到 `vendor/smithay/`（原 `<test>/smithay-patch/` 已并入仓库，
Cargo.toml `[patch.crates-io]` 改为相对路径）。

## 修复清单

### A. submit 失败根因：smithay map_texture 解绑 EGL surface ✅
- 根因：smithay 0.7.0 `GlesRenderer::map_texture` 调 `egl.make_current()` =
  `eglMakeCurrent(NO_SURFACE, NO_SURFACE)`，解绑 draw/read surface → screenshot
  readback 后 `eglSwapBuffersWithDamage` 报 EGL_BAD_SURFACE → swap_buffers 重建
  surface 时 `eglCreatePlatformWindowSurfaceEXT` 报 EGL_BAD_ALLOC →
  `submit failed (ContextLost(EGLCreateSurface(BadAlloc)))`。触发条件：screenshot 命令后必现。
- 修复（vendor/smithay/src/backend/renderer/gles/mod.rs）：map_texture 改为
  `if !self.egl.is_current() { self.egl.make_current()?; }`。
- 验证：test-client + 5 次 screenshot、wine bevy 场景均 0 submit failed / 0 BAD_SURFACE
  / 0 BAD_ALLOC。

### B. wine bevy 渲染：configure_request 授予合法窗口 ✅
- 问题：wine X11 主窗口 configure 1280x720 被 `src/state.rs` 的 configure_request
  no-op 忽略 → map 时 geo 停在 119x34 → 被当小窗居中，截图只有测试图案一角。
- 修复：configure_request 对 junk 窗口（title 空 / 含 "fake window"）忽略；合法窗口
  调 `window.configure(Some(Rectangle::from_loc_and_size(loc, Size::from((new_w, new_h)))))`。
- 验证：wine bevy 主窗口 map geo=1280x720 → 全屏化 → 截图完整测试图案
  （棋盘格 + 红绿蓝黄四角色块 + 行列编码条）。

### C. wine bevy 输入注入：AutomateFocus enum ✅
- 问题：SeatHandler 的 KeyboardFocus/PointerFocus 只有 `WlSurface`，X11 窗口无
  WlSurface → `inject_target` 返回 None → 注入事件被 smithay 丢弃（送达 0）。
- 方案：新增 `src/focus.rs` 的 `AutomateFocus` enum（`Wayland(WlSurface) | X11(X11Surface)`），
  实现 `IsAlive` / `KeyboardTarget`（enter/leave/key/modifiers）/ `PointerTarget`
  （15 个方法，含 gesture 系列）/ `WaylandFocus`（X11 分支 wl_surface()=None）。
  X11 分支转发 smithay xwm 已实现的 X11Surface target（内部转发 X11 set_input_focus
  与关联 wl_surface）。
- 适配点：handlers/mod.rs（focus 类型 + focus_changed）、state.rs（focus_under）、
  control/mod.rs（inject_target）、input.rs（78 行 surface_under→focus_under、
  click-to-focus 去 toplevel filter）、grabs/move_grab.rs、grabs/resize_grab.rs
  （PointerGrab 签名）、handlers/xdg_shell.rs（same_client_as 走 WaylandFocus）。
- 验证（wine bevy）：MOTION 18、BUTTON 956（click 800 500 + c 执行循环）送达。

### D. inject_target fallback：过滤 wine 垃圾窗口 ✅
- 问题：key 注入按指针位置补设 keyboard focus，loc_tracker 落空时 fallback
  「唯一窗口」在 wine 多窗口场景（fake window / wgpu Device Class / 空 title）返回 None。
- 修复：fallback 过滤 junk 窗口（title 空 / fake window / wgpu / <200x150），
  过滤后唯一才 fallback。
- 验证：inj-key target=x11（bevy 主窗口）稳定命中。

### E. smithay GloballyActive 不设 X11 input focus ✅（部分）
- 问题：wine 窗口的 WM_HINTS.input=false + WM_TAKE_FOCUS 被判 GloballyActive，
  smithay 的 X11Surface enter 该分支 `set_input_focus=false` → X server 的 KeyPress
  无投递目标 → 注入按键到不了 X11 客户端。
- 修复（vendor/smithay/src/xwayland/xwm/surface.rs）：GloballyActive 分支改为
  `(true, true)`（也设 input focus），附注释说明嵌套合成器场景的必要性。
- 效果：wine 侧 `X11DRV_KeyEvent` 收到 keycode 65（space）并
  `X11DRV_send_keyboard_input hwnd 0x10068`（WINEDEBUG=+key 证实）。

### F. 不透明背景（主人反馈问题 1）✅
- 问题：wayland/EGL 透明合成在 KWin 下不可靠——透明像素（alpha=0）截图能截到，
  但显示时把下方桌面内容完全遮住而非透出。
- 修复（src/winit.rs render_frame）：空白区域统一不透明深灰 [0.1,0.1,0.1,1.0]；
  `AUTOMATE_TRANSPARENT=1` 保留透明清屏（实验对照）。

### G. 全屏模式覆盖任务栏（主人反馈问题 2）✅
- automate 已有 borderless fullscreen 逻辑（winit.rs，`AUTOMATE_NO_FULLSCREEN=1`
  跳过）；本轮验证去掉该变量后：winit Resized 2560x1545 → 2560x1600（覆盖任务栏），
  且全屏 resize 后 EGL submit 0 失败（A 修复后 NVIDIA 驱动下的 resize 阻塞未复现）。
- 注意：此前所有验证都带 `AUTOMATE_NO_FULLSCREEN=1`（agent-6 为绕开 EGL resize
  阻塞加的）；A 修复后全屏模式可直接使用。

## 验证结果汇总

| 场景 | 渲染 | MOTION | BUTTON | KEY | submit failed |
| --- | --- | --- | --- | --- | --- |
| test-client（wl_shm） | ✅ 2560x1545 | — | ✅ 59 | — | 0 |
| linux bevy（wayland，NO_RENDER） | — | ✅ 248 | ✅ 126 | ✅ 255（key=63 Space） | 0 |
| wine bevy（xwayland） | ✅ 完整测试图案 | ✅ 18 | ✅ 956 | ✅ 722（key=63 Space，H 修复） | 0 |

注入协议注意：clicker DSL 的 `click/k/t` 是指令入表，须再发 `c`（execute）才执行；
`c` 触发循环执行语义（表尾回绕），单条验证用 `c` 后跟 `stop`。

## 遗留问题

1. **wine bevy 的 KEY 注入未端到端送达**——✅ **已修复**（2026-12-13 第三轮攻关，
   主人决策方向 A：automate 侧控 foreground，不改 wine/bevy client）：

   **修复（H）**：vendor/smithay `src/xwayland/xwm/mod.rs` 的 FocusIn/FocusOut
   处理加 root 过滤——`n.event == xwm.screen.root` 时不更新 `_NET_ACTIVE_WINDOW`。

   **根因链**（wine 11.23 源码 + WINEDEBUG=+key,+event,+x11drv 实证）：
   1. smithay xwm 原本在 X11 FocusIn/FocusOut 事件时无条件把
      `_NET_ACTIVE_WINDOW` 设为 `n.event`。
   2. input focus 被设为 None/PointerRoot 时（如 X11Surface leave 的
      `set_input_focus(NONE)`），X server 把 FocusIn 发给 **root window**
      （n.event=root，wine 侧 X11 ID 0x3a9）→ smithay 把 `_NET_ACTIVE_WINDOW`
      设成 root。
   3. wine 的 `net_active_window_notify`（winex11.drv/window.c:2013）收到
      PropertyNotify → `handle_state_change` **mismatch**（wine 期望实际窗口
      0x1400006，实收 root 0x3a9，k8 日志 warn 实锤）→ wine 的
      net_active_window 状态机混乱。
   4. 状态混乱经 `WM_WINE_WINDOW_STATE_CHANGED`（winex11.drv/event.c 4 个发送点）
      → `X11DRV_GetWindowStateUpdates`（window.c:1825）→ foreground 被算成
      错误窗口 → `set_foreground_window(错误窗口, FALSE, TRUE)`（internal=1，
      dlls/win32u/message.c:2239）→ bevy 窗口失去 foreground/active。
   5. 键盘硬件消息路由（wineserver server/queue.c 的
      `find_hardware_message_window` QS_KEY 分支）按 `input_shm->focus/active`
      选目标窗口（**不看 msg->win**，鼠标分支才看 msg->win——这是 mouse 通
      keyboard 不通的根本差异）→ focus/active 混乱后键盘消息路由失败/丢弃。

   **验证**（修复后）：wine bevy 注入 k space → **722 个 KEY 事件**
   （key=63 Space pressed/released）端到端送达；回归：wine bevy click →
   BUTTON 168 / MOTION 10，test-client → CLICK 60 + 截图 0 submit failed，
   linux bevy → KEY 257 + 0 submit failed。

   **排查过程存档**（ wine 源码级分析，供后续参考）：注入链路全通到 wine
   （automate → smithay seat → X11Surface KeyboardTarget → wl_keyboard.key →
   xwayland → X11 KeyPress → wine X11DRV_KeyEvent → send_keyboard_input hwnd
   0x10068 → NtUserSendHardwareInput → server_send_hardware_message）；
   winit 0.30.13 的 WM_KEYDOWN 处理无 focus 条件（windows/keyboard.rs:106+）、
   bevy_winit 0.20.1 的 KeyboardInput 入队只滤 is_synthetic（state.rs:271+），
   应用层排除。实验记录：注入前 leave+enter 强制协商失败（引入 UNFOCUSED，
   已回退）；click 恢复 foreground 后紧邻按键仍 0（click 不改变 wine 内部
   focus）；+relay 全量追踪 2.4G 放弃。
2. **bevy 主窗口尺寸不跟随 automate 全屏化**（2026-12-13 第二轮调查）：
   - 根因：wine 的 X11 窗口尺寸由 wine 窗口管理决定，不跟随 WM 的 ConfigureNotify
     调整（wine 收到 2048x1280 建议后保持 1280x720，也不发 resize_request）。
   - automate 全屏化 configure 时序正确（mapped_onto/frame 在 map_window_request
     回调前设置，configure 走 send_configure_notify 分支，wine 能收到通知）但 wine 忽略。
   - xwm 的 ConfigureNotify 同步（vendor/smithay xwm/mod.rs:1632+）把 wine 实际尺寸
     （1280x720 + (4,30)）同步回 X11Surface geometry → space 元素 geometry 跟随 →
     元素只覆盖 wine 实际窗口区域，测试图案只占 output 左上。
   - 修复方向评估：A（让 wine 跟随）wine 行为不可控不可行；B（automate 强制元素
     geometry 全屏化）X11Surface geometry 被 xwm 同步覆盖 + 渲染会把 1280x720 内容
     拉伸到全屏（视觉变形），复杂度超出低成本范围；C（bevy client 请求全屏尺寸）
     不通用（PvZ 窗口尺寸是游戏自己的）。暂不修复；注入可靠性已由 inject_target
     的 junk 过滤 fallback 兜底。
3. linux bevy GPU 渲染模式仍被挡（vulkan surface 需创建前 buffer 死结 + gles
   wl_display 不一致），NO_RENDER 模式输入验证正常。

## bevy client 清理记录（主人指令）

- 保留交付物：
  - `bevy-input-client-win/bevy-input-client-test.exe`（78 MiB，windows/proton）
  - `bevy-input-client/bin/bevy-input-client`（174 MiB，linux/wayland，release 编译）
- 已清理：`bevy-input-client/target/`（3.3G debug + 1.4G release 中间产物）全部删除。
- mingw 工具链按主人指示暂时保留（bevy client 若仍有 bug 需重编译 windows exe）。
- tmpfs 占用 18G → 15G。

## 环境/命令要点

- 编译：`cd <test>/.nested-wt && CARGO_HOME=<test>/.cargo-home CARGO_TARGET_DIR=<test>/.nested-target cargo build`
- test-client：`AUTOMATE_NO_FULLSCREEN=1 RUST_LOG=info timeout N .nested-target/debug/automate .nested-target/debug/automate-test-client`
- wine bevy：`WINEPREFIX=<test>/.wine WINEDEBUG=-all AUTOMATE_NO_FULLSCREEN=1 RUST_LOG=info timeout N .nested-target/debug/automate wine <test>/bevy-input-client-win/bevy-input-client-test.exe`（wine 启动慢，等 20-25s）
- linux bevy：`BEVY_NO_RENDER=1 AUTOMATE_NO_FULLSCREEN=1 RUST_LOG=info timeout N .nested-target/debug/automate <test>/bevy-input-client/bin/bevy-input-client`
- control plane：端口读 `<fakehome>/automate/port`；命令 `screenshot <path>` / `click <x> <y>` / `k <name>` / `m <x> <y>` / `t <text>` / `c`（执行）/ `stop`
- 进程管理：`pgrep -x automate` / `pgrep -x wineserver` 精确 kill；禁用 `pkill -f`