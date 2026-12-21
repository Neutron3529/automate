# Changelog

本项目所有显著变更记录于此（格式保持简单：日期 + 条目）。

## 2026-12-21

### rec-gui 四 BUG 修复 + 录制格式 v2（主人 BUG 报告）

主人报告 rec-gui 四个 BUG，逐一修复；其中 BUG 2/4 涉及录制格式语义，
升 `RECORDING_VERSION` 1 → 2（v1 文件不再支持：回放/加载报 Version 错误，
需重新录制——旧文件本就带重复 Button 缺陷）。

- **BUG 1：Button press/release 重复记录（第二次 delta=0）→ 按钮修复**——
  根因调查实锤：主人录制文件每次点击 press×2 + release×2、重复条 delta≈0，
  与「同一输入事件喂 Recorder 两次」吻合；先做的防御修复（tap_key 去重）
  经主人环境复现**无效**，根因确认在输入本身（输入源对一次点击发多次
  button 事件），防御修改已回退。改为**按钮修复**：新增 `RecordEvent::Click`
  指令 + `rec_core::edit::merge_clicks`——「裁剪 motion」按钮加「点击合并」
  开关（两后端，默认开），开启时把连续的 press/release 配对去重合并成单个
  Click（连续相同 (btn, pressed) 去重；第 k 个 press 配第 k 个 release；
  坐标以 press 为准，主人裁定；press/release 之间有 motion 的 drag 不合并，
  drag 处理见近期 TODO）。Click 回放语义（`expand` 展开）：press 之前先
  发 motion(x,y)，经过 min(10ms, duration/3) 后 press（`CLICK_PRESS_DELAY_MS`
  入 consts），duration 结束时 release。测试：merge_clicks×7 + Click 展开×3。
- **BUG 2：Button 记录鼠标位置 + 回放先 motion 再 button**——`RecordEvent::Button`
  加 `pos: Option<[f64; 2]>`（serde default 兼容无坐标 Button）：录制端
  记录点击时鼠标位置（去掉「Button 前补 Motion」旧机制）；回放（rec-core
  `inject_plan` + automate `inject_event`）先 motion 到 pos 再注入 button；
  裁剪锚点坐标优先用 Button.pos；GUI「插入 Button」带当前鼠标位置（shm
  读端）。
- **BUG 3：delta 时间直接/批量编辑**——新增 `rec_core::edit::set_delta_ms`
  （Motion/Button/Key/Mark 的 delta_ms 与 InterpMotion 的 duration_ms）；
  两渲染后端参数区加 delta 输入框（ms），「应用参数」对选区内事件批量
  设置（单选 = 直接编辑、shift 多选 = 批量编辑；LoopStart/LoopEnd/
  ScaleGap 无时间增量自动跳过）。
- **BUG 4：loop 渲染层级 + 两条指令 + 选区首尾包裹**——`Loop { count }`
  拆成 `LoopStart { count }` + `LoopEnd` 配对：回放展开按配对段重复
  count 次（支持嵌套，内层先展开；未配对标记防御性忽略 + validate 报错）；
  GUI「添加循环指令」改为「包裹选区为循环」（选区第一条之前插 LoopStart、
  最后一条之后插 LoopEnd，无选区报错）；事件列表渲染层级（loop 内事件
  缩进 + 略深背景，LoopStart/LoopEnd 用 ▶/◀ 标记 + 特殊色区分何时开始/
  结束；GPUI margin 缩进 / iced 空格缩进）。
- **顺手修：Recording 态修饰键泄漏**——主人录制文件实测出现
  `key: "keycode:56"`（Alt 键）Key 事件：Arming 态修饰键有过滤、Recording
  态却直接 record。修复：Recording 态修饰键也走 apply_modifier（只维护
  mods 集合不记录），组合键语义与 Arming 态一致。
- 测试：rec-core 34（新增 Button pos / 重复喂入 / 修饰键过滤 / 循环配对
  展开 / 嵌套 / 未配对防御 / pos 回放）/ automate 93 / rec-gui 14 ×
  iced+gpui 两 feature / record_smoke 7 用例全过；rec-gui 两 feature
  clippy 零警告。

### 录制编辑界面增强（主人需求，6 个功能）

- **录制格式改时间增量语义**：`RecordEvent` 的 `ts_ms`（绝对事件时间）改为
  `delta_ms`（本事件与上一个事件之间的时间增量；第一个事件 = 与录制起点间隔）。
  持续事件（sleep / InterpMotion）的增量即事件持续时间。录制器维护增量基准、
  回放展开改 delta 累加、循环展开改「重复段首事件 delta 置 0 紧接上一段」语义、
  `trim` 改前缀累加绝对时间、`validate` 移除 ts 单调检查；automate / tools /
  rec-gui 构造点与 JSON 字段同步。
- **InterpMotion 裁剪指令**：新增 `RecordEvent::InterpMotion { x0, y0, x1, y1,
  duration_ms }`——起点 (x0,y0) → 终点 (x1,y1)，在 duration_ms 内线性插值发出
  motion 事件；回放展开按 16ms 步长插值（gap_scale 作用于 duration）。
- **裁剪算法**：`rec_core::edit::trim_motion_to_interp()`——生效区域（选区或
  全部代码）内相邻点击事件（Button/Key press，含鼠标位置锚点）逐对合并 motion
  → InterpMotion；起点/终点 = 点击事件发生时鼠标位置（需求 3.4 批量兼容），
  duration = 段内被删 motion 的 delta 跨度（点击事件时刻不变）；「首尾 motion」
  开关（需求 3.3）：开 = 首事件为 motion 以它为起点、尾事件为 motion 以它为
  终点，关 = 删除第一个点击事件之前 / 最后一个点击事件之后的 motion。
- **批量选取**：编辑界面 shift 点击扩展选区（`Selection` 锚点/焦点闭区间，
  两个后端共享）；删除 / interp / 移动 / 插入 / 应用参数全部批量兼容；
  GPUI 版按 `ClickEvent` 修饰键判断，iced 版监听 `ModifiersChanged` 维护
  shift 状态（iced 鼠标事件不带修饰键）。
- **裁剪 GUI**：编辑 tab「裁剪 motion」按钮（有选区 = 选区内部生效、无选区 =
  全部代码生效）+「首尾 motion」bool 开关（绿开 / 灰关）。
- **添加循环指令按钮**：选区末尾之后插入 `Loop{count}`（count = 参数区 loop
  输入框），回放时它之前的段（选区段）重复 count 次。
- **调试播放**：编辑 tab「调试播放」区域——播放 = 编辑器当前录制转 BatchPlan
  发送回放（无需保存文件），停止 = 全局停止；高效调试编辑结果。
- 测试：rec-core 26（裁剪 11 + InterpMotion 展开 3 + 既有 12）/ rec-gui 14 /
  automate lib 93 / record_smoke 全过；两个渲染后端编译零警告。

### rec-gui 重排版（主人需求）

- **区域命名分组**：每个功能区域 = 分组标题（命名）+ 说明文字 + 控件行；
  两个 stop 分属「录制（rec）」与「控制（clicker）」区域并各自命名
  （`rec stop` / `全局停止`），消除混淆；mark start/end 保留（录制中打标记，
  导出后可按 Mark 裁剪），靠区域说明 + tips 消除与 arm/stop 的观感重复。
- **标签页**：「录制 / 控制」与「编辑」两个 tab（rec 编辑功能独立，不与
  录制/发送简单命令混排）；日志区常驻底部（两 tab 共享反馈）。
- **按钮悬停提示**：GPUI 版原生 tooltip（`TipView` 实体承载文本）、iced 版
  tooltip widget（`tooltip::Position::Bottom`）；每个按钮配中文说明。
- **路径输入框自适应**：端口目录 / 任意命令 / 录制路径随窗口缩放
  （GPUI `flex_1` / iced 默认 `Length::Fill`），短字段（host/port/speed/
  loop/gap/pacing/key）保持固定宽。
- **鼠标位置显示**：shm 读端（[mouse_shm.rs](crates/rec-gui/src/mouse_shm.rs)）
  接入两个渲染后端——GPUI spawn 轮询循环 / iced subscription 后台线程，
  50ms 轮询 seqlock 读，**值变化才刷新**（按需刷新，不变零重绘）；
  automate 重启（pid 变化）自动重开映射，未启动显示「未连接」。
  （原 TODO「rec-gui 显示鼠标位置」条目完成，直接移除，不在 TODO 标注。）
- **clear 按钮**：新增残留检测/清理——程序启动时与点击灰色按钮时检测
  automate 不正常退出残留（新模块 [cleanup.rs](crates/rec-gui/src/cleanup.rs)：
  `ports/<port>` + `/dev/shm/automate-mouse-*`，pid 不存活或 pid 被复用非
  automate 判残留），有残留置红，点红清理残留文件并恢复灰色。
- **共享层**：新增 `crates/rec-gui/src/cleanup.rs`（残留检测 + 清理 + 5 单测，
  并行测试竞争已 robust 化）；`mouse_shm.rs` 的 `discover_pid` pub 化、
  `MouseShmReader` 增加 `pid()` 字段与方法；`consts.rs` 新增轮询间隔与
  clear 按钮颜色常量（GPUI 专用颜色常量在 gpui_ui.rs 本地）。
- 两个渲染后端（iced 默认 / gpui feature）功能对齐，`cargo check` /
  `cargo test` 两个 feature 全过、零警告。

### READ_ONLY_DIRS 语义修正（主人需求）

- **目录映射替代只读目录**：`READ_ONLY_DIRS` / `AUTOMATE_READ_ONLY_DIRS` 格式由
  `dir1:dir2`（src=dst 只读挂载）改为 `src1=>dst1:src2=>dst2`（宿主路径=>沙箱路径
  的只读映射）；默认值 `/game` → `/game=>/game`（行为不变）。
- `parse_read_only_dirs()` 改名 `parse_ro_bindings()`，返回 `(src, dst)` 对；
  launcher.rs 的 bwrap 参数由 `--ro-bind dir dir` 改为 `--ro-bind src dst`。
- README 表格与示例同步更新；seat_smoke 的 bwrap 参数校验改为核对 `--ro-bind src dst` 序列。
