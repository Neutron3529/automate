# NVIDIA dmabuf 压缩/tiled 布局 CPU 解码可行性调研报告

> 调研者：agent-4（猫娘）喵 🐾 2026-12-13
> 任务：调研 NVIDIA dmabuf 每一种显示方式（modifier 组合）的 CPU 解码可行性，
> 为 automate 的原生 capture 解码提供依据。
> 环境：RTX 5090 Laptop（GB202/Blackwell）+ 驱动 620.85.02 + KWin wayland。

## 0. 结论速览

| 显示方式 | modifier 特征 | CPU 解码可行性 | 依据 |
|---|---|---|---|
| Linear（vendor NONE / NVIDIA pitch） | vendor≠NVIDIA 或 NVIDIA params bit4=0 | ✅ 可行（已实现） | mmap 直接读 |
| NVIDIA TEGRA_TILED | params==1 | ❌ 桌面 GPU 不会遇到；Tegra 2/3/4 布局有 TRM 文档但本环境不适用 | drm_fourcc.h |
| BLOCK_LINEAR_2D c=0（无压缩 tiled） | bit4=1, c=0 | ❌ 目前不可行（规则无公开文档，实验反推未成功） | §4-§5 |
| BLOCK_LINEAR_2D c=1/2（ROP/3D layout1/2） | bit4=1, c=1/2 | ❌ 目前不可行（实测数据无压缩编码但布局重排未知；压缩格式无公开规范） | §4-§5 |
| BLOCK_LINEAR_2D c=3/4（CDE horizontal/vertical） | bit4=1, c=3/4 | ❌ 目前不可行（无实测数据、无公开规范） | §5 |

**核心结论**：NVIDIA 桌面 GPU 的 `DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D` 布局
（GOB → 3D block → sector → PageKind/SectorLayout bit 重排）是**专有格式**：
- GOB 大小、GOB 内 sector 排列、PageKind 的 bit 重排规则、SectorLayout 的
  bit 重排规则，均**无公开文档、无开源实现**；
- 实验反推（bevy 测试图案 + AUTOMATE_DUMP_RAW dump + 色块/棋盘格锚点扫描，
  共 1392 种布局参数组合）未能还原重排规则；
- 因此**目前无法实现正确的 CPU 解码**。capture 应对这些布局**明确报错**，
  不得按 linear 误读输出错乱图片。

ROP（c=1/2）和 CDE（c=3/4）是 NVIDIA 的无损帧缓冲压缩（FBC 系列），压缩格式
由硬件 ROP/显示引擎实现，**无公开编码规范**，CPU 软件解压同样不可行。

## 1. 任务背景

automate 的 wayland proxy 拦截应用的 dmabuf buffer 做 capture 截图。此前
`read_dmabuf_frame` 只判断 vendor 位（NVIDIA=0x03 就放行）并假设 linear 布局，
按 linear（stride）mmap 读。实测：

- **bevy 测试版（Vulkan，NVIDIA GBM）**：modifier=`0x0300000000e08014`
  → `BLOCK_LINEAR_2D{c:1, s:1, g:2, k:8, h:4}`，stride=6400，1600x900。
  按 linear 读 → 周期条纹/块状重排的严重错乱图片。
- **PvZ（wine/proton）**：modifier=`0x0300000000606014`
  → `BLOCK_LINEAR_2D{c:0, s:1, g:2, k:6, h:4}`，stride=10240，2560x1600。
  同样错乱。

根因：NVIDIA 桌面 GPU 经 nvidia-drm/GBM 分配的 buffer 使用 NVIDIA tiled
modifier，布局不是 linear，CPU 按 stride 直接读必然错乱。

## 2. NVIDIA modifier 编码解析（drm_fourcc.h）

`/usr/include/libdrm/drm_fourcc.h` 第 924-1081 行是 NVIDIA 块的权威定义：

### 2.1 TEGRA_TILED（`fourcc_mod_code(NVIDIA, 1)` = 0x0300000000000001）

Tegra 2/3/4 的 16x16 字节 tile 布局。桌面 GPU（nvidia-drm）不会使用。

### 2.2 BLOCK_LINEAR_2D(c, s, g, k, h)

`fourcc_mod_code(NVIDIA, 0x10 | (h&0xf) | ((k&0xff)<<12) | ((g&0x3)<<20) | ((s&0x1)<<22) | ((s&0x6)<<25) | ((c&0x7)<<23))`

位段（drm_fourcc.h 原文）：

| 位 | 参数 | 含义 |
|---|---|---|
| 3:0 | h | log2(block height, in GOBs)。实测 h=4 → block 高 4 个 GOB |
| 4 | - | 必须 1（block-linear 标识） |
| 8:5, 11:9 | - | 保留（必须 0） |
| 19:12 | k | Page Kind。影响 bit 在内存里的精确布局，由 (format, GPU model, compression type, samples) 决定 |
| 21:20 | g | GOB Height + PageKind 代次映射：0=GobH8 Fermi-Volta/Tegra K1+、1=GobH4 G80-GT2XX、2=GobH8 Turing+ |
| 22, 25:26 | s | Sector layout：0=Tegra K1-Parker/TX2、1=Pre-GB20x/GB20x 32+bpp/GB10/Tegra Xavier-Orin、2=GB20x 8bpp、3=GB20x 16bpp |
| 25:23 | c | 无损帧缓冲压缩：0=none、1=ROP/3D layout1、2=ROP/3D layout2、3=CDE horizontal、4=CDE vertical |
| 55:28 | - | 保留（必须 0） |

实测解析验证（与任务描述一致）：
- bevy `0xe08014` → h=4, k=8, g=2, s=1, c=1（ROP 压缩声明）
- PvZ `0x606014` → h=4, k=6, g=2, s=1, c=0（无压缩 tiled）

另有 `drm_fourcc_canonicalize_nvidia_format_mod()`：旧式 16BX2 modifier
（只有 h 位）的 page kind 0 被驱动重映射为 0xfe（Fermi-Volta 的 generic
single-sample uncompressed kind）。

### 2.3 16BX2_BLOCK(v)（Tegra K1+）

`BLOCK_LINEAR_2D(0, 0, 0, 0, v)`：GOB = 64x8（"Groups Of Bytes"），GOB 内
数据按 **16B x 2 lines sector 以 Z 形（Z-shape）排列**，GOB 垂直堆叠 1-32 个
成 block。参考 Tegra X1 TRM 第 20 章 "Pixel Memory Formats"。

## 3. 参考实现调研

### 3.1 nvidia-drm 官方源码（/usr/src/nvidia-575.57.08/，NVIDIA 开源 DRM 驱动）

- `nvidia-drm/nvidia-drm-fb.c`（创建 FB 路径）：
  - `params.layout = (modifier & 0x10) ? NvKmsSurfaceMemoryLayoutBlockLinear : NvKmsSurfaceMemoryLayoutPitch;`
  - `params.log2GobsPerBlockY = modifier & 0xf;` —— **确认 modifier 低 4 位 h
    就是 NVKMS 的 log2(GobsPerBlockY)**，即 block 高度（GOB 数）。
  - 若 layout 为 BlockLinear 且 c≠0：`"Cannot create FB from compressible
    surface allocation"` —— **压缩 surface 不能创建显示 FB**（显示路径限制，
    非 CPU 可读性限制）。
- `nvidia-drm/nvidia-drm-gem-nvkms-memory.c`：分配时可指定 `block_linear` 和
  `compressible` 标志（应用可请求压缩分配）。
- `common/inc/nvkms-kapi.h` / `nvkms-api-types.h`：`NvKmsSurfaceMemoryLayout`
  只有 BlockLinear/Pitch 两种；**GOB 大小、sector 排列、PageKind/SectorLayout
  的 bit 重排规则都在 NVKMS 闭源实现里**，公开头文件只有接口。

### 3.2 NVIDIA open-gpu-kernel-modules（GitHub，Turing+ 开源内核驱动）

- 目录结构确认（src/nvidia/src/kernel/gpu/{disp,mem_mgr,...}），但 NVKMS 核心
  闭源（nv-kernel.o_binary），开源部分无 GOB/sector/PageKind 布局代码。
- GitHub code search 需认证（401），无法全文检索。

### 3.3 nouveau / mesa

- mesa `nouveau_screen.c`：`tegra_sector_layout` 标志（TK1/GK20A、TX1/GM20B、
  TX2/GP10B = true，Xavier 及以后 = false）—— 印证 modifier 的 s（Sector
  layout）代次映射，但 nouveau 不做 tiled 纹理上传，无 GOB 解码代码。
- mesa 仓库（gitlab.freedesktop.org/mesa/mesa、github.com/mesa3d/mesa）：
  nouveau 驱动无 GOB/block-linear/sector 解码实现；code search 不可用。

### 3.4 Tegra 相关

- **Tegra X1 TRM 第 20 章 "Pixel Memory Formats"**：GOB/16Bx2 布局的权威文档，
  但 TRM PDF 未能获取（NVIDIA 官网 404，搜索引擎不可达）。且 TRM 描述的是
  **Tegra** 的 GOB 布局（64x8 像素、16Bx2 Z 形 sector），桌面 GPU 的 GOB
  大小/排列未公开，不能直接套用。
- Tegra 显示驱动镜像（OE4T/nv-kernel-display-driver 等，nv-tegra.nvidia.com
  镜像）：只有显示控制（DC/head/surface 注册），无 CPU 解码代码。
- epiverge（Tegra 开源驱动）：GitHub 上未找到（whoan/epiverge 404，仓库搜索
  0 结果）。

### 3.5 开源 CPU 解压实现搜索

- GitHub 仓库搜索（nvidia block linear decode / framebuffer compression /
  tegra gob / tegra gralloc / epiverge 等关键词）：无相关项目。
- libdrm / drm 子系统：只有 modifier 定义（drm_fourcc.h），无解码工具。
- 网络限制：Google/Bing/DuckDuckGo/Brave 等搜索引擎在本环境全部连接失败
  （超时/重置），仅 GitHub/GitLab API 与 raw 文件可达；无法做全文代码搜索。

**小结**：没有任何公开参考实现能还原 NVIDIA 桌面 GPU 的 GOB/sector/PageKind/
SectorLayout 布局规则，也没有 ROP/CDE 压缩的公开编码规范。

## 4. 实验反推（bevy 测试图案 + dump raw）

用 agent-3 留下的 `AUTOMATE_DUMP_RAW`（feature debug）dump bevy 测试版的原始
dmabuf 字节（`.dump_raw.bin`，5,760,000 字节 = stride 6400 × 900 行），对照
bevy 测试图案（32x32 棋盘格 + 96 列/行灰度编码条 + 四角 32x32 色块，图案
1280x720 拉伸 1.25 到 1600x900 窗口）反推布局。

### 4.1 数据特征（已确认）

1. **数据是原始像素值，无压缩编码**：64B 块仅 74 种唯一值，白块 `ffffffff`
   （36464 个）、黑块 `000000ff`（36385 个）占 80%+，与棋盘格吻合。即
   modifier 声明 c=1（ROP 压缩），但**实际数据未做压缩编码**（或压缩对纯色
   区域无增益）——至少 bevy 场景下不需要「解压」，只需「重排还原」。
2. **swapchain 实际字节序 = XBGR8888（内存 R,G,B,X）**：四角色块模式确认
   （红 `ff0000ff`、绿 `00ff00ff`、蓝 `0000ffff`、黄 `ffff00ff`），与任务
   描述的 "XRGB8888" 不符（format 字段可能为 XRGB8888 但字节序按 XBGR 语义，
   或记录有误）。
3. **block 高 32 行**：行相似度分析中 k=32 的相邻行相似度 0.749 显著高于
   其他 k（k=1:0.505, k=2:0.544, k=8:0.478, k=64:0.647），印证 h=4（4 GOB ×
   8 行 = 32 行）。
4. **色块/编码条锚点**：红块（图案左上）在 dump 开头（blk 0-99 分散于
   row 0-2）、绿块（右上）在 blk 12420+、蓝块（左下）在 blk 76890+、黄块
   （右下，90 块）在 blk 89300+。色块位置与「sprite 拉伸 1.25、四角 40x40」
   吻合。

### 4.2 反推方法与结果（全部未成功）

- **色块锚点严格验证**（`.corner_scan.py` / `.corner_scan2.py`）：以 4 个
  40x40 色块区域 100% 匹配为判据，扫描 GOB 宽 {8,16,32,64,128,256} × GOB 高
  {4,8} × block 高 {1,2,4,8} × sector 规则 {linear, 16bx2 row/col/Z/ZR/
  交织, 8bx2 row/Z} × block 排列 {row, col, morton}，共 **1392 种组合，
  0 匹配**。
- **棋盘格符合度评分**（`.decode_score.py`）：以棋盘格（40 像素单元格）还原
  率为判据扫描，最高 47.58%（≈随机 50%），无有效假设。
- **块矩阵可视化**（`.block_matrix.png`）：棋盘格区域呈无规律黑白噪声，
  无简单周期。
- **游程/行相似度分析**：combo0 解码的棋盘格被 GOB 边界切割（水平游程
  192/128 为 GOB 宽倍数而非 40 像素单元格）；编码条灰度值（208/216/224/241
  等）与 sRGB((y*5)%256) 理论值不符，提示可能存在 **PageKind/SectorLayout
  的像素内 bit 重排**（白/黑块不变、中间灰度被改变）。

### 4.3 反推结论

布局重排至少包含多层：GOB/block 位置重排 + GOB 内 sector 重排 +（可能）
PageKind/SectorLayout 的 bit 级重排。这些规则的组合空间超出实验反推能力，
且无公开文档可对照。**无法从 dump 数据还原出正确的解码规则**。

## 5. 每种显示方式的 CPU 解码可行性

### 5.1 Linear（vendor NONE / NVIDIA pitch）

✅ **可行**，现状已实现（mmap + stride 读 + 格式解码）。NVIDIA 桌面 GPU 的
pitch 分配（`NvKmsSurfaceMemoryLayoutPitch`）也是 linear，CPU 可读。

### 5.2 NVIDIA TEGRA_TILED（params==1）

Tegra 2/3/4 的 16x16 字节 tile。桌面 GPU（nvidia-drm）不会分配此布局；
本环境（RTX 5090）不会遇到。Tegra 的 tile 布局有 TRM 文档（16x16 tile 的
排列规则公开），理论上可研究，但对桌面 capture 无意义。**处理：遇到即报错
说明（桌面 GPU 不应出现）**。

### 5.3 BLOCK_LINEAR_2D c=0（无压缩 tiled）

❌ **目前不可行**。GOB/block 重排理论上是确定性的（drm_fourcc.h + NVKMS
接口确认了 block 高 = h 个 GOB、GOB 高 = 8 行（g=2）），但：
- GOB 大小（宽 × 高，字节还是像素）无公开定义；
- GOB 内 sector 排列（16Bx2 的 Z 形细节）无公开定义；
- PageKind（k）的 bit 重排规则无公开定义；
- SectorLayout（s）的 bit 重排规则无公开定义；
- 实验反推（§4）未成功。

### 5.4 BLOCK_LINEAR_2D c=1/2（ROP/3D layout1/2）

❌ **目前不可行**。ROP/3D 压缩是 NVIDIA 的无损帧缓冲压缩（FBC 系列），
「exact compression format implied by Page Kind field」（drm_fourcc.h）——
压缩格式由 PageKind 隐含，无公开编码规范。实测（§4.1）bevy 场景数据未做
压缩编码（纯色区域原样存储），但布局重排仍未知；即使重排可还原，非纯色
区域的 ROP 压缩数据也需要压缩格式规范才能解压。**无公开规范 → 不可行**。

### 5.5 BLOCK_LINEAR_2D c=3/4（CDE horizontal/vertical）

❌ **目前不可行**。CDE（Compressed Data Encoding，horizontal/vertical）是
NVIDIA 的另一种无损压缩，无公开规范、无实测数据（本环境未遇到 c=3/4 的
buffer）。**无规范 → 不可行**。

## 6. GOB size 确定方法

- **modifier 参数 + format 不能推断 GOB 大小**：drm_fourcc.h 只说 "GOB size
  and layout varies based on the architecture generation"，g 参数只给 GOB
  高度（4/8 行），GOB 宽度（字节/像素）和 sector 排列不在 modifier 里。
- **NVKMS 公开接口**（nvkms-kapi.h）只有 `log2GobsPerBlockY`（= modifier h），
  GOB 大小在闭源实现里。
- **可行的确定方法**（如果要做）：
  1. NVIDIA 内部文档/逆向工程（NVKMS 闭源二进制、Windows 驱动）；
  2. 运行时探测：分配已知图案的 buffer，dump 后对照图案反推（本次已尝试，
     因规则组合空间过大未成功）；
  3. 向 NVIDIA 提交 bug/请求文档（不现实）。
- **结论**：目前没有可靠方法从公开信息确定桌面 GPU 的 GOB size 与排列规则。

## 7. 实现难度评估与建议

| 项 | 难度 | 说明 |
|---|---|---|
| Linear 解码 | 低（已完成） | mmap + stride + 格式解码 |
| TEGRA_TILED 解码 | 中 | 桌面 GPU 不会遇到；Tegra 布局有文档但本环境不适用 |
| BLOCK_LINEAR_2D c=0 解码 | **高（不可行）** | 规则无公开文档，反推未成功 |
| ROP（c=1/2）解压 | **极高（不可行）** | 专有压缩格式无公开规范 |
| CDE（c=3/4）解压 | **极高（不可行）** | 无规范无数据 |

**建议**：
1. capture 对 NVIDIA BLOCK_LINEAR_2D / TEGRA_TILED 布局**明确报错**
   （"NVIDIA {layout} not CPU-decodable: {reason}"），不保存错乱图片；
2. Linear 路径保持不变；
3. 若将来 NVIDIA 公开布局文档或出现逆向成果，再实现解码（本报告 §4 的
   dump/反推工具链可复用）。

## 8. 调研过程记录（可复现）

- dump：`AUTOMATE_DUMP_RAW=<test>/.dump_raw.bin automate <test>/bin/bevy-input-client-test`
  （feature debug 构建），capture 触发时 dump raw dmabuf 字节。
- 分析脚本：`.analyze_raw.py`、`.decode_test.py`（参数化解码器）、
  `.decode_score.py`（棋盘格评分）、`.corner_scan.py` / `.corner_scan2.py`
  （色块锚点扫描）、`.block_matrix.pgm/png`（块矩阵可视化）。
- 参考源码：`/usr/include/libdrm/drm_fourcc.h`、`/usr/src/nvidia-575.57.08/`
  （nvidia-drm + NVKMS 头文件）、GitHub `NVIDIA/open-gpu-kernel-modules`、
  `OE4T/nv-kernel-display-driver`、mesa nouveau（gitlab/github）。