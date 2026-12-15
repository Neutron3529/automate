# PvZ（proton）异常根因分析报告

> 分析者：lead（猫娘）喵 🐾 2026-12-12
> 约束：DSH 沙箱无 GPU（/dev/dri 不可见）、<fakehome> 只读；主人指正「不应直接跑
> steam 程序」——本喵已停止直接 `proton waitforexitandrun` 复现（见 §5）。

## 1. 症状汇总（按日志时间序）

| 日志 | 时间 | 现象 |
|---|---|---|
| automate-pvz.log | 12-11 13:11~16:36 | `inject_key failed: connection closed` ×N；游戏 exit 0 退出 |
| automate-pvz-fix.log | 12-12 14:47 | `Proton: No compat data path?`，10s 无 wayland 连接，ConnectionClosed |
| automate-pvz-fix2.log | 12-12 14:55 | zenity 连入 bind → 4 分钟后 auto-rule rebind（32x32），游戏存活 |
| automate-pvz-fix3.log | 12-12 15:00 | zenity bind → rebind 缺失，13 秒后游戏 exit 0 退出 |
| automate-pvz-fix4.log | 12-12 15:03 | zenity bind → 6 秒后 auto-rule rebind 到 384x128（pid=1601242=游戏主进程），34 秒后游戏 exit 0 退出 |

共同特征：
- 启动链 = Steam 完整链（steam-launch-wrapper → reaper → SteamLaunch AppId=3590 →
  _v2-entry-point → proton waitforexitandrun PlantsVsZombies.exe）。
- GE-Proton 的 pvz fix（protonfixes/gamefixes-steam/3590.py）生效：
  `-changedir` 参数 + `PlantsVsZombies.exe → PlantsVsZombies_good.exe` 改名。
- fix2/fix3/fix4 都有 `MESA-EGL: warning: egl: failed to create dri2 screen`
  ×3 —— **无 GPU 设备特征**（这些日志是沙箱环境跑的）。
- 游戏退出方式 = `exit status: 0`（正常退出码，不是 crash 信号）。

## 2. 逐条分析

### 2.1 `inject_key failed: connection closed`（12-11 旧日志）
- 根因：`bind_app_conn` 初始绑定 `after.first()` = wine 启动早期建立的辅助连接
  （zenity 对话框等），该连接短生命周期、很快死掉（forward loop exit: dead），
  长生命周期的主游戏连接后建立；注入时绑定连接已死 → connection closed。
- **状态：已修**。8.16（commit b12da39 等，2026-12-12）引入「分辨率自动连接
  规则」：on_new_connection 延迟 5 秒比较各连接最大 surface buffer 面积，大于
  当前绑定则 rebind。fix2/fix3/fix4 日志里已出现 `auto-rule: rebinding to
  larger connection` 证明生效。12-11 的旧日志是修复前的 build。

### 2.2 游戏 14~33 秒退出（exit 0）
- 最可能根因：**沙箱无 GPU**。wine 的渲染初始化失败（MESA-EGL "failed to
  create dri2 screen" ×3，DXVK/ddraw 拿不到 EGL device），游戏主体检测渲染
  失败自行退出（exit 0）。
- 佐证：fix2 里游戏活了 4 分钟没退出（也许那次渲染路径不同/窗口未触发检测），
  fix3/fix4 十几~几十秒退出；退出码都是 0（主动退出非崩溃）。
- **这是环境限制（DSH 沙箱无 /dev/dri），不是 automate 的 bug**。主人环境有
  GPU（RTX 5090 + KWin），从 Steam 启动应能正常渲染。需主人实测确认。

### 2.3 auto-rule rebind 到小窗口（384x128 / 256x128 / 32x32）
- rebind 目标 pid 与 Steam console 日志的「游戏主进程」一致（如 fix4 的
  pid=1601242 = 15:03:15 Adding process），**进程层面 rebind 是对的**。
- 但窗口尺寸 384x128 远小于 pvz 正常的 800x600。可能解释：
  a) wine 启动初期窗口尚未 resize 到游戏尺寸，auto-rule 的 5 秒延迟检查时
     取到的是过渡期 buffer；
  b) 该连接内游戏主窗口 surface 还没 attach buffer（无 GPU 渲染失败），
     resolution() 取到了同连接内其他辅助 surface（wine 的 popup/工具窗口）。
- **潜在风险**：若 rebind 后按键注入到辅助 surface 而非游戏主窗口，游戏收不到
  按键。但无 GPU 环境下游戏本身跑不起来，无法在沙箱内验证；需主人环境实测
  （游戏正常渲染后观察 auto-rule 是否 rebind 到 800x600 主窗口）。
- 缓解现状：8.16 的失效条件（注入成功/capture_select 后置 auto_rule_disabled）
  + capture 命令兜底，主人实测若发现注入目标不对，可用 `capture_select` 手工
  选定主窗口连接。

### 2.4 `Proton: No compat data path?`（fix.log）
- proton 找不到 compatdata（沙箱 <fakehome> 只读 + Steam 启动链的
  STEAM_COMPAT_DATA_PATH 解析问题）。属于沙箱环境限制；主人环境 compatdata
  可写，不应复现。

### 2.5 `Proton: Error: unable to use parent for game drive`
- proton 的 drive 路径警告（fakehome 布局相关），fix2~fix4 里游戏仍继续启动，
  非致命。主人环境若 Steam 目录布局正常则不会出现。

## 3. 结论

| 问题 | 定性 | 状态 |
|---|---|---|
| inject_key connection closed | automate bug（bind 错连接） | ✅ 8.16 auto-rule 已修 |
| 游戏 14~33s 退出 | 环境限制（沙箱无 GPU，wine 渲染失败） | ⏳ 待主人环境实测 |
| rebind 小窗口 | 待观察（wine 过渡期窗口/辅助 surface） | ⏳ 待主人环境实测 + capture_select 兜底 |
| No compat data path / game drive | 沙箱只读限制 | ⏳ 主人环境应不复现 |

**automate 侧无需为「pvz 异常」再改代码**（bind/auto-rule 已修；剩余症状都指向
沙箱无 GPU / 只读的文件系统限制）。主人环境实测是下一步。

## 4. 主人环境验证建议

1. 从 Steam 正常启动 pvz（automate 包裹：`automate <steam 启动链>` 或者主人的
   现有启动方式），确认游戏窗口正常显示（800x600）。
2. 观察 automate 日志的 `auto-rule: rebinding` 目标尺寸是否为游戏主窗口。
3. 发按键命令（`k <name>` / `t <text>`）验证游戏响应；若注入目标不对，
   `capture_10` 截图确认各连接内容 → `capture_select <pid>.<fd>` 手工选定
   游戏主窗口连接后再注入。
4. 若游戏仍异常退出，抓 `AUTOMATE_LOG_FILE` 日志 + proton 日志给本喵分析。

## 5. 复现尝试记录（已按主人指正停止）

本喵曾尝试直接 `proton waitforexitandrun <exe>` 复现（补 STEAM_COMPAT_* 环境
变量），结果游戏弹 wine Fatal Error「Steam must be running to play this game」
——pvz 依赖 steam_api 检测 Steam 客户端运行，直接跑 proton 不经过 Steam 启动链
必然失败。主人指正后已停止该路线；pvz 验证走主人从 Steam 启动的正路。