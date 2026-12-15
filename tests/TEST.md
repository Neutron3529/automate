# TEST.md — automate 测试代码说明

> 主人裁定 2026-12-15：整理测试代码 + 描述用途。

## 目录结构

```
<test>/tests/          # 测试脚本（本次整理移入）
  run_cmd_test.py        # run/run_command 命令测试
  shortterm_test.py      # 短期目标验收测试
<automate>/       # automate 仓库（cargo 测试）
  src/bin/*_smoke.rs     # smoke 测试（cargo bin）
  src/control/mod.rs     # lib 测试（cargo test --lib）
```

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

## automate 仓库的 smoke 测试（cargo bin）

**位置**：`<automate>/src/bin/*_smoke.rs`

**运行**：`cargo run --bin <smoke名>`（需要 wayland 环境 + automate 依赖）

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

**位置**：`src/control/mod.rs` 等模块的 `#[test]`

**运行**：
```bash
cd <test>/automate
CARGO_TARGET_DIR=<automate>/target cargo test --release --features debug --lib
```

**测试覆盖**（91 个测试）：
- `parse_color`：六位/八位颜色解析（主人裁定 2026-12-15）
- `draw_crosshair`：准星绘制（alpha blending / 线宽 / 越界安全）
- `record_xdg_app_id`：xdg_toplevel 元信息旁路记录（set_app_id + set_title）
- `save_png`：png 编码验证
- 其他 control / proxy / seat 模块的逻辑测试

## 测试顺序约定（主人强调）

**先 wayland bevy，再 proton bevy**（不能跳过第一步）：
1. **第一步：wayland bevy client** —— 检测按键是否能触及原生 wayland 客户端
   （排除 wine/proton 层干扰）
2. **第二步：proton bevy client** —— 检查 proton 路径是否正常

跳过早一步直接测 proton 可能导致 BUG 难以定位。详见
`<automate>/TEST.md`（automate 仓库的验收流程）。

## bevy client 测试流程

**启动 bevy client（wayland）**：
```bash
cd <test>/automate
rm -f <test>/debug-wayland-bevy.log /tmp/debug-wayland-bevy-stdout.log
AUTOMATE_PROXY_DEBUG=1 AUTOMATE_LOG_FILE=<test>/debug-wayland-bevy.log \
  RUST_LOG=info,automate=debug \
  ./target/release/automate <test>/bin/bevy-input-client \
  > /tmp/debug-wayland-bevy-stdout.log 2>&1 &
sleep 6
# 从 <test>/debug-wayland-bevy.log grep 端口
grep "control plane listening" <test>/debug-wayland-bevy.log
```

**bevy client 的 KEY/BUTTON 事件输出到 stdout**（automate 继承 bevy 的
stderr/stdout），追踪按键次数：
```bash
grep "KEY.*Digit3" /tmp/debug-wayland-bevy-stdout.log | wc -l
```

## 清理约定

- **无用截图**：测试产生的 png/ppm 截图用完即删（/tmp/ 下的测试截图）
- **无用 log**：debug-*.log / automate-stderr.log 等临时 log 用完即删
- **测试脚本**：放 `<test>/tests/`（本目录），不放 <test>/ 顶层
- **报告/研究/笔记**：放 `<test>/reports/` / `research/` / `notes/`（已整理）