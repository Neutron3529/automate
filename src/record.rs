//! 人工操作录制/回放（M3）：把嵌套窗口上的人手输入（指针/键盘）录成带时间戳的
//! 行式文件；回放经控制平面按原节奏重新注入。
//!
//! 格式：`M <ms> <x> <y>` 移动 / `B <ms> <btn> <0|1>` 按钮 / `K <ms> <code> <0|1>` 按键。
//! ms 为录制开始起的毫秒数。只录人手事件（tap 点在 input.rs）；控制平面的注入
//! 直接走 seat，不经过 tap 点，因此天然不会被录进去。

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

pub const DEFAULT_REC_PATH: &str = "/me/fakehome/automate/recording.rec";

pub struct Recorder {
    enabled: bool,
    path: PathBuf,
    start: Instant,
    file: Option<BufWriter<File>>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            enabled: false,
            path: PathBuf::from(DEFAULT_REC_PATH),
            start: Instant::now(),
            file: None,
        }
    }
}

impl Recorder {
    pub fn enable(&mut self, path: &Path) -> std::io::Result<()> {
        self.file = Some(BufWriter::new(File::create(path)?));
        self.path = path.to_path_buf();
        self.start = Instant::now();
        self.enabled = true;
        Ok(())
    }

    pub fn disable(&mut self) {
        self.enabled = false;
        self.file = None;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn t(&self) -> u128 {
        self.start.elapsed().as_millis()
    }

    fn emit(&mut self, line: String) {
        if !self.enabled {
            return;
        }
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }

    pub fn tap_motion(&mut self, x: f64, y: f64) {
        self.emit(format!("M {} {x} {y}", self.t()));
    }

    pub fn tap_button(&mut self, btn: u32, pressed: bool) {
        self.emit(format!("B {} {btn} {}", self.t(), u8::from(pressed)));
    }

    pub fn tap_key(&mut self, code: u32, pressed: bool) {
        self.emit(format!("K {} {code} {}", self.t(), u8::from(pressed)));
    }
}

/// 录制文件里的一条事件（t 为相对录制开始的绝对毫秒）。
#[derive(Debug)]
pub enum ReplayEvent {
    Motion { t: u128, x: f64, y: f64 },
    Button { t: u128, btn: u32, pressed: bool },
    Key { t: u128, code: u32, pressed: bool },
}

impl ReplayEvent {
    pub fn t(&self) -> u128 {
        match self {
            ReplayEvent::Motion { t, .. }
            | ReplayEvent::Button { t, .. }
            | ReplayEvent::Key { t, .. } => *t,
        }
    }
}

/// 解析录制文件；空行与坏行跳过（手写文件容错）。
pub fn parse_recording(path: &Path) -> std::io::Result<Vec<ReplayEvent>> {
    let content = std::fs::read_to_string(path)?;
    let mut events = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        match it.next() {
            Some("M") => {
                let t: Option<u128> = it.next().and_then(|s| s.parse().ok());
                let x: Option<f64> = it.next().and_then(|s| s.parse().ok());
                let y: Option<f64> = it.next().and_then(|s| s.parse().ok());
                if let (Some(t), Some(x), Some(y)) = (t, x, y) {
                    events.push(ReplayEvent::Motion { t, x, y });
                }
            }
            Some("B") => {
                let t: Option<u128> = it.next().and_then(|s| s.parse().ok());
                let btn: Option<u32> = it.next().and_then(|s| s.parse().ok());
                let pressed: Option<bool> =
                    it.next().and_then(|s| s.parse::<u8>().ok().map(|b| b != 0));
                if let (Some(t), Some(btn), Some(pressed)) = (t, btn, pressed) {
                    events.push(ReplayEvent::Button { t, btn, pressed });
                }
            }
            Some("K") => {
                let t: Option<u128> = it.next().and_then(|s| s.parse().ok());
                let code: Option<u32> = it.next().and_then(|s| s.parse().ok());
                let pressed: Option<bool> =
                    it.next().and_then(|s| s.parse::<u8>().ok().map(|b| b != 0));
                if let (Some(t), Some(code), Some(pressed)) = (t, code, pressed) {
                    events.push(ReplayEvent::Key { t, code, pressed });
                }
            }
            _ => {}
        }
    }
    Ok(events)
}