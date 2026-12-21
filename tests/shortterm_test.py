#!/usr/bin/env python3
"""短期目标验收测试脚本（主人裁定 2026-12-15）。

测试项：
1. 鼠标坐标共享内存：读 /dev/shm/automate-mouse-<pid> 回真实指针位置
   （l/location 命令已删除，主人裁定 2026-12-21：坐标外发走共享内存）
2. capture_with_pointing：截图 + 准星（png 格式）
3. png 格式截图：capture / capture_select 输出 png

用法：python3 <test>/shortterm_test.py <端口>
"""
import socket
import subprocess
import sys
import time

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 33505

def send_cmd(cmd, wait=2.0):
    """送命令 + 收响应。"""
    s = socket.create_connection(('127.0.0.1', PORT), timeout=15)
    s.settimeout(10.0)
    try:
        s.recv(65536)  # 清 ready 消息
    except Exception:
        pass
    s.sendall((cmd + '\n').encode())
    time.sleep(wait)
    out = b''
    try:
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            out += chunk
    except Exception:
        pass
    s.close()
    return out.decode(errors='replace').strip()

print(f"=== 短期目标验收测试（端口 {PORT}）===\n")

# 测试 1：鼠标坐标共享内存验证（l/location 命令已删除，主人裁定 2026-12-21：
# 坐标外发走 /automate-mouse-<pid> 共享内存；本测试读 /dev/shm 文件验证）
import struct

PORTS_DIR = "/me/fakehome/automate/ports"


def discover_pid():
    """从 ports/ 目录发现存活 automate pid（crash 残留检测 + 升序取第一个，
    与 Rust 端 discover_pid / control::discover_port 同逻辑）。"""
    import os
    found = []
    try:
        for name in os.listdir(PORTS_DIR):
            try:
                port = int(name)
            except ValueError:
                continue
            try:
                with open(os.path.join(PORTS_DIR, name)) as f:
                    pid = int(f.read().strip())
                if os.path.exists(f"/proc/{pid}"):
                    found.append((port, pid))
            except (ValueError, OSError):
                continue
    except OSError as e:
        print(f"⚠️ 读 {PORTS_DIR} 失败: {e}")
        return None
    if not found:
        return None
    found.sort()
    return found[0][1]


def read_mouse_loc(pid):
    """读共享内存坐标（seqlock 简化：seq 奇数 sleep 重试；/dev/shm 文件即
    字节镜像，直接 read 解析。布局与 rec_core::mouse_shm::MouseLocShared
    一致：seq u64 + x_bits u64 + y_bits u64，小端，64B 单 cacheline）。"""
    import os
    path = f"/dev/shm/automate-mouse-{pid}"
    if not os.path.exists(path):
        return None, f"对象不存在: {path}（automate shm 初始化失败？）"
    for _ in range(1000):
        with open(path, "rb") as f:
            data = f.read(24)
        if len(data) < 24:
            return None, "对象长度不足 24 字节"
        seq, xb, yb = struct.unpack("<QQQ", data)
        if seq & 1:
            time.sleep(0.0001)  # 写中：让出后重试
            continue
        x = struct.unpack("<d", struct.pack("<Q", xb))[0]
        y = struct.unpack("<d", struct.pack("<Q", yb))[0]
        return (x, y), None
    return None, "seqlock 重试超限（写端可能崩溃）"


print(">>> 测试 1：鼠标坐标共享内存（/dev/shm/automate-mouse-<pid>）")
_pid = discover_pid()
if _pid is None:
    print("⚠️ 未发现存活 automate（未启动或端口文件全是 crash 残留）")
else:
    _loc, _err = read_mouse_loc(_pid)
    if _err:
        print(f"⚠️ {_err}")
    elif _loc == (0.0, 0.0):
        print("⚠️ 坐标仍是 (0, 0)——可能鼠标没移动，或者 LocTrackerTap 未生效")
    else:
        print(f"✅ 共享内存坐标: ({_loc[0]}, {_loc[1]})（automate pid={_pid}）")

# 测试 2：capture_with_pointing（截图 + 准星，png）
print("\n>>> 测试 2：capture_with_pointing（截图 + 准星）")
resp = send_cmd("capture_with_pointing 100 200", wait=4.0)
print(f"capture_with_pointing 响应: {resp[:120]}")

# 测试 3：png 格式截图
print("\n>>> 测试 3：png 格式截图（capture）")
resp = send_cmd("capture /tmp/shortterm_shot.png", wait=4.0)
print(f"capture 响应: {resp[:120]}")

# 验证 png 文件
import os
if os.path.exists('/tmp/shortterm_shot.png'):
    size = os.path.getsize('/tmp/shortterm_shot.png')
    with open('/tmp/shortterm_shot.png', 'rb') as f:
        header = f.read(8)
    if header[:4] == b'\x89PNG':
        print(f"✅ png 格式正确（{size} 字节，PNG signature）")
    else:
        print(f"⚠️ 不是 png 格式（header: {header[:4]}）")
else:
    print("⚠️ png 文件不存在")

# 验证 capture_with_pointing 的 png（准星）
if os.path.exists('/tmp/capture_with_pointing.png'):
    print("✅ capture_with_pointing 的 png 存在（准星截图）")

print("\n=== 验收测试完成 ===")
print("提示：用 magick /tmp/shortterm_shot.png /tmp/shot_view.png 转换后 read_image 查看准星")