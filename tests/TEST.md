# TEST.md — automate 测试代码说明

> 主人裁定 2026-12-15：整理测试代码 + 描述用途。
> 2026-12-16：bevy-input-client / test-client 移入 `tests/`，测试方法更新（es2gears / wayland bevy / proton bevy / test-client）。

## 目录结构

```
<test>/tests/                    # 测试代码（本目录）
  run_cmd_test.py                # run/run_command 命令测试
  shortterm_test.py              # 短期目标验收测试
  test-client/                   # automate-test-client（渲染与输入路由验证客户端）
  bevy-input-client/             # bevy-input-client（按键注入验收客户端，wayland + windows 交叉编译）
<automate>/                      # automate 仓库（cargo 测试）
  automate/src/control/mod.rs   # lib 测试（cargo test --lib）
  tools/*_smoke/                 # smoke 测试工具（独立 crate，cargo run -p <名>）
```

> 路径约定：`<test>` = `/me/test`，`<automate>` = `/me/test/automate`。

## 测试客户端

### test-client（automate-test-client）

**用途**：验证嵌套 compositor 的渲染与输入路由——每帧动画（移动斜纹 + 帧计数条）、指针十字线跟随 + 点击换色调色板、键盘 raw keycode/utf8 打印。

**源码**：`tests/test-client/`（automate workspace member）。

**编译**：
```bash
cd <automate>
CARGO_TARGET_DIR=<automate>/target cargo build -p automate-test-client
# 产物：<automate>/target/debug/automate-test-client
```
> 注意：`debug` feature 是 automate 主 crate 的，automate-test-client 没有此 feature，编译**不要**带 `--features debug`（会报 "does not contain this feature"）。

**运行**：
```bash
./target/release/automate -- ./automate-test-client
# WAYLAND_DISPLAY 由 automate 注入；或手动 WAYLAND_DISPLAY=wayland-N automate-test-client
```

### bevy-input-client

**用途**：标准 Wayland 图形程序（Bevy 0.20 渲染窗口），把鼠标/键盘输入事件以单行文本持续记录到 stdout（`[ms] KEY key=.. key_name=.. state=pressed/released` 等），用于按键注入验收。tiled 布局验证版画棋盘格 + 行列编码条。

**源码**：`tests/bevy-input-client/`（**独立** cargo 项目，自带 `[patch.crates-io]` wgpu-hal / bevy_render，不在 automate workspace 内）。

**wayland 版编译**：
```bash
cd <test>/tests/bevy-input-client
CARGO_TARGET_DIR=<automate>/target cargo build --release
# 产物：tests/bevy-input-client/target/release/bevy-input-client
# 交付副本：拷到 <test>/bin/bevy-input-client（供 automate 启动）
```
> 无 GPU 环境（DSH 沙箱无 /dev/dri）靠 `wgpu` 的 `gles` feature 走 mesa llvmpipe 软件渲染；`blake3` 用 `pure` feature（纯 Rust，避开 windows-gnu 交叉编译的 SIMD 汇编链接问题）。

**windows 版交叉编译**（proton 验收用）：
```bash
cd <test>/tests/bevy-input-client
CARGO_HOME=<test>/.cargo-home RUSTUP_HOME=<test>/.rustup \
  PATH=<test>/mingw/usr/bin:$PATH RUSTFLAGS="" \
  cargo build --release --target x86_64-pc-windows-gnu
# 产物：<test>/bevy-input-client-win/bevy-input-client-test.exe
```
完整工具链与踩坑见 `<automate>/docs/reports/win-build-report.md`。

## 测试方法

### 测试顺序约定（主人强调，必须按此顺序）

**先 wayland bevy，再 proton bevy**（不能跳过第一步）：
1. **第一步：wayland bevy client** —— 检测按键是否能触及原生 wayland 客户端（排除 wine/proton 层干扰）
2. **第二步：proton bevy client** —— 检查 proton 路径是否正常

跳过早一步直接测 proton 可能导致 BUG 难以定位（注入层 vs wine 层分不清）。完整验收流程见 `<automate>/TEST.md`。

### es2gears（wayland 渲染 / proxy 转发验证）

**用途**：`es2gears_wayland` 是系统 wayland 渲染测试程序（`/usr/bin/es2gears_wayland`），验证 automate proxy 对真实 wayland 渲染程序（EGL/dmabuf 路径）的转发。

**运行**：
```bash
cd <automate>
./target/release/automate es2gears_wayland
```

**已知限制**：DSH 沙箱嵌套限制——automate launcher 的 bwrap `--dev-bind / /` 不递归绑定 `<test>`（DSH 沙箱独立 mount），bwrap 里 proxy socket 不可达 → `EGLUT: failed to initialize native display`。**主人宿主环境**（`<test>` 是普通目录，bwrap 可达）可正常测。proxy 转发 es2gears 的历史排查（EGLUT / 段错误根因）见 `<automate>/DESIGN.md` 的 es2gears 相关条目。

### wayland bevy client（按键注入验收 · 第一步）

**启动**：
```bash
cd <automate>
rm -f <test>/debug-wayland-bevy.log /tmp/debug-wayland-bevy-stdout.log
AUTOMATE_PROXY_DEBUG=1 AUTOMATE_LOG_FILE=<test>/debug-wayland-bevy.log \
  RUST_LOG=info,automate=debug \
  ./target/release/automate <test>/bin/bevy-input-client \
  > /tmp/debug-wayland-bevy-stdout.log 2>&1 &
sleep 6
# 从日志 grep 控制平面端口
grep "control plane listening" <test>/debug-wayland-bevy.log
```

**验证按键注入**（control plane TCP 行文本协议，evdev 风格 key name，**不是** winit 的 `KeyZ`/`Digit3`）：
```bash
k 3      # Digit3
k d      # KeyD
k a      # KeyA
t hello  # 文本
click 100 100
cr 200 200
```
**预期**：bevy 的 stdout.log 出现 KEY 事件行（pressed + released）：
```
[22104] KEY key=9 key_name=Digit3 state=pressed
[22154] KEY key=9 key_name=Digit3 state=released
```

**unfocus release 修复验证**（commit 8fa8f00）：触发 unfocus（聚焦别的窗口让 bevy 失活），检查 Alt 左/右 + Tab 的 release 事件是否发给 app（清除 wine 侧 stuck 状态）。详见 `<automate>/TEST.md`。

### proton bevy client（按键注入验收 · 第二步）

**必须设置的环境变量**（automate 的 env.rs **不设置**这些，PvZ 靠 Steam 启动链设置）：
```bash
STEAM_COMPAT_DATA_PATH=/tmp/bevy-compatdata/3590        # 含数字 appid 的路径（proton 用 re.findall(r'\d+') 提取）
STEAM_COMPAT_CLIENT_INSTALL_PATH=/usr/share/steam        # Steam 安装路径
```

**启动**：
```bash
cd <automate>
mkdir -p /tmp/bevy-compatdata/3590
AUTOMATE_PROXY_DEBUG=1 AUTOMATE_LOG_FILE=<test>/debug-proton-bevy.log \
  RUST_LOG=info,automate=debug \
  STEAM_COMPAT_DATA_PATH=/tmp/bevy-compatdata/3590 \
  STEAM_COMPAT_CLIENT_INSTALL_PATH=/usr/share/steam \
  ./target/release/automate \
    /usr/share/steam/compatibilitytools.d/proton-ge-custom/proton \
    waitforexitandrun <test>/bevy-input-client-win/bevy-input-client-test.exe \
  > /tmp/debug-proton-bevy-stdout.log 2>&1 &
```

**wine 双窗口 + auto-rule 绑错窗口（已知问题）**：proton 跑 console 程序会开**两个 wayland 窗口**——console 窗口（2560x512，标题为 exe 路径，bevy stdout 进这里）+ client 本体窗口（1408x768，游戏画面）。auto-rule 按面积选最大连接，console 窗口面积更大 → 初始绑定到 console → 按键注入到 console，client 收不到。
**解决**：用 `capture_select <client窗口pid>.<fd>` 手工绑定 client 窗口后注入正常。

**验证**：绑定 client 窗口后发按键（`k z` / `k x` / `k 3` / `k enter`），注入响应全部 `ok key ...`；capture console 窗口截图确认 bevy 打印了 KEY 事件行。

## tests/ 测试脚本

### run_cmd_test.py

**用途**：测试 control plane 的 run / run_command 命令（主人裁定 2026-12-15 重构）。

**测试项**：
1. `run <文件>`：读取文件执行（\n 分隔，# 注释，trim 空白，跳过空行）
2. `run_command <dsl>`：短指令（分号分隔，过滤空行——尾分号会多出来空行）
3. `label/goto` 循环：k 3 被按多次（循环跳转）+ stop 中断

**用法**：
```bash
python3 <test>/tests/run_cmd_test.py <端口>
```

**前置**：先启动 automate + bevy client（wayland），从日志 grep 端口。

### shortterm_test.py

**用途**：测试短期目标（主人裁定 2026-12-15）：
1. loc debug：`l` 命令返回真实指针位置（LocTrackerTap）
2. capture_with_pointing：截图 + 准星（png 格式）
3. png 格式截图：capture / capture_select 输出 png

**用法**：
```bash
python3 <test>/tests/shortterm_test.py <端口>
```

**前置**：先启动 automate + bevy client（wayland），从日志 grep 端口。

## automate 仓库的 smoke 测试（独立 crate）

**位置**：`<automate>/tools/<smoke名>/`（主人问题 2「workspace 与 bin 分开」：每个 smoke 是独立 crate，独立 Cargo.toml + 文件夹）

**运行**：`cargo run -p <smoke名>`（需要 wayland 环境 + automate 依赖；原 `cargo run --bin <smoke名>`）

| smoke | 用途 |
|---|---|
| `control_smoke` | control plane 命令系统测试（click/k/t/run/run_command/capture 等）|
| `proxy_smoke` | proxy 转发测试（KWin → app 的事件转发）|
| `proxy_seat_smoke` | proxy seat 测试（automate-seat socket）|
| `seat_smoke` | seat 测试（ControlledApp / proxy seat）|
| `record_smoke` | 录制测试（rec arm/mark/stop/replay）|
| `x11_bridge_smoke` | x11 bridge 测试（Xwayland bridge，x11 feature）|

**注意**：smoke 测试需要 wayland 环境（KWin / automate-seat socket），DSH 沙箱
环境受限（<runtime> 只读 + 无 /dev/dri），部分 smoke 在沙箱内跑不通
（环境限制非回归）。纯逻辑验证用 `cargo test --lib`。

## automate 仓库的 lib 测试（cargo test --lib）

**位置**：`automate/src/control/mod.rs` 等模块的 `#[test]`

**运行**：
```bash
cd <automate>
CARGO_TARGET_DIR=<automate>/target cargo test --release --features debug --lib
```

**测试覆盖**（91 个测试）：
- `parse_color`：六位/八位颜色解析（主人裁定 2026-12-15）
- `draw_crosshair`：准星绘制（alpha blending / 线宽 / 越界安全）
- `record_xdg_app_id`：xdg_toplevel 元信息旁路记录（set_app_id + set_title）
- `save_png`：png 编码验证
- 其他 control / proxy / seat 模块的逻辑测试

## 清理约定

- **无用截图**：测试产生的 png/ppm 截图用完即删（/tmp/ 下的测试截图）
- **无用 log**：debug-*.log / automate-stderr.log 等临时 log 用完即删
- **测试脚本**：放 `<test>/tests/`（本目录），不放 <test>/ 顶层
- **报告/研究/笔记**：放 `<automate>/docs/` 下的 `reports/` / `research/` / `notes/`（已整理）