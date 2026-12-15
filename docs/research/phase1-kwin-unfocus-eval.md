# 阶段 1 评估报告：KWin 窗口失活检测机制

> automate rec 架构重构阶段 1 交付物（2026-12-11）。
> 需求来源：主人指令「过滤 wl_pointer.leave/wl_keyboard.leave + KWin 窗口失活事件；
> focus/unfocus 生成 rec 命令（rec 子线程响应，不放入录制 json）」。
> 本报告评估「automate 怎么检测窗口失活（unfocus）」的候选机制 + 可行性 + 推荐方案。
> 结论先行：**推荐用标准 wayland 事件（wl_keyboard.leave 为主要 unfocus 信号）**，
> KWin 私有协议（org_kde_plasma_*）作为远期增强候选，阶段 1-3 不引入。

## 1. 调研方法

- **实测日志证据**：`<test>/wl_debug_direct.log`（38029 行，es2gears 直连 KWin
  的 WAYLAND_DEBUG 日志，KWin 6.8.3）+ `<test>/wl_debug_proxy.log`（经 proxy）。
- **协议清单**：KWin 6.8.3 的 global 广播（日志 07:51:48 段）+ 宿主机
  `/usr/share/wayland-protocols/`（stable/staging/unstable）+
  `/usr/share/wayland/wayland.xml`。
- **既有文档**：automate 的 TODO.md 条目 2.5（es2gears 聚焦/节流卡点）、
  DESIGN.md 8.13、`<test>/rec-arch-design.md`（rec 架构重构设计草案）。

## 2. 关键实测证据（KWin 激活/失活信号）

### 2.1 标准事件：wl_keyboard.enter/leave + wl_pointer.enter/leave

`wl_debug_direct.log` 实测（es2gears 直连 KWin，窗口激活/失活时间线）：

```
[07:51:48.790398] wl_keyboard#16.enter(421458, wl_surface#7, array[0])   ← 窗口激活
[07:51:50.282372] wl_pointer#19.enter(421463, wl_surface#7, 2.43, 133.19) ← 指针进入窗口
[07:51:50.319081] wl_pointer#19.leave(421464, wl_surface#7)               ← 指针离开窗口
[07:51:52.999360] wl_keyboard#16.leave(421468, wl_surface#7)              ← 窗口失活
[07:51:54.012416] wl_keyboard#16.enter(421479, wl_surface#7, array[0])   ← 窗口再次激活
```

**结论（实锤）**：KWin 对 client 的窗口激活/失活信号就是标准 wayland 事件——
- **窗口激活** → `wl_keyboard.enter`（键盘焦点进入窗口 surface）；
- **窗口失活** → `wl_keyboard.leave`（键盘焦点离开窗口 surface）；
- 指针进入/离开窗口 → `wl_pointer.enter` / `wl_pointer.leave`（与键盘焦点独立）。

与 TODO.md 2.5 的既有记录一致：「KWin 直连时稳定激活 es2gears 窗口
（keyboard.enter 启动后 0.42 秒到达，5 次全中）」——keyboard.enter 就是 KWin
激活窗口的信号，automate 侧可直接识别。

### 2.2 KWin 私有协议 global 清单（KWin 6.8.3 实测）

日志 07:51:48 段 KWin 广播的私有协议（节选）：

| global | 版本 | 说明 |
|---|---|---|
| `org_kde_plasma_window_management` | 21 | 窗口管理协议（activate_window/close_window 等请求 + 窗口列表事件） |
| `org_kde_plasma_activation_feedback` | 1 | 激活反馈协议（KWin → client 的激活通知） |
| `org_kde_plasma_shell` | 8 | plasma shell 协议 |
| `org_kde_plasma_virtual_desktop_management` | 4 | 虚拟桌面管理 |
| `org_kde_kwin_appmenu_manager` | 2 | 应用菜单 |
| `org_kde_kwin_server_decoration_manager` | 1 | 服务端装饰 |
| `org_kde_kwin_shadow_manager` | 2 | 阴影 |
| `org_kde_kwin_dpms_manager` | 1 | DPMS 电源管理 |

**宿主机无这些协议的 xml**：`/usr/share/wayland-protocols/` 只有标准协议
（xdg-shell/linux-dmabuf/pointer-constraints/text-input 等），KWin 私有协议 xml
在 KWayland 库仓库（invent.kde.org/libraries/kwayland，需登录/独立源码），不在
automate 的 build.rs 生成源（`/usr/share/wayland/wayland.xml` +
`/usr/share/wayland-protocols/**/*.xml`）里 → **interface.rs 生成表不含任何
org_kde_plasma_\* 接口**（实测确认：`by_name("org_kde_plasma_window_management")`
返回 None）。

## 3. 候选方向逐一评估

### 候选 A：标准 wl_keyboard.enter/leave（+ wl_pointer.enter/leave）

- **机制**：见 2.1 实测。窗口激活 → keyboard.enter；失活 → keyboard.leave；
  指针进出窗口 → pointer.enter/leave。
- **可行性**：✅ **完全可用**。零私有依赖（标准协议、interface 表已有）、
  proxy 转发线程已能识别（阶段 1 的 `focus::classify_event` + `FocusState`
  跟踪已落地）、与现有 input gate / tap / 注入机制天然兼容。
- **限制**：
  - `pointer.leave` 只表示指针离开窗口，**不等于窗口失活**（鼠标移出窗口但
    窗口仍有键盘焦点是常态）；unfocus 判定应以 `keyboard.leave` 为主信号，
    `pointer.leave` 为辅助（指针离开 + 键盘离开 = 完整失活）。
  - 窗口失活的「原因」不可见（KWin 为什么不激活/为什么失活，标准事件不带
    原因）——但这不影响过滤需求（过滤只看事件本身）。
- **评估**：**推荐方案**（阶段 1-3 主方案）。

### 候选 B：org_kde_plasma_window_management（KWin 私有，v21）

- **机制**：KWin 的窗口管理接口（KWayland server 端），供窗口管理工具
  （plasma 面板、KRunner 等）使用。提供窗口激活/关闭/移动等请求
  （activate_window/close_window/move_to_desktop/...）+ 窗口列表/工作区事件
  （activatable_windows_changed/...）。窗口对象通过 `get_window(serial)`
  （**已 deprecated**）或 `get_window_by_handle(handle)` 获取；org_kde_plasma_window
  对象理论上带窗口状态（active/minimized 等 bitfield）事件/请求（KWayland
  org-kde-plasma-window-v1.xml，**具体事件名/语义需核对 xml 后确认**）。
- **可行性**：⚠️ **可用但成本高、破坏透明性**：
  1. 宿主机无 xml → 需手工引入协议定义（扩展 build.rs 源或手写接口表），
     违背「自写 wire 层 + 宿主机 xml 生成」的既有设计（防供应链攻击裁定）；
  2. proxy 需额外绑定 management 接口 + 拿窗口对象（get_window deprecated，
     需 window 事件拿 internal_window_id——TODO.md 2.5 已记录此坑）；
  3. 事件发给的是绑定 management 的 client（proxy），**不是 app 的窗口对象**
     ——检测的是「全局窗口状态变化」，需要 proxy 自己维护窗口 ↔ app surface
     的对应关系（内部窗口 id ↔ surface 映射，复杂度高）；
  4. 绑定私有协议让 proxy 依赖 KWin 版本（v21 是 6.8.3 的版本，跨版本可能漂移）。
- **评估**：不适合阶段 1-3。若将来要**主动激活窗口**（TODO.md 2.5 候选 A：
  `org_kde_plasma_window.set_state(active)`），可考虑作为增强（届时需先解决
  xml 来源 + window 对象获取）。

### 候选 C：org_kde_plasma_activation_feedback（KWin 私有，v1）

- **机制**：KWin 的「激活反馈」协议。基于 KWayland 文档/记忆：client 绑定后，
  KWin 在窗口被用户激活（如点击窗口标题栏/任务栏）时发激活通知事件，client
  可据此做聚焦提示（**具体事件名/方向/语义需核对 xml 后确认**；本喵无法访问
  invent.kde.org（需登录），GitHub 镜像未找到该 xml）。
- **可行性**：⚠️ **不确定**：
  1. 同样无 xml（同候选 B 的 xml 来源问题）；
  2. 语义存疑：该协议更像「用户交互激活通知」（feedback = 反馈），未必覆盖
     「窗口失活」方向（失活可能不发）；
  3. 即使可用，也是全局通知（非 per-surface），与候选 B 一样需要窗口映射。
- **评估**：待验证，不推荐现阶段用。若主人将来需要「窗口被用户激活」的精确
  信号（如游戏窗口点击聚焦检测），可先核对 xml 再评估。

### 候选 D：wl_surface / xdg_toplevel 相关事件

- **机制**：wayland 标准协议**无窗口失活事件**。wl_surface 只有 buffer/damage/
  preferred_buffer_scale 等事件；xdg_toplevel 只有 configure/close/
  configure_bounds/wm_capabilities（尺寸/关闭/能力，无激活状态）。
- **可行性**：❌ **不可行**（标准协议无此信号，KWin 也不通过 xdg 事件表达
  失活）。
- **评估**：排除。

### 候选 E：KWin 窗口管理事件（综合）

- **机制**：KWin 私有事件里与「窗口状态变化」相关的还有
  org_kde_plasma_virtual_desktop_management（工作区切换，窗口随工作区失活）等。
- **可行性**：⚠️ 同候选 B/C（xml 来源 + 透明性问题），且工作区切换失活是
  间接信号（keyboard.leave 已覆盖）。
- **评估**：不推荐。

## 4. 推荐方案

**阶段 1-3：用候选 A（标准事件）作为 unfocus 检测主方案**：

1. **unfocus 主信号**：`wl_keyboard.leave`（窗口失活）；
2. **unfocus 辅助信号**：`wl_pointer.leave`（指针离开窗口；单独出现不等于
   失活，与 keyboard.leave 合并判定）；
3. **focus 信号**：`wl_keyboard.enter` / `wl_pointer.enter`；
4. 阶段 1 已落地：`src/proxy/focus.rs` 的 `FocusEventKind`（四事件标识）+
   `FocusState`（pointer_focus/keyboard_focus/focused_surface 跟踪）+
   `conn.rs` 的 `track_focus_event`（forward_kwin_event 在 input gate 之前
   调用，真实输入 enter/leave 更新跟踪）。
5. **阶段 3 过滤语义建议**（结合主人需求「focus 默认不过滤、unfocus 默认过滤」）：
   - `FocusFilter::allow(ev)` 默认实现：`ev.kind.is_focus()` → true（放行）、
     `ev.kind.is_unfocus()` → false（过滤）；
   - 可配置：主人要求「提供一条命令修改 focus/unfocus 的过滤」——建议控制
     平面加 `focus_filter` 指令（如 `focus_filter {unfocus: bool, focus: bool}`
     或 `focus_filter on/off`），阶段 3 实现时与 rec 命令通道复用；
   - **注意**：过滤 `keyboard.leave` 会让 app 收不到「窗口失活」事件 → app
     可能继续以为自己有焦点（KWin 节流未聚焦窗口的行为在 KWin 侧，app 侧
     表现取决于 app 对 leave 的处理）。这正是主人要的「unfocus 过滤」语义
     （回放时保持游戏聚焦），阶段 3 按此实现即可。

**远期增强（阶段 3+ 视需求评估）**：候选 B/C（KWin 私有协议）——仅当标准
事件不够用（如需要主动激活窗口、需要精确的窗口状态 bitfield、需要检测
「用户点击激活」）时再引入，前提是先解决 xml 来源（手工 xml 或扩展 build.rs
生成源）+ 窗口对象映射。

## 5. 对阶段 3 的接口基础（已落地）

阶段 1 为阶段 3 打好的接口（`src/proxy/focus.rs`）：

- **标识**：`FocusEventKind { PointerEnter, PointerLeave, KeyboardEnter,
  KeyboardLeave }` + `is_focus()` / `is_unfocus()`（阶段 3 过滤默认语义依据）；
- **事件**：`FocusEvent { kind, surface }`（surface = app 面 id，to_server
  映射后；`has_surface()` 供阶段 3 按需判断）；
- **状态跟踪**：`FocusState { pointer_focus, keyboard_focus, focused_surface }`
  + `apply(kind, surface)`（真实输入更新）+ `clear_surface(surface)`（对象
  销毁清理）；
- **过滤钩子**：`FocusFilter` trait（`allow(ev) -> bool`，阶段 3 接线：
  unfocus 默认过滤、focus 默认不过滤、可配置）；
- **rec 命令钩子**：`FocusRecorder` trait（`on_focus(ev)`，阶段 3 接线：
  focus/unfocus 生成 rec 命令交 rec 子线程，不进 Recorder 的 events /
  录制 json）；
- **接线点**：`conn.rs` 的 `track_focus_event`（forward_kwin_event 在 input
  gate 之前调用）——阶段 3 在此处追加 Filter 判断 + Recorder 回调即可，
  识别/跟踪逻辑不用动。

## 6. 遗留问题（供后续阶段参考）

1. **KWin 经 proxy 不稳定激活窗口**（TODO.md 2.5 根因未解）：es2gears 经
   proxy 时 keyboard.enter 到达不稳定（有时 0.21s、有时 5s+），与本报告
   「检测机制」无关（检测机制本身 OK），是 KWin 对 proxy client 的激活
   决策问题（focus stealing prevention / 窗口映射时序 / client pid 识别）。
   阶段 3 过滤逻辑若依赖「keyboard.enter 一定到达」，需先解决此问题
   （或接受「到达与否不影响过滤正确性」——过滤只处理到达的事件）。
2. **org_kde_plasma_\* 协议 xml 语义**：候选 B/C 的具体事件名/方向/状态
   bitfield 需核对 KWayland xml（invent.kde.org 需登录；GitHub 镜像未找到），
   引入前先补调研。
3. **pointer.leave 与 keyboard.leave 的合并判定**：阶段 3 过滤时，是否
   「只有 keyboard.leave 才算 unfocus」还是「pointer.leave 也算」，需结合
   主人对「unfocus 事件」的定义确认（rec-arch-design.md 待确认细节 1 的
   A/B 选项；本报告按「A 为主 + KWin 失活 = keyboard.leave」推荐）。