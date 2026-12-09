//! zwp_linux_dmabuf_v1 导入：硬件加速客户端（DXVK/wine、GL/EGL 应用）的缓冲区都走这里。
//! 导入失败（format/modifier 不兼容）时通知客户端失败，由客户端降级 shm。
//! 模式来自 smithay anvil v0.7.0 的 winit.rs。

use smithay::{
    backend::{allocator::dmabuf::Dmabuf, renderer::ImportDma},
    delegate_dmabuf,
    wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
};

use crate::AutomateState;

impl DmabufHandler for AutomateState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        let ok = self
            .backend
            .as_mut()
            .map(|b| b.renderer().import_dmabuf(&dmabuf, None).is_ok())
            .unwrap_or(false);
        if ok {
            let _ = notifier.successful::<AutomateState>();
        } else {
            notifier.failed();
        }
    }
}

delegate_dmabuf!(AutomateState);