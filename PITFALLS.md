# PITFALLS — 踩过的坑记录（交接参考）

> 主人指令 2026-12-10：记录本次会话踩过的坑防止后继者重蹈。未完成目标见 [TODO.md](TODO.md)。

## 工具使用
- **编辑必须用 edit/apply_patch/write 工具，不要因工具不好用就绕过用 python/sed 脚本编辑文件**（主人裁定）：脚本可能不会正确报错（静默失败 / 替换错位置 / 不报错的坏结果），工具给出明确错误 + 可回滚。sed 仅用于批量简单替换且事后 grep 确认。
- **pkill -f 自匹配自杀**：`pkill -f "pattern"` 的 pattern 若在调用 shell 自己的命令行里，会匹配并杀掉 shell 本身，后续命令全中断。用精确 `kill <pid>` 或 `pgrep -x <comm>` 再 kill。
- **cargo test 结果检查用 grep "test result" 而非 tail -1**：tail -1 可能抓到空行 / warning 行导致误判。
- **grep -c 数的是行数不是匹配数**：strings 输出 .rodata 连续排布会把多个 env 名拼在同一行，grep -c 误读（行数 ≠ 名数）；逐名用 grep -oE 确认。
- **ps | head -N 截断误报进程不存在**：grep 输出被 head 截断会误报进程没了（实际活着）；查特定 pid 用 `ps -p <pid>`。
- **log 不能代替截图**（主人硬要求）：窗口弹出 / 显示 / 模糊问题必须截图（spectacle -b -o /tmp/x.png + read_image）验证，log 只作辅助；截图要在窗口还活着时截（先 sleep 等窗口起来）。

## Xwayland / bridge
- **rootless 外部 WM redirect 权限死结**：Xwayland compext.c VERIFY_WINDOW 拒绝普通客户端做 redirect（BadAccess）；redirect 权限只跟 -wm client 身份绑定；-wm fd 机制另有「-wm client 后续 X 客户端连接卡 poll」坑未解。用 rootful。
- **rootful -fullscreen viewport 缩放模糊 + X server 报 640x480**：-fullscreen 只用 viewport 把 640x480 root 缩放到 output 显示，X server 屏幕尺寸仍是 -geometry 缺省 640x480 + 画面模糊。用 -geometry 物理分辨率 + -dpi（物理宽/逻辑宽 × 96）。
- **rootful -geometry 物理 surface > KWin 逻辑被裁**：-geometry 2560x1600（物理）的 surface 逻辑尺寸 > KWin 逻辑 2048x1280（125% 缩放），无 -fullscreen 时超出屏幕被裁 + KWin 当普通窗口放；需 -fullscreen 全屏（盖任务栏）+ buffer 1:1 映射。
- **无 WM client → X11 客户窗口停默认几何**（左上角 + 应用请求尺寸，其余黑）：需放置 WM client（MapRequest → XConfigureWindow 全屏 + XMapWindow 真映射；不做 redirect/focus 坏请求避开黑屏坑）。
- **X 协议细节**：ConfigureWindow 值字段是 CARD32 非 CARD16；有 WM 接管时 XMapWindow 只发 MapRequest，WM 必须再 XMapWindow 真映射（只 configure 不 map → IsUnmapped 黑屏）。

## proton / 游戏
- **proton Wayland 路实验性崩溃**：PROTON_ENABLE_WAYLAND=1 使 proton（PvZ 等 Windows 游戏）Wayland 路崩溃（黑屏 + 连接 ~10s 死）；走 X11/bridge（不注入 PROTON_ENABLE_WAYLAND=1）。
- **steam-launch-wrapper 链 5s 早退（exit 0）**：仍在发生，根因未定位（假设 b route_display/proxy 转发嫌疑，未解）。

## automate 架构
- **set_var 污染本体 env → 时序坑**：env 必须子进程隔离（Command.envs 传 map），本体 env 不 set_var（防 proxy 上游 KWin 连接读到被改 env 把内容转发给自己）。
- **process_group 是区分游戏链与 bridge 的机制**：kill(-pgid) 只杀游戏链组；移除 process_group（goal3 假设 a）会让 kill_orphan_tree 误杀 bridge（seat_smoke 多阶段 panic），已回退。
- **删 smithay 丢 wayland-protocols unstable feature**：zv1/zv3 接口门控在 unstable feature，删 smithay 前经 feature 统一由 smithay 开启；删后 automate 须自声明 unstable。
- **wm_ready 时序 flake**：放置 WM 线程就绪时序，首跑 smoke 偶发 flake（重编译 race）；重跑稳定。

## 调试手段
- **strace 被 Yama ptrace_scope=1 挡**：看不到子进程细节；换 Xwayland 源码事件循环分析 / 上游 issue / proxy debug 日志（AUTOMATE_PROXY_DEBUG=1）。
- **PROTON_LOG=1 proton 日志不被 console-linux.txt 捕获**：proton stderr 被 Steam 吞；proton crash 原因难从日志获取。

## 自写 wayland 重写（2026-12-11，DESIGN.md 8.13）
- **sync 根因排查方法**：es2gears 段错误别只盯 op 码/版本——用 `WAYLAND_DEBUG=1` 抓 es2gears 协议日志对比直连 vs 经 proxy（看 `wl_callback.done` 的 serial 真/假）；再用 wl-proxy 做链式对照（垫在前头 / 手动改本地应答）隔离唯一变量。本案根因是 sync 本地应答破坏 roundtrip 时序，不是协议版本错位。
- **gdb 分析段错误**：core dump 走 systemd-coredump（`coredumpctl list` / `coredumpctl dump -1 -o <file>` 提取）；`gdb -batch -ex bt <bin> <core>` 看崩栈；`disassemble /r <func>` 看 call 目标（本案 rip=0x20 = 函数指针垃圾）。
- **临时 crate 验证单模块**：主 crate 编译不过时（重写中间态），把单模块（如 wire.rs）+ 生成表复制到独立临时 crate（/tmp/xxx）跑单元测试验证逻辑，不破坏主 crate、不依赖主 crate 编译通过。
- **build.rs 生成 enum 代码**：生成的 variant 引用要带类型前缀（`ArgType::Object(&"wl_surface")`）——static/const 初始化里裸写 `Object(...)` 会「cannot find value」；带生命周期参数的 variant（`Object(&'static str)`）即使 child 空也要带参数（`ArgType::Object(&"")`），不能裸用。
- **OwnedFd 不能 derive(Clone)**：含 `Fd(OwnedFd)` 的 enum 不能 `#[derive(Clone)]`（OwnedFd 独占所有权，clone 需 dup 有副作用）；转发用 move，需要副本时显式 dup。手动 impl Clone 只覆盖无副作用变体（Int/Uint/Fixed/Str/Array），Object/NewId/Fd 变体 clone 是 unreachable 断言。
- **CStr vs CString**：`as_bytes_with_nul` 是 CString 的方法，CStr 没有；要含 NUL 字节用 `CString::as_bytes_with_nul()` 或 `CStr::to_bytes_with_nul()`。wayland string 解析：`CStr::from_bytes_with_nul(data)` 后 `.to_owned()` 转 CString。
- **wayland wire format fd 语义**：fd 参数**不占 wire 字节**、length 字段不含 fd，fd 纯经 SCM_RIGHTS 控制消息按参数顺序传递（参考 wayland-backend rs/wire.rs 验证 + 单测）。recvmsg/sendmsg 用 `libc::{cmsghdr, iovec, msghdr, recvmsg, sendmsg, SCM_RIGHTS, SOL_SOCKET}`——**libc 没有 `control` 模块**（别写 `use libc::control`）。
- **parse_message 返回借用要显式生命周期**：`fn parse_message<'a>(raw: &'a [u8], ...) -> Result<(Message, &'a [u8]), _>`，否则 E0106 missing lifetime。
- **apply_patch 路径相对 session 工作目录**：工作目录 <test> 时，automate 内文件路径写 `automate/Cargo.toml`（直接写 `<automate>/...` 或 `Cargo.toml` 会解析错/找不到）。
- **宿主复现稳定**：es2gears 经 proxy seat 5 轮全段错误（SIGSEGV）；proxy 转发消息数恒定（136）= 确定性崩溃非 flake。

### 验收期新坑（2026-12-11 es2gears 跑通过程，全部已修）
- **Mutex 数组字面量重入死锁**：`let arr = [m.lock().unwrap().0, m.lock().unwrap().1];` —— MutexGuard 临时值生命周期**延长到整个数组表达式结束**，第二个 lock 同线程重入 → futex 死锁（实测 hang，exit 124）。转发循环 pollfds 构造踩过：一次 lock 取出字段再构造数组。
- **build.rs attr() 属性名子串误匹配**：`attr(attrs, "since")` 会命中 `deprecated-since="3"` 里的 "since" 子串（zxdg_output_v1.done 的 since 被误解析成 3 → 版本裁剪事件表错位）。属性提取必须检查 key 前边界（开头/空白/引号/=），实现见 build.rs `attr`。
- **wayland.xml 定义与 wire 实际格式可能不一致**：宿主机 wayland.xml 1.26 的 `wl_registry.bind` 只列 2 args（name/id），但 wire 实际是 4 args（name/interface/version/new_id）——wayland-scanner 1.26 生成的 `wl_registry_bind` marshal 同传 4 个 wire 参数，es2gears/libwayland 与 KWin 实测均按 4 args 交互。生成表必须修正（build.rs `fix_registry_bind_wire`），否则 proxy 解析 client bind 错位（interface 字符串长度被当 new_id）。**教训：xml 是协议文档，wire 格式以运行时库行为为准，有疑义用 WAYLAND_DEBUG 对照直连验证**。
- **display 对象必须显式登记**：wayland 约定新连接 display 对象 id=1（client/server 两侧都是）。proxy 若不登记 app/KWin 两侧的 display 对象，app 第一条消息（get_registry，sender=display）会被 drain 当「未知对象」整条跳过 → proxy 不广播 globals、client 卡死。setup 时两侧 `add_server/add_upstream(1, wl_display, 1)`。
- **client 分配 id 起点 = 2**：display=1 是约定，client 后续分配的 new_id 从 2 起。ObjectTable 的 next_server_id/next_upstream_id 若从 1 起，proxy 给 KWin 分配 registry id=1 会撞 display → KWin 报 invalid arguments（error 消息被 handshake 当 registry 事件解析 → malformed）。
- **proxy 侧对象无孪生时转发 NULL 会让对端断连**：proxy 自己应答的请求（get_registry）建的 server 侧对象没有 KWin 孪生；es2gears/mesa 的 `wl_fixes.destroy_registry(registry)` 经 Object 映射成 NULL 转发 → KWin 断连（Broken pipe）。这类「对端对象 proxy 侧独有」的请求要拦截消化（wl_fixes.destroy_registry 忽略不转发）。
- **wl_display.delete_id/error 的 object_id 必须显式映射**：这两个事件的 object_id 是 **Uint 参数**（不是 Object 变体），proxy 通用的 object/new_id 映射不覆盖 Uint → 原样转发 KWin 侧 id → client 收到后**误销毁自己同名 id 的对象**（buffer/callback），渲染卡死（es2gears 消息数恒定 424、画面卡在第 3 帧）。修复：forward_kwin_event 对 wl_display op=0/1 显式映射 args[0]。**教训：转发事件时所有 id 类参数（含 Uint 形式的 object_id）都要过映射，别只盯着 Object/NewId 变体**。
- **display id 要建双向映射（link(1,1)）**：KWin 的 wl_display 事件 sender=1（display 约定 id），proxy 的 to_server(1) 无映射得 0 → client 收到 sender=0 被 libwayland 当 unknown 对象 discarded（delete_id 全丢）。server/KWin 两侧 display 约定 id 都是 1，setup 时 `objects.link(1, 1)` 即可。
- **「画面卡死」≠「窗口没出来」**：es2gears 窗口显示但动画停帧（消息数恒定、commit/frame 计数极少）也是 bug。对照直连的消息规模（WAYLAND_DEBUG 行数 / commit 计数）是判断渲染是否流畅的硬指标；client 自身视角（WAYLAND_DEBUG=1 跑经 proxy 的 client）看 `discarded [unknown]#0` 能快速定位 sender 映射缺失。
- **渲染期 wl_callback.done 的 serial 是 5 亿级大数属正常**：KWin 内部计数器，直连时同样如此（499362159 同量级），别误判为 serial 字段污染。
- **sendmsg 短写丢消息体（strace 实锤）**：`send_with_fds` 只检查 `n < 0` 没处理短写——非阻塞 socket + 对端不读时 sendmsg 可能只发部分字节。es2gears 收到 8 字节的 wl_callback.done **头**（serial body 丢失）→ libwayland 静默丢弃 → frame done 丢失 → 渲染卡住。**排查法**：strace es2gears 的 recvmsg，看读到的消息 length 字段和实际字节数是否吻合（wl_callback.done 应 12 字节，读到 8 字节 = 短写）。**修复**：循环重发剩余字节；SCM_RIGHTS 的 fd 控制消息只在第一次 sendmsg 发送（fd 不可重复送达）。
- **delete_id(0) 不被 libwayland 接受**：libwayland 没有「全局 delete_id」语义，转发 delete_id(object_id=0) 会报 `received delete_id for unknown id (0)`。proxy 在 done 后 unlink_server 清了映射，KWin 随后自删 callback 发 delete_id → to_server=0 → 必须跳过（error 的 object_id=0 是合法全局错误，保留转发）。
- **es2gears 动画依赖窗口聚焦（KWin 节流未聚焦窗口的 frame callback）**：es2gears 经 proxy 动画流畅不稳定（消息数 424=卡住 / 2万+=流畅）。KWin 直连时稳定激活 es2gears 窗口（keyboard.enter 0.42 秒到达），经 proxy 时不稳定激活 → 未聚焦 → KWin 节流 frame callback → 动画卡住。输入活动（ctrl+enter）能短暂恢复。**排查法**：对比直连 vs 经 proxy 的 `wl_keyboard.enter` 到达率 + 消息规模；strace es2gears 看 frame done 是否到达。KWin 为什么经 proxy 不稳定激活窗口待解（见 TODO.md 2.5）。
- **bash `export X=... && cmd &` 的 & 陷阱**：`&` 会把整个 `export && cmd` 链拆进后台子 shell，前台后续命令**不继承 export 的 env**。验证脚本里 es2gears 没继承 XDG_RUNTIME_DIR → 用 <runtime> 拼 socket 路径 ENOENT。export 要独立成行（或用 env 前缀显式传参）。
- **DSH 沙箱 /tmp 不跨 bash 调用持久**：每次 bash 调用是全新环境，/tmp 下建的目录/文件下次调用就没了。跨步骤的临时产物放工作区（<test>/...）；验证用的可写 XDG_RUNTIME_DIR 也放工作区（<test>/.dri_round_*）。
- **es2gears 验收环境**：DSH 沙箱 <runtime> 只读 + 无 /dev/dri；es2gears 软件渲染可行（无 EGLUT 错误），proxy seat socket 建在可写目录 + symlink <runtime>/wayland-1 当 upstream 即可跑通全链路。
- **clicker DSL 命令入队不执行 + 短连接 Session drop（rec-gui 发命令游戏没反应）**：clicker DSL 的 click/key/type 等命令只 push 入队 `Session.main`，要发 `c`/`C` 才 execute 执行（clicker 循环脚本语义）。rec-gui 是短连接模式（每条命令独立 TCP 连接），而 automate 的 Session 是 handle_client 的局部变量（每连接新建）→ 命令入队后连接一关 Session 就 drop、命令入队即丢；就算再发 `c` 也是新连接的空队列。**修复**：`push_and_run`（push + 立即执行单条），动作命令改用；c/C 保留循环语义。GUI 单条交互语义下命令必须立即生效，不能依赖「入队 + 触发执行」两段式。
- **server 事件 new_id 必须透传不能替换（es2gears EGLUT 失败根因，对比 wl-proxy）**：KWin 分配的 server 侧 new_id 全在高位（>= `0xff000000`，wl-proxy 的 `MIN_SERVER_ID`），client（es2gears/libwayland）自己分配的 client id 从 1 递增在低位——两个 id 空间天然分离。proxy 转发 KWin 事件的 new_id（dmabuf created 的 wl_buffer 等）时**直接透传**（恒等映射 `link(id, id)`），**不能 `alloc_server_id` 替换成自己分配的 id**。替换成「中间值」（如 `0x80000000`）会让 client 的 libwayland 语义混乱（既非 client 低位、也非 server 高位），mesa 的 dmabuf buffer 状态机错乱 → `eglCreateWindowSurface` 收到 created 事件仍判 EGLUT 失败。**排查法**：strace client 的 recvmsg 看是否收到事件但处理失败（收到 created 仍写 EGLUT 错误 = 内容/语义问题不是事件丢失）；对比 wl-proxy 的 id 分配（`MIN_SERVER_ID` 分离 client/server 空间，KWin 事件 new_id 直接透传）。**教训：proxy 是透明转发器，server 分配的 new_id 原样透传，别替 client「重新分配」——client 的 id 语义由 client 的 libwayland 解释，替换会破坏它的状态机**。
- **clicker execute 循环语义卡死 handle_client**：clicker 的 execute 是循环（表跑完从头再来，直到 CapsLock 变化 / stop），且 `click_key` 内有 `sleep(half_interval)`。用户发 `C` 执行非空队列时 execute 无限循环 → handle_client 卡在 execute（for line 循环阻塞），**读不了后续 stop 命令** → 死循环停不下来（除非 CapsLock）。线程表现为 S 状态 + CPU 0.0%（大部分时间在 sleep）。需给 execute 加最大次数/超时，或 handle_client 并发读 stop。

## 2026-12-15 会话踩坑（wayland-proxy 分支，键盘注入 + capture + control plane 重构）

### 键盘注入 / 修饰键

- **KWin 拦截 alt+tab 的 Tab key 事件**：unfocus release 修复不能发 Tab release。KWin 窗口切换器拦截 Tab key 事件，app 侧 Tab 无 press（只发 AltLeft press，keycode=56），发 Tab release 会造成按键状态不平衡（bevy client 实测：Tab 0 press + N release）。只 release Alt 左（56）/ 右（100）即可。
- **rec-core KEYCODE_TO_KEY 表不含修饰键**：keycode 29/42/54/56/97/100/125/126（ctrl/shift/alt/super 等修饰键）在 modifier_bit 单独处理，不在 KEYCODE_TO_KEY 表 → keycode_to_key(56) 返回 "keycode:56" fallback → press/release 命令的 expand FAILED bug（key="keycode:56"）。修复：keycode_for_key 加修饰键名映射（alt=56 / alt_r=100 / altgr=108 / shift=42 / shift_r=54 / ctrl=29 / ctrl_r=97 / super=125 / super_r=126）。
- **多 app 连接 keyboard_obj 绑错（PvZ 按键注入 regression 根因）**：wine/Proton 启动建立多条 wayland 连接（zenity 启动对话框 + 游戏主连接），automate 的 auto-rule rebinding 到游戏连接时，keyboard_obj/pointer_obj 可能绑到 zenity 的 wl_keyboard/wl_pointer 而非游戏的 → 注入按键到达不了游戏。**修复**（主人方案）：代理转发 KWin 的键盘/鼠标事件时分别记录最近活动 object（last_keyboard_object / last_pointer_object），注入往最近活动的 object 发（而不是固定的 keyboard_obj/pointer_obj）。
- **wine Alt 键 stuck（VK_MENU 持续翻译）**：unfocus 时 Alt release 事件丢失，wine 内部 VK_MENU 标记持续翻译（NtUserTranslateMessage Translating VK_MENU 1098 次还在增长）。修复：unfocus 被过滤时发送 Alt 左/右的 release 事件清除 stuck 状态（release_unfocus_modifiers）。

### capture / 截图

- **bevy 不发 set_app_id（capture 自动锁定失败根因）**：bevy_winit 0.20.1 只在 window.name（bevy 0.20 的 Option 字段）为 Some 时才经 winit 0.30.13 发 set_app_id；bevy-input-client 源码只设置 title、没设置 name → conn.xdg_app_id = None → capture_frame_locked 的 xdg_app_id.and_then(...) 直接短路 → 锁定失败。**实测 bevy 只发 xdg_toplevel op=2（set_title）+ op=7/8（set_max/min_size），没有 op=3（set_app_id）**。**修复**：conn.rs 加 window_title 旁路记录（set_title opcode 2），capture_frame_locked 锁定输入 = xdg_app_id.or(window_title)（xdg_app_id 优先，缺失时 window_title 兜底做 caption 匹配）。
- **KRunner uuid 带 0_ 前缀（CaptureWindow 报 InvalidWindow）**：KRunner Match 返回的窗口 UUID 格式是 0_{uuid}（KRunner 内部 ID），但 KWin ScreenShot2 CaptureWindow 需要不带前缀的格式（实测 0_{...} 报 InvalidWindow，{...} 或裸 uuid 成功）。**修复**：screenshot_dbus::capture_window 入口统一 strip_prefix("0_")（capture / capture_select 两条路径都受益）；window_tracker 记录保持 KRunner 原始格式（cleanup 逻辑不受影响）。
- **KRunner WM_CLASS 和 xdg_app_id 不匹配**：window_tracker 的 app_id 来自 KRunner Match 的 WM_CLASS（bevy = "wayland"），capture 自动锁定用 xdg_app_id（bevy = "bevy-input-client"），两者不匹配 → capture 锁定失败。**修复**：caption 匹配（bevy caption = set_title 值 "bevy-input-client"，KRunner 的 caption 字段同款值）+ window_title 兜底。
- **loc 只在 move_abs 注入时更新（l 命令恒为 (0,0)）**：AutoDevice 的 loc 只在 move_abs 注入 Motion 时更新，真实移动鼠标不更新 → loc 恒为初始 (0,0)。**修复**：新增 LocTrackerTap（TapSink 实现），proxy 转发 KWin 的 wl_pointer.motion 时回调 on_input，更新 loc 为真实指针位置（surface-local）。注意：bevy 失焦时 KWin 不转发 motion（环境限制），需窗口聚焦时才有真实指针更新。
- **parse_color 六位颜色 alpha=0（准星不可见）**：之前 parse_color 没处理六位/八位区别，六位颜色（FF0000）→ from_str_radix 返回 0xFF0000（没有 alpha 位）→ draw_crosshair 的 alpha = color & 0xFF = 0（完全透明）→ 准星不可见。**修复**（主人裁定）：六位颜色（RRGGBB）解析成 RGB，alpha 默认为 0x80（RRGGBB80）；八位颜色（RRGGBBAA）使用 RGBA（低 8 位 alpha）。
- **ppm 格式截图尺寸过大**：capture 之前用 ppm 格式（P6 二进制），可能导致图形尺寸过大。**修复**：改用 png 格式（capture::save_png，png crate 0.18）。

### control plane / clicker DSL

- **clicker DSL 的分号黏在 token 上（run_command 解析）**：run_line 用 split_whitespace 分词，分号会黏在前一个 token 上（比如 "k 3;" 分词成 ["k", "3;"]）。**修复**：run_command 用 rest.join(" ") 还原完整 dsl 再按分号切分（split(';') + trim + 过滤空行）。
- **TCP 行协议的换行限制（run 命令用文件传指令）**：TCP 行协议逐行处理（reader.lines()），多行 clicker dsl 无法一次送。**修复**（主人裁定）：run 命令用文件传指令（run <文件路径>，文件以 \n 隔开各指令，# 开头行为注释，trim 每行）——确保传输正确，不出现换行，方便 debug。
- **execute 循环 + label/goto 跳转的循环模拟**：execute 循环用 states.curr 作循环变量，goto 跳转 states.curr = label 下标，下一轮循环条件仍满足 → 继续执行 → 循环效果成立（不需要主动循环，goto 跳转模拟循环）。无限循环用 Timer 模拟：label start 31536000s（1 年）+ 末行 goto start。
- **指令结束清空 Vec<Command>（防污染）**：主人裁定「拿到新指令时丢弃全部旧指令，防止新旧指令重合污染执行」。实现：run/run_command 命令先 stop 清除旧命令（device.stop + worker.request_stop + 清空 main），execute 执行完（正常完成 + stop/play_stop 中断）统一清空 main + 重置 curr/labels。
- **删除 clicker C/c/pop 命令 + run/run_command 替代**：主人裁定删除 clicker 的 C/c/pop 命令，改成 run（文件）+ run_command（短指令，分号分隔）。抽取 parse_line_to_command（从 run_line 抽取 parse 逻辑，run_line / run_file / run_command_cmd 三处复用）。push_and_run 删除改 run_cmd（直接执行单条，不 push；TCP 逐行协议每条命令独立）。
