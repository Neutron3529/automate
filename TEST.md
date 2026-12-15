# TEST — automate 按键注入验收流程

> lead（猫娘）喵 🐾 2026-12-15 整理。防止后续忘记验收顺序与流程。
> 验收结果参考 [acceptance-report.md](/me/test/acceptance-report.md)；踩坑记录见 [PITFALLS.md](PITFALLS.md)。

## 验收顺序（主人裁定 2026-12-15，必须按此顺序）

**先 wayland bevy，再 proton bevy**。跳过早一步直接测 proton 可能导致 BUG
验证失败（wayland 基础注入没确认，proton 的问题分不清是注入层还是 wine 层）。

1. **第一步：wayland bevy client** —— 检测按键是否能触及 wayland 客户端
   （验证 automate 按键注入基础功能 + unfocus release 修复）
2. **第二步：proton bevy client** —— 检查 proton 路径是否正常
   （验证 wine/proton 环境的按键注入，跟真实 PvZ 环境非常接近）

## 第一步：wayland bevy client 测试

**目的**：确认按键注入能触及原生 wayland 客户端（排除 wine/proton 层干扰）。

### 二进制

- `/me/test/bin/bevy-input-client`（bevy 0.20.1，DefaultPlugins + Vulkan，
  ELF 64-bit linux 原生 wayland 客户端）

### 启动

```bash
cd /me/test/automate
AUTOMATE_PROXY_DEBUG=1 \
AUTOMATE_LOG_FILE=/me/test/debug-wayland-bevy.log \
RUST_LOG=info,automate=debug \
./target/release/automate /me/test/bin/bevy-input-client \
> /tmp/debug-wayland-bevy-stdout.log 2>&1 &
```

- 端口从 `AUTOMATE_LOG_FILE`  grep `control plane listening on 127.0.0.1:<port>`
- bevy client 的 KEY/BUTTON 事件输出到 **stdout**（automate 的 stdout.log，
  因为 bevy 直接写 stderr/stdout，被 automate 继承）

### 验证按键注入

发送注入命令（evdev 风格 key name，**不是** winit 的 `KeyZ`/`Digit3`）：

```bash
# control plane TCP 行文本协议
k 3      # Digit3
k d      # KeyD
k a      # KeyA
k s      # KeyS
t hello  # 文本
click 100 100
cr 200 200
```

**预期**：bevy client 的 stdout.log 出现 KEY 事件行（pressed + released）：

```
[22104] KEY key=9 key_name=Digit3 state=pressed
[22154] KEY key=9 key_name=Digit3 state=released
[22704] KEY key=23 key_name=KeyD state=pressed
...
```

### 验证 unfocus release 修复（本次会话修复，commit 8fa8f00）

触发 unfocus（聚焦别的窗口让 bevy client 失活），检查 stdout.log：

```bash
grep -iE "unfocus-release|focus-filter|KEY key=.*Alt|KEY key=.*Tab" \
  /tmp/debug-wayland-bevy-stdout.log
```

**预期**：

```
automate proxy: [focus-filter] filtered keyboard.leave surface=<n>
automate proxy: [unfocus-release] keycode=56 released    # Alt 左（KEY_LEFTALT）
automate proxy: [unfocus-release] keycode=100 released   # Alt 右（KEY_RIGHTALT）
automate proxy: [unfocus-release] keycode=15 released    # Tab（KEY_TAB）
```

bevy client 收到 Alt 左/右 + Tab 的 release 事件：

```
[3119] KEY key=51 key_name=AltLeft state=released
[3119] KEY key=52 key_name=AltRight state=released
[3119] KEY key=64 key_name=Tab state=released
```

## 第二步：proton bevy client 测试

**目的**：验证 wine/proton 环境的按键注入（跟真实 PvZ 环境非常接近）。

### 二进制

- `/me/test/bevy-input-client-win/bevy-input-client-test.exe`
  （x86_64-pc-windows-gnu 交叉编译，wine/proton 下 Vulkan + RTX 5090 渲染正常）

### proton 环境（关键！automate 的 env.rs 不设置这些）

automate 的 env.rs **不设置** `STEAM_COMPAT_DATA_PATH` / `STEAM_COMPAT_CLIENT_INSTALL_PATH`
（PvZ 靠 Steam 启动链 steam-launch-wrapper 设置）。直接 `automate proton waitforexitandrun`
会报错：

- `Proton: No compat data path?` —— 缺 STEAM_COMPAT_DATA_PATH
- `IndexError: list index out of range` —— STEAM_COMPAT_DATA_PATH 必须含数字
  （proton 脚本用 `re.findall(r'\d+', path)[-1]` 提取 appid）
- `KeyError: 'STEAM_COMPAT_CLIENT_INSTALL_PATH'` —— 缺 STEAM_COMPAT_CLIENT_INSTALL_PATH

**必须设置**：

```bash
STEAM_COMPAT_DATA_PATH=/tmp/bevy-compatdata/3590        # 含数字 appid 的路径
STEAM_COMPAT_CLIENT_INSTALL_PATH=/usr/share/steam        # Steam 安装路径
```

### 启动

```bash
cd /me/test/automate
mkdir -p /tmp/bevy-compatdata/3590
AUTOMATE_PROXY_DEBUG=1 \
AUTOMATE_LOG_FILE=/me/test/debug-proton-bevy.log \
RUST_LOG=info,automate=debug \
STEAM_COMPAT_DATA_PATH=/tmp/bevy-compatdata/3590 \
STEAM_COMPAT_CLIENT_INSTALL_PATH=/usr/share/steam \
./target/release/automate \
  /usr/share/steam/compatibilitytools.d/proton-ge-custom/proton \
  waitforexitandrun /me/test/bevy-input-client-win/bevy-input-client-test.exe \
> /tmp/debug-proton-bevy-stdout.log 2>&1 &
```

### wine 双窗口 + auto-rule 绑错窗口（已知问题）

proton 跑 console 程序会开**两个 wayland 窗口**：

- **console 窗口**（2560x512，标题为 exe 路径）——bevy 的 stdout 事件输出进这里
- **client 本体窗口**（1408x768，标题 bevy-input-client）——游戏画面

**auto-rule 绑错窗口问题**：分辨率自动连接规则按面积选最大连接，console 窗口
（2560×512=1.31M 像素）> client 窗口（1408×768=1.08M 像素），初始绑定到
console 窗口 → 按键注入到 console，client 收不到。

**解决**：用 `capture_select <client窗口pid>.<fd>` 手工绑定 client 窗口后注入正常。

### 验证

```bash
# 绑定 client 窗口后发按键（evdev 风格）
k z
k x
k 3
k enter
```

**预期**：注入响应全部 `ok key ...`；capture console 窗口截图确认 bevy 打印了
KEY 事件行（pressed + released）。

## unfocus release 修复说明（commit 8fa8f00）

**问题**：wine 侧 Alt 键 stuck 是 wine 内部状态（alt+tab 切窗口等场景下
Alt/Tab 的 release 事件丢失，wine 认为 Alt/Tab 一直按下，导致后续注入的按键
被当成 Alt 组合键 WM_SYSCHAR，游戏不响应）。

**修复**：unfocus 被过滤（不转发给 app）时，发送 Alt 左/右 + Tab 的 release
事件给 app，清除 wine 侧的 stuck 状态。

**实现**：

- `src/proxy/input.rs` 的 `release_unfocus_modifiers(conn)`：发送 Alt 左
  （KEY_LEFTALT=56）+ Alt 右（KEY_RIGHTALT=100）+ Tab（KEY_TAB=15）的 release
  事件（wl_keyboard.key opcode=3，KEY_RELEASED=0）
- `src/proxy/conn.rs` 的 `forward_kwin_event`：unfocus 被过滤
  （`focus_filter.allow=false` 且 `ev.kind.is_unfocus()`）时调用

**keycode 注意**（linux input event / input-event-codes.h）：

- KEY_LEFTALT = 56，KEY_RIGHTALT = **100**（不是 57！57 是 KEY_SPACE）
- KEY_TAB = 15
- 修饰键 56/100 在 modifier_bit 单独处理，不在 rec-core 的 KEYCODE_TO_KEY 表

## 验收脚本参考

- `/me/test/verify_host.sh`（key name 已修正为 evdev 风格）
- 验收报告：`/me/test/acceptance-report.md`