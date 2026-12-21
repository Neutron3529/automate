# automate

应用级 MITM Wayland proxy 编排工具：对目标应用扮演 compositor、对真实 KWin 扮演
client，在 bwrap 沙箱中运行目标程序并接管其 Wayland/X11 连接，提供按键/指针注入、
录制回放、截图等控制平面能力。

> **当前只支持 KWin Wayland**（开发/验收环境只有 KWin Wayland 会话，没有其他
> compositor 可测试）。主要用途：**harness 在隔离环境中使用电脑**——把目标程序
> （游戏、客户端等）包进 automate 的 proxy seat + bwrap 沙箱，从外部通过 control
> plane 注入输入、录制、截图。

# 为什么要用automate

> 这一节是纯人写的，Agent不应该修改这一段，如果必须修改，Agent必须提醒“哪一句错了，应该如何修改”，而且必须止于提示，不能由Agent修改。

这是（另）一个Computer Use的设计。

我们需要什么样的Computer Use？我们需要让AI点击图形界面关机，或者我们真的需要AI通过操作系统桌面提供的接口，去修改操作系统的设置，然后改坏了设置导致无法开机吗？

很显然，我们需要的并不是这种不受控的Computer Use。我们并不需要一个跟用户抢鼠标的Agent。我们需要的是，允许AI打开隔离的窗口，在隔离的窗口中，进行截屏/鼠标点击/发送键盘之类的操作。

这里，显而易见地，需要做一个隔离，将用户的家目录，与打开的程序做隔离。

如果允许Agent访问用户家目录，Agent有可能读取到家目录的重要文件（比如.ssh中的私钥）。因此，家目录必须用bwrap之类的程序做一次隔离。

出于隔离/自动化/程序操作……之类的角度，我（找qwen4）做了这个程序。

初版程序耗时一周（走了好几条弯路，或许直接上deepseek会更快一些），仅在kwin上做了测试了Wayland程序（capture只适配了kwin，因为qwen4不会写截图）
由于X11需要多写不少代码，而且都可以替换成wayland（proton有一个用wayland的环境变量（`PROTON_ENABLE_WAYLAND=1`），godot也可以直接指定使用wayland（通过`--display-driver wayland --display-server wayland`）），automate暂时不支持X11。这个支持，可以由用户找AI修（大概跟qwen4差不多的AI就能修了），也可以等我哪天发现有绕不过的X11需求（或者等X11被彻底淘汰）

## 环境要求

- KWin Wayland 会话（`WAYLAND_DISPLAY` 可用，如 `wayland-1`）
- NVIDIA GPU（A 类 env 默认走 PRIME offload 到 RTX）
- `bwrap`（bubblewrap，沙箱隔离）
- Rust toolchain（workspace 根 `Cargo.toml`，edition 2024）

## 编译

```bash
cd automate

# 默认（kwin + temp-key-inject feature）
cargo build --release

# debug/test 场景：开启 debug feature（AUTOMATE_LOG_FILE / AUTOMATE_PROXY_DEBUG 等
# debug env 的读取代码才编译进二进制；默认 release 不含这些）
cargo build --release --features debug

# x11/xwayland 支持（远期目标，默认关；需要时显式开启）
cargo build --release --features x11 # 目前x11的支持并不完善，后续可能会支持。目前你可以让AI帮你支持
```

> 测试用 `cargo test --release --features debug --lib`（91 个 lib 测试）。

### 编译时环境变量（`option_env!`，编译期取值，不设则用默认值）

路径常量集中在 `automate/src/consts.rs`，全部走 `option_env!` —— **编译时**设置对应环境变量
即可覆盖默认值，不设置则用内置默认值（编译后固定，运行时改 env 无效）：

| 环境变量 | 常量 | 默认值 | 说明 |
|---|---|---|---|
| `AUTOMATE_FAKEHOME` | `FAKEHOME` | `/me/fakehome` | 沙箱/游戏配置 HOME |
| `AUTOMATE_REAL_HOME` | `REAL_HOME` | `/home/neutron` | 真实家目录（fallback） |
| `AUTOMATE_PORT_FILE_DIR` | `PORT_FILE_DIR` | `/me/fakehome/automate` | 端口/信息落盘根目录 |
| `AUTOMATE_READ_ONLY_DIRS` | `READ_ONLY_DIRS` | `/game=>/game` | bwrap 只读挂载映射（`src=>dst`，多个映射冒号分隔） |
| `AUTOMATE_X11_SOCKET_DIR` | `x11::SOCKET_DIR` | `/me/fakehome/automate/x11` | bridge X server socket 目录（需 x11 feature） |
| `AUTOMATE_X11_UNIX_DIR` | `x11::UNIX_DIR` | `/tmp/.X11-unix` | X11 协议标准 socket 目录（需 x11 feature） |

示例（编译时覆盖沙箱路径）：
```bash
AUTOMATE_FAKEHOME=/my/fakehome AUTOMATE_READ_ONLY_DIRS=/game=>/game:/opt/game=>/mnt/game \
  cargo build --release
```

## 运行

```bash
./target/release/automate [--record <path>] [--] <command> [args...]
```

启动 proxy seat（双路全开 MITM）并在 bwrap 沙箱中运行 `<command>`。

- `--record <path>`：从启动起录制人手输入（等价 `rec arm`，JSON 落盘）
- `--`：分隔 automate 选项与目标程序参数
- 示例：`./target/release/automate es2gears_wayland`、
  `./target/release/automate -- ./tests/bevy-input-client/target/release/bevy-input-client`

### 运行时环境变量

| 环境变量 | 生效条件 | 说明 |
|---|---|---|
| `RUST_LOG` | 总是 | 日志级别（默认 `warn,automate=info`） |
| `AUTOMATE_LOG_FILE` | debug feature | 日志落到文件（Steam 启动吞 stderr 时用） |
| `AUTOMATE_PROXY_DEBUG` | debug feature | proxy 协议调试日志 |
| `AUTOMATE_PORT_DIR` | debug feature | 端口落盘目录覆盖（测试用临时目录） |
| `AUTOMATE_NO_BWRAP` | debug feature | 跳过 bwrap 沙箱 |
| `AUTOMATE_EXIT_GRACE` | debug feature | 目标退出后整组 SIGKILL 前的 grace 秒数 |

### 子进程 env 注入（`automate/src/env.rs`，不污染 automate 本体）

automate 给子进程（目标程序）注入两类 env，**只改子进程 map，不 `set_var` 本体**：

- **A 类 gaming 默认**（本体未定义才填默认，用户显式设置可覆盖）：NVIDIA PRIME
  offload 三件套（`__NV_PRIME_RENDER_OFFLOAD` 等）+ proton/wine/DXVK 调优
  （`PROTON_ENABLE_WAYLAND=1`、`WINEDLLOVERRIDES`、`DXVK_FRAME_RATE` 等）。
- **B 类强制路由**（强制覆盖，否则应用直连真实 KWin 绕过 proxy）：`WAYLAND_DISPLAY`、
  `DISPLAY`、`HOME`（=FAKEHOME）、`DOTNET_ROOT`（仅 wine/proton 目标）。

## 调试 / 深入了解看哪些 md

| 文档 | 内容 |
|---|---|
| `DESIGN.md` | 架构设计（proxy 架构、启动时序、各模块职责、历史根因排查） |
| `PITFALLS.md` | 踩坑记录（遇到的坑 + 解法） |
| `TEST.md` | 按键注入验收流程（wayland bevy → proton bevy 顺序） |
| `tests/TEST.md` | 测试代码说明（测试客户端、es2gears/bevy 测试方法、smoke/lib 测试） |
| `TODO.md` | 待办与远期目标（rootless、x11 等） |
| `docs/notes/` | 开发笔记 |
| `docs/reports/` | 验收/修复报告（acceptance、capture-tiled-fix、submit-deadlock、win-build 等） |
| `docs/research/` | 研究文档（capture 设计/解码、rec 架构、cua driver 等） |

调试建议：先开 `AUTOMATE_PROXY_DEBUG=1`（需 debug feature 编译）+ `RUST_LOG=info,automate=debug`
跑一遍，对照 `DESIGN.md` 的 proxy 协议序列定位问题。
