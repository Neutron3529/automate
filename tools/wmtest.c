/* wmtest.c —— 实验性最小放置 WM client（验证 MapRequest 接管 + configure 全屏放置）。
 *
 * 用法：
 *   gcc tools/wmtest.c -o /tmp/wmtest -lX11
 *   /tmp/wmtest :7            # 连 bridge display，接管 + configure 已存在窗口 + 事件循环
 *
 * 逻辑：
 * 1. XSelectInput(root, SubstructureRedirect | SubstructureNotify) 接管；
 * 2. 初始扫描：QueryTree(root) → 对 IsViewable 窗口 XConfigureWindow(0,0,W,H)；
 * 3. 事件循环：MapRequest -> XConfigureWindow(0,0,W,H)；MapNotify/其他打印。
 *    不做 Composite redirect、不做 XSetInputFocus（避开 agent-10 黑屏坑）。
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static void configure_fullscreen(Display *dpy, Window win, int W, int H) {
    XWindowChanges changes;
    changes.x = 0;
    changes.y = 0;
    changes.width = W;
    changes.height = H;
    changes.border_width = 0;
    /* 只配几何（CWX/CWY/CWWidth/CWHeight/CWBorderWidth）；不配 CWSibling/CWStackMode
     *（stack_mode=Above 需要有效 sibling，sibling=None 会 BadWindow）。 */
    int rc = XConfigureWindow(dpy, win,
                              CWX | CWY | CWWidth | CWHeight | CWBorderWidth,
                              &changes);
    XSync(dpy, False);
    printf("[wm] configure 0x%lx -> 0,0 %dx%d rc=%d\n", win, W, H, rc);
    fflush(stdout);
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
    int W = attrs.width, H = attrs.height;
    printf("[wm] connected %s root=0x%lx screen=%dx%d\n", argv[1], root, W, H);

    /* 1. 接管 SubstructureRedirect（MapRequest 事件来源）。 */
    XSelectInput(dpy, root, SubstructureRedirectMask | SubstructureNotifyMask);
    XSync(dpy, False);
    printf("[wm] SelectInput done\n");

    /* 2. 初始扫描：configure 已存在窗口（bridge 场景 X server 刚启动通常无窗口，
     *    但 WM client 启动时客户 app 可能已 map，兜底处理）。 */
    Window r, parent, *children;
    unsigned n;
    if (XQueryTree(dpy, root, &r, &parent, &children, &n)) {
        printf("[wm] initial scan: %u children\n", n);
        for (unsigned i = 0; i < n; i++) {
            XWindowAttributes a;
            if (XGetWindowAttributes(dpy, children[i], &a)) {
                printf("[wm]   0x%lx map_state=%d %dx%d\n", children[i], a.map_state, a.width, a.height);
                if (a.map_state == IsViewable) {
                    configure_fullscreen(dpy, children[i], W, H);
                }
            }
        }
        if (children) XFree(children);
    }

    /* 3. 事件循环：MapRequest -> configure 全屏。跑 8 秒后退出（实验用）。 */
    XEvent ev;
    for (int t = 0; t < 80; t++) { /* 8s * 100ms */
        while (XPending(dpy)) {
            XNextEvent(dpy, &ev);
            if (ev.type == MapRequest) {
                printf("[wm] MapRequest window=0x%lx\n", ev.xmaprequest.window);
                configure_fullscreen(dpy, ev.xmaprequest.window, W, H);
            } else if (ev.type == MapNotify) {
                printf("[wm] MapNotify window=0x%lx\n", ev.xmap.window);
            } else if (ev.type == ConfigureNotify) {
                printf("[wm] ConfigureNotify window=0x%lx %d,%d %dx%d\n",
                       ev.xconfigure.window, ev.xconfigure.x, ev.xconfigure.y,
                       ev.xconfigure.width, ev.xconfigure.height);
            } else if (ev.type == UnmapNotify) {
                printf("[wm] UnmapNotify window=0x%lx\n", ev.xunmap.window);
            } else {
                printf("[wm] event type=%u\n", ev.type);
            }
        }
        usleep(100 * 1000);
    }
    printf("[wm] done\n");
    XCloseDisplay(dpy);
    return 0;
}