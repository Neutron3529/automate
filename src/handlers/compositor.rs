//! wl_compositor / wl_shm 的 commit 处理：buffer 提交、子表面同步、toplevel/popup 的
//! configure 时序。模式来自 smithay smallvil v0.7.0。

use crate::{state::ClientState, AutomateState};
use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    delegate_compositor, delegate_shm,
    reexports::wayland_server::{
        protocol::{wl_buffer, wl_surface::WlSurface},
        Client,
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            get_parent, is_sync_subsurface, CompositorClientState, CompositorHandler, CompositorState,
        },
        shm::{ShmHandler, ShmState},
    },
};

use super::xdg_shell;

impl CompositorHandler for AutomateState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // Xwayland server 自己的 client 连接没有我们的 ClientState：
        // XWaylandClientData 自带 compositor_state 字段（anvil 同款兜底）。
        if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &state.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        // 客户端 commit = 内容变化 → 置 dirty + 请求重绘（渲染循环驱动源）。
        self.dirty = true;
        self.commit_redraws = self.commit_redraws.wrapping_add(1);
        if self.commit_redraws % 200 == 1 {
            tracing::debug!("[fix1] commit redraws: {}", self.commit_redraws);
        }
        if let Some(backend) = self.backend.as_ref() {
            backend.window().request_redraw();
        }
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self.space.elements().find(|w| {
                // X11 窗口的 toplevel() 是 None：wl_surface 从 x11_surface 拿。
                let surf = w
                    .toplevel()
                    .map(|t| t.wl_surface().clone())
                    .or_else(|| w.x11_surface().and_then(|x| x.wl_surface()));
                surf.map(|s| &s == &root).unwrap_or(false)
            })
            {
                window.on_commit();
            }
        };

        xdg_shell::handle_commit(&mut self.popups, &self.space, surface);
        crate::grabs::resize_grab::handle_commit(&mut self.space, surface);
    }
}

impl BufferHandler for AutomateState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for AutomateState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

delegate_compositor!(AutomateState);
delegate_shm!(AutomateState);
