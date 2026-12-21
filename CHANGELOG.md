# Changelog

本项目所有显著变更记录于此（格式保持简单：日期 + 条目）。

## 2026-12-21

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
