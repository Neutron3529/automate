# capture-screencopy-report —— KWin 截图协议调研 + D-Bus 实测存档

> 任务：为 automate 实现「合成器转换 + shm buffer」原生截图路线（参考 ext-image-copy-capture / wlr-screencopy）。
> 结论先行：**KWin 6.8 不支持任何 Wayland 截图协议**；KWin 的「合成器转换」能力只暴露在 **D-Bus org.kde.KWin.ScreenShot2**（实测可用、内容正确）。
> 主人已裁定：**转向嵌套合成器方向**（monochromatic-nested-wayland-session / cua-driver 思路），proxy 集成路线搁置，本报告作为调研存档。

---

## 1. 背景与任务

- automate 在 `<automate>/`（Rust wayland proxy，自实现 wire 层 + build.rs 从宿主机 wayland xml 生成接口定义表）。
- 现有 capture（`src/proxy/capture.rs`）直接 mmap 读目标程序的 dmabuf/shm buffer。NVIDIA 桌面 GPU（RTX 5090，Blackwell）上游戏 dmabuf 用 NVIDIA 专有 modifier（BLOCK_LINEAR_2D tiled/压缩），CPU 无法解码，已实现诚实报错（`nvidia_layout_error`，见 `capture-tiled-fix-report.md`）。
- 新路线设想：让合成器（KWin）完成 GPU→CPU 转换，客户端提供 shm buffer 读最终结果（ext-image-copy-capture-v1 / wlr-screencopy 思路）。
- 环境：RTX 5090 + KWin 6.8.3（wayland-1，`<runtime>/wayland-1`）。

## 2. 阶段 1：KWin 截图协议支持确认（实测）

### 2.1 实测方法

1. **dump globals**：手写最小 wayland 客户端（python，直接走 wire 协议）连 `<runtime>/wayland-1`，发 `wl_display.get_registry`，读全部 `wl_registry.global` 事件。
   - 踩坑记录（供后续复用）：
     - wl_display 对象 id = **1**（id 0 是 NULL 保留；es2gears 的 WAYLAND_DEBUG 日志 `wl_display#1.get_registry` 印证）；
     - header 第二 word = `(length << 16) | opcode`，且 **length = 整条消息字节数（含 8 字节头）**，不是参数长度——发错会被 KWin 回 `invalid arguments for wl_display#1.get_registry`。
2. **es2gears_wayland 对照**：`WAYLAND_DEBUG=1 es2gears_wayland` 得到 KWin 6.8 完整 globals 列表（74 个接口），与自写 dump 交叉确认。
3. **KWin 源码确认**：克隆 KDE/kwin GitHub 镜像 `Plasma/6.8` 分支（`https://github.com/KDE/kwin`），检查 `src/wayland/`（协议实现）与 `src/plugins/screenshot/`（截图插件）。

### 2.2 结论：KWin 6.8 支持的截图类机制清单

| 机制 | KWin 6.8 支持？ | 说明 |
|---|---|---|
| `ext_image_copy_capture_manager_v1`（Wayland 官方 image capture 标准，staging） | ❌ **不支持** | globals 实测无；KWin 源码 `src/wayland/protocols/` 只有 `wlr-layer-shell-unstable-v1.xml` / `xx-fractional-scale-v2.xml` / `xx-pip-v1.xml`，无 image-copy-capture 实现；GitLab issue/MR 搜索 `image-copy-capture` / `screencopy` / `ext-image` 均无结果（无支持计划） |
| `zwlr_screencopy_manager_v1`（wlroots 私有协议） | ❌ **不支持** | wlroots 专属，KWin 非 wlroots 合成器 |
| `zkde_screencast_unstable_v1` v6（KDE 私有 screencast 协议） | ⚠️ 支持但**语义不合** | KWin globals 有（es2gears 对照确认，`src/wayland/screencast_v1.cpp` 实现）。但它是 **PipeWire feed 协议**：`stream_output` / `stream_window` / `stream_region` 创建 PipeWire 持续流，消费端需要 libpipewire 集成——不是「客户端提供 shm buffer 读单帧」的语义，对 automate 太重 |
| **D-Bus `org.kde.KWin.ScreenShot2` v5**（KWin screenshot 插件） | ✅ **支持，实测可用** | 见 §3 实测证据。KWin 的「合成器转换」能力就暴露在这里 |
| `org_kde_plasma_window_management` v21 等 | 无截图语义 | 只是窗口管理（可配合 D-Bus CaptureWindow 做窗口定位，见 §4） |

**KWin 6.8 完整 globals 中与输出/窗口相关的接口**（es2gears 对照摘录）：`wl_output` v4、`kde_output_management_v2` v22、`zxdg_output_manager_v1` v3、`org_kde_plasma_window_management` v21、`org_kde_plasma_shell` v8、`zkde_screencast_unstable_v1` v6、`kde_output_order_v1` v1、`org_kde_kwin_fake_input` v6 等——**没有任何 wayland 截图协议**。

## 3. D-Bus ScreenShot2 实测证据（调研对照）

### 3.1 接口能力（KWin 源码 `src/plugins/screenshot/org.kde.KWin.ScreenShot2.xml`）

- 方法：`CaptureWindow(handle, options, pipe)` / `CaptureActiveWindow(options, pipe)` / `CaptureArea(x,y,w,h,options,pipe)` / `CaptureScreen(name,options,pipe)` / `CaptureActiveScreen(options,pipe)` / `CaptureInteractive` / `CaptureWorkspace`
- 传输：raw 像素经 **pipe fd**（`h` 类型参数）写回调用方；results QVariantMap 返回 `type=raw` / `width` / `height` / `stride` / `format`（QImage::Format）/ `scale`
- 内部机制（`screenshot.cpp` 的 `ScreenShotBuffer::from`）：
  ```
  device->download(buffer, std::move(sync), target);   // GPU→CPU 转换（RenderDevice）
  QImage target(..., *info->qimageFormat);             // 输出 CPU 可读 QImage
  ```
  **KWin 用 RenderDevice::download 完成 GPU→CPU 转换**——合成器渲染目标窗口时已经解码了 NVIDIA tiled 布局，download 出来的 raw 像素天然 CPU 可读，**完全不受 modifier 布局影响**。这正是「合成器转换」路线的 D-Bus 版。

### 3.2 实测过程与结果

用 libdbus-1 写最小 C 探针（`.tmp-dbus-screencap-probe.c`，临时文件，已清理）：

1. `CaptureActiveScreen`（无活动窗口/黑屏时）：返回 `type=raw width=2048 height=1280 stride=8192 format=16`，pipe 读回 10485760 字节。当前桌面无可见窗口，内容为全黑（`000000ff`，alpha=255）——协议本身跑通。
2. `CaptureActiveWindow`（启动 `<test>/bin/bevy-input-client-test`，winit 窗口 1280x720，FOCUSED）：
   - 返回 `type=raw width=1600 height=900 stride=6400 format=18`（KWin 输出带 scale 1.25 的 native size）
   - pipe 读回 5760000 字节 = 6400 × 900 ✓
   - 按 ARGB8888 小端（B,G,R,A/X）解码成 PNG：**32x32 棋盘格 + 四角色块（左上蓝/右上绿/左下红/右下青）+ 行列编码条 + KWin 窗口装饰全部正确呈现** ✅
   - format 语义（Qt6 `QImage::Format` 枚举）：16 = `Format_RGBX8888`，18 = `Format_RGBA8888_Premultiplied`；两者在小端下字节排列一致（B,G,R,最后一位），解码正确。

**结论：D-Bus ScreenShot2 路线在 KWin 6.8 上完全可用，截图内容正确，是 KWin 上唯一可行的「合成器转换」原生接口。**

### 3.3 窗口定位（供实现参考）

- `CaptureWindow(handle)` 的 handle = KWin 窗口 internalId（`QUuid`，`workspace()->findWindow(QUuid(handle))`）。
- `org_kde_plasma_window_management` v21（wayland 协议）的 `window` 事件广播 `windowId` + `uuid`（`send_window_with_uuid`，KWin `plasmawindowmanagement.cpp`），可映射到 D-Bus handle。
- 简化路线：`CaptureActiveWindow`（目标程序窗口聚焦时）/ `CaptureScreen`（整屏）。

## 4. 方案对比（存档，主人已裁定）

| 方案 | 可行性 | 评估 |
|---|---|---|
| A. D-Bus ScreenShot2 | ✅ 已实测验证 | KWin 原生接口，语义就是「合成器转换 + 客户端读 buffer」（pipe fd 版）；但违反任务红线「不许把 KWin D-Bus ScreenShot2 当作主要方案」，且非 wayland 标准（KDE 桌面特定） |
| B. zkde_screencast + PipeWire | ⚠️ 可行但重 | 需要 libpipewire 集成（automate 目前零第三方依赖），流式语义取单帧要处理 buffer 生命周期，工程量大 |
| C. ext-image-copy-capture / wlr-screencopy | ❌ 死路 | KWin 6.8 不支持（§2.2），无支持计划 |
| D. **嵌套合成器（主人新方向）** | ✅ 已裁定 | automate 自己 host 目标程序（monochromatic-nested-wayland-session / cua-driver 思路），合成器完全掌控输入路由 + 截图 readback；截图由合成器自己解决（CPU 可读），**不需要 proxy 架构下集成 KWin 协议** |

## 5. 遗留决策点

- **主人已裁定（睡前）**：转向嵌套合成器方向，proxy 集成路线搁置。本报告作为调研存档。
- D-Bus ScreenShot2 是否可接受：**不再是决策点**（新方向不需要 proxy 集成）。若未来需要在非嵌套（proxy）架构下截图，本报告 §2-§3 的结论可直接复用：KWin 上只有 D-Bus 路线，Wayland 协议路线要等 KWin 未来支持 ext-image-copy-capture（目前无计划）。

## 6. 清理清单（收尾）

已删除（本次调研产生的临时文件）：

- `<test>/.tmp-dump-globals.py`（wayland globals dump 脚本）
- `<test>/.tmp-wl-probe.py`（socket 代理脚本）
- `<test>/.tmp-dbus-screencap-probe.c` + `.tmp-dbus-screencap-probe`（libdbus C 探针）
- `<test>/.tmp-kwin2/`（KDE/kwin Plasma/6.8 源码克隆，仅用于源码确认）
- `<test>/.tmp-kwin/`（失败的浅克隆残留）
- `/tmp/kwin-screencap*.raw|png`、`/tmp/kwin-bevy-window*.raw|png`（截图产物）
- `/tmp/probe.log`、`/tmp/probe2.log`、`/tmp/es2.log`、`/tmp/bevy-test.log`、`/tmp/socat.log`
- `<runtime>/wl-probe.sock`（代理 socket）

**保留**（按任务要求不动）：

- `<automate>/` 源码 + `target/release`（未做任何改动——proxy 集成路线搁置）
- `<test>/bevy-input-client/` 源码、`<test>/bin/`（bevy-input-client / bevy-input-client-test）
- `capture-decode-research.md`、`capture-tiled-fix-report.md`（既有报告）
- `<test>/.cargo-home`
- 主人的 steam/wine 相关进程（全程未触碰；bevy 测试进程为本次自启，已 kill）