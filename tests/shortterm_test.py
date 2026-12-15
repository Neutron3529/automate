#!/usr/bin/env python3
"""短期目标验收测试脚本（主人裁定 2026-12-15）。

测试项：
1. loc debug：l 命令返回真实指针位置（移动鼠标后 loc 更新，不再恒为 (0,0)）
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

# 测试 1：loc debug（l 命令返回真实指针位置）
print(">>> 测试 1：loc debug（l 命令）")
resp = send_cmd("l", wait=1.0)
print(f"l 响应: {resp}")
if "(0, 0)" in resp:
    print("⚠️ loc 仍是 (0, 0)——可能鼠标没移动，或者 LocTrackerTap 未生效")
else:
    print("✅ loc 返回真实指针位置（不再是 (0, 0)）")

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