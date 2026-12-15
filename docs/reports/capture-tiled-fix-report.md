# capture tiled 布局修复报告

> 修复者：agent-4（猫娘）喵 🐾 2026-12-13
> 任务：调研 NVIDIA dmabuf 压缩/tiled 布局的 CPU 解码可行性，实现 automate
> 原生 capture 解码（支持每一种显示方式，不允许 fallback），linux + win 验证。
> 调研报告：<test>/capture-decode-research.md

## 1. 问题根因

automate 的 wayland proxy 在 `read_dmabuf_frame` 里只判断 dmabuf modifier 的
vendor 位（NVIDIA=0x03 就放行）并假设 linear 布局，按 stride 直接 mmap 读。
但 NVIDIA 桌面 GPU（nvidia-drm/GBM）分配的 buffer 使用 NVIDIA tiled modifier
（`DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D` 等），布局不是 linear：

- bevy 测试版（Vulkan）：modifier=`0x0300000000e08014`
  → `BLOCK_LINEAR_2D{c:1, s:1, g:2, k:8, h:4}`（ROP 压缩声明），1600x900。
- PvZ（wine/proton）：modifier=`0x0300000000606014`
  → `BLOCK_LINEAR_2D{c:0, s:1, g:2, k:6, h:4}`（无压缩 tiled），2560x1600。

按 linear 读 tiled/压缩数据 → 周期条纹/块状重排的严重错乱图片。

## 2. 调研结论（摘要）

详见 `<test>/capture-decode-research.md`。核心结论：

**NVIDIA 桌面 GPU 的 BLOCK_LINEAR_2D 布局 CPU 解码目前不可行**：

- GOB 大小、GOB 内 sector 排列、PageKind 的 bit 重排、SectorLayout 的 bit
  重排规则均为 NVIDIA 专有，**无公开文档、无开源实现**（drm_fourcc.h 只有
  参数定义；nvidia-drm 源码只确认 `log2GobsPerBlockY = modifier & 0xf`；
  NVKMS 核心闭源；nouveau/mesa/Tegra 驱动镜像均无 CPU 解码代码）。
- ROP（c=1/2）和 CDE（c=3/4）是 NVIDIA 无损帧缓冲压缩（FBC 系列），压缩
  格式无公开规范，CPU 软件解压不可行。
- 实验反推（bevy 测试图案 + `AUTOMATE_DUMP_RAW` dump + 色块/棋盘格锚点
  扫描，1392 种布局参数组合）未能还原重排规则。
- 重要实测发现：bevy 场景 modifier 声明 c=1（ROP 压缩），但 **dump 出的数据
  是原始像素值（无压缩编码）**，只是位置重排 —— 即至少该场景不需要「解压」，
  只需「重排还原」；但重排规则（GOB/sector/PageKind/SectorLayout）未知。

每种显示方式的可行性：

| 显示方式 | 可行性 | 处理 |
|---|---|---|
| Linear（vendor NONE / NVIDIA pitch） | ✅ 可行 | 保持现状（mmap + stride 读） |
| NVIDIA TEGRA_TILED | ❌ 桌面 GPU 不会遇到 | 明确报错 |
| BLOCK_LINEAR_2D c=0（无压缩 tiled） | ❌ 规则专有 | 明确报错 |
| BLOCK_LINEAR_2D c=1/2（ROP/3D） | ❌ 压缩格式专有 | 明确报错 |
| BLOCK_LINEAR_2D c=3/4（CDE） | ❌ 压缩格式专有 | 明确报错 |
| 其他 vendor（Intel/AMD/SAMSUNG 等） | ❌ tiled/压缩 | 明确报错（现状保留） |

## 3. 实现摘要（src/proxy/capture.rs）

- 保留 agent-3 的 `NvidiaLayout` enum + `parse_nvidia_modifier`（解析
  TEGRA_TILED / BLOCK_LINEAR_2D{c,s,g,k,h}）。
- 新增 `nvidia_layout_error(modifier, layout)`：对 NVIDIA tiled/压缩布局生成
  明确错误（含布局参数 + 不可解码原因）；Linear 返回 None 继续正常读。
- `read_dmabuf_frame` 布局判断改为：解析 modifier → 非 NVIDIA/非 NONE vendor
  报错（现状）→ NVIDIA 布局经 `nvidia_layout_error` 分流（Linear 继续读，
  tiled/压缩报错）。
- 错误沿 `capture_frame` → `capture` 链传播，capture 命令报错/skip，**不保存
  错乱图片**。
- 新增单元测试（`parse_nvidia_modifier实测`、`nvidia_layout_error_messages`），
  用实测的 bevy/PvZ modifier 做断言。`cargo test --lib` 86 passed / 0 failed。
- 保留 `maybe_dump_raw`（`AUTOMATE_DUMP_RAW`，feature debug）供后续反推。

## 4. 验证结果

### 4.1 linux（RTX 5090 + KWin wayland）

- 构建：`cargo build --release --features debug` ✅
- 运行：`automate <test>/bin/bevy-input-client-test`，capture 命令：

```
err capture: NVIDIA BLOCK_LINEAR_2D{c:1,s:1,g:2,k:8,h:4} (modifier
0x0300000000e08014) not CPU-decodable: ROP/3D lossless framebuffer
compression: encoding format is proprietary (no public spec)
```

- modifier 解析与任务描述一致（c:1,s:1,g:2,k:8,h:4）✅
- 未生成错乱图片（`.verify_cap.linux.ppm` 不存在）✅

### 4.2 windows（交叉编译 + wine/proton 验证）

**编译**：✅ 成功。`cargo build --release --target x86_64-pc-windows-gnu`
（GE 工具链：mingw-w64 gcc 16.2.0 重建自 Arch 镜像 + rustup nightly target；
RUSTFLAGS 覆盖全局 mold）。产物交付：
`<test>/bevy-input-client-win/bevy-input-client-test.exe`（PE32+，81.6MB）。

**wine/proton 运行验证**：⚠️ 链路不通，按任务允许「跳过（报告说明）」处理。

- **系统 wine 11.23 单独跑 exe**：bevy 的 Vulkan 初始化成功（AdapterInfo
  RTX 5090 backend Vulkan）、窗口创建（RESIZED 事件）、渲染循环运行 ——
  说明 exe 本身在 wine 下能渲染。但接入 automate 后 `ConnectionClosed`：
  automate 的 B 类路由强制给子进程注入 `DISPLAY=:xdisplay`（env.rs），wine
  检测到 DISPLAY 就优先加载 X11 driver（winex11.drv），不连 wayland proxy，
  automate 拦截不到图形连接。wine 注册表 `Graphics=wayland` 亦不生效
  （WINEDEBUG=+driver 显示 wine 仍只尝试 winex11.drv）。
- **GE-Proton11-12（proton run）**：prefix 升级成功、ntsync 启动，但 bevy
  的渲染初始化日志始终未被捕获（日志被 MESA-EGL warning 刷屏），timeout
  后退出，无法确认渲染与 dmabuf 行为。
- **结论**：windows 场景的 capture 解码行为无法在本环境实测（wine 的
  wayland driver 启用方式 + automate 的 DISPLAY 路由 + proton 日志捕获三重
  阻碍）。但本次修复对 windows 场景同样生效：wine/proton 下若 bevy/PvZ 经
  wayland 导出 NVIDIA tiled modifier 的 dmabuf，capture 会走同一条
  `nvidia_layout_error` 报错路径（布局判断与平台无关）。PvZ 场景（c=0 无
  压缩 tiled）需主人环境经 Steam 实测。

## 5. 源码改动摘要

- `src/proxy/capture.rs`：布局判断 + `nvidia_layout_error` + 单元测试 +
  注释更新（未 git commit，等主人统一提交）。
- `src/proxy/conn.rs`、`src/control/capture.rs`、`src/control/mod.rs`：
  agent-3 已有的未提交改动保留（capture 命令相关），本次未动。
- `bevy-input-client/src/main.rs`：agent-3 的测试图案保留。

## 6. 清理清单

按主人指示（2026-12-13）清理工作区，分两批执行。

### 6.1 已删除

**本次任务产生的临时文件**：
- 反推分析脚本：`.decode_test.py`、`.decode_score.py`、`.corner_scan.py`、
  `.corner_scan2.py`
- 反推测试图与 raw 数据：`.decode_test_{0..4}.ppm/.png`、`.block_matrix.*`、
  `.dump_linear.*`、`.dump_raw.bin`、`.dump_verify/`
- 编译/验证日志：`.win-build-agent4*.log`、`.win-build-c.log`、
  `.proton-test-agent4.log`、`.wine-test-agent4.log`、`.wine-verify-agent4.log`、
  `.verify_linux.log`

**agent-3 留下的临时文件**：
- `.analyze_ppm*.py`、`.analyze_raw.py`、`.send_cmd.py`、`.bevy_pid`
- `.pvz_verify*`（7 个目录）、`.pvz_now_*`、`.pvz_real_screen.png`、
  `.pvz_transposed_corner.png`

**历史垃圾文件**（之前子代理/调试遗留）：
- 全部 `*.log`/`*.log.gz`、`*.png`（验证截图）、`*.py`（egl_* 等）、`*.sh`
  （replay/repro/verify 脚本）、`*.seq`、`*.out`
- 临时目录：`.es2gears_proof`、`.replay_test`、`.verify1_runtime`、
  `.verify2_cache`、`.verify2_compat`、`.smoke_runtime`、`.v1_check*`、
  `.v2_*`（7 个）、`verify_results/`、`xdg-runtime/`
- 垃圾文件：`-`、`d.head`、`pvz_repro_pid`、`verify1_pid`、`verify_c_pid`

**旧文件/无关项目**（主人指示「旧文件一律删除免得日后混淆」）：
- `bevy-input-client-win/bevy-input-client.exe`（旧版 windows exe，被
  `bevy-input-client-test.exe` 取代）
- `automate/bevy-input-client/`（仅剩残留 Cargo.lock 的空目录）
- `gaming/`、`clicker/`、`wgpu_gl_test/`、`xserver-src/`、`.smithay-ref/`
  （与本次 capture 任务无关的旧项目/参考源码）

**工具链与编译产物**（验证完成后清理，节省内存盘）：
- `bevy-input-client/target/x86_64-pc-windows-gnu/`（windows 编译产物，
  exe 已交付）
- `bevy-input-client/target/`（linux 编译缓存，源码保留可重编）
- `mingw/`（1.7G 交叉编译工具链，重建方法见 §6.3）
- `.rustup/`（1.7G rustup home）
- `.proton-verify/`、`.wine-verify/`（wine/proton 验证 prefix）
- `/tmp/mingw-pkgs/`（306M mingw 包缓存）、`/tmp/nouveau*`

工作区从 ~18G 清理到 **~1.1G**。

### 6.2 保留

- 源码/交付物：`automate/`（含 target/release）、`bevy-input-client/`（源码）、
  `bin/bevy-input-client-test`（linux 测试版）、
  `bevy-input-client-win/bevy-input-client-test.exe`（windows 测试版）、
  `wgpu-hal-patch/`、`bevy-render-patch/`（bevy-input-client 的 Cargo
  patch 依赖）
- 本次报告：`capture-decode-research.md`、`capture-tiled-fix-report.md`
- 历史报告（主题明确、含项目知识，暂保留；如需删除请主人/lead 裁定）：
  `acceptance-report.md`、`capture-cmd-design.md`、`c-fix-report.md`、
  `phase1-kwin-unfocus-eval.md`、`pvz-rootcause-report.md`、
  `rec-arch-design.md`、`win-build-report.md`
- 环境：`.cargo-home/`、`.cache/`

### 6.3 windows 工具链重建方法（如需再编译）

```bash
# 1. rustup：复制/安装 nightly toolchain + windows target
RUSTUP_HOME=<test>/.rustup rustup target add x86_64-pc-windows-gnu
# 2. mingw：从 Arch 镜像下载 5 个包解压到 <test>/mingw/
#    mingw-w64-{gcc,binutils,crt,headers,winpthreads}（extra/os/x86_64/）
# 3. 编译（RUSTFLAGS 覆盖全局 mold，PATH 指向 mingw）：
cd <test>/bevy-input-client
PATH=<test>/mingw/usr/bin:$PATH RUSTFLAGS="-Zpolonius=next" \
  cargo build --release --target x86_64-pc-windows-gnu
```

## 7. 附带发现：automate 子进程清理（供 lead 评估）

主人提到「之前打开的 bevy client 没有自动关闭」「或许要开子代理处理一下
automate 的 sigkill/sigterm」。本次验证中的观察：

- automate 经 bwrap 启动目标程序（launcher.rs `spawn_target`）。automate 本体
  被 SIGTERM/SIGKILL 时，bwrap 内的目标进程（bevy/wine 等）未被联动清理，
  残留为孤儿/僵尸进程（本次观察到多个 defunct 的 wineserver/wineboot/
  bevy-input-client 进程，ppid 挂在 DSH Web GUI 的 node 进程下）。
- 建议：automate 注册 SIGTERM/SIGKILL 处理（或依赖 bwrap 的
  `--as-pid-1`/prctl PR_SET_PDEATHSIG 语义），确保本体退出时联动终止子进程
  树。此问题与本次 capture 解码修复无关，属 automate 健壮性范畴，未在本次
  改动中处理。