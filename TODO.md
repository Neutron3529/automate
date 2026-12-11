# TODO — automate 未完成工作（交接清单）

> 主人裁定 2026-12-10：后续任务由其他 agent 接手；本文件记录未完成目标防止遗忘。
> 踩坑记录见 [PITFALLS.md](PITFALLS.md)；诊断工具已移 `tools` branch（本体 master 不含）。

## 中期目标（主人指令 2026-12-11 优先清单）
- [x] **1. 修复对 wayland 的支持，允许执行 wayland 应用**（**自写重写完成，2026-12-11 验收通过**）：
  - **根因已实锤**（DESIGN.md 8.13）：es2gears 经 proxy 段错误 = wayland-backend 内置 `wl_display.sync` 本地应答 `done(0)` 破坏 roundtrip 时序承诺（es2gears/libdecor 强依赖「done 时 configure 已就绪」→ libdecor frame 状态机错乱 → `libdecor_frame_commit` 垃圾指针崩）。链式/wl-proxy 对照实验确认（唯一变量 = sync 是否真实 roundtrip）。旧「版本事件序错位」假设**排除**（`xdg_toplevel op=2` 是 xdg-shell v7 的 configure_bounds，合法；KWin/libdecor/proxy 三方都用 v7 表）。
  - **主人决策**：参考 wl_proxy 架构**自写整个 wayland 支持**（不引入 wl-proxy / 不 patch wayland-backend），防供应链攻击 + 少依赖；xml 读宿主机 + 自写生成器；删 wayland crate；smallvec 换 Vec。
  - **已完成（全部）**：清理依赖 + build.rs 生成器（宿主机 xml → 177 接口定义表，含 wl_registry.bind wire 格式修正）+ interface.rs / wire.rs / object.rs / bookkeeping.rs / conn.rs（双 socket 转发 + registry/global 广播 + bind + 请求/事件转发 + **sync 拦截根因修复** + 簿记 + AppConn）+ input.rs 迁移 + interfaces.rs 去 wayland + probe.rs 自写迁移 + capture.rs 适配 + mod.rs 接入。**编译零错误零警告 + cargo test 27 个全过**。
  - **es2gears 验收（2026-12-11）**：窗口显示 + 无 EGLUT/协议错误通过；sync 拦截实锤生效（`wl_callback.done` 带真实 serial 而非 0）。**但「动画流畅」受 KWin 聚焦/节流问题影响**（消息数 424=卡住 / 2万+=流畅，不稳定），记入下方新条目。验收中还修复了 7 个新发现的坑（见 DESIGN.md 8.13「验收期修复」与 PITFALLS.md）。
  - **环境备注**：DSH 会话沙箱 /run/user/1000 只读 + 无 /dev/dri，es2gears 验收用可写 XDG_RUNTIME_DIR（/me/test/.dri_round_*）+ symlink wayland-1 跑通（es2gears 软件渲染可行）；主人环境（/run/user/1000 可写 + /dev/dri）可直接 `bash /me/test/repro_wayland.sh` 复验。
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
   - **rec 架构重构阶段 3 进展（2026-12-11，部分缓解）**：已实现 unfocus 过滤（wl_pointer.leave / wl_keyboard.leave 默认不转发给 app，`focus filter` 命令可配置）+ 聚焦 rec 命令（FocusRecorder -> batch worker，回放期间保持窗口聚焦：unfocus 恢复聚焦，游戏后台不暂停）+ `focus on/off [surface]` 主动激活/失活命令（合成 enter/leave）。**注意**：过滤/合成聚焦只解决「app 侧不知道失焦」+「回放期间窗口保持聚焦」，KWin 侧对未聚焦窗口的节流（frame callback）是 compositor 行为，proxy 无法直接干预——真正「保持窗口激活」需候选方案 A（KWin 私有协议，阶段 1 评估列远期，见 /me/test/phase1-kwin-unfocus-eval.md）。
- [ ] **3. 增加 x11 支持**：feature gate 化已完成（2026-12-11：Cargo.toml `x11` feature + proxy/x11_bridge.rs mod gate + seat/detect 行为 gate + bin required-features + x11_proto.rs 移出 src/bin/）；**主人裁定 2026-12-11：x11 是远期目标，先关掉走纯 wayland 路**——Cargo.toml `default = []`（x11 默认关，需要时 `--features x11` 显式开启），配套 PROTON_ENABLE_WAYLAND=1 注入（8167f3d）让 proton/wine 走 wayland 路；**标注未完成**，开发目标跟 rootless 放在一起做（见远期目标）。**关 x11 的动机**：避免 Xwayland bridge 全屏黑屏（rootful + -fullscreen 的 root window surface）+ X11 路录制 tap/注入缺失（录制 tap 和注入只支持 wayland 路）。

## FPS / 性能
- [x] **解除 vsync 限制查真实帧率（调研完成，实测待主人环境）**：
  - 结论：**可关**（应用侧环境变量，无需改 automate）。NVIDIA 专有驱动（当前 620.85.02）`__GL_SYNC_TO_VBLANK=0`；Mesa `vblank_mode=0`；Vulkan 应用用 present mode FIFO_RELAXED。KWin 6.8.3 是合成器按输出刷新率同步（无官方关 vsync 配置）；Wayland 协议 wp_presentation 只是 feedback 不控制 vsync。
  - automate env 透传（child_env，用户直接设 env 覆盖）：`__GL_SYNC_TO_VBLANK=0 automate -- glxgears` 即生效。
  - 实测命令（需 GPU 环境，本会话 DSH 沙箱无 /dev/dri 跑不了）：`__GL_SYNC_TO_VBLANK=0 glxgears` vs 默认（~282-299 被 vsync 钳制）；关后应 >300 或远超刷新率。
  - 现状：rootful glxgears ~282 vs KWin 对照 ~299（均 vsync 限制）；真实帧率待主人环境实测（若关 vsync 可行再做开/不开 automate 对比）。

## 远期目标（主人裁定暂不做，中期优先）
- [ ] **x11 支持开发（跟 rootless 一起）**：bridge Xwayland rootless -wm client 坑未解 + relay 认证 Xconnect auth 格式待解；x11 feature gate 已独立（Cargo.toml），**主人裁定 2026-12-11 默认关（`default = []`）走纯 wayland 路**（x11 是远期目标），开发完成前需要 x11 时 `--features x11` 显式开启。
- [ ] **X11 relay 方案落地**（主人想法，2026-12-11 原型验证，见 DESIGN.md 8.11）：automate 不启动 Xwayland、只转发 X11 协议到外部 Xwayland。原型 `src/bin/x11_relay.rs` 转发机制验证工作（abstract socket 监听 + 握手 MITM + 字节透明代理），但 KWin Xwayland 认证拒绝 relay 授权字段（reason "Authorization required..."），窗口显示验证被阻塞。X 协议解析器 `src/bin/x11_proto.rs` 已写（请求/响应/事件/错误头 + GetImage opcode 73 + capture 像素，6 单测过），relay 集成 capture 截图（PPM/raw），认证解决后可验证。落地前需：① 解决认证（XAUTHORITY 格式破解 / 主人提供 cookie / 无认证 Xwayland 外部提供）② capture 端到端验证。Wayland 路现状已天然延迟转发（程序连入才连 upstream），无需改。
- [ ] **rootless -wm client 方案**：bridge Xwayland rootless 模式 WM 深挖。2026-12-11 源码级调研（Xwayland 24.1.15）：WM 识别 = root 上 SubstructureRedirect mask 的 client（`wm_client_id`，xwl_change_window_attributes）；`wm_client_id` 无清除逻辑（WM 断开残留）；坑未 100% 定位（strace 被 Yama 挡）。修复方向：WM client 保持连接 + 完整 WM 事件循环（处理 MapRequest）/ 上游报 issue / 试新版本。详见 DESIGN.md 8.10 调研补充。
  - 现状替代：rootful（-geometry 物理 + -dpi + -fullscreen + 放置 WM client），工作正常。

## 已知局限 / 小问题
- [ ] **relay 认证 Xconnect auth 格式待解**（2026-12-11）：server 语义已部分确认（10 bytes 前缀 major/minor CARD16 + auth 字段 units×4 读取 + CheckAuthorization name_length 匹配 18），但 Xlib 实际格式拿不到源码（Xtrans/libX11 gitlab/github 需认证）+ 五轮实验穷举无解。需 Xtrans/Xlib 源码或抓包 Xlib 实际 Xconnect 字节。详见 DESIGN.md 8.11。
- [ ] **proxy Wayland 路对 EGL 应用有 bug**（2026-12-11 关键发现）：es2gears_wayland 直连 proxy seat（绕过 bwrap）EGLUT 失败 + forward loop exit dead (round 28)；[req] 序列 dmabuf_v1 op2/op0 + feedback_v1 op0 + wp_presentation op0 多轮。假设方向 dmabuf feedback 转发 / create_params 簿记 / presentation 转发。需深度定位（EGL 初始化序列 + dmabuf 协议 op 语义 + conn.rs 审查）。详见 DESIGN.md 8.12。
- [ ] **五 smoke 回归需主人环境**（2026-12-11 确认）：DSH 会话沙箱 `/run/user/1000` 只读 + bwrap 嵌套受限 + 无 `/dev/dri`，seat/x11_bridge/control/proxy smoke 的 launch 链报 ConnectionClosed/NoCompositor（stash 对照旧版同样失败 = 环境限制非回归）。纯逻辑验证已绿：cargo test --lib 10 + record_smoke 全过 + rec-gui 3 过。cargo 缓存需 `CARGO_HOME=/me/test/.cargo-home`（/me/fakehome/.cargo 只读，已复制 995M）。
- [ ] **WM client 只做放置**（configure+map），不做焦点/移动/最小化等完整 WM 功能（rootful Xwayland 自身管焦点）；需完整 WM 体验再扩展。
- [ ] **xmessage 手动直跑字体问题**（Missing charsets 退出），经 automate smoke 正常（环境差异，不影响修复）。
- [ ] **LD_PRELOAD 32 位 gameoverlayrenderer ELFCLASS32 error**：大概率无害/既有（正常 Steam 启动也有），未深查。

## 已完成参考（git log master）
f330e3c bridge X11 窗口放置修复 / 1667166 移除 PROTON_ENABLE_WAYLAND 注入 / 7435784 rootful 分辨率修复 / 3e5cb7c rootful 切换 / 13075d7 glamor 注入修复 / 1bd538b env 重构 / 0884f12 清理 smithay 依赖 / e7f992f 删死文件
