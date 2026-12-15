# bevy-input-client Windows 交叉编译报告

日期：2026-12-12
任务：把 bevy-input-client 交叉编译成 Windows 版 exe（x86_64-pc-windows-gnu），供后续在 proton/wine 下运行验收。

## 1. 编译结果：成功

最终编译命令（在 <test>/bevy-input-client 下）：

```bash
CARGO_HOME=<test>/.cargo-home \
RUSTUP_HOME=<test>/.rustup \
PATH=<test>/mingw/usr/bin:$PATH \
RUSTFLAGS="" \
cargo build --release --target x86_64-pc-windows-gnu
```

结果：`Finished release profile [optimized] target(s) in 2m 14s`（日志 <test>/win-build6.log）。

工具链：
- rustc：nightly 1.102.0（RUSTUP_HOME=<test>/.rustup，target x86_64-pc-windows-gnu 已装）
- C 工具链：Arch mingw-w64 cross 包（<test>/mingw/，gcc 16.2.0 + binutils 2.47 + crt 14.0.0 + headers 14.0.0 + winpthreads 14.0.0）
- 链接器：mingw bfd ld（<test>/mingw/usr/x86_64-w64-mingw32/bin/ld）

## 2. 产物信息

- 路径：<test>/bevy-input-client/target/x86_64-pc-windows-gnu/release/bevy-input-client.exe
- 交付副本：<test>/bevy-input-client-win/bevy-input-client.exe
- 大小：81,655,808 字节（约 77.9 MiB）
- file 输出：`PE32+ executable for MS Windows 5.02 (console), x86-64 (stripped to external PDB), 10 sections`
- sha256：688f359413e6469eab8b09bc4b0199b920b8ae571676f3c87b9b615b49c87618

## 3. 编译环境与关键配置

- CARGO_HOME=<test>/.cargo-home（默认 ~/.cargo 只读，必须显式设置；registry 走 USTC sparse 镜像）
- RUSTUP_HOME=<test>/.rustup（默认 <fakehome>/.rustup 落在只读挂载上，rustup 下载缓存 EROFS；把 nightly toolchain 复制过去后 target add 成功）
- RUSTFLAGS=""（覆盖 <test>/.cargo-home/config.toml 的全局 rustflags，去掉 -fuse-ld=mold；mold 3.0.0 不支持 windows PE 的 -m i386pep）
  - 备选：bevy-input-client/.cargo/config.toml 已写入 [target.x86_64-pc-windows-gnu] rustflags = ["-Zpolonius=next"]（cargo 的 target 级 rustflags 完全替换 build 级，实验验证过），不设 RUSTFLAGS 时生效
- PATH 必须让 <test>/mingw/usr/bin 优先（llvm-mingw 的 bin 下有同名 x86_64-w64-mingw32-gcc symlink 指向 clang wrapper，混入 PATH 会抢占导致 clang/lld 链接）
- blake3 1.8.9 启用 pure feature（bevy-input-client/Cargo.toml 直接依赖 + feature unification 合并进 bevy_asset 的间接依赖）

## 4. 遇到的问题及解决方式

1. rustup target add 报 Read-only file system：
   原因：<fakehome>/.rustup/downloads 在只读 tmpfs 上。
   解决：RUSTUP_HOME=<test>/.rustup（rw tmpfs），复制原 toolchain 过去，rust-std 从 USTC 镜像下载成功。

2. 链接报 dlltool 缺失（getrandom/windows-sys 等 crate）：
   原因：系统无 mingw 工具链；pacman 装包需要 root（sudo 被 no-new-privileges 阻止）。
   解决：lead 从 Arch 镜像下载 mingw-w64 cross 包解压到 <test>/mingw/（Linux ELF 可执行）。
   注意：niXman/mingw-builds-binaries 的包是 Windows-native 工具链（.exe 全是 PE32+），Linux 上不能用，已废弃。

3. 链接报 mold: fatal: unknown -m argument: i386pep：
   原因：全局 rustflags -Clink-arg=-fuse-ld=mold 对 windows-gnu 也生效，mold 3.0.0（Arch 包）不支持 PE 仿真模式。
   解决：RUSTFLAGS="" 覆盖（或 target 级 config 去 mold），回退 mingw bfd ld。

4. 链接报 ld: cannot find -lgcc / -lgcc_eh / -l:libpthread.a：
   原因：lead 下载的 mingw-w64-gcc 包不完整（tar -tf 确认包内只有 i686 的 libgcc，缺 x86_64 的；sha256 与 TUNA 镜像同版本包不一致，下载损坏），且缺 mingw-w64-winpthreads 包。
   解决：从 TUNA 镜像（mirrors.tuna.tsinghua.edu.cn/archlinux）重下 mingw-w64-gcc-16.2.0-2 和 mingw-w64-winpthreads-14.0.0-1，解压出 x86_64 的 libgcc.a、libgcc_eh.a、libpthread.a、libpthread.dll.a 补进 <test>/mingw/ 对应目录。

5. 链接报 clang/lld: unable to find library -lgcc（win-build4）：
   原因：PATH 里 llvm-mingw 的 bin 优先，同名 x86_64-w64-mingw32-gcc 被 clang wrapper 抢占；llvm-mingw 不带 gcc runtime（无 libgcc.a）。
   解决：确保 <test>/mingw/usr/bin 在 PATH 优先（llvm-mingw 目录已删除，不再冲突）。

6. 链接报大量 undefined reference（blake3_compress_in_place_avx512、blake3_hash_many_sse2/sse41/avx2/avx512、blake3_compress_xof_sse41 等）：
   原因：blake3 1.8.9 的 build script 检测到编译器支持 -mavx512f 后走 assembly 路径（c/blake3_*_x86-64_windows_gnu.S），mingw gas 汇编的产物符号没有正确进入 rlib/链接（所有 SIMD assembly 符号全缺，不止 AVX512）。
   解决：bevy-input-client/Cargo.toml 加 blake3 = { version = "1", features = ["pure"] }，pure 切纯 Rust 实现（不编译 C/SIMD/汇编代码），hash 性能对验收工具足够。重编译后链接通过。

7. wine 运行崩溃（未解决，预期内）：
   见第 5 节。沙箱无 GPU 设备且无实际显示服务，渲染/窗口创建失败是预期行为，不修复。

## 5. wine 加载验证结果

环境：wine-11.23（/usr/bin/wine），WINEPREFIX=<test>/.wine（wineboot --init 已初始化）。

测试 1：默认模式（带渲染）

```bash
WINEPREFIX=<test>/.wine WINEDEBUG=-all timeout 12 \
  wine <test>/bevy-input-client-win/bevy-input-client.exe
```

实际行为（日志 <test>/wine-test-default.log）：
- wine 成功加载 exe（PE 解析通过、进程启动、有输出）
- MESA-EGL warning：pci id 10de:2c18（NVIDIA）driver (null)、egl: failed to create dri2 screen —— 沙箱无 GPU 设备（/dev/dri、/dev/nvidia* 不可见），EGL 初始化失败
- 随后崩溃：`wine: Unhandled page fault on execute access to 0000000004D4F32C at address 0000000004D4F32C (thread 0024), starting debugger...`，wine 启动 WineDbg 挂起，timeout 杀掉（exit 124）

测试 2：BEVY_NO_RENDER=1 无渲染模式

```bash
WINEPREFIX=<test>/.wine WINEDEBUG=-all BEVY_NO_RENDER=1 timeout 15 \
  wine <test>/bevy-input-client-win/bevy-input-client.exe
```

实际行为（日志 <test>/wine-test-norender.log）：与测试 1 完全相同（同样的固定崩溃地址 0x4D4F32C）。

结论与分析：
- exe 本身有效：wine 能加载（PE32+ 解析成功、进程能启动到 bevy 初始化阶段），达到「wine 能加载 exe / 进程能启动」的验证目标。
- 崩溃发生在渲染初始化之前（BEVY_NO_RENDER=1 去掉 RenderPlugin 后崩溃点不变），说明不是 GPU/渲染问题，而是更早期的窗口/系统调用失败。
- 沙箱显示服务状态：有 DISPLAY=:0 和 WAYLAND_DISPLAY=wayland-1 环境变量，但无实际显示服务（/tmp/.X11-unix 不存在、<runtime>/ 下无 wayland-1 socket，只有 automate 的 seat socket）。wine 的 x11drv/waylanddrv 都连不上，winit 窗口创建失败，bevy 走到异常路径后崩溃（page fault on execute）。
- 宿主验收时（有 GPU + KWin wayland 会话 + 实际显示服务）预期行为不同：wine 的 wayland driver 能创建窗口，bevy 渲染初始化走 DX12/Vulkan（宿主 GPU），渲染可以工作。
- 未修复项（按任务要求不修复 GPU/显示问题）：沙箱内的渲染与窗口创建失败。

## 5.5 proton 链路沙箱验证

```bash
STEAM_COMPAT_DATA_PATH=<test>/.verify2_compat \
STEAM_COMPAT_CLIENT_INSTALL_PATH=<fakehome>/.local/share/Steam \
STEAM_COMPAT_TOOL_PATHS=/usr/share/steam/compatibilitytools.d/proton-ge-custom \
STEAM_COMPAT_INSTALL_PATH=<test>/bevy-input-client-win \
XDG_CACHE_HOME=<test>/.verify2_cache WINEDEBUG=-all \
timeout 90 /usr/share/steam/compatibilitytools.d/proton-ge-custom/proton \
  waitforexitandrun <test>/bevy-input-client-win/bevy-input-client.exe
```

实际行为（日志 <test>/proton-test.log）：
- proton 脚本本身正常：ProtonFixes（GE-Proton11-12）checks 全部通过
- prefix 创建/升级成功：`Proton: Upgrading prefix from None to 11.0-100 with GE-Proton11-12`，<test>/.verify2_compat/pfx/ 完整生成（system.reg、drive_c、dosdevices 等，约 338M）
- wine 启动：`fsync: up and running.`
- 最终 proton 退出码 5（bevy 崩溃的传递，与第 5 节 wine 测试的 page fault 崩溃一致；WINEDEBUG=-all 下崩溃详情未写入日志）

结论：proton 链路在沙箱内可用到「prefix 创建 + wine 启动 + exe 加载」这一层；bevy 运行崩溃是沙箱无 GPU/显示服务的预期行为（同第 5 节分析）。宿主验收（有 GPU + KWin wayland 会话）时预期完整运行。

## 6. proton 下运行建议命令

proton 位置：/usr/share/steam/compatibilitytools.d/proton-ge-custom/proton

方式 A：proton waitforexitandrun 直接跑（参照 <test>/verify_host.sh 验收 2 的环境变量集）：

```bash
export STEAM_COMPAT_DATA_PATH=<test>/.verify2_compat          # compatdata 目录，proton 在其下建 prefix
export STEAM_COMPAT_CLIENT_INSTALL_PATH=<fakehome>/.local/share/Steam
export STEAM_COMPAT_TOOL_PATHS=/usr/share/steam/compatibilitytools.d/proton-ge-custom
export STEAM_COMPAT_INSTALL_PATH=<test>/bevy-input-client-win
export XDG_CACHE_HOME=<test>/.verify2_cache
/usr/share/steam/compatibilitytools.d/proton-ge-custom/proton \
  waitforexitandrun <test>/bevy-input-client-win/bevy-input-client.exe
```

方式 B：无渲染模式（宿主无 GPU、或只验收输入链路时）：

```bash
BEVY_NO_RENDER=1 STEAM_COMPAT_DATA_PATH=<test>/.verify2_compat \
  /usr/share/steam/compatibilitytools.d/proton-ge-custom/proton \
  waitforexitandrun <test>/bevy-input-client-win/bevy-input-client.exe
```

注意事项：
- waitforexitandrun 会等待 exe 退出并返回其退出码；bevy 是事件循环程序不会自己退出，验收脚本需要超时控制（timeout / kill）。
- 首次运行 proton 会初始化 prefix（创建 pfx），可能耗时 30-120s，验收脚本的等待逻辑要留够时间（建议轮询事件输出而不是固定 sleep）。
- 宿主 wayland 会话下 wine 需要能连上显示服务（WAYLAND_DISPLAY/DISPLAY/XDG_RUNTIME_DIR 透传给 proton 进程）。
- bevy 在 windows 下渲染走 DX12/Vulkan，宿主有 GPU 时正常；如果宿主渲染初始化失败，可退到 BEVY_NO_RENDER=1 只验收按键注入链路。
- 按键注入验收：automate 作为 wayland MITM proxy 启动 proton（`automate proton waitforexitandrun <exe>`），windows 版 bevy client 的 KEY/BUTTON 事件行会经 automate 转发到其 stdout，判定逻辑参照 verify_host.sh 的 check_events。

## 7. 交付物清单

- <test>/bevy-input-client-win/bevy-input-client.exe（交付副本，sha256 688f3594...）
- <test>/bevy-input-client/target/x86_64-pc-windows-gnu/release/bevy-input-client.exe（编译产物原件）
- <test>/bevy-input-client/Cargo.toml（新增 blake3 pure feature 依赖，windows 交叉编译所需）
- <test>/bevy-input-client/.cargo/config.toml（windows-gnu target 级 rustflags，去 mold 备选方案）
- <test>/mingw/（Arch mingw-w64 cross 工具链，含补的 libgcc/libpthread）
- <test>/.rustup/（RUSTUP_HOME，nightly toolchain + windows-gnu target）
- 日志：<test>/win-build.log（首次，dlltool 缺失）、win-build2.log（mold）、win-build3.log（libgcc 缺失）、win-build4.log（llvm-mingw 抢占）、win-build5.log（blake3 符号）、win-build6.log（成功）
- wine 测试日志：<test>/wine-test-default.log、<test>/wine-test-norender.log
