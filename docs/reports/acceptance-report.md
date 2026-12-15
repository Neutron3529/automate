# automate 按键注入验收报告

> lead（猫娘）喵 🐾 2026-12-12 宿主机环境验收（RTX 5090 + KWin wayland）

## 验收结论：两条全过 ✅

### 验收 1：wayland 原生 bevy client 接收按键 —— PASS

- 二进制：`<test>/bin/bevy-input-client`（bevy 0.20.1，DefaultPlugins + Vulkan）
- 注入命令：`k 3` `k d` `k a` `k s` `t hello` `click 100 100` `cr 200 200`
- 结果：**KEY 事件 18 条、BUTTON 事件 4 条**，全部送达 bevy client
- 样例日志：
  ```
  [10285] KEY key=9 key_name=Digit3 state=pressed
  [10335] KEY key=9 key_name=Digit3 state=released
  [10685] KEY key=23 key_name=KeyD state=pressed
  [12436] BUTTON button=272 name=Left state=pressed
  ```

### 验收 2：proton 运行 windows bevy client 接收按键 —— PASS

- exe：`<test>/bevy-input-client-win/bevy-input-client.exe`（x86_64-pc-windows-gnu
  交叉编译，wine/proton 下 Vulkan + RTX 5090 渲染正常）
- 启动：`automate <proton> waitforexitandrun <exe>`（GE-Proton11-12）
- **wine 双窗口现象**：proton 跑 console 程序会开两个 wayland 窗口——
  console 窗口（2560x512，标题为 exe 路径）+ client 本体窗口（1408x768，
  标题 bevy-input-client）。bevy 的 stdout 事件输出进 console 窗口，不进
  automate 日志。
- **auto-rule 绑错窗口问题**：分辨率自动连接规则按面积选最大连接，console
  窗口（2560×512=1.31M 像素）> client 窗口（1408×768=1.08M 像素），初始
  绑定到 console 窗口 → 按键注入到 console，client 收不到。用
  `capture_select <client窗口pid>.<fd>` 手工绑定 client 窗口后注入正常。
- 验证：绑定 client 窗口后发 `k z` `k x` `k 3` `k enter`，注入响应全部
  `ok key ...`；capture console 窗口截图确认 bevy 打印了 KEY 事件行
  （pressed + released）。主人已确认「windows 能显示 key 指令」。

## 关键发现与修复（本次会话）

| 项 | 内容 | 状态 |
|---|---|---|
| C 命令卡死 | `execute` 循环检查全局 `play_stop`，跨连接 stop 可中断 | ✅ 修复 + 验证（c-fix-report.md） |
| capture 逻辑 | 截图 ≤ 屏幕时旧行为写 err 不生成 png；改存原图 png（主人指出 2560x512/1408x768 应可截图） | ✅ 修复 + 84 测试过 |
| k 命令 key name | automate 用 evdev 风格（单字符小写 `k z`、特殊键 `k enter`），**不是** winit 的 `KeyZ`/`Digit3`（会报 err unknown key name） | ✅ 确认 + 验收脚本修正 |
| auto-rule wine 双窗口 | console 窗口面积大于 client 窗口时绑错；需 `capture_select` 手工绑定 client 窗口 | ⚠️ 记录（wine 场景限制，单窗口场景正常） |
| windows bevy client | agent-2 修复编译后默认模式（Vulkan 渲染）wine 下正常运行；BEVY_NO_RENDER 模式仍有 init_asset panic（不影响验收） | ✅ 可跑 |
| PvZ 异常根因 | inject_key connection closed 已被 8.16 auto-rule 修复；游戏退出指向沙箱无 GPU 环境限制 | ✅ 分析完成（pvz-rootcause-report.md） |

## 交付物清单

- 验收脚本：`<test>/verify_host.sh`（key name 已修正为 evdev 风格）
- linux bevy client：`<test>/bin/bevy-input-client`
- windows bevy client：`<test>/bevy-input-client-win/bevy-input-client.exe`
- automate（含 capture 修正）：`<automate>/target/release/automate`
- 报告：c-fix-report.md、pvz-rootcause-report.md、win-build-report.md、win-crash-fix-report.md（agent-2 部分）

## 未提交 git 的改动

- automate：C 命令卡死修复（src/control/mod.rs）+ capture 逻辑修正
  （src/control/mod.rs、src/control/capture.rs）
- 验收后待主人确认统一提交（git 身份：qwen4-35b-a3b.medium / basalt@dsh.meow）