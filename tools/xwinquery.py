#!/usr/bin/env python3
"""xwinquery.py —— 用 libX11 查询指定 X display 上的窗口树/几何（诊断 bridge Xwayland 窗口放置）。

用法：
  python3 xwinquery.py :N              # 打印窗口树（每个窗口：id、name、x,y,w,h、map_state）
  python3 xwinquery.py :N <window_id>  # 只查指定窗口

依赖：libX11（系统已装 /usr/lib/libX11.so.6）。
"""
import ctypes
import sys

libX11 = ctypes.CDLL("libX11.so.6")


class XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int), ("y", ctypes.c_int),
        ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("border_width", ctypes.c_int), ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p), ("root", ctypes.c_ulong),
        ("class", ctypes.c_int), ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong), ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int), ("colormap", ctypes.c_void_p),
        ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_ulong), ("your_event_mask", ctypes.c_ulong),
        ("do_not_propagate_mask", ctypes.c_ulong),
        ("override_redirect", ctypes.c_int),
        ("screen", ctypes.c_void_p),
    ]


# XOpenDisplay 返回 Display*（指针），必须设 restype，否则默认 c_int 截断指针 → 段错误。
libX11.XOpenDisplay.restype = ctypes.c_void_p
libX11.XDefaultRootWindow.restype = ctypes.c_void_p
libX11.XQueryTree.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                              ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
                              ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint)]
libX11.XGetGeometry.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int),
                                ctypes.POINTER(ctypes.c_uint), ctypes.POINTER(ctypes.c_uint),
                                ctypes.POINTER(ctypes.c_uint), ctypes.POINTER(ctypes.c_uint)]
libX11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                        ctypes.POINTER(XWindowAttributes)]
libX11.XFetchName.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                              ctypes.POINTER(ctypes.c_char_p)]
libX11.XFetchName.restype = ctypes.c_int


def query(display: str, target: int | None = None):
    dpy = libX11.XOpenDisplay(display.encode())
    if not dpy:
        print(f"XOpenDisplay({display}) 失败")
        sys.exit(1)

    # 查询 root 尺寸
    root = libX11.XDefaultRootWindow(dpy)
    x = ctypes.c_int(); y = ctypes.c_int()
    w = ctypes.c_uint(); h = ctypes.c_uint()
    bw = ctypes.c_uint(); d = ctypes.c_uint()
    r = libX11.XGetGeometry(dpy, root, ctypes.byref(root), ctypes.byref(x), ctypes.byref(y),
                            ctypes.byref(w), ctypes.byref(h), ctypes.byref(bw), ctypes.byref(d))
    print(f"display={display} root=0x{root:x} screen={w.value}x{h.value}")

    # 查询窗口树
    root_ret = ctypes.c_ulong(); parent_ret = ctypes.c_ulong()
    children = ctypes.POINTER(ctypes.c_ulong)()
    nchildren = ctypes.c_uint()
    if not libX11.XQueryTree(dpy, root, ctypes.byref(root_ret), ctypes.byref(parent_ret),
                             ctypes.byref(children), ctypes.byref(nchildren)):
        print("XQueryTree 失败")
        sys.exit(1)
    print(f"root children={nchildren.value}")
    for i in range(nchildren.value):
        win = children[i]
        if target is not None and win != target:
            continue
        dump_window(dpy, win, indent="  ")


def dump_window(dpy, win, indent=""):
    x = ctypes.c_int(); y = ctypes.c_int()
    w = ctypes.c_uint(); h = ctypes.c_uint()
    bw = ctypes.c_uint(); d = ctypes.c_uint()
    root_ret = ctypes.c_ulong()
    if not libX11.XGetGeometry(dpy, win, ctypes.byref(root_ret), ctypes.byref(x), ctypes.byref(y),
                                ctypes.byref(w), ctypes.byref(h), ctypes.byref(bw), ctypes.byref(d)):
        print(f"{indent}0x{win:x}: XGetGeometry 失败")
        return
    # 窗口名
    name = ctypes.c_char_p()
    if libX11.XFetchName(dpy, win, ctypes.byref(name)):
        name_s = name.value.decode() if name.value else ""
    else:
        name_s = ""
    # map_state / override_redirect（XGetWindowAttributes）
    attrs = XWindowAttributes()
    map_state = -1; override = -1
    if libX11.XGetWindowAttributes(dpy, win, ctypes.byref(attrs)):
        map_state = attrs.map_state  # 0=IsUnmapped 1=IsUnviewable 2=IsViewable
        override = attrs.override_redirect
    print(f"{indent}0x{win:x} name={name_s!r} geom={x.value},{y.value} {w.value}x{h.value} "
          f"map_state={map_state} override={override}")
    # 子窗口（递归一层）
    root_ret2 = ctypes.c_ulong(); parent_ret2 = ctypes.c_ulong()
    children2 = ctypes.POINTER(ctypes.c_ulong)()
    nchildren2 = ctypes.c_uint()
    if libX11.XQueryTree(dpy, win, ctypes.byref(root_ret2), ctypes.byref(parent_ret2),
                         ctypes.byref(children2), ctypes.byref(nchildren2)):
        for j in range(nchildren2.value):
            dump_window(dpy, children2[j], indent + "  ")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    display = sys.argv[1]
    target = int(sys.argv[2], 0) if len(sys.argv) > 2 else None
    query(display, target)