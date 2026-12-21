// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// 调研原型：control plane TCP 轮询延迟基线（对照 shm 路线）。
//
// 模拟 automate 现状：外部客户端连 127.0.0.1 端口，发 "l\n" 查询，服务端
// 读 loc（Arc<Mutex<(f64,f64)>>，由独立线程 1 kHz 正弦摆动更新）后回
// "loc: (x, y)\n"。测 client 视角的请求-响应往返延迟，量化「port 刷新滞后」。
//
// 用法：
//   tcp_bench server            打印监听端口后循环服务（Ctrl-C 退出）
//   tcp_bench client <port>     连接并高频查询 <port>，统计往返延迟分布
//
// 注意：这是「按需查询」模型——client 不发 l 就永远看不到坐标更新；shm 是
// 「随时可见最新值」模型，两者延迟语义不同（shm 无查询往返，只有传播延迟）。

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("server") => server(),
        Some("client") => {
            let port: u16 = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .expect("usage: tcp_bench client <port>");
            client(port);
        }
        _ => {
            eprintln!("usage: tcp_bench server | tcp_bench client <port>");
            std::process::exit(1);
        }
    }
}

/// 服务端：1 kHz 更新 loc + 循环响应 "l\n" 查询（automate 的 handle_client
/// 短连接模型：每连接一个线程，读到 EOF 断开）。
fn server() {
    let loc = Arc::new(Mutex::new((0.0f64, 0.0f64)));
    let stop = Arc::new(AtomicBool::new(false));
    // loc 更新线程：正弦摆动，1 kHz（模拟 proxy 转发 wl_pointer.motion）。
    let loc_up = loc.clone();
    let stop_up = stop.clone();
    thread::spawn(move || {
        let mut i = 0.0f64;
        while !stop_up.load(Ordering::Relaxed) {
            let x = 500.0 + 400.0 * (i * 0.05).sin();
            let y = 400.0 + 300.0 * (i * 0.03).cos();
            *loc_up.lock().unwrap() = (x, y);
            i += 1.0;
            thread::sleep(Duration::from_millis(1));
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind failed");
    let port = listener.local_addr().unwrap().port();
    println!("tcp_bench server: listening on 127.0.0.1:{port}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let loc = loc.clone();
        thread::spawn(move || {
            // 每连接：读行 → 响应 loc（与 automate handle_client 同语义）。
            let mut writer = match stream.try_clone() {
                Ok(w) => w,
                Err(_) => return,
            };
            let mut reader = BufReader::new(&stream);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                let line = line.trim();
                let resp = if line == "l" || line == "location" {
                    let (x, y) = *loc.lock().unwrap();
                    format!("loc: ({x}, {y})\n")
                } else {
                    "ok\n".to_string()
                };
                if writer.write_all(resp.as_bytes()).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });
    }
}

/// 客户端：连接后高频发 "l\n"，测请求-响应往返延迟分布。
fn client(port: u16) {
    let addr = format!("127.0.0.1:{port}");
    let stream = TcpStream::connect(&addr).unwrap_or_else(|e| {
        eprintln!("tcp_bench client: connect {addr} failed: {e}");
        std::process::exit(1);
    });
    stream
        .set_nodelay(true)
        .expect("set_nodelay failed");
    let mut writer = stream.try_clone().expect("try_clone failed");
    let mut reader = BufReader::new(&stream);

    let mut min_ns = u64::MAX;
    let mut max_ns = 0u64;
    let mut sum_ns = 0u128;
    let mut count = 0u64;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);

    while Instant::now() < deadline {
        let t0 = Instant::now();
        if writer.write_all(b"l\n").is_err() {
            break;
        }
        let _ = writer.flush();
        let mut resp = String::new();
        // 响应格式 "loc: (x, y)\n"；读到换行为止（阻塞读，无轮询）。
        if reader.read_line(&mut resp).is_err() {
            break;
        }
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        min_ns = min_ns.min(elapsed_ns);
        max_ns = max_ns.max(elapsed_ns);
        sum_ns += elapsed_ns as u128;
        count += 1;
    }

    if count == 0 {
        println!("tcp_bench client: no round-trips completed");
        return;
    }
    let avg = sum_ns as f64 / count as f64;
    println!(
        "tcp_bench client: rtt count={count} avg={avg:.0}ns min={min_ns}ns max={max_ns}ns (5s burst)"
    );
}