# TODO — automate 未完成工作（交接清单）

> 主人裁定 2026-12-10：后续任务由其他 agent 接手；本文件记录未完成目标防止遗忘。
> 踩坑记录见 [PITFALLS.md](PITFALLS.md)；诊断工具已移 `tools` branch（本体 master 不含）。

## 中期目标（优先）
- [ ] **编辑录制内容的图形界面**：recording.rs 录制内容的编辑 UI（时间线/轨道编辑、mark/片段调整、导出）。
  - 现状：recording.rs 有结构化录制/回放（rec/ arm/mark/stop/export/replay 指令、控制平面 DSL）；control_smoke 覆盖回放语义。GUI 编辑器未做。

## FPS / 性能
- [ ] **解除 vsync 限制查真实帧率**：fps 被 vsync 限制（~299/300Hz）说明不了问题；找解除 vsync 的办法（应用侧 __GL_SYNC_TO_VBLANK=0 / GLX_EXT_swap_control off / Vulkan present off 等）测真实帧率；FPS 波动可能是初始化导致。
  - 现状：rootful glxgears ~282 vs KWin 对照 ~299（均 vsync 限制）；真实帧率未测。

## 远期目标（主人裁定暂不做，中期优先）
- [ ] **rootless -wm client 方案**：bridge Xwayland rootless 模式 WM 深挖。-wm fd 机制验证 redirect 权限可行，但「-wm client 后续 X 客户端连接卡 poll」深层坑未解（Xwayland 事件循环级，strace 被 Yama ptrace_scope=1 挡）。DESIGN.md 8.10 记录。
  - 现状替代：rootful（-geometry 物理 + -dpi + -fullscreen + 放置 WM client），工作正常。

## 已知局限 / 小问题
- [ ] **WM client 只做放置**（configure+map），不做焦点/移动/最小化等完整 WM 功能（rootful Xwayland 自身管焦点）；需完整 WM 体验再扩展。
- [ ] **xmessage 手动直跑字体问题**（Missing charsets 退出），经 automate smoke 正常（环境差异，不影响修复）。
- [ ] **LD_PRELOAD 32 位 gameoverlayrenderer ELFCLASS32 error**：大概率无害/既有（正常 Steam 启动也有），未深查。

## 已完成参考（git log master）
f330e3c bridge X11 窗口放置修复 / 1667166 移除 PROTON_ENABLE_WAYLAND 注入 / 7435784 rootful 分辨率修复 / 3e5cb7c rootful 切换 / 13075d7 glamor 注入修复 / 1bd538b env 重构 / 0884f12 清理 smithay 依赖 / e7f992f 删死文件