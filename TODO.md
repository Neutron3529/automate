# TODO — automate 未完成工作（交接清单）

> 主人裁定 2026-12-10：后续任务由其他 agent 接手；本文件记录未完成目标防止遗忘。
> 踩坑记录见 [PITFALLS.md](PITFALLS.md)；诊断工具已移 `tools` branch（本体 master 不含）。

## 2026-12-12/13 会话工作（wayland-proxy 分支留档说明）

> 主人 2026-12-13 睡前指示：当前 proxy 架构代码留档到 `wayland-proxy` 分支，
> 新方向转向**嵌套合成器**（见下「新方向」）。本分支 = proxy 架构的完整存档。

### 本次会话已完成
- [x] **C 命令卡死 handle_client 修复**（原 2.1 待解项）：`execute` 循环检查全局
  `play_stop`（跨连接 stop 可中断卡死循环）+ 进入循环清标志。TCP 实测 + 84 lib 测试过。
- [x] **capture 截图修复（两件事）**：
  - 截图 ≤ 屏幕时旧行为写 err 不生成 png → 改存原图 png（主人指出 2560x512/1408x768
    应可截图；save_err 保留用于 cleanup_captures 清理旧文件）。
  - **NVIDIA dmabuf tiled/压缩布局**：调研 + 实验反推确认 NVIDIA 桌面 GPU 的
    `DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D`（GOB/sector/PageKind/SectorLayout bit
    重排 + ROP/3D/CDE 压缩）是专有格式、无公开规范，**CPU 解码不可行**。已实现
    「不可解码布局诚实报错」（nvidia_layout_error，不保存错乱图片），Linear 正常读。
    调研报告 <test>/capture-decode-research.md、修复报告 capture-tiled-fix-report.md。
- [x] **KWin 截图协议调研**（agent-5，报告 capture-screencopy-report.md）：KWin 6.8
  不支持 ext-image-copy-capture / wlr-screencopy（zkde_screencast 是 PipeWire 流语义
  不合）；D-Bus ScreenShot2 支持且实测正确（KWin device->download 做 GPU→CPU 转换，
  不受 NVIDIA tiled 影响）——但主人裁定新方向用嵌套合成器，proxy 集成搁置。
- [x] **按键注入验收**（主人指令的验收 1/2）：linux bevy client（KEY 18 + BUTTON 4）
  PASS；proton + windows bevy client 按键注入 ok（主人确认 windows 显示 key 指令）。
  验收脚本 <test>/verify_host.sh、报告 acceptance-report.md。
- [x] **windows bevy client 交叉编译**：x86_64-pc-windows-gnu，wine/proton 下可跑
  （Vulkan RTX 5090 渲染正常）；BEVY_NO_RENDER 模式仍有 init_asset panic（不影响验收）。

### 通不过的场景 / 非最优取舍（主人要求记录）
- [ ] **NVIDIA BLOCK_LINEAR_2D tiled/压缩 dmabuf 的 capture 截图**：proxy 架构下
  CPU 解码不可行（专有格式无公开规范），当前只能诚实报错。**嵌套合成器新方向下
  此问题自然消解**（合成器 readback CPU 可读）。
- [ ] **wine 双窗口 auto-rule 绑错连接**：console 窗口面积 > 游戏主窗口时
  auto-rule 按面积选连接会绑到 console，按键注入到 console 游戏收不到。当前靠
  `capture_select` 手工绑定正确连接。**嵌套合成器新方向下此问题自然消解**
  （合成器掌控所有 surface 的输入路由）。
- [ ] **PvZ（DirectInput 老游戏）按键响应**：注入命令返回 ok，但游戏界面是否响应
  未确认（capture 截图错乱看不到画面 + DirectInput 可能不读 wine 转发的消息队列）。
  主人拿按键问题简述去咨询 AI（多 fd 路由 + 注入无响应疑点），**嵌套合成器方向
  重点解决此问题**。
- [x] **删除 Clicker 命令（C 命令）的相关操作**（主人裁定 2026-12-15，**已完成**）：
  C/c/pop 命令已删除，execute 循环改造（删除 reset_labels + clicker_flag，指令结束
  清空 main），新增 run（文件，\n 分隔，# 注释）+ run_command（分号分隔）命令，
  parse_line_to_command 抽取复用，push_and_run 删除改 run_cmd（直接执行单条）。
  bevy client 验收 PASS（run / run_command / label/goto 循环 + stop 中断）。
- [x] **键盘注入没执行 BUG**（主人 2026-12-15 发现，**已修复**）：根因是多 app 连接
  （zenity + 游戏）场景下 keyboard_obj/pointer_obj 绑错（绑到 zenity 的 wl_keyboard
  而非游戏的）。修复：last_keyboard_object / last_pointer_object（代理转发键盘/鼠标
  事件时记录最近活动 object，注入往那里发）。commit 4e2d1c5。
- [ ] **loc 获取有误（surface 只能获取到 (0,0)）**（主人 2026-12-15 发现）：`l` /
  `location` 命令返回 loc: (0, 0)，原因不明。**短期目标**：debug loc 获取（可能在
  转发鼠标事件 wl_pointer.motion 的时候更新 loc）。loc 获取可能关系到回放是否准确。
- [ ] **capture 带鼠标位置与颜色修改（capture_with_pointing）**（主人 2026-12-15
  指示）：**短期目标**：新增 capture_with_pointing 命令，参数 x y [color]，color
  默认 0xFF000080（RGBA，alpha=0x80，支持 0xABCDEF80 或不带 0x 的十六进制）。
  截图完成后以传参 x,y 为中心画准星，允许模型检查某个点击坐标是否的确是自己希望
  的坐标。
- [ ] **png 格式截图（替代 ppm）**（主人 2026-12-15 指示）：**短期目标**：capture /
  capture_select / capture_with_pointing 改用 png 格式输出（ppm 格式可能导致图形
  尺寸过大）。
- [ ] **bevy BEVY_NO_RENDER 模式 init_asset panic**：无渲染模式缺 Shader asset
  初始化（RenderPlugin disable 后），手动 init_asset 时序不对仍 panic。不影响
  验收（验收用默认渲染模式），未深修。

### 新方向：嵌套合成器（主人 2026-12-13 指示，wayland-proxy 分支之后的开发线）
- **思路来源**：monochromatic-nested-wayland-session / cua-driver——合成器内部
  完全掌控输入路由（focus-FREE per-surface KEYBOARD injection、多指针注入）+
  截图 readback。
- **automate 早期就是 smithay 嵌套 compositor**（smithay 分支 commit 4face92，
  M0~M4 完整：handlers/compositor.rs、dmabuf.rs、xdg_shell.rs、grabs/、input.rs、
  winit.rs、state.rs），M6 才转向 proxy。新方向 = 回到/借鉴嵌套合成器架构。
- **要解决的问题**：多 fd 路由（wine 双窗口）、focus（KWin 焦点策略）、截图
  （NVIDIA tiled dmabuf）——嵌套合成器架构下都自然消解。
- **验收目标**（主人指示）：截图 / bevy 模拟键盘鼠标操作；优先功能完整，允许漏
  细节保证 bevy 测试通过；通不过的场景/取舍写本 TODO。
- **探索笔记**：<test>/nested-compositor-notes.md。

#### 2026-12-13 agent-6 会话进展（nested-compositor 分支）

- [x] **wp_presentation 集成**：PresentationState + delegate_presentation + 每帧
  feedback（60Hz fixed refresh + CLOCK_MONOTONIC）。wp-pres-test 客户端验证 PASS
  （global 广告 / bind / clock_id=1）。
- [x] **截图 readback**：control plane `screenshot`/`capture` 命令 + render_frame
  submit 前 ExportMem readback（Abgr8888 + 行翻转）+ png 写文件。test-client
  验收 PASS（2560x1545 RGBA PNG，测试图案方向正确）。
- [x] **按键注入**：keycode 域修复（evdev↔xkbcommon +8 错位，control plane 注入
  +8、input.rs 录制 -8）+ 单窗口 focus fallback（bevy NO_RENDER 窗口 bbox=0
  时 surface_under 落空）。test-client（k/click/t）+ bevy NO_RENDER
  （Space/KeyH/KeyI/BUTTON 272/FOCUSED）验收 PASS。
- [x] **bevy NO_RENDER 修通**：disable 整条渲染插件链（CorePipelinePlugin 是
  Shader panic 源）+ 补 UiScale/Image/TextureAtlasLayout 资源。
- [x] **渲染循环修复**：8ms Timer pump（winit fd 不被客户 commit 唤醒）+
  frame_callback 节流绕过 + pending_screenshots 清空 + submit 错误不 panic。
- **报告**：<test>/nested-compositor-report.md（验收证据 + 改动摘要 + 清理清单）。

#### 嵌套合成器方向新增 TODO

- [ ] **submit 阻塞 / EGL ContextLost 根因**（高优先级）：第二帧起
  eglSwapBuffers 在 ppoll(KWin buffer release) 上自我死锁（主线程阻塞 → 事件
  循环停摆 → 回复没人读），或返回 ContextLost(EGLCreateSurface(BadAlloc))。
  与 resize 无关（NO_FULLSCREEN 实验排除）。候选：submit 独立线程 /
  EGL_EXT_swap_buffers_with_damage / wl_surface.commit 直提。影响：client
  commit 驱动的持续渲染不可用（画面停首帧）；截图/按键验收不受影响。
- [ ] **bevy 渲染画面验收**（加分项）：vulkan present_modes 空（NVIDIA 驱动
  vkGetPhysicalDeviceSurfacePresentModesKHR 返回 []，非 wp_presentation 缺失）/
  gles 后端 wl_display 不一致（bevy 0.20 initialize_renderer display_handle=
  None）/ 上述 submit 阻塞。三者任一不解 bevy 渲染画面跑不起来。
- [ ] **持续渲染循环**：Timer 直驱目前只在 screenshot 请求时渲染一帧；client
  commit 驱动的持续渲染等 submit 问题解决后恢复。

## 中期目标（主人指令 2026-12-11 优先清单）
- [x] **1. 修复对 wayland 的支持，允许执行 wayland 应用**（**自写重写完成，2026-12-11 验收通过**）：
  - **根因已实锤**（DESIGN.md 8.13）：es2gears 经 proxy 段错误 = wayland-backend 内置 `wl_display.sync` 本地应答 `done(0)` 破坏 roundtrip 时序承诺（es2gears/libdecor 强依赖「done 时 configure 已就绪」→ libdecor frame 状态机错乱 → `libdecor_frame_commit` 垃圾指针崩）。链式/wl-proxy 对照实验确认（唯一变量 = sync 是否真实 roundtrip）。旧「版本事件序错位」假设**排除**（`xdg_toplevel op=2` 是 xdg-shell v7 的 configure_bounds，合法；KWin/libdecor/proxy 三方都用 v7 表）。
  - **主人决策**：参考 wl_proxy 架构**自写整个 wayland 支持**（不引入 wl-proxy / 不 patch wayland-backend），防供应链攻击 + 少依赖；xml 读宿主机 + 自写生成器；删 wayland crate；smallvec 换 Vec。
  - **已完成（全部）**：清理依赖 + build.rs 生成器（宿主机 xml → 177 接口定义表，含 wl_registry.bind wire 格式修正）+ interface.rs / wire.rs / object.rs / bookkeeping.rs / conn.rs（双 socket 转发 + registry/global 广播 + bind + 请求/事件转发 + **sync 拦截根因修复** + 簿记 + AppConn）+ input.rs 迁移 + interfaces.rs 去 wayland + probe.rs 自写迁移 + capture.rs 适配 + mod.rs 接入。**编译零错误零警告 + cargo test 27 个全过**。
  - **es2gears 验收（2026-12-11）**：窗口显示 + 无 EGLUT/协议错误通过；sync 拦截实锤生效（`wl_callback.done` 带真实 serial 而非 0）。**但「动画流畅」受 KWin 聚焦/节流问题影响**（消息数 424=卡住 / 2万+=流畅，不稳定），记入下方新条目。验收中还修复了 7 个新发现的坑（见 DESIGN.md 8.13「验收期修复」与 PITFALLS.md）。
  - **环境备注**：DSH 会话沙箱 <runtime> 只读 + 无 /dev/dri，es2gears 验收用可写 XDG_RUNTIME_DIR（<test>/.dri_round_*）+ symlink wayland-1 跑通（es2gears 软件渲染可行）；主人环境（<runtime> 可写 + /dev/dri）可直接 `bash <test>/repro_wayland.sh` 复验。
- [ ] **2. 完善录制回放 gui**：rec-gui crate（iced 0.14）已有连接控制平面/rec 命令/编辑录制/重放全功能 + 截图验证；扩展编辑录制内容 UI（时间线/轨道编辑、mark/片段调整、导出）。wayland 支持修好 + PROTON_ENABLE_WAYLAND 加回后测试回放系统和 gui。
- [ ] **2.1 rec-gui 命令/录制问题（主人 2026-12-11 反馈，打磨中）**：
  - **已修：type/click/key 命令游戏没反应**——根因：clicker DSL 命令只 push 入队 self.main 不执行（c/C 才 execute），而 rec-gui 短连接模式每条命令独立 TCP 连接、Session 每连接新建 → 命令入队后连接一关 Session 就 drop、命令入队即丢。**修复**：control/mod.rs 加 `push_and_run`（push + 立即执行单条），click/cr/m/k/t/s 六个动作命令改用；c/C 保留 clicker 循环语义。
  - **待解：录制完全失败**——rec arm 后 `recorder attached to app tap` 日志正常、set_tap 注册与 emit_taps 用同一个 Conn（AppConn.inner）、opcode 正确（motion=2/button=3/key=3），但 recording.json 的 events 是空数组。疑点：**KWin 没发输入事件给 proxy**（游戏窗口未聚焦时 KWin 不路由输入；可能与条目 2.5 的 es2gears 聚焦问题同根因——KWin 经 proxy 时窗口激活/输入路由异常）。需主人开 `AUTOMATE_PROXY_DEBUG=1` 复现，看 `[ev]` 日志有没有 wl_pointer/wl_keyboard 事件到达 proxy。
  - **待解：C 命令卡死 handle_client**——clicker execute 循环语义（表跑完从头再来，直到 CapsLock 变化/stop）+ click_key 内 sleep(half_interval) → 无限执行队列命令时 handle_client 卡在 execute（线程 S + CPU 0.0%），for line 循环读不了 stop 命令 → 死循环停不下来（除非 CapsLock）。rec-gui 用户发 C 会卡住连接。需改 execute 加最大次数/超时，或 handle_client 并发读 stop。
- [ ] **2.5 es2gears 经 proxy 动画卡住（KWin 窗口聚焦 / frame callback 节流）**（主人裁定 2026-12-11 优先级：rec-gui 打磨之后、x11 之前）：
  - **现象**：es2gears 经 proxy 窗口能显示（三齿轮 + libdecor 装饰），但动画经常卡住（消息数 424=卡住 / 2万+=流畅，不稳定）；直连 KWin 5 轮全流畅。主人实验：按 ctrl+enter（输入活动）动画恢复正常，停止输入又卡。
  - **根因链**：es2gears 动画依赖 frame callback（frame done）→ KWin 对未聚焦窗口节流 frame callback（省电/焦点策略）→ **KWin 直连时稳定激活 es2gears 窗口（keyboard.enter 启动后 0.42 秒到达，5 次全中），经 proxy 时不稳定激活**（有时 0.21 秒到达、有时 5 秒都不到）→ 未聚焦 → 节流 → 动画卡住。
  - **已排除**：xdg 流程完整（xdg_surface.configure/ack_configure/set_window_geometry/xdg_toplevel.configure/首次 commit 都正常转发）；delete_id/error 映射已修；sendmsg 短写已修（畸形 done 消息）；input_gate 默认打开。
  - **待解**：KWin 为什么经 proxy 时不稳定激活窗口——focus stealing prevention / 窗口映射时序 / client pid 识别 / app_id 都解释不通（xdg_toplevel app_id 一致、xdg 流程一致）。
  - **候选方案**：A. proxy 用 KWin 特有 `org_kde_plasma_window.set_state(active=0x1)` 主动激活窗口（能修复但改变 proxy 透明语义，且 get_window 已 deprecated 需 window 事件拿 internal_window_id）；B. 深挖 KWin 激活差异根源（开 KWin debug 日志/查窗口规则，难但治本）；C. 调整验收标准（动画依赖聚焦是 KWin/es2gears 行为特性，proxy 转发本身正常）。详见 DESIGN.md 8.13「聚焦/节流卡点」。
   - **rec 架构重构阶段 3 进展（2026-12-11，部分缓解）**：已实现 unfocus 过滤（wl_pointer.leave / wl_keyboard.leave 默认不转发给 app，`focus filter` 命令可配置）+ 聚焦 rec 命令（FocusRecorder -> batch worker，回放期间保持窗口聚焦：unfocus 恢复聚焦，游戏后台不暂停）+ `focus on/off [surface]` 主动激活/失活命令（合成 enter/leave）。**注意**：过滤/合成聚焦只解决「app 侧不知道失焦」+「回放期间窗口保持聚焦」，KWin 侧对未聚焦窗口的节流（frame callback）是 compositor 行为，proxy 无法直接干预——真正「保持窗口激活」需候选方案 A（KWin 私有协议，阶段 1 评估列远期，见 <test>/phase1-kwin-unfocus-eval.md）。
- [ ] **3. 增加 x11 支持**：feature gate 化已完成（2026-12-11：Cargo.toml `x11` feature + proxy/x11_bridge.rs mod gate + seat/detect 行为 gate + bin required-features + x11_proto.rs 移出 src/bin/；2026-12-21 主人问题 2 又随 x11_relay 迁到 tools/x11_relay/）；**主人裁定 2026-12-11：x11 是远期目标，先关掉走纯 wayland 路**——Cargo.toml `default = []`（x11 默认关，需要时 `--features x11` 显式开启），配套 PROTON_ENABLE_WAYLAND=1 注入（8167f3d）让 proton/wine 走 wayland 路；**标注未完成**，开发目标跟 rootless 放在一起做（见远期目标）。**关 x11 的动机**：避免 Xwayland bridge 全屏黑屏（rootful + -fullscreen 的 root window surface）+ X11 路录制 tap/注入缺失（录制 tap 和注入只支持 wayland 路）。

## FPS / 性能
- [x] **解除 vsync 限制查真实帧率（调研完成，实测待主人环境）**：
  - 结论：**可关**（应用侧环境变量，无需改 automate）。NVIDIA 专有驱动（当前 620.85.02）`__GL_SYNC_TO_VBLANK=0`；Mesa `vblank_mode=0`；Vulkan 应用用 present mode FIFO_RELAXED。KWin 6.8.3 是合成器按输出刷新率同步（无官方关 vsync 配置）；Wayland 协议 wp_presentation 只是 feedback 不控制 vsync。
  - automate env 透传（child_env，用户直接设 env 覆盖）：`__GL_SYNC_TO_VBLANK=0 automate -- glxgears` 即生效。
  - 实测命令（需 GPU 环境，本会话 DSH 沙箱无 /dev/dri 跑不了）：`__GL_SYNC_TO_VBLANK=0 glxgears` vs 默认（~282-299 被 vsync 钳制）；关后应 >300 或远超刷新率。
  - 现状：rootful glxgears ~282 vs KWin 对照 ~299（均 vsync 限制）；真实帧率待主人环境实测（若关 vsync 可行再做开/不开 automate 对比）。

## 远期目标（主人裁定暂不做，中期优先）
- [ ] **x11 支持开发（跟 rootless 一起）**：bridge Xwayland rootless -wm client 坑未解 + relay 认证 Xconnect auth 格式待解；x11 feature gate 已独立（Cargo.toml），**主人裁定 2026-12-11 默认关（`default = []`）走纯 wayland 路**（x11 是远期目标），开发完成前需要 x11 时 `--features x11` 显式开启。
- [ ] **X11 relay 方案落地**（主人想法，2026-12-11 原型验证，见 DESIGN.md 8.11）：automate 不启动 Xwayland、只转发 X11 协议到外部 Xwayland。原型 `tools/x11_relay/`（原 `src/bin/x11_relay.rs`，主人问题 2 迁到独立 crate）转发机制验证工作（abstract socket 监听 + 握手 MITM + 字节透明代理），但 KWin Xwayland 认证拒绝 relay 授权字段（reason "Authorization required..."），窗口显示验证被阻塞。X 协议解析器 `tools/x11_relay/src/x11_proto.rs` 已写（请求/响应/事件/错误头 + GetImage opcode 73 + capture 像素，6 单测过），relay 集成 capture 截图（PPM/raw），认证解决后可验证。落地前需：① 解决认证（XAUTHORITY 格式破解 / 主人提供 cookie / 无认证 Xwayland 外部提供）② capture 端到端验证。Wayland 路现状已天然延迟转发（程序连入才连 upstream），无需改。
- [ ] **rootless -wm client 方案**：bridge Xwayland rootless 模式 WM 深挖。2026-12-11 源码级调研（Xwayland 24.1.15）：WM 识别 = root 上 SubstructureRedirect mask 的 client（`wm_client_id`，xwl_change_window_attributes）；`wm_client_id` 无清除逻辑（WM 断开残留）；坑未 100% 定位（strace 被 Yama 挡）。修复方向：WM client 保持连接 + 完整 WM 事件循环（处理 MapRequest）/ 上游报 issue / 试新版本。详见 DESIGN.md 8.10 调研补充。
  - 现状替代：rootful（-geometry 物理 + -dpi + -fullscreen + 放置 WM client），工作正常。
- [ ] **GPUI 文本输入框完整版（IME / 选择范围 / 光标移动）**（主人裁定 2026-12-21：暂不需要，x11 支持做完之后再搞）：rec-gui GPUI 版（`crates/rec-gui/src/gpui_ui.rs`）当前文本输入框是简化实现（光标永远在末尾，支持字符输入 / backspace / delete），无 IME（中文输入法）、无选择范围、无光标左右移动。完整版需实现 `EntityInputHandler`（参考 gpui `crates/gpui/examples/input.rs` 约 500 行）。优先级排在 x11 支持（上方条目）之后。

## 已知局限 / 小问题
- [ ] **按钮修复后续（主人 2026-12-21 裁定）**：BUG 1 重复记录根因确认在
  输入本身（输入源对一次点击发多次 button 事件，press×2 + release×2），
  防御修改（tap_key 去重）复现无效已回退；改用按钮修复——`merge_clicks`
  把连续 press/release 配对去重合并成 Click 指令 +「裁剪 motion」按钮的
  「点击合并」开关（默认开）。后续条目：
  - [ ] **drag 处理**：press/release 之间有 motion 的拖拽场景，当前合并不
    处理（motion 打断 Button 连续性天然跳过合并），需要专门的 drag 录制/
    回放支持（主人裁定暂时不需要处理）。
  - [ ] **录制计数器防覆盖**：录制落盘格式应为 `[路径前缀] [编号].json`，
    编号自动递增（如 recording-001.json / recording-002.json），防止新录制
    覆盖旧录屏文件。
  - [ ] **编辑面板批量读取录屏**：编辑面板支持批量读取 `[前缀] [编号].json`
    系列文件，方便在不同录屏之间切换。
  - [ ] **录屏重命名**：允许给录屏重命名（方便记忆）。
- [ ] **relay 认证 Xconnect auth 格式待解**（2026-12-11）：server 语义已部分确认（10 bytes 前缀 major/minor CARD16 + auth 字段 units×4 读取 + CheckAuthorization name_length 匹配 18），但 Xlib 实际格式拿不到源码（Xtrans/libX11 gitlab/github 需认证）+ 五轮实验穷举无解。需 Xtrans/Xlib 源码或抓包 Xlib 实际 Xconnect 字节。详见 DESIGN.md 8.11。
- [ ] **proxy Wayland 路对 EGL 应用有 bug**（2026-12-11 关键发现）：es2gears_wayland 直连 proxy seat（绕过 bwrap）EGLUT 失败 + forward loop exit dead (round 28)；[req] 序列 dmabuf_v1 op2/op0 + feedback_v1 op0 + wp_presentation op0 多轮。假设方向 dmabuf feedback 转发 / create_params 簿记 / presentation 转发。需深度定位（EGL 初始化序列 + dmabuf 协议 op 语义 + conn.rs 审查）。详见 DESIGN.md 8.12。
- [ ] **五 smoke 回归需主人环境**（2026-12-11 确认）：DSH 会话沙箱 `<runtime>` 只读 + bwrap 嵌套受限 + 无 `/dev/dri`，seat/x11_bridge/control/proxy smoke 的 launch 链报 ConnectionClosed/NoCompositor（stash 对照旧版同样失败 = 环境限制非回归）。纯逻辑验证已绿：cargo test --lib 10 + record_smoke 全过 + rec-gui 3 过。cargo 缓存需 `CARGO_HOME=<test>/.cargo-home`（<fakehome>/.cargo 只读，已复制 995M）。
- [ ] **WM client 只做放置**（configure+map），不做焦点/移动/最小化等完整 WM 功能（rootful Xwayland 自身管焦点）；需完整 WM 体验再扩展。
- [ ] **xmessage 手动直跑字体问题**（Missing charsets 退出），经 automate smoke 正常（环境差异，不影响修复）。
- [ ] **LD_PRELOAD 32 位 gameoverlayrenderer ELFCLASS32 error**：大概率无害/既有（正常 Steam 启动也有），未深查。

## 已完成参考（git log master）
f330e3c bridge X11 窗口放置修复 / 1667166 移除 PROTON_ENABLE_WAYLAND 注入 / 7435784 rootful 分辨率修复 / 3e5cb7c rootful 切换 / 13075d7 glamor 注入修复 / 1bd538b env 重构 / 0884f12 清理 smithay 依赖 / e7f992f 删死文件
