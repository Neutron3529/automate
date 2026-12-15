#!/usr/bin/env python3
"""run / run_command 命令测试脚本（主人裁定 2026-12-15 重构验证）。

测试项：
1. run <文件>：读取文件执行（\n 分隔，# 注释，trim 空白）
2. run_command <dsl>：短指令（分号分隔，过滤空行）
3. label/goto 循环：k 3 被按多次（循环跳转）

用法：python3 <test>/run_cmd_test.py <端口>
"""
import socket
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

print(f"=== 测试端口 {PORT} ===")

# 测试 1：run 文件（k 3 + k 5，# 注释行）
with open('/tmp/test_run.dsl', 'w') as f:
    f.write("# 注释行（应跳过）\n")
    f.write("  k 3  \n")  # 前后空白（应 trim）
    f.write("\n")  # 空行（应跳过）
    f.write("k 5\n")
print(">>> 测试 1：run /tmp/test_run.dsl")
print(send_cmd("run /tmp/test_run.dsl", wait=2.5))

# 测试 2：run_command（分号分隔，过滤空行）
print(">>> 测试 2：run_command k 3; k 5;")
print(send_cmd("run_command k 3; k 5;", wait=2.5))

# 测试 3：label/goto 循环（k 3 被按多次）
with open('/tmp/test_loop.dsl', 'w') as f:
    f.write("label start 10s\n")
    f.write("k 3\n")
    f.write("goto start 1\n")
print(">>> 测试 3：run /tmp/test_loop.dsl（label/goto 循环，k 3 多次）")
print(send_cmd("run /tmp/test_loop.dsl", wait=4.0))

print("=== 测试完成，检查 bevy client stdout.log 的 KEY 事件 ===")