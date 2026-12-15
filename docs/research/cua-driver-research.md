# cua-driver 调研笔记（agent-7）

> 日期：2026-12-13
> 任务：主人指示「调研 cua_driver 看看这条路是否更容易些」（嵌套合成器方向之后的备选评估）
> 调研对象：[trycua/cua](https://github.com/trycua/cua) 的 Cua Driver（`libs/cua-driver`，Rust，MIT）
> 结论先行：**对 automate 的目标（KWin 桌面上控制 PvZ + 截图）不是更容易的路**，理由见 §4；但有可借鉴点（§5）。

## 1. cua-driver 是什么 📦

- trycua/cua 仓库（35k+ stars）的桌面自动化驱动：「inspect and operate native desktop apps and browsers on macOS, Windows, and Linux」。
- 形态：MCP（stdio）/ CLI（`cua-driver call`）/ SDK（Python `cua_driver`、TS `@trycua/cua-driver`），统一走 C ABI + UniFFI。
- 核心工具：`get_window_state`（窗口树 + 截图）、`get_desktop_state`（全屏截图）、`zoom`、输入动作（click/key/scroll/drag/type）。
- 安装：`/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"`（独立产品，不需要 VM/sandbox）。
- License：Driver 本体 MIT；可选 perception 扩展（OmniParser）AGPL-3.0。

## 2. Linux 支持状态（action-support.md 权威账本）📊

| 环境 | 状态 | 输入路径 | 截图路径 |
| --- | --- | --- | --- |
| X11/Openbox | ✅ 116/116 全过 | XTest 指针/键盘 + GTK3 AT-SPI | X11 capture |
| Sway/wlroots | ✅ 116/116 全过 | libei/portal（focus-bound） | ext-screencopy |
| niri | ✅ 132/132 全过 | niri IPC（FocusWindow + virtual keyboard） | niri IPC / ext-toplevel |
| GNOME/Mutter | ✅ 31/31 GTK3 | portal/libei + WinRects helper | stage capture |
| **KDE/KWin** | ⚠️ 实验性（headless harness，非 canonical matrix） | portal/libei **focus-bound** + **Cua KWin helper input gate（protocol 2，KWin 插件，需 host build）** | org.kde.KWin.ScreenShot2（`cua-driver kwin-capture on`） |
| nested cua-compositor | ⚠️ experimental（shared run 还有 10 failures） | 控制 socket（CUA_INJECT_SOCKET） | scene subtree offscreen + memfd SCM_RIGHTS |

## 3. KWin 路径细节（对 automate 环境最关键）🔑

automate 宿主环境 = **KWin 6.8 wayland**。cua-driver 的 KWin 适配（`platform-linux/src/wayland/kwin_*.rs`）：

### 3.1 截图：可用 ✅
- `org.kde.KWin.ScreenShot2.CaptureWindow` + Plasma window management UUID：精确窗口截图（被遮挡也能截、不激活目标）。
- KWin 6.8+ 无接口限制（「Any executable of the same user」）；6.7 及更早需要 desktop entry + kbuildsycoca6。
- 开关：`cua-driver kwin-capture on`（默认 off，写 `~/.cua-driver/kwin-window-capture`）。
- 桌面截图：`CaptureWorkspace`（逻辑像素、全输出）。

### 3.2 输入：门槛高 ⚠️
- KWin 的 portal/libei 路径是 **focus-bound, not window-bound**：「activation plus read-back alone cannot stop focus changing before KWin processes the input」。
- **Foreground raw input 必须加载 Cua KWin helper 的 input gate（protocol 2）**：一个 KWin 输入过滤器，让驱动自己的 libei 事件只到达目标窗口（及其 transient），其余 hold 住（`input_interrupted`）。
- helper 是 **ABI 特定的 KWin 插件，目前只能 host build**（「The ABI-specific helper remains optional and is currently obtained by a host build」）——对主人的 KWin 6.8 + NVIDIA 环境要自己编译对应版本的插件。
- **background raw input 永远 refused**；没有 gate 时 foreground 也 refused（`foreground_unavailable`）。
- 对游戏控制的含义：PvZ 需要持续按键/点击，foreground-only + focus-bound + gate 依赖，输入可靠性存疑。

### 3.3 nested cua-compositor（同类架构，experimental）
- 机制（`cua_compositor_capture.rs`）：compositor 把目标 toplevel 的 scene subtree（surface/subsurfaces/popups）渲染到 offscreen buffer，经控制 socket（`CUA_INJECT_SOCKET`）用 SCM_RIGHTS 传 memfd（ARGB8888）回驱动。
- 协议：hello 握手 → `s <pid>` → `image <w> <h>` + memfd / `err <reason>`。
- 卖点：「a window stacked above the target never shows and the target is never focused or raised to be captured」。
- 状态：experimental，shared run 26/36（10 failures 未修完），「This private route is not evidence of a stock-Wayland capability」。

## 4. 对 automate 的评估：是否更容易？❌

automate 的目标（TODO.md / nested-compositor-notes.md）：控制 PvZ（wine/proton 游戏）——输入注入到游戏窗口 + 截图游戏画面；选嵌套合成器方向是为了绕开 proxy 架构的三大痛点（多 fd 路由、KWin focus 策略、NVIDIA tiled dmabuf 截图）。

| 维度 | automate 嵌套合成器（现状） | cua-driver KWin 路径 | 评估 |
| --- | --- | --- | --- |
| 截图 | 合成器内部 readback（已 PASS，CPU 可读） | ScreenShot2（KWin 6.8 可用） | 打平（cua 的截图反而更省事，但 automate 已解决） |
| 输入注入 | 合成器直接控制 client（focus-FREE per-surface，已 PASS） | libei focus-bound + helper gate + host build + foreground-only | **automate 明显更优** |
| 游戏适配（PvZ/DirectInput） | 合成器掌控路由，多 fd 问题消解 | KWin 桌面上控制 wine 窗口，focus 竞争 + 转发限制 | automate 更优 |
| 成熟度 | 核心路径已验证（agent-6 验收） | KWin 实验性 / nested experimental | automate 更优 |
| 跨平台/工具面 | 无（Rust 自研） | MCP/CLI/SDK 成熟、X11/Sway/niri/GNOME 验证充分 | cua 更优（但 automate 不需要） |

**结论**：cua-driver 在 KWin 上的输入注入门槛（helper + gate + host build + foreground-only + focus-bound）对「游戏持续输入」这个核心需求不友好；它的 nested cua-compositor 跟 automate 的嵌套合成器是同类东西且更不成熟。**这条路不是更容易的路**。

## 5. 可借鉴点 💡

1. **nested cua-compositor 的截图协议**：scene subtree offscreen + memfd SCM_RIGHTS + 行协议（hello/`s <pid>`/`image w h`/`err reason`）——跟 automate 的 readback 同类，其「被遮挡也能截、不需要 focus」的语义和 refusal 契约可参考。
2. **libei 实现**（`wayland/libei.rs`，119KB）：wayland emulated input 的标准化方案（KWin/GNOME 系输入注入），如果 automate 未来要做「合成器外」的输入路径可参考。
3. **capture_id / 坐标帧 / refusal 契约**：cua 的「screenshot 帧绑定动作授权」「logical/physical 坐标帧统一」「exact refusal codes」设计，对 automate 的 control plane（screenshot/click/key 命令）有借鉴价值。
4. **KWin ScreenShot2 协议细节**（`kwin_capture.rs`，52KB）：如果 automate 想截 KWin 桌面上的窗口（而不是嵌套合成器内的），这是现成方案。

## 6. 参考资料 🔗

- 仓库：https://github.com/trycua/cua（`libs/cua-driver`）
- 行为账本：`libs/cua-driver/docs/action-support.md`
- KWin 适配：`libs/cua-driver/docs/kwin-window-capture.md` + `rust/crates/platform-linux/src/wayland/kwin_*.rs`
- Linux 验证：`libs/cua-driver/docs/linux-desktop-validation.md`
- 安装：`https://cua.ai/driver/install.sh`

## 7. 建议 🎯

- **继续嵌套合成器方向**（automate 已验证核心路径，比 cua 的同类实现成熟）。
- 若后续需要「截 KWin 桌面窗口」能力（比如对比验证），可单独借鉴 ScreenShot2 协议，不必引入 cua-driver 整体。
- 若主人想实际试跑 cua-driver（安装 + `kwin-capture on` + 截 KWin 桌面窗口），可以先做只读验证（截图路径无门槛），输入路径（helper/gate）门槛高暂缓。