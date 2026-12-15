# capture 命令 + 分辨率自动连接规则设计方案（主人最新方案）

> 主人最新裁定：**不要黑名单**（否决阶段 A 的 AUXILIARY_APP_IDS），用**规则**识别主
> 游戏连接（分辨率最大）。capture_10 先做。规则失效条件：手工选定 / 注入成功。

## 1. 根因回顾（为什么不用黑名单）

**bind_app_conn 取 after.first() 绑错了连接**（实测 PvZ）：
- app_fd=13：zenity 连接（set_app_id="zenity"，ProtonFixes 修复工具的对话框，短生命周期，死了）
- app_fd=33：PvZ 主连接（set_app_id="plantsvszombies_good.exe"，长生命周期，活着）
- 阶段 A 的黑名单方案漏了 zenity（不在 AUXILIARY_APP_IDS），bind_app_conn 选了 zenity（死了）

**主人裁定**：不要黑名单（难以穷举所有辅助工具），用**规则**（分辨率最大）。

## 2. 主人的完整方案

### 2.1 分辨率自动连接规则

- **每开一个新 fd**（on_new_connection 回调），**延迟 5 秒**
- 比较 fd 的分辨率是否大于当前分辨率（当前绑定的连接）
- 大于则更新绑定到分辨率最大的连接
- **不轮询**（有 capture 兜底）

### 2.2 规则失效条件

- **手工选定屏幕**（capture_select）后，分辨率自动规则失效
- **注入成功**（inject_key/capture 成功，连接活着）后，自动规则失效

### 2.3 capture 命令（先做 capture_10）

- **capture_10**：截图分辨率最大的 10 个连接（链接多于 10 个只截分辨率最大的 10 个）
- **capture_all**：截图全部连接（备选，capture_10 选不到时用）
- **capture_select <pid>.<fd>**：设置绑定的连接，删除 `$pid.*.png` + `$pid.*.err`

### 2.4 截图保存

- `$pid.$fd.png` 保存到运行文件夹（<fakehome>/automate/）
- $pid = AppConn::pid()（SO_PEERCRED 对端 pid），$fd = app_fd
- 连接可能关闭：错误处理（跳过，记录响应）

### 2.5 pooling 压缩尺寸（average pooling）

- 分辨率大于屏幕分辨率时 pooling
- **average pooling**：对 m*n 像素块做平均（不是隔 n 像素取一个 sample pooling，会失真）
- m/n 由缩放比例决定（截图分辨率 / 屏幕分辨率，向上取整块大小）
- 无法 pooling（块大小 <= 1）：生成 `$pid.*.err`（写截图分辨率），不生成 png

### 2.6 PNG 编码

- 引入 png crate（主人确认，最小依赖）

## 3. 代码现状（本喵已查清）

- **AppConn::pid()**（conn.rs 1577）：对端真实 pid（SO_PEERCRED）
- **AppConn app_fd**（conn.rs 53）：连接 fd
- **AppConn::xdg_app_id()**（conn.rs 1617）：xdg_toplevel app_id（阶段 A 加的，保留但不用于黑名单）
- **probe.rs**：物理分辨率探测（wl_output.mode）
- **conn.surfaces**（conn.rs 84）：HashMap<u32, SurfaceState>，attached buffer width/height
- **primary_frame**（capture.rs 74）：选 area（宽×高）最大的 surface，commit 次数平局裁决
- **on_new_connection 回调**（proxy/mod.rs 107）：listener 线程 accept 新连接 → AppConn → 触发回调
- **ControlledApp.conn**（seat.rs 95）：Arc<AppConn>，更新绑定需替换 inner.conn
- **connected_apps()**（mod.rs 245）→ Vec<AppId>；**app(id)**（257）→ Option<Arc<AppConn>>
- **PNG 库**：无（需引入 png crate）

## 4. 实现方案（分任务）

### 任务 1：capture_10 命令（先做）

- 遍历 connected_apps()，读各连接分辨率（primary_frame 的 area，或者 surfaces attached buffer）
- 按分辨率（area）排序，取最大的 10 个
- 截图保存 `$pid.$fd.png`（运行文件夹 <fakehome>/automate/）
- pooling average 压缩尺寸（分辨率大于屏幕时）
- 错误处理（连接关闭/读不到帧跳过，记录响应）
- PNG 编码（png crate）

### 任务 2：capture_all 命令

- 类似 capture_10，截图全部连接（不限制 10 个）
- 备选（capture_10 选不到时用）

### 任务 3：capture_select 命令

- `capture_select <pid>.<fd>`：设置绑定的连接为 `<pid>.<fd>`
- 更改 ControlledApp 的 conn 绑定（替换 inner.conn）
- 删除运行文件夹的 `$pid.*.png` + `$pid.*.err`（清理截图）
- 设置「手工选定」标志，分辨率自动规则失效

### 任务 4：分辨率自动连接规则

- on_new_connection 回调：新连接启动延迟 5 秒的任务
- 延迟 5 秒后：比较新 fd 的分辨率和当前绑定的连接的分辨率
- 大于则更新绑定（ControlledApp 的 conn 替换）
- 不轮询
- 规则失效标志：手工选定（capture_select）/ 注入成功时，自动规则失效

### 任务 5：规则失效

- capture_select 手工选定后：设置失效标志
- 注入成功（inject_key/capture 成功）后：设置失效标志
- 失效标志检查：分辨率自动规则执行前检查，失效则跳过

### 任务 6：移除阶段 A 的黑名单（可选）

- 阶段 A 的 AUXILIARY_APP_IDS 黑名单 + select_primary_app 是否移除/保留
- 主人说「不要黑名单」——倾向移除 select_primary_app 的黑名单逻辑，改用分辨率规则
- 或者保留 xdg_app_id 记录（元信息），但 bind_app_conn 不再用黑名单识别

## 5. 待确认细节

1. **运行文件夹**：<fakehome>/automate/（和 ports/info.json 同目录）？
2. **屏幕分辨率来源**：probe.rs 的 wl_output.mode（物理分辨率）？
3. **ControlledApp conn 更新机制**：inner.conn 是 Arc<AppConn>，更新需 Mutex/Atomic 替换？
4. **阶段 A 黑名单去留**：移除 select_primary_app 黑名单，还是保留 xdg_app_id 元信息？
5. **注入成功失效的实现**：inject_key/capture 成功时设置失效标志，标志存哪里？

## 6. 验收标准（草案）

- capture_10/capture_all/capture_select 命令工作，截图保存 png，pooling average 压缩
- 分辨率自动规则：新 fd 延迟 5 秒比较分辨率，更新绑定
- 规则失效：手工选定 / 注入成功后失效
- 编译 0 warning，cargo test 通过

---

> 本喵梳理了主人的最新方案（分辨率规则 + capture_10 + 规则失效）。待主人确认细节后
> 拉子代理实现。
