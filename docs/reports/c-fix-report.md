# C 命令卡死修复报告（TODO 2.1）

## 问题
clicker 的 `C`/`CLICKER`/`clicker` 命令调 `Session::execute`（无限循环语义：
队列跑完从头再来，直到 CapsLock 变化 / stop）。`handle_client` 的 for line
循环卡在 execute 里时读不了本连接的后续命令，局部 `device.stop` 无法被置位
= 死循环停不下来（除非 CapsLock）。

## 修复（src/control/mod.rs）
1. `Session::execute`：
   - 进入循环前清全局 `play_stop`（`device.play_stop.store(false)`，新执行不受
     之前 stop 影响；与 `submit_play` 同款语义）。
   - 循环条件增加 `&& !device.play_stop.load(SeqCst)`。
2. `Command::Sleep` 分片循环：增加 `play_stop` 检查（长睡眠期间也能被 stop
   中断，最多 1 秒延迟）。

## 原理
`stop` 命令已经调 `device.worker.request_stop()` = `play_stop.store(true)`
（全局标志，所有连接共享，main.rs 创建）。修复前 execute 循环只检查局部
`device.stop`（本连接私有，卡住时读不到 stop 命令置不了位）；修复后检查全局
`play_stop`——**其他连接发 stop 即可中断卡住的 execute 循环**。

## 验证
- `cargo build --release --features debug` 通过；`cargo test --lib` 84 全过。
- TCP 实测（<test>/verify_c_stop.py）：连接 A 入队 `k KeyD` + 发 `C`，
  2 秒后连接 B 发 `stop`，A 的 C 命令立即返回 `exec done (curr=1)`（修复前
  会无限卡死）。PASS。
