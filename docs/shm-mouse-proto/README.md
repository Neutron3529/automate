# shm-mouse-proto：共享内存鼠标坐标 IPC 最小原型

调研配套原型，验证「POSIX 共享内存（shm_open + seqlock）传鼠标坐标」路线。
配套文档：[../research/shm-mouse-ipc-research.md](../research/shm-mouse-ipc-research.md)。

零第三方依赖：三个文件都是单文件 Rust，`rustc` 直接编译（不需要 cargo / libc crate，
extern "C" 裸声明 shm_open/mmap/clock_gettime；glibc ≥ 2.34 下 shm_open 符号在 libc.so，
无需 -lrt）。

## 文件

| 文件 | 角色 |
| --- | --- |
| `writer.rs` | 写端：模拟 LocTrackerTap 更新点，1 kHz 写坐标 + 时间戳，seqlock 写协议 |
| `reader.rs` | 读端：外部客户端视角，shm_open + mmap + 忙轮询，统计端到端传播延迟 |
| `tcp_bench.rs` | 对照基线：模拟 control plane TCP `l` 查询，测请求-响应往返延迟 |

## 编译

```bash
rustc -O writer.rs -o writer
rustc -O reader.rs -o reader
rustc -O tcp_bench.rs -o tcp_bench
```

## 运行

### 1. shm 传播延迟（写端 + 读端）

```bash
./writer /automate-mouse-proto &     # 后台写，1 kHz
./reader /automate-mouse-proto 5000 print   # 读 5 秒，每秒打印采样
kill %1
```

输出示例（本机实测）：

```
reader: frames=4684 avg=479.3ns min=20ns max=796480ns outliers=69 over 5000ms
```

- `avg` 是典型传播延迟（写端写入 → 读端命中），百 ns 量级。
- `outliers` 是跨进程 CLOCK_MONOTONIC 抖动导致的回绕帧（>5ms 丢弃），约 1.5%。
- `max` 偏大是读端被抢占的调度抖动，非 shm 开销。

### 2. TCP 查询往返基线（对照）

```bash
./tcp_bench server &                 # 打印监听端口
./tcp_bench client <port>            # 5 秒高频查询，统计往返
```

输出示例（本机实测）：

```
tcp_bench client: rtt count=1146780 avg=4306ns min=3035ns max=1245060ns (5s burst)
```

### 3. bwrap 沙箱可达性验证

```bash
./writer /automate-mouse-proto &
bwrap --dev-bind / / ./reader /automate-mouse-proto 2000   # 沙箱内读同一对象
kill %1
```

沙箱内 reader 能读到宿主创建的对象（实测 frames=1881，延迟量级一致）。

## 清理

```bash
rm -f /dev/shm/automate-mouse-proto
```

原型不做信号处理（零依赖限制）；残留对象只占一个 inode，不阻塞下次启动
（O_CREAT 幂等重开无害）。automate 真实集成时应在退出路径调 `shm_unlink`。

## 已知坑（实测踩到）

1. **跨进程时钟回绕**：CLOCK_MONOTONIC 有几十 ns per-cpu 抖动，`now - ts` 偶发
   回绕成 u64 巨值。reader 按「>5ms 丢弃」过滤（`outliers` 计数），统计才干净。
2. **后台任务卷走 cd**：bash 里 `cd ... && ./writer &` 会把 cd 也放进后台子 shell，
   导致后续 `./reader` 找不到——拆开写（先 cd，再单独起后台）。
3. **seq 停奇数**：写端崩溃在写区会让 seq 停在奇数，读端空转。reader 有保护：
   连续奇数超过 ~10ms 报错退出。