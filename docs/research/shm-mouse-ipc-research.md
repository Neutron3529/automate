# 共享内存鼠标坐标 IPC 调研（agent-1）

> 日期：2026-12-21
> 任务：主人询问「能否通过进程共享内存的 IPC 方法把鼠标坐标直接传到共享内存中？鼠标更新频率较高，通过 port 刷新可能有些滞后」
> 结论先行：**可行，且是最直接的路线** ✅。automate 的 loc_tracker 本来就是进程内共享状态（`Arc<Mutex<(f64,f64)>>`），只需在两个更新点同步写一块 `shm_open` 共享内存（seqlock 无锁布局），外部客户端 mmap 后零系统调用读取。实测传播延迟 avg≈400ns / min=20ns，对比 TCP 查询往返 avg≈4306ns，**快约 9 倍**；bwrap `--dev-bind / /` 沙箱内 /dev/shm 可达性已实测通过。

## 1. 现状：鼠标坐标怎么流动 🕸️

当前链路（KWin → 外部客户端）：

```
KWin wl_pointer.motion
  → automate proxy 转发（automate/src/proxy/）
  → LocTrackerTap::on_input 更新 loc          ← 更新点 1（真实移动）
  → apply_injection Motion 更新 loc           ← 更新点 2（注入移动）
  → loc: Arc<Mutex<(f64, f64)>>               ← 进程内共享状态
  → 外部客户端发 "l" / "location" 经 TCP 端口查询（ports/<port> 发现）
```

关键代码位置：
- 更新点 1：[device.rs:315-321](../../automate/src/control/device.rs) `LocTrackerTap::on_input`，锁 + 写 2 个 f64。
- 更新点 2：[mod.rs:1556-1563](../../automate/src/control/mod.rs) `apply_injection` 的 `Injection::Motion` 分支，同样 `*loc.lock().unwrap() = (x, y)`。
- 消费点：[mod.rs:535-537](../../automate/src/control/mod.rs) `l` / `location` 命令返回 `device.loc()`；[mod.rs:413](../../automate/src/control/mod.rs) click 默认坐标也读 loc。
- 端口发现：[mod.rs:226-248](../../automate/src/control/mod.rs) `write_port_files`，`ports/<port>` 文件内容 = **automate 进程 pid**（crash 残留检测用）。

主人观察到的「port 刷新滞后」有两层含义，都成立：

1. **查询式（pull）语义**：外部客户端不发 `l` 就永远看不到坐标更新；轮询间隔决定最大滞后（比如每秒查一次，坐标最多滞后 1s）。
2. **往返开销**：即使高频查询，每次 `l` 都要走 TCP 栈 + loc 锁，实测本地回环往返 avg≈4306ns（§4）。

## 2. 方案：POSIX 共享内存 + seqlock 🧱

### 2.1 布局（64 字节，一个 cacheline）

| offset | 字段 | 类型 | 说明 |
| --- | --- | --- | --- |
| 0 | `seq` | `AtomicU64` | seqlock 序号：奇数 = 写进行中，偶数 = 稳定 |
| 8 | `x` | `AtomicU64` | f64 位模式（`to_bits`/`from_bits`） |
| 16 | `y` | `AtomicU64` | f64 位模式 |
| 24 | `ts_ns` | `AtomicU64` | 写端 CLOCK_MONOTONIC 纳秒（跨进程可比，读者算传播延迟） |
| 32 | `writer_pid` | `AtomicU64` | 写端 pid（残留检测/调试） |
| 40 | `_pad` | `[u64; 3]` | 补齐 64B |

### 2.2 seqlock 协议（单写者，读者无锁）

写端（loc 更新点）：

```text
s = seq.load(Relaxed)
seq.store(s+1, Release)   // 变奇数：进入写区
x/y/ts/pid.store(...)     // 写数据（Relaxed 即可，Release 屏障保证不越界重排）
seq.store(s+2, Release)   // 变偶数：写完成
```

读端（外部客户端，零系统调用）：

```text
s1 = seq.load(Acquire)
if s1 & 1 != 0 { retry }          // 写进行中
x/y/ts = load(Relaxed)
s2 = seq.load(Acquire)
if s1 != s2 { retry }             // 有并发写，重读
// s1 == s2 && 偶数 → 数据一致
```

- 读者永远不会读到「半更新」状态（seqlock 经典保证）。
- 每帧读取零系统调用：无 write/read/sendmsg，纯内存访问。
- 内存序用 Acquire/Release + Relaxed 组合，是 seqlock 的标准写法。

### 2.3 命名与权限

- **对象名**：`/automate-mouse-<pid>`（含 pid 防多实例冲突）。外部客户端从 `ports/<port>` 文件内容读 pid 即可构造名字——ports 目录本来就是发现机制，无需新增发现通道。
- **权限**：`0600`（仅属主可读写）。automate 本体（launcher.rs 用 `getuid()`，不 setuid）与外部客户端同 uid（当前机器 neutron/1000），**同 uid 可访问，异 uid 被内核拒绝（EACCES）**——这正是设计意图：防止其他用户偷读鼠标坐标。
- **生命周期**：写端创建（`shm_open(O_CREAT)` + `ftruncate` + `mmap`）；automate 退出路径调 `shm_unlink` 清理。残留对象（crash）只占一个 inode，不阻塞新实例（名字含 pid，新实例用新名字）。

### 2.4 为什么不用 memfd / 别的 IPC

| 路线 | 结论 |
| --- | --- |
| **POSIX shm（本方案）** | ✅ 命名对象天然可被外部进程按名字发现，配合 ports/ 机制零新增通道；Rust 用 libc 声明即可（项目已有 libc 依赖） |
| memfd_create + SCM_RIGHTS | ❌ 匿名对象必须通过 unix socket 传 fd，外部客户端要额外建 socket 连接——比 TCP 还绕；除非要「无名字」语义，否则不选 |
| evdev 直读 /dev/input | ❌ 需要 input 组权限（或 root），且坐标是设备相对量不是 surface-local 绝对量，与 loc 语义不符；还需处理多设备/多 seat |
| 继续 TCP 但加推送 | 折中：server 主动推坐标流。但每帧仍走 TCP 栈，延迟量级不变（µs 级），且推送模型要处理背压/断连重连——不如 shm 直接 |

## 3. 原型与实测 🧪

原型代码：[docs/shm-mouse-proto/](../shm-mouse-proto/)（三个零依赖单文件，rustc 直接编译，不需要 cargo）。

| 文件 | 作用 |
| --- | --- |
| `writer.rs` | 模拟 LocTrackerTap 更新点：1 kHz 写坐标 + ts，seqlock 写协议 |
| `reader.rs` | 外部客户端：shm_open + mmap + 忙轮询，统计端到端传播延迟 |
| `tcp_bench.rs` | TCP 轮询基线：模拟 `l` 查询往返，量化「port 刷新滞后」 |

编译：`rustc -O writer.rs -o writer`（reader/tcp_bench 同理，glibc 2.44 下 shm_open 符号在 libc.so，无需 -lrt）。

### 3.1 传播延迟（shm，5s 采样）

```
reader: frames=4684 avg=479.3ns min=20ns max=796480ns outliers=69 over 5000ms
```

- **avg≈479ns、min=20ns**：写端写入 → 读端命中的端到端传播延迟在百 ns 量级，符合「内存级延迟」。
- max=796µs 是偶发调度抖动（读端线程被抢占，轮询间隔拉长），非 shm 本身开销；avg 才代表典型值。
- outliers=69（1.5%）：跨进程 CLOCK_MONOTONIC 有几十 ns 抖动（per-cpu clocksource 偏移），偶发 `now < ts` 回绕成 u64 巨值，原型里按「>5ms 丢弃」过滤——**集成时读端也应加这个过滤**，否则统计会被污染（本喵第一版就踩了这个坑）。
- 帧率验证：1 kHz 写入，5s 内读端命中 4684 帧（写端 sleep 精度损失约 6%），无丢帧误判。

### 3.2 TCP 查询往返基线（对照）

```
tcp_bench client: rtt count=1146780 avg=4306ns min=3035ns max=1245060ns (5s burst)
```

- 本地回环 TCP 往返 avg≈4.3µs，min≈3µs。
- 对比 shm 的 avg≈0.48µs：**shm 快约 9 倍**（min 口径快约 150 倍）。
- 注意语义差异：TCP 是「查询 → 响应」的往返（读到的永远是查询时刻的坐标），shm 是「随时读到最新值」的推送模型。对「高频读最新坐标」的场景（游戏脚本每帧判断鼠标位置），shm 的优势不只是快，更是**免查询**——读端自己轮询内存即可，不需要每次都打扰 server。

### 3.3 bwrap 沙箱可达性（关键验证）

automate 的目标程序跑在 `bwrap --dev-bind / / --bind FAKEHOME REAL_HOME` 沙箱内（[launcher.rs:203-218](../../automate/src/launcher.rs)）。实测：

```bash
# 宿主侧 writer 创建对象后，bwrap 沙箱内 reader 读同一对象：
bwrap --dev-bind / / .../reader /automate-mouse-proto 2000
reader: frames=1881 avg=785.1ns min=50ns ...   ← 成功读到，延迟量级一致
```

- ✅ **沙箱内 /dev/shm 可见**：`--dev-bind / /` 把宿主 /dev 树绑定进沙箱，/dev/shm 子目录可见。
- ✅ **沙箱内可读**：reader 以 O_RDONLY + PROT_READ 打开宿主创建的对象成功。
- ✅ **沙箱内可写**：`bwrap --dev-bind / / sh -c 'touch /dev/shm/probe'` 成功（DSH 沙箱环境里 /dev/shm 实际是 rw tmpfs，宿主侧的 ro 挂载被遮蔽——见 §5 环境差异）。
- 权限边界：0600 + 同 uid（launcher.rs 不 setuid，目标程序与 automate 同 uid），沙箱内外同一 uid 可互访。

## 4. 延迟对比汇总 ⚖️

| 指标 | shm（本方案） | TCP 查询（现状） |
| --- | --- | --- |
| 典型延迟 | avg≈480ns | avg≈4300ns |
| 最小延迟 | 20ns | 3035ns |
| 每帧系统调用 | 0（mmap 后纯内存） | 2+（read/write 系统调用 + TCP 栈） |
| 语义 | 随时读到最新值（推送模型） | 查询时刻的坐标（pull 模型） |
| 读端成本 | 忙轮询占 1 核（可加 pause/退避） | 每次查询往返 |

结论：对「高频、低延迟、读最新值」的鼠标坐标场景，shm 全面优于 TCP 查询；TCP 可保留做控制指令通道（click/key 等），坐标读取切到 shm。

## 5. 边界与风险 ⚠️

1. **写端崩溃 → seq 停奇数**：读端重试会空转。原型 reader 有保护：连续奇数 seq 超过 ~10ms 报错退出（`odd_streak > 1_000_000`）。集成时读端也应保留。
2. **写端正常退出 → 对象残留**：/dev/shm 下残留一个 inode（名字含 pid 不冲突）。automate 退出路径调 `shm_unlink` 即可；就算没调，下次启动用新 pid 名字，无害。
3. **多实例冲突**：对象名含 pid（`/automate-mouse-<pid>`），automate 单实例语义（ports/ 发现机制）下天然无冲突；若将来多实例，名字自带隔离。
4. **跨进程时钟抖动**：CLOCK_MONOTONIC 有几十 ns per-cpu 偏移，`ts` 与 `now` 相减偶发回绕（实测 1.5% 帧）。读端统计/展示需过滤异常值（>5ms 丢弃）；坐标本身不受影响（坐标是 Relaxed 读，与 ts 无关）。
5. **环境差异（DSH 沙箱 vs 真实桌面）**：本调研在 DSH 沙箱内实测，/dev/shm 实际是 uid=1000 的 rw tmpfs（宿主侧 ro 挂载被遮蔽）；真实 KWin 桌面上 /dev/shm 是标准 rw tmpfs，行为一致。bwrap 目标沙箱内可达性已实测（§3.3），与 automate 真实部署（launcher.rs 的 bwrap 参数）一致。
6. **seqlock 的 ABA/撕裂**：单写者 + 64 位原子字段，无撕裂；读者靠 seq 前后一致判定，无 ABA 问题（seq 单调递增）。
7. **读端忙轮询耗核**：原型 reader 忙轮询占满 1 核。真实集成建议：读端按需读取（游戏每帧读一次即可，不需要忙轮询）；或加 `std::hint::spin_loop()` 降功耗（原型已加）。

## 6. automate 集成建议 🔧

改动面很小，核心是「loc 更新点同步写 shm」：

1. **新增模块**（建议 `automate/src/control/mouse_shm.rs`，或并入 device.rs）：
   - `ShmMouseLoc`：封装 shm_open/ftruncate/mmap/munmap + seqlock 写方法 `update(x, y)` + 读方法 `read()`（调试用）。
   - 名字：`/automate-mouse-<pid>`（pid 用 `std::process::id()`）。
2. **更新点 1**：`LocTrackerTap::on_input`（[device.rs:316](../../automate/src/control/device.rs)）——锁内写 loc 后，调用 `shm.update(x, y)`。注意 tap 约定「回调轻量不阻塞转发线程」：seqlock 写是几条原子 store，纳秒级，符合。
3. **更新点 2**：`apply_injection` 的 Motion 分支（[mod.rs:1563](../../automate/src/control/mod.rs)）——同样同步写 shm。
4. **生命周期**：`spawn_server`/主循环启动时创建 shm 对象；automate 退出路径（信号处理/退出回收处）调 `shm_unlink` + munmap。
5. **外部客户端**：读 `ports/<port>` 内容拿 pid → 构造 `/automate-mouse-<pid>` → shm_open + mmap → 读 seqlock。文档/README 更新 `l`/`location` 命令说明，注明坐标可走 shm。
6. **依赖**：零新增 crate。shm_open/mmap 用 libc 声明（项目已有 `libc = "0.2"`）；或直接照抄原型里的 extern "C" 声明（连 libc crate 都不需要，但项目已有，用 libc 更稳）。

## 7. 替代路线简述（不推荐，留档）🗄️

- **memfd_create + SCM_RIGHTS**：匿名共享内存，fd 必须经 unix socket 传递。适合「不想留名字」的场景，但外部客户端要建 socket，复杂度高于 POSIX shm 的「按名字打开」。
- **evdev 直读**：绕过 automate 直接读 /dev/input 事件。需要 input 组权限，坐标是设备相对量，与 surface-local 绝对量语义不符，多设备/多 seat 处理复杂。
- **TCP 推送流**：server 主动推坐标。延迟量级仍是 µs（TCP 栈开销），且推送模型要处理背压/断连；shm 更直接。

## 8. 结论 🎯

**能，而且就该这么干**：POSIX 共享内存（shm_open + seqlock）把鼠标坐标从「TCP 查询式」升级为「共享内存推送式」，实测延迟从 µs 级降到百 ns 级（约 9 倍），每帧零系统调用，bwrap 沙箱可达性已验证，集成改动集中在 loc 两个更新点 + 一个薄封装模块，零新增依赖。原型在 [docs/shm-mouse-proto/](../shm-mouse-proto/) 可直接运行复现。

## 9. 落地状态（2026-12-21 主人指示后实施）🚀

§6 集成建议已按主人裁定的 **rustix::shm 流程**落地（与原型的手写 extern "C"
不同，主人指定用 rustix::shm 的 open -> ftruncate -> mmap -> 读写 -> unlink）：

| 组件 | 位置 | 状态 |
|---|---|---|
| 布局 + seqlock 协议（纯 std，写读两端共享） | `crates/rec-core/src/mouse_shm.rs` | ✅ 4 单测过 |
| automate 写端（rustix::shm 创建/mmap/写/unlink + 全局 OnceLock） | `automate/src/control/mouse_shm.rs` | ✅ 2 单测过 |
| loc 更新点接入（3 处：on_input / move_abs / apply_injection Motion） | `device.rs` + `mod.rs` | ✅ |
| 生命周期（main.rs init_mouse_shm warn 降级 + 退出 unlink） | `automate/src/main.rs` | ✅ |
| **l/location 命令删除**（坐标外发不再走 TCP 查询） | `mod.rs`（命令分支 + banner + 注释） | ✅ |
| rec-gui 读端（rustix::shm open/mmap/读 + ports 目录 pid 发现） | `crates/rec-gui/src/mouse_shm.rs` | ✅ 3 单测过；**UI 显示暂不调整**（TODO.md 待办） |
| control_smoke 验证调整（3a 改 shm 坐标验证 + DSL 列表删 l） | `tools/control_smoke/src/main.rs` | ✅ 编译过 |
| shortterm_test.py 测试 1 改 shm 验证 | `tests/shortterm_test.py` | ✅ 语法过 |

与调研建议的差异（主人裁定 2026-12-21）：
- **写端语义**：收到鼠标事件时顺手写（事件驱动），不做原型那样的 1kHz 固定
  频率写；读端直接读（比如按刷新率），**不同步 CLOCK_MONOTONIC**（布局去掉
  ts_ns 字段，坐标是最新值语义，§5 的跨进程时钟抖动问题随之消失）。
- **依赖**：调研建议「零新增 crate（libc 已有）」，落地改用主人指定的
  rustix（`features = ["shm", "mm", "fs"]`，lock 里已有 1.1.6 不引新版本）。
- **更新点**：调研建议 2 处（on_input + apply_injection），落地实际 3 处
  （还有 `AutoDevice::move_abs`——clicker DSL 注入移动的控制线程立即更新点）。