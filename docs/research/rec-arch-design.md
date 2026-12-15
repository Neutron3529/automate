# rec 架构重构设计方案（待主人确认）

> 主人指令：重写 proxy/rec 逻辑。automate 开一个子线程负责处理指令（兼管端口），
> 给主线程发送模拟命令；子线程独立，CPU 吃满/sleep 不影响主线程。
> 主线程负责转发 + 过滤。rec-gui 做复杂 sleep/goto/循环/编辑逻辑。

## 1. 需求理解（主人原话梳理）

### 1.1 指令处理子线程（兼管端口）
- automate 开一个**子线程**负责处理指令，**兼管端口**（control plane 收批量指令）
- 由这个线程**给主线程发送模拟命令**（注入指令）
- 子线程独立：**CPU 吃满 / sleep 到地老天荒，都不影响主线程**（proxy 转发）
- **rec 录制由这个子线程完成**，录制结束时保存成 json

### 1.2 主线程（转发线程）的职责：转发 + 过滤
- **转发**：wayland 消息 KWin ↔ app（现有职责）
- **过滤**（新增）：
  - **回放开启时过滤键盘鼠标事件**（input gate，现有 set_input_gate 已有）
  - **无条件过滤窗口 unfocus 事件**
  - **focus 和 unfocus 都要额外做一份 rec 命令**（仅用于回放，不记录）
  - **focus 默认不过滤，unfocus 默认过滤**
  - **提供一条命令修改 focus/unfocus 的过滤**

### 1.3 批量指令格式
- **JSON + 循环次数**
- 循环次数非负，**0 = 无限循环**（或许用 `Option<NonZeroUsize>`）
- rec-gui 做 sleep/goto/循环展开逻辑，automate 接收展开后的批量指令

### 1.4 背景
- 主人之前提到「automate 需要控制窗口是否被聚焦，以避免某些游戏在后台不运行」
- 窗口 unfocus 事件会让游戏暂停（KWin 节流未聚焦窗口）
- 回放时需要重现窗口聚焦状态（focus/unfocus rec 命令），保持游戏聚焦

## 2. 当前线程模型（DESIGN.md 第 4 节）

| 组件 | 线程 | 说明 |
|---|---|---|
| ProxySeat listener | 独立线程 | accept 新连接 → 建 AppConn |
| 每条 AppConn 转发 | 独立转发线程 | 双 backend 消息派发 + Role 记账 + inject 队列 drain + tap 调用 |
| 注入调用方 | 任意线程 | inject_* 入队，转发线程 drain |
| 控制平面 | TCP 线程 | 收指令 → push Injection / 调 rec 指令 |
| 注入消费线程 | 独立线程 | drain InjectionQueue → conn.inject_key |
| 主线程 | calloop | launch 编排、事件循环、退出回收 |

## 3. 新架构设计（草案，待确认）

### 3.1 指令处理子线程（新增，兼管端口）
```
┌─────────────────────────────────────────┐
│ 指令处理子线程（兼管端口）                  │
│  - control plane 端口：收 rec-gui 批量指令 │
│  - 批量指令 JSON 解析 + 循环次数展开        │
│  - 按时间序调度（sleep/goto/循环）          │
│  - 给主线程（转发线程）发模拟命令           │
│  - rec 录制：录制结束时保存 json           │
└─────────────────────────────────────────┘
         │ 模拟命令（conn.inject_* 入队）
         ▼
┌─────────────────────────────────────────┐
│ 主线程（每条 AppConn 转发线程）            │
│  - 转发：wayland 消息 KWin ↔ app          │
│  - 过滤：                                  │
│    - 回放开启时过滤键鼠（input gate）       │
│    - 无条件过滤窗口 unfocus 事件           │
│    - focus 默认不过滤，unfocus 默认过滤    │
│    - focus/unfocus 额外做 rec 命令         │
│  - 执行模拟命令：execute_step → send       │
└─────────────────────────────────────────┘
```

### 3.2 批量指令 JSON 格式（草案）
```json
{
  "version": 1,
  "loop": 0,
  "events": [
    {"Motion": {"ts_ms": 0, "x": 100.0, "y": 200.0}},
    {"Button": {"ts_ms": 500, "btn": 272, "pressed": true}},
    {"Key": {"ts_ms": 800, "combo": {...}, "pressed": true}}
  ],
  "pacing": 1.0
}
```
- `loop`：循环次数，0 = 无限循环（`Option<NonZeroUsize>` 语义）
- `events`：展开后的指令序列（rec-gui 做 sleep/goto/循环展开）

### 3.3 focus/unfocus 过滤 + rec 命令（草案，待确认细节）
- **窗口 unfocus 事件**：指什么？（wl_pointer.leave/wl_keyboard.leave / KWin 窗口失活 / 其他）
- **focus/unfocus rec 命令**：格式是什么？记录到哪里？「不记录」指不记录到录制 json 还是别的？
- **过滤命令**：新增什么命令修改 focus/unfocus 过滤？

## 4. 待主人确认的细节

1. **「窗口 unfocus 事件」指什么**？
   - A. wl_pointer.leave / wl_keyboard.leave（指针/键盘离开 surface）
   - B. KWin 窗口失活事件（org_kde_plasma_window set_state / 窗口状态变化）
   - C. 其他

2. **「focus 和 unfocus 都要额外做一份 rec 命令（仅用于回放，不记录）」的确切含义**？
   - rec 命令的格式？记录到哪里（录制 json / 独立存储 / 内存）？
   - 「不记录」指不记录到录制 json 的 events，还是别的？
   - 回放时怎么用这份 rec 命令重现窗口聚焦状态？

3. **批量指令 JSON 的具体字段**？（上面 3.2 是草案，主人有具体格式要求吗）

4. **指令处理子线程和当前线程模型的关系**？
   - 替换「控制平面 TCP 线程 + 注入消费线程」，还是一个专门的处理指令的子线程（新增）？
   - 当前的 click/key/type/move 等单条指令还保留吗，还是全部走批量指令？

5. **rec 录制的子线程实现**？
   - 当前 Recorder 状态机（Arming/Recording）+ tap 捕获 → 保存 json
   - 新架构「rec 由子线程完成，录制结束时保存 json」——子线程怎么接管录制？
   - tap 捕获的输入事件还是转发线程内同步调用（DESIGN.md 铁律），子线程怎么拿到事件？

6. **本喵先出更详细的设计文档（含线程交互图 + 端口协议 + 迁移步骤），还是直接开始写代码**？

---

> 本喵理解主人要的是一个**职责清晰的新架构**：指令处理子线程（批量指令 + rec 录制 + 端口）
> 独立运行，主线程专注转发 + 过滤。这个调整比较大，本喵先把需求理解和设计方案整理成
> 文档，主人确认细节后再动手，避免方向跑偏。
