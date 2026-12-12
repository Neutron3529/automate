//! wp_presentation 绑定测试：验证 automate 广告了 wp_presentation global +
//! bind 成功 + clock_id 事件送达。用法：WAYLAND_DISPLAY=wayland-N wp-pres-test

use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::wl_registry,
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::presentation_time::client::wp_presentation::WpPresentation;

type PresEvent = <WpPresentation as wayland_client::Proxy>::Event;

#[derive(Default)]
struct State {
    clock_id: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpPresentation, u32> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentation,
        event: PresEvent,
        data: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            PresEvent::ClockId { clk_id } => {
                state.clock_id = Some(clk_id);
                eprintln!("[wp-pres-test] clock_id event: clk_id={clk_id} (udata={data})");
            }
            other => eprintln!("[wp-pres-test] unexpected event: {other:?}"),
        }
    }
}

fn main() {
    let conn = Connection::connect_to_env().expect("connect to env failed");
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).expect("registry_queue_init failed");

    let found = globals
        .contents()
        .with_list(|gs| gs.iter().any(|g| g.interface == "wp_presentation"));
    eprintln!("[wp-pres-test] wp_presentation global present: {found}");
    if !found {
        globals.contents().with_list(|gs| {
            eprintln!("[wp-pres-test] globals:");
            for g in gs.iter() {
                eprintln!("  {} v{}", g.interface, g.version);
            }
        });
        std::process::exit(1);
    }

    let qh = queue.handle();
    globals
        .bind::<WpPresentation, State, u32>(&qh, 1..=2, 0)
        .expect("bind wp_presentation failed");
    eprintln!("[wp-pres-test] bind ok, dispatching...");

    let mut state = State::default();
    for _ in 0..20 {
        if state.clock_id.is_some() {
            break;
        }
        match queue.blocking_dispatch(&mut state) {
            Ok(0) => {
                let _ = conn.flush();
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("[wp-pres-test] dispatch error: {e:?}");
                break;
            }
        }
    }

    match state.clock_id {
        Some(clk_id) => {
            eprintln!("[wp-pres-test] PASS: wp_presentation bound, clock_id={clk_id}");
        }
        None => {
            eprintln!("[wp-pres-test] FAIL: no clock_id event received");
            std::process::exit(1);
        }
    }
}
