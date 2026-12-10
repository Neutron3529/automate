/* xwininfo_c.c —— Xlib 直连查询 bridge display 窗口树/几何（诊断 bridge Xwayland 窗口放置）。
 *
 * 用法：
 *   gcc tools/xwininfo_c.c -o /tmp/xwininfo_c -lX11
 *   /tmp/xwininfo_c :6
 *
 * 打印：root 尺寸 + 每个窗口（id、name、x,y,w,h、map_state、override_redirect）。
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>

static void dump_window(Display *dpy, Window win, int indent) {
    XWindowAttributes attrs;
    if (!XGetWindowAttributes(dpy, win, &attrs)) {
        printf("%*s0x%lx: XGetWindowAttributes 失败\n", indent, "", win);
        return;
    }
    char *name = NULL;
    if (XFetchName(dpy, win, &name) && name) {
        printf("%*s0x%lx name=\"%s\" geom=%d,%d %dx%d map_state=%d override=%d\n",
               indent, "", win, name, attrs.x, attrs.y, attrs.width, attrs.height,
               attrs.map_state, attrs.override_redirect);
        XFree(name);
    } else {
        printf("%*s0x%lx name=\"\" geom=%d,%d %dx%d map_state=%d override=%d\n",
               indent, "", win, attrs.x, attrs.y, attrs.width, attrs.height,
               attrs.map_state, attrs.override_redirect);
    }
    Window root, parent, *children;
    unsigned n;
    if (XQueryTree(dpy, win, &root, &parent, &children, &n)) {
        for (unsigned i = 0; i < n; i++) {
            dump_window(dpy, children[i], indent + 2);
        }
        if (children) XFree(children);
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s :N\n", argv[0]);
        return 1;
    }
    Display *dpy = XOpenDisplay(argv[1]);
    if (!dpy) {
        fprintf(stderr, "XOpenDisplay(%s) 失败\n", argv[1]);
        return 1;
    }
    Window root = DefaultRootWindow(dpy);
    XWindowAttributes attrs;
    XGetWindowAttributes(dpy, root, &attrs);
    printf("display=%s root=0x%lx screen=%dx%d\n", argv[1], root, attrs.width, attrs.height);
    Window r, parent, *children;
    unsigned n;
    if (!XQueryTree(dpy, root, &r, &parent, &children, &n)) {
        fprintf(stderr, "XQueryTree(root) 失败\n");
        XCloseDisplay(dpy);
        return 1;
    }
    printf("root children=%u\n", n);
    for (unsigned i = 0; i < n; i++) {
        dump_window(dpy, children[i], 2);
    }
    if (children) XFree(children);
    XCloseDisplay(dpy);
    return 0;
}