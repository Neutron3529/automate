# PvZ 键盘输入排查进展记录（2026-12-13）

## 🎯 根因确认：Alt 键状态 stuck 导致按键被当成 Alt 组合键

### 完整因果链（已实锤）
```
用户用 alt+tab 切换窗口（聚焦游戏/取消聚焦）
→ Alt 键按下事件到达 automate 嵌套窗口的 smithay seat（pressed_keys 记录 Alt + mods_state 带 Alt）
→ alt+tab 切出后焦点离开嵌套窗口，Alt 释放事件发给了新焦点窗口（桌面），automate seat 没收到
→ smithay seat 的 mods_state stuck 在 Alt 按下（pressed_keys 里的 Alt 没移除）
→ 后续所有注入按键的 wl_keyboard.key 事件 mods_depressed 都带 Alt（Mod1Mask）
→ xwayland 转成 X11 KeyPress state 0x0008（Mod1Mask = Alt）
→ wine 把按键当成 Alt+数字 组合键 → NtUserTranslateMessage 翻译成 WM_SYSCHAR（菜单加速键消息）
→ 游戏读的是 WM_CHAR（普通字符输入），收到 WM_SYSCHAR 不响应
→ 游戏对按键和点击都无反应
```

### 关键证据（wine WINEDEBUG=+key,+event,+x11drv,+dinput 日志）
- **61876 个按键事件全部 `state 0x0008`**（Mod1Mask = Alt），无任何正常按键（state 0x0000）
- `NtUserTranslateMessage -> PostMessageW(0x100a6, WM_SYSCHAR, ...) for L"3"/"5"/"2"/"9"`（WM_SYSCHAR 而非 WM_CHAR）
- `X11DRV_send_keyboard_input hwnd 0x100a6`（按键到达 wine 窗口，但被当 Alt 组合键处理）

### 验证（决定性）
- **注入 `k alt`（按下+释放）不能清除 stuck**（888 按键仍 WM_SYSCHAR）——stuck 的 Alt 不是简单注入 alt 释放能清的
- **用户手动清除 Alt 状态后（切到游戏物理释放 Alt），游戏立即开始重复 type 3529**——证明清除 Alt 后按键恢复 WM_CHAR，游戏正常响应！

### smithay mods stuck 机制（源码级）
smithay `src/input/keyboard/mod.rs` 的 `key_input`：
```rust
fn key_input(&mut self, keycode, state) {
    match state {
        Pressed => self.pressed_keys.insert(keycode),   // 记录按下
        Released => self.pressed_keys.remove(keycode),  // 移除释放
    };
    xkb.state.update_key(keycode, direction);
    if modifiers_changed { self.mods_state.update_with(&xkb.state); }
}
```
alt+tab 切出时 Alt 释放事件丢失 → pressed_keys 的 Alt 没移除 → mods_state stuck。

## 🔧 后续任务（主人指示 2026-12-13）

### 任务 1：给 automate 加 Pause 键窗口层级控制功能
需求：避免用户用 alt+tab 切换窗口（导致 Alt stuck），提供替代方案：
- **抬起 Pause 键时**：让 automate 窗口显示在所有窗口之下（最低 z-order）
- **automate 收到 unfocus 时**：让 automate 窗口正常显示（显示在有焦点的窗口之下）

### 任务 2：重新测试
用 Pause 键切换（不用 alt+tab），验证游戏能否正常响应键盘输入。

## 📊 排查路径存档
1. capture 截图正常（嵌套合成器 readback，不受 NVIDIA tiled 影响）
2. 按键注入链路排查：automate → xwayland → wine 链路通（X11DRV_KeyEvent / send_keyboard_input 到达）
3. wine 日志发现 WM_SYSCHAR（不是 WM_CHAR）+ state 0x0008（Mod1Mask Alt）
4. 定位 Alt stuck 根因（alt+tab 导致 mods_state stuck）
5. 用户清除 Alt 后游戏响应确认
## 🔧 实现与验证（方案 D：unfocus 自动重置，2026-12-13，commit b992f32）

### 实现（automate 侧，不改 wine/bevy client）
1. **winit.rs 事件循环**：加 `WinitEvent::Focus(false)` 分支——嵌套窗口
   失焦（alt+tab 切出）时调 `reset_modifiers_on_unfocus()`。
2. **state.rs 的 `reset_modifiers_on_unfocus`**（三步）：
   - **set_focus 到主窗口**（X11 非 junk 窗口）：确保 input_forward 有
     转发目标（keyboard 无 focus 时 smithay 不转发按键事件）。
   - **对 8 个常见修饰键注入 Released 事件**（LEFTALT/RIGHTALT/LEFTCTRL/
     RIGHTCTRL/LEFTSHIFT/RIGHTSHIFT/LEFTMETA/RIGHTMETA，evdev+8 域转换）：
     用 `keyboard.input(Forward)` 而不是 `input_intercept`——**关键**：
     xwayland/wine 侧自己跟踪 X11 修饰键状态（stuck 的 Alt Pressed 已在
     它们那边记录），只有收到 Alt 的 KeyRelease 事件才清除跟踪状态；
     intercept 不转发会导致 smithay 侧清干净了、wine 侧 state 仍带 Alt。
   - **`set_modifier_state(ModifiersState::default())` 兜底**：清除 xkb
     state 的 latched/locked/layout 残留 + mods_state 归零。
3. **control plane 加 `modsreset` 调试命令**：手动触发重置（与 unfocus
   自动重置同路径，Injection::ResetModifiers 入队 → apply_injections
   主线程执行）。

### 排查中的关键发现
- **只清 smithay 侧不够**：smithay 的 mods_state 清除后（0x8 → 0x0），
  wine 侧的 X11 KeyPress state 仍带 Alt（0x0008）——xwayland/wine 自己
  跟踪 X11 修饰键状态，需要 KeyRelease 事件到达它们那边才清除。
- **input_intercept vs input(Forward)**：intercept 只更新 smithay 内部
  状态不转发客户端；必须用 Forward 让 Released 事件经 wl_keyboard.key
  转发到 xwayland 的关联 surface。
- **验证工具的时序坑**：`c`（execute）循环未 stop 时后续命令的响应读取
  会时序混乱，验证 stuck/reset 链路要用干净序列（altstick → modsreset →
  注入验证）。

### 验证结果（WINEDEBUG=+key + 注入诊断日志）
| 阶段 | smithay mods_depressed | wine X11 state | 消息 | bevy KEY |
| --- | --- | --- | --- | --- |
| 制造 stuck（Alt 按下不释放） | 0x8 | 0x0008 | WM_SYSCHAR | — |
| reset 后注入 | **0x0** | **0x0000** | **WM_CHAR 281（无 WM_SYSCHAR）** | **1125（Digit3）** |
| 回归正常注入 | 0x0 | 0x0000 | WM_CHAR | 1699（k space） |

- reset 转发的 Alt Released 事件到达 wine（X11DRV_KeyEvent type 3
  keycode 64，state 0x0008 为释放前状态，X11 协议语义正常）。
- 真实场景（用户 alt+tab 切出）由 WinitEvent::Focus(false) 自动触发，
  无需手动 modsreset；modsreset 仅作调试入口保留。

### 状态
- commit **b992f32**（nested-compositor 分支）：state.rs + winit.rs +
  control/{device,mod}.rs，96 行新增。
- 编译通过；wine bevy 回归正常（KEY 注入 1699 事件，0 异常）。
