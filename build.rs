//! 构建时间戳：build.rs 在每次构建时把 UTC 时间写进 AUTOMATE_BUILD_TIME env，
//! 运行期可见（启动日志 / port 目录 info.json），保证主人能确认跑的是不是
//! 最新二进制。
//!
//! feature gate 隔离（见 DESIGN.md 8.9）：只有 debug feature 开（CARGO_FEATURE_DEBUG
//! 存在，即 cargo build --features debug / cargo test --features debug）时才注入；
//! 默认（release）不注入，release 二进制不含构建时间戳读取代码（代码侧
//! debug::BUILD_TIME 兜底 "unknown"，见 src/debug.rs）。

use std::time::{SystemTime, UNIX_EPOCH};

/// days from epoch -> (year, month, day)；civil_from_days 算法（Howard Hinnant）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn main() {
    if std::env::var_os("CARGO_FEATURE_DEBUG").is_none() {
        // debug feature 关（默认/release）：不注入 AUTOMATE_BUILD_TIME。
        return;
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before epoch")
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let stamp = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    );
    println!("cargo:rustc-env=AUTOMATE_BUILD_TIME={stamp}");
}
