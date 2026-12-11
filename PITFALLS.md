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
- **OwnedFd 不能 derive(Clone)**：含 `Fd(OwnedFd)` 的 enum 不能 `#[derive(Clone)]`（OwnedFd 独占所有权，clone 需 dup 有副作用）；转发用 move，需要副本时显式 dup。
- **CStr vs CString**：`as_bytes_with_nul` 是 CString 的方法，CStr 没有；要含 NUL 字节用 `CString::as_bytes_with_nul()` 或 `CStr::to_bytes_with_nul()`。wayland string 解析：`CStr::from_bytes_with_nul(data)` 后 `.to_owned()` 转 CString。
- **wayland wire format fd 语义**：fd 参数**不占 wire 字节**、length 字段不含 fd，fd 纯经 SCM_RIGHTS 控制消息按参数顺序传递（参考 wayland-backend rs/wire.rs 验证 + 单测）。recvmsg/sendmsg 用 `libc::{cmsghdr, iovec, msghdr, recvmsg, sendmsg, SCM_RIGHTS, SOL_SOCKET}`——**libc 没有 `control` 模块**（别写 `use libc::control`）。
- **parse_message 返回借用要显式生命周期**：`fn parse_message<'a>(raw: &'a [u8], ...) -> Result<(Message, &'a [u8]), _>`，否则 E0106 missing lifetime。
- **apply_patch 路径相对 session 工作目录**：工作目录 /me/test 时，automate 内文件路径写 `automate/Cargo.toml`（直接写 `/me/test/automate/...` 或 `Cargo.toml` 会解析错/找不到）。
- **宿主复现稳定**：es2gears 经 proxy seat 5 轮全段错误（SIGSEGV）；proxy 转发消息数恒定（136）= 确定性崩溃非 flake。