#!/usr/bin/env python3
"""xprobe.py —— X 协议 socket 直连查询 bridge display 窗口几何（诊断用）。

避开 libX11 ctypes 偶发段错误：直接用 X11 core 协议（ConnectAttachment 握手 +
QueryTree + GetGeometry + GetProperty），socket 路径由参数传入（默认探测
/tmp/.X11-unix/X<N>）。

用法：
  python3 xprobe.py :6            # 查 display :6 的窗口树 + 几何
  python3 xprobe.py :6 --dump     # 同时 dump QueryTree 原始响应字节（格式分析）
"""
import socket
import struct
import sys


def connect_x(socket_path: str) -> socket.socket:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(socket_path)
    # ConnectAttachment 请求（12 bytes）：byteOrder(1) pad(1) major(2) minor(2)
    # + authProtoLen(2) authStrLen(2) pad(2)。无 auth。
    req = struct.pack("<BBHHHHH", ord("l"), 0, 11, 0, 0, 0, 0)
    s.sendall(req)
    # 读 setup 响应：8 bytes prefix + length*4 bytes info。
    prefix = s.recv(8)
    if len(prefix) < 8 or prefix[0] != 1:
        raise RuntimeError(f"setup 响应异常: {prefix!r}")
    length = struct.unpack("<H", prefix[6:8])[0]
    info = b""
    # setup 长度语义（对齐 x11_bridge.rs 的 x_connect_setup）：
    # length = ConnectionInfo 的长度（4 byte 单位，不含 8 bytes prefix）。
    while len(info) < length * 4:
        chunk = s.recv(length * 4 - len(info))
        if not chunk:
            break
        info += chunk
    return s, info


def parse_root_window(info: bytes) -> int:
    """解析 ConnectionInfo 拿 root window id（roots[0].windowId @0）。

    布局：xConnSetup(32) + vendor(nbytesVendor, pad4) + formats(numFormats*8)
    + roots(numRoots * xWindowRoot)。
    """
    nbytes_vendor = struct.unpack("<H", info[16:18])[0]
    num_formats = info[21]
    num_roots = info[20]
    vendor_pad = (nbytes_vendor + 3) & ~3
    roots_offset = 32 + vendor_pad + num_formats * 8
    if num_roots < 1 or len(info) < roots_offset + 4:
        raise RuntimeError(f"roots 解析失败: num_roots={num_roots}")
    return struct.unpack("<I", info[roots_offset:roots_offset + 4])[0]


def read_reply(s: socket.socket) -> bytes:
    """读一个 X reply。

    X 协议 reply 格式（X11/Xproto.h xGenericReply）：
    - 通用头 8 bytes：type(1) pad(1) sequence(2) length(4)
    - length = 「4-byte quantities beyond size of GenericReply」：
      reply 总长 = 32 + length*4；reply-specific 数据从 offset 8 开始，
      变长数据（如 QueryTree 的 children[]）从 offset 32 开始。
    """
    head = b""
    while len(head) < 8:
        chunk = s.recv(8 - len(head))
        if not chunk:
            raise RuntimeError("reply 头不完整")
        head += chunk
    length = struct.unpack("<I", head[4:8])[0]
    total = 32 + length * 4
    body = b""
    while len(body) < total - 8:
        chunk = s.recv(total - 8 - len(body))
        if not chunk:
            raise RuntimeError("reply 体不完整")
        body += chunk
    return head + body


def query_tree(s: socket.socket, window: int, dump: bool = False):
    """QueryTree（opcode 17）：window -> (root, parent, n_children, children[])。

    响应 xQueryTreeReply（32 bytes 头）：type(1) pad(1) seq(2) length(4)
    root(4) parent(4) nChildren(2) pad(2) pad3(4) pad4(4) pad5(4)，随后 children[]。
    """
    req = struct.pack("<BBHI", 17, 0, 2, window)
    s.sendall(req)
    reply = read_reply(s)
    if dump:
        print(f"  [dump] QueryTree({window:#x}) reply 前 40 bytes: {reply[:40].hex()}")
    if reply[0] != 1:
        raise RuntimeError(f"QueryTree 错误响应: {reply!r}")
    root = struct.unpack("<I", reply[8:12])[0]
    parent = struct.unpack("<I", reply[12:16])[0]
    n_children = struct.unpack("<H", reply[16:18])[0]
    children = [struct.unpack("<I", reply[32 + 4 * i:36 + 4 * i])[0] for i in range(n_children)]
    return root, parent, children


def get_geometry(s: socket.socket, window: int):
    """GetGeometry（opcode 15）：window -> (root, x, y, width, height, border, depth)。

    响应 xGetGeometryReply（32 bytes）：type(1) depth(1) seq(2) length(4)
    root(4) x(2) y(2) width(2) height(2) borderWidth(2) pad(2) pad2(4) pad3(4)。
    """
    req = struct.pack("<BBHI", 15, 0, 2, window)
    s.sendall(req)
    reply = read_reply(s)
    if reply[0] != 1:
        raise RuntimeError(f"GetGeometry 错误响应: {reply!r}")
    root = struct.unpack("<I", reply[8:12])[0]
    x = struct.unpack("<h", reply[12:14])[0]
    y = struct.unpack("<h", reply[14:16])[0]
    width = struct.unpack("<H", reply[16:18])[0]
    height = struct.unpack("<H", reply[18:20])[0]
    border = struct.unpack("<H", reply[20:22])[0]
    depth = reply[1]
    return root, x, y, width, height, border, depth


def get_window_name(s: socket.socket, window: int) -> str:
    """GetProperty(WM_NAME)：窗口标题（尽力而为，失败返回空）。"""
    try:
        # InternAtom(WM_NAME)：opcode 16，length 3，nameLen(2) pad(2) name
        name = b"WM_NAME"
        req = struct.pack("<BBHHI", 16, 0, (8 + len(name) + 3) // 4, len(name), 0) + name
        req = req[:8].ljust(((8 + len(name) + 3) & ~3), b"\0")
        s.sendall(struct.pack("<BBHHI", 16, 0, (8 + len(name) + 3) // 4, len(name), 0) + name)
        reply = read_reply(s)
        if reply[0] != 1:
            return ""
        atom = struct.unpack("<I", reply[8:12])[0]
        # GetProperty(opcode 20)：window, type, delete, property, longOffset(4), longLength(4)
        req = struct.pack("<BBHIII", 20, 0, 3, window, atom, 0, 0, 0, 0)[:28]
        req = struct.pack("<BBHIIII", 20, 0, 3, window, atom, 0, 0)
        # 注意 GetProperty 请求是 28 bytes：opcode(1) unused(1) length(2) window(4)
        # property(4) type(1) delete(1) pad(1) pad(1) longOffset(4) longLength(4)
        req = struct.pack("<BBHIBBHHII", 20, 0, 7, window, atom, 0, 0, 0, 0, 0)
        s.sendall(req)
        reply = read_reply(s)
        if reply[0] != 1:
            return ""
        # GetPropertyReply: type(1) pad(1) seq(2) length(4) format(1) bytesAfter(4)?
        # 布局：type(1) pad(1) sequence(2) length(4) format(1) pad(1) bytesAfter(2)??
        # 实际 xGetPropertyReply: type,pad,seq,length(4),format(1),pad(1),bytesAfter(2),valueLength(4)
        fmt = reply[8]
        bytes_after = struct.unpack("<H", reply[10:12])[0]
        value_len = struct.unpack("<I", reply[12:16])[0]
        # value 从 offset 32 开始（头 32 bytes）
        value = reply[32:32 + value_len]
        if fmt == 8:
            return value.decode(errors="replace").strip()
        return ""
    except Exception:
        return ""


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    display = sys.argv[1]
    dump = "--dump" in sys.argv
    # socket 路径：优先 /tmp/.X11-unix/X<N>（symlink），fallback fakehome。
    n = display.lstrip(":")
    sock_path = f"/tmp/.X11-unix/X{n}"
    if not __import__("os").path.exists(sock_path):
        sock_path = f"/me/fakehome/automate/x11/X{n}"
    s, info = connect_x(sock_path)
    root = parse_root_window(info)
    pix_w = struct.unpack("<H", info[parse_roots_offset(info) + 20:parse_roots_offset(info) + 22])[0]
    pix_h = struct.unpack("<H", info[parse_roots_offset(info) + 22:parse_roots_offset(info) + 24])[0]
    print(f"display={display} socket={sock_path} root=0x{root:x} screen={pix_w}x{pix_h}")
    _, parent, children = query_tree(s, root, dump)
    print(f"root children={len(children)}")
    for win in children:
        _, x, y, w, h, border, depth = get_geometry(s, win)
        name = get_window_name(s, win)
        print(f"  0x{win:x} name={name!r} geom={x},{y} {w}x{h} border={border} depth={depth}")
    s.close()


def parse_roots_offset(info: bytes) -> int:
    nbytes_vendor = struct.unpack("<H", info[16:18])[0]
    num_formats = info[21]
    vendor_pad = (nbytes_vendor + 3) & ~3
    return 32 + vendor_pad + num_formats * 8


if __name__ == "__main__":
    main()