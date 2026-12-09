//! recording.rs —— 结构化录制/回放（M6 proxy 重构，见 DESIGN.md 3.10 / 6 / 7.4 / 7.5）。
//!
//! 与旧 `src/record.rs`（M/B-K 平铺格式，smithay 编排回退保险用）并存：本模块是
//! 新 proxy 架构下的结构化录制（serde JSON），Phase 5（migrate-control）再把
//! main.rs 统一接到这里。
//!
//! 设计要点（主人裁定汇总，见 DESIGN.md 8.6）：
//! - JSON 格式（version=1），不兼容旧 M/B-K 格式（根本没正式录过）；
//! - arm/mark/stop 起终点：Arming 态纯 Motion 不记录（忽略开头移动鼠标），
//!   第一个 Button/Key 才转 Recording 并开始记录；
//! - loop / scale_gap / motion interp 三种编辑指令（回放时展开）；
//! - 回放前置 set_input_gate(false) 过滤人工操作（真人同时动鼠标不干扰应用），
//!   回放毕恢复 true；
//! - export_json 留结构化导出接口，图形界面日后做。
//!
//! 坐标语义（DESIGN.md 6）：全程 surface-local——录制 tap 坐标与回放注入坐标
//! 同坐标系，round-trip 一致（录什么坐标就回放什么坐标）。

use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::proxy::{KeyCombo, ModMask, TapSink, TappedEvent};

/// 当前录制格式版本（Recording.version；不兼容旧 M/B-K 格式）。
pub const RECORDING_VERSION: u32 = 1;

// ------------------------------------------------------------------
// 录制格式（serde JSON，见 DESIGN.md 3.10）
// ------------------------------------------------------------------

/// 结构化录制（JSON/serde 序列化，取代旧 M/B/K 平铺行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    /// 格式版本（当前 1）。
    pub version: u32,
    /// 事件流（时间序）。
    pub events: Vec<RecordEvent>,
    /// 全局间隔倍率（1.0 = 原速；>1 放慢，<1 加速）。
    pub pacing: f32,
}

/// 录制事件（见 DESIGN.md 3.10）。
///
/// `interp` 只在 Motion 上出现：回放时在此事件与「下一个 Motion 事件」之间做
/// 平滑插值（主人裁定②）。Loop/ScaleGap 是编辑指令标记，回放展开时消费掉。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RecordEvent {
    /// 鼠标移动（surface-local 坐标）。
    Motion { x: f64, y: f64, ts_ms: u64, interp: bool },
    /// 按钮按下/抬起（btn 为 Linux input 码，如 BTN_LEFT）。
    /// 无坐标字段：回放用「最近 Motion 事件」维护的光标坐标（见 replay）。
    Button { btn: u32, pressed: bool, ts_ms: u64 },
    /// 按键（KeyCombo：modifiers + keysym 名/字符；proxy 内部 keysym -> keycode）。
    Key {
        #[serde(with = "key_combo_serde")]
        combo: KeyCombo,
        pressed: bool,
        ts_ms: u64,
    },
    /// 循环标记：把此前到上一个 Loop 之间的事件重复 count 次（主人裁定②）。
    /// 展开语义：原段本身算 1 次，重复段 ts 加偏移保证时间单调。
    Loop { count: usize },
    /// 间隔调整标记：把后续事件间隔乘以 factor（主人裁定②「减少点击间隔」）。
    ScaleGap { factor: f32 },
    /// 起终点标记（RecCommand::MarkStart/MarkEnd 插入；回放忽略，编辑/裁剪用）。
    ///
    /// 注：DESIGN.md 3.10 要求「在事件流插入标记点」但 RecordEvent 未定义对应
    /// 变体，此处补齐（回放忽略该变体；JSON 格式无历史数据，零兼容成本）。
    Mark { start: bool, ts_ms: u64 },
}

/// 手写 PartialEq：KeyCombo（proxy/types.rs）未 derive PartialEq（复用边界），
/// 组合键按 modifiers 位 + keysym 名比较（record_smoke 断言用）。
impl PartialEq for RecordEvent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                RecordEvent::Motion { x, y, ts_ms, interp },
                RecordEvent::Motion { x: x2, y: y2, ts_ms: t2, interp: i2 },
            ) => x == x2 && y == y2 && ts_ms == t2 && interp == i2,
            (
                RecordEvent::Button { btn, pressed, ts_ms },
                RecordEvent::Button { btn: b2, pressed: p2, ts_ms: t2 },
            ) => btn == b2 && pressed == p2 && ts_ms == t2,
            (
                RecordEvent::Key { combo, pressed, ts_ms },
                RecordEvent::Key { combo: c2, pressed: p2, ts_ms: t2 },
            ) => {
                combo.modifiers.bits() == c2.modifiers.bits()
                    && combo.key == c2.key
                    && pressed == p2
                    && ts_ms == t2
            }
            (RecordEvent::Loop { count }, RecordEvent::Loop { count: c2 }) => count == c2,
            (RecordEvent::ScaleGap { factor }, RecordEvent::ScaleGap { factor: f2 }) => {
                factor == f2
            }
            (RecordEvent::Mark { start, ts_ms }, RecordEvent::Mark { start: s2, ts_ms: t2 }) => {
                start == s2 && ts_ms == t2
            }
            _ => false,
        }
    }
}

/// KeyCombo 的 JSON 编解码（proxy/types.rs 的 KeyCombo/ModMask 未 derive serde，
/// 复用边界约束不动 proxy；这里自定义模块把组合键编成
/// `{"modifiers":"ctrl+shift","key":"a"}`，解析时按 "+" 分割、未知位忽略）。
mod key_combo_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::proxy::{KeyCombo, ModMask};

    pub fn serialize<S: Serializer>(combo: &KeyCombo, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("modifiers", &mods_to_str(combo.modifiers))?;
        map.serialize_entry("key", &combo.key)?;
        map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<KeyCombo, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            modifiers: String,
            key: String,
        }
        let raw = Raw::deserialize(d)?;
        Ok(KeyCombo {
            modifiers: str_to_mods(&raw.modifiers),
            key: raw.key,
        })
    }

    /// ModMask -> "ctrl+shift" 形式（顺序：shift/ctrl/alt/super）。
    fn mods_to_str(m: ModMask) -> String {
        let mut parts: Vec<&'static str> = Vec::with_capacity(4);
        if m.contains(ModMask::SHIFT) {
            parts.push("shift");
        }
        if m.contains(ModMask::CTRL) {
            parts.push("ctrl");
        }
        if m.contains(ModMask::ALT) {
            parts.push("alt");
        }
        if m.contains(ModMask::SUPER) {
            parts.push("super");
        }
        parts.join("+")
    }

    /// "ctrl+shift" 形式 -> ModMask（未知位忽略）。
    fn str_to_mods(s: &str) -> ModMask {
        let mut m = ModMask::EMPTY;
        for part in s.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "shift" => m = m.with(ModMask::SHIFT),
                "ctrl" | "control" => m = m.with(ModMask::CTRL),
                "alt" | "option" => m = m.with(ModMask::ALT),
                "super" | "cmd" | "command" | "meta" => m = m.with(ModMask::SUPER),
                _ => {}
            }
        }
        m
    }
}

// ------------------------------------------------------------------
// 录制控制（RecCommand / Recorder，见 DESIGN.md 3.10 起终点语义）
// ------------------------------------------------------------------

/// 录制状态机（Idle / Arming / Recording）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecState {
    /// 未开始录制（on_tap 忽略）。
    #[default]
    Idle,
    /// 待录：纯 Motion 不记录（忽略开头移动鼠标），第一个 Button/Key 才转 Recording。
    Arming,
    /// 录制中：每个 TappedEvent 写入事件流。
    Recording,
}

/// 录制控制指令（控制平面 rec 指令映射；主人裁定①起终点）。
pub enum RecCommand {
    /// 进入待录：从第一个真实动作（click/key）才开始记录，忽略开头纯 motion。
    Arm,
    /// 手动打起点标记（Recording 态在事件流插入标记点）。
    MarkStart,
    /// 手动打终点标记。
    MarkEnd,
    /// 结束录制（事件流保留，仍可 save/export_json）。
    Stop,
}

/// 结构化录制器：tap 回调驱动（接 AppConn::set_tap，经 [`TapRecorder`] 适配）。
///
/// 起终点语义（主人裁定①）：
/// - `apply(Arm)` 后进入 Arming 态：纯 Motion 不记录，直到第一个 Button/Key
///   才转 Recording 并开始记录（含触发它的那个动作）。
/// - `apply(MarkStart/MarkEnd)` 在 Recording 态插入标记点（回放忽略，编辑用）。
/// - `apply(Stop)` 结束录制；事件流保留，可 save/export_json。
///
/// 修饰键处理：ctrl/shift/alt/super 的按下/抬起事件不单独记录（它们是组合的
/// 一部分，单独记录回放会错乱），只用于把后续普通键记录成组合键 KeyCombo。
pub struct Recorder {
    state: RecState,
    events: Vec<RecordEvent>,
    /// 录制起点（第一个记录事件时刻，ts_ms 相对基准）。
    start: Option<Instant>,
    /// 最近一次 Motion 坐标（Arming 态 Motion 不记录，但坐标仍跟踪）。
    last_motion: (f64, f64),
    /// 事件流里最近一次已记录 Motion 的坐标（Button 前是否需要补 Motion 用）。
    last_recorded_motion: Option<(f64, f64)>,
    /// 当前按下的修饰键（组合键 KeyCombo 用）。
    mods: Vec<ModMask>,
}

impl Recorder {
    /// 新建（Idle 态）。
    pub fn new() -> Self {
        Self {
            state: RecState::Idle,
            events: Vec::new(),
            start: None,
            last_motion: (0.0, 0.0),
            last_recorded_motion: None,
            mods: Vec::new(),
        }
    }

    /// 当前状态（查询用）。
    pub fn state(&self) -> RecState {
        self.state
    }

    /// 当前事件流（查询用）。
    pub fn events(&self) -> &[RecordEvent] {
        &self.events
    }

    /// tap 回调（接到 AppConn::set_tap，经 TapRecorder 转调）：
    /// 按 state 决定是否记录 + 起终点过滤。
    pub fn on_tap(&mut self, ev: &TappedEvent) {
        match self.state {
            RecState::Idle => {}
            RecState::Arming => match ev {
                TappedEvent::Motion { x, y } => {
                    // 纯 Motion 不记录（忽略开头移动鼠标），但坐标仍跟踪
                    // （Button 回放光标基准兜底）。
                    self.last_motion = (*x, *y);
                }
                TappedEvent::Button { .. } => {
                    self.start_recording();
                    self.record(ev);
                }
                TappedEvent::Key { keycode, pressed } => {
                    if modifier_bit(*keycode).is_some() {
                        // 修饰键按下是组合的一部分：转 Recording 态但不记录。
                        self.start_recording();
                        self.apply_modifier(*keycode, *pressed);
                    } else {
                        self.start_recording();
                        self.record(ev);
                    }
                }
            },
            RecState::Recording => self.record(ev),
        }
    }

    /// 应用控制指令（见 RecCommand）。
    pub fn apply(&mut self, cmd: RecCommand) {
        match cmd {
            RecCommand::Arm => {
                // 仅 Idle 态可 Arm（非 Idle 忽略：需重录先 stop 再 arm）。
                if self.state == RecState::Idle {
                    self.state = RecState::Arming;
                    self.events.clear();
                    self.start = None;
                    self.last_motion = (0.0, 0.0);
                    self.last_recorded_motion = None;
                    self.mods.clear();
                }
            }
            RecCommand::MarkStart | RecCommand::MarkEnd => {
                if self.state == RecState::Recording {
                    self.events.push(RecordEvent::Mark {
                        start: matches!(cmd, RecCommand::MarkStart),
                        ts_ms: self.now_ms(),
                    });
                }
                // 非 Recording 态忽略。
            }
            RecCommand::Stop => {
                // 结束录制；事件流保留（stop 后仍可 save/export_json）。
                self.state = RecState::Idle;
            }
        }
    }

    /// 落盘 JSON（serde 序列化 Recording；文件写失败透传 io::Error）。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = serde_json::to_string_pretty(&self.recording_view())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }

    /// 结构化导出（主人裁定④：留接口供日后图形界面，现在不实现 UI）。
    pub fn export_json(&self) -> String {
        serde_json::to_string_pretty(&self.recording_view())
            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }

    /// 紧凑单行导出（控制平面 rec export 用：TCP 协议每行一条响应，单行友好）。
    pub fn export_json_compact(&self) -> String {
        serde_json::to_string(&self.recording_view())
            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }

    /// Arming 态第一个动作到达：转 Recording 态 + 记录起点（ts_ms 基准）。
    fn start_recording(&mut self) {
        if self.state != RecState::Recording {
            self.state = RecState::Recording;
            self.start = Some(Instant::now());
        }
    }

    /// Recording 态记录一个 TappedEvent（起终点过滤已在外层完成）。
    fn record(&mut self, ev: &TappedEvent) {
        match ev {
            TappedEvent::Motion { x, y } => {
                self.last_motion = (*x, *y);
                self.events.push(RecordEvent::Motion {
                    x: *x,
                    y: *y,
                    ts_ms: self.now_ms(),
                    interp: false,
                });
            }
            TappedEvent::Button { btn, pressed } => {
                // Button 无坐标字段：若事件流里最近记录的 Motion 坐标与当前
                // 光标不一致（或从未记录过 Motion），先补一个 Motion 作回放
                // 光标基准——否则回放 Button 坐标 (0,0) 错位。Arming 态纯
                // Motion 不记录，补的正是「触发点击时鼠标所在处」。
                if self.last_recorded_motion != Some(self.last_motion) {
                    self.events.push(RecordEvent::Motion {
                        x: self.last_motion.0,
                        y: self.last_motion.1,
                        ts_ms: self.now_ms(),
                        interp: false,
                    });
                    self.last_recorded_motion = Some(self.last_motion);
                }
                self.events.push(RecordEvent::Button {
                    btn: *btn,
                    pressed: *pressed,
                    ts_ms: self.now_ms(),
                });
            }
            TappedEvent::Key { keycode, pressed } => {
                // 普通键（非修饰键）：记成组合键（modifiers = 当前按下的修饰键）。
                let combo = KeyCombo {
                    modifiers: self.combo_mods(),
                    key: keycode_to_key(*keycode),
                };
                self.events.push(RecordEvent::Key {
                    combo,
                    pressed: *pressed,
                    ts_ms: self.now_ms(),
                });
            }
        }
    }

    /// 修饰键按下/抬起：维护当前按下的修饰键集合（不产生事件）。
    fn apply_modifier(&mut self, keycode: u32, pressed: bool) {
        let Some(bit) = modifier_bit(keycode) else {
            return;
        };
        if pressed {
            if !self.mods.contains(&bit) {
                self.mods.push(bit);
            }
        } else {
            self.mods.retain(|m| *m != bit);
        }
    }

    /// 当前修饰键集合 -> ModMask（从 EMPTY 逐位 with 构造，不依赖 proxy 内部）。
    fn combo_mods(&self) -> ModMask {
        let mut m = ModMask::EMPTY;
        for &b in &self.mods {
            m = m.with(b);
        }
        m
    }

    /// 相对录制起点的毫秒（未开始时为 0）。
    fn now_ms(&self) -> u64 {
        self.start
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0)
    }

    /// 组装待序列化的 Recording（pacing 录制端固定 1.0，编辑/图形界面日后改）。
    fn recording_view(&self) -> Recording {
        Recording {
            version: RECORDING_VERSION,
            events: self.events.clone(),
            pacing: 1.0,
        }
    }
}

impl Default for Recorder {
    fn default() -> Self {
        Self::new()
    }
}

/// Recorder 的 TapSink 适配器（接到 AppConn::set_tap）。
///
/// Recorder::on_tap 需要 &mut self（状态机），而 TapSink::on_input 是 &self，
/// 用 Mutex 包一层：转发线程回调时 lock 后转调。Recorder 字段全 Send，
/// TapRecorder 满足 set_tap 的 `Box<dyn TapSink + Send>` 要求。
pub struct TapRecorder {
    inner: Mutex<Recorder>,
}

impl TapRecorder {
    /// 用现有 Recorder 构造适配器。
    pub fn new(recorder: Recorder) -> Self {
        Self {
            inner: Mutex::new(recorder),
        }
    }

    /// 借出内部 Recorder（查询 events/state；on_input 回调期间可能短暂竞争）。
    pub fn recorder(&self) -> std::sync::MutexGuard<'_, Recorder> {
        self.inner.lock().unwrap()
    }
}

impl TapSink for TapRecorder {
    fn on_input(&self, ev: &TappedEvent) {
        // lock 不会失败：on_input 不重入、无 panic 路径（毒锁不可能出现）。
        self.inner.lock().unwrap().on_tap(ev);
    }
}

// ------------------------------------------------------------------
// 回放（见 DESIGN.md 7.5）
// ------------------------------------------------------------------

/// 回放错误类型。
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// 文件 IO 失败（读/写）。
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON 解析/序列化失败。
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// 录制版本不支持（当前只认 RECORDING_VERSION）。
    #[error("unsupported recording version {0}")]
    Version(u32),
    /// 录制内容非法（结构校验失败）。
    #[error("invalid recording: {0}")]
    Invalid(String),
    /// 注入目标报错（AppConn 转发失败等）。
    #[error("inject failed: {0}")]
    Inject(String),
}

/// 回放目标（抽象注入 + 输入闸门 API，便于单测不依赖真 proxy）。
///
/// AppConn 已实现本 trait（见本文件底部）；Mock 实现见 src/bin/record_smoke.rs。
pub trait ReplayTarget {
    /// 注入指针移动（surface-local 坐标）。
    fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError>;
    /// 注入按钮按下/抬起（btn 为 Linux input 码）。
    fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError>;
    /// 注入按键（KeyCombo；keysym -> keycode 由目标内部映射）。
    fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<(), ReplayError>;
    /// 注入文本（逐字符合成按键）。
    fn inject_text(&self, text: &str) -> Result<(), ReplayError>;
    /// 注入滚动（离散格数，正 = 右/下）。
    fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ReplayError>;
    /// 输入闸门（DESIGN.md 7.5）：false = 关闭真实输入转发（过滤人工操作）。
    fn set_input_gate(&self, open: bool);
}

/// AppConn 的 ReplayTarget 实现（同 crate 内 trait/类型皆本地，无孤儿规则问题）。
///
/// 注入方法返回 proxy::Result（ProxyError），统一转 ReplayError::Inject。
impl ReplayTarget for crate::proxy::AppConn {
    fn inject_motion(&self, x: f64, y: f64) -> Result<(), ReplayError> {
        // inherent AppConn::inject_motion 优先于 trait 同名方法（方法解析规则）。
        self.inject_motion(x, y).map_err(inject_err)
    }

    fn inject_button(&self, x: f64, y: f64, btn: u32, pressed: bool) -> Result<(), ReplayError> {
        self.inject_button(x, y, btn, pressed).map_err(inject_err)
    }

    fn inject_key(&self, combo: &KeyCombo, pressed: bool) -> Result<(), ReplayError> {
        self.inject_key(combo, pressed).map_err(inject_err)
    }

    fn inject_text(&self, text: &str) -> Result<(), ReplayError> {
        self.inject_text(text).map_err(inject_err)
    }

    fn inject_scroll(&self, dx: i32, dy: i32) -> Result<(), ReplayError> {
        self.inject_scroll(dx, dy).map_err(inject_err)
    }

    fn set_input_gate(&self, open: bool) {
        self.set_input_gate(open);
    }
}

fn inject_err(e: crate::proxy::ProxyError) -> ReplayError {
    ReplayError::Inject(e.to_string())
}

/// 解析录制文件（JSON -> Recording；版本校验失败报 ReplayError::Version）。
pub fn parse_recording(path: &Path) -> Result<Recording, ReplayError> {
    let json = std::fs::read_to_string(path)?;
    let rec: Recording = serde_json::from_str(&json)?;
    if rec.version != RECORDING_VERSION {
        return Err(ReplayError::Version(rec.version));
    }
    Ok(rec)
}

/// 回放：解析 Recording → 循环展开 + ScaleGap 间隔调整 + Motion interp 插值 →
/// 按时间序（× pacing）逐事件注入。
///
/// 输入闸门（主人裁定③，DESIGN.md 7.5）：回放开始前置 `set_input_gate(false)`
/// 关闭真实输入转发（真人同时动鼠标不干扰应用）；回放毕恢复 `true`
/// （无论成败，恢复总是要做的）。
pub fn replay(rec: &Recording, target: &impl ReplayTarget) -> Result<(), ReplayError> {
    if rec.version != RECORDING_VERSION {
        return Err(ReplayError::Version(rec.version));
    }
    // 回放前置：过滤人工操作（关闭 KWin 真实输入转发）。
    target.set_input_gate(false);
    let plan = expand(&rec.events);
    let result = inject_plan(&plan, target, rec.pacing);
    // 恢复真实输入转发（无论回放成败）。
    target.set_input_gate(true);
    result
}

/// 回放计划事件（原始事件 + 调整后时间，单位 ms，相对第一个事件）。
struct PlannedEvent {
    event: RecordEvent,
    t_ms: f64,
}

/// 回放展开：循环展开 → ScaleGap 间隔调整（时间递推）→ Motion interp 插值。
///
/// pacing 不在此处缩放（在注入时按事件间隔乘，见 inject_plan）。
fn expand(events: &[RecordEvent]) -> Vec<PlannedEvent> {
    let flat = loop_expand(events);
    // ScaleGap 间隔调整 + 时间递推：第一个事件 t=0；后续事件
    // t = 上一事件 t + 原始间隔 × gap_scale（ScaleGap 更新 gap_scale，替换语义）。
    let mut out: Vec<PlannedEvent> = Vec::new();
    let mut gap_scale: f32 = 1.0;
    let mut acc: f64 = 0.0;
    let mut prev: Option<u64> = None;
    for ev in flat {
        match &ev {
            RecordEvent::ScaleGap { factor } => {
                gap_scale = factor.max(0.0);
            }
            RecordEvent::Loop { .. } => {} // 展开阶段已处理，防御性跳过
            _ => {
                let ts = event_ts(&ev);
                let t = match prev {
                    None => 0.0,
                    Some(p) => acc + (ts.saturating_sub(p) as f64) * gap_scale as f64,
                };
                out.push(PlannedEvent { event: ev, t_ms: t });
                acc = t;
                prev = Some(ts);
            }
        }
    }
    interp_expand(&out)
}

/// 循环展开：Loop{count} 把「此前到上一个 Loop」的段重复 count 次。
///
/// 展开语义：原段本身算 1 次，重复段 ts 加偏移（= 段内 ts 跨度）保证时间
/// 单调；空段或 count=0 的 Loop 直接丢弃。Loop/ScaleGap 标记不进输出。
fn loop_expand(events: &[RecordEvent]) -> Vec<RecordEvent> {
    let mut out: Vec<RecordEvent> = Vec::new();
    let mut seg_start = 0usize;
    for (i, ev) in events.iter().enumerate() {
        if let RecordEvent::Loop { count } = ev {
            let seg = &events[seg_start..i];
            seg_start = i + 1;
            if seg.is_empty() || *count == 0 {
                continue;
            }
            let offset = segment_ts_span(seg);
            for k in 0..*count {
                let off = offset.saturating_mul(k as u64);
                for e in seg {
                    out.push(shift_ts(e, off));
                }
            }
        }
    }
    // 最后一个 Loop 之后的剩余段。
    out.extend_from_slice(&events[seg_start..]);
    out
}

/// 段内 ts 跨度（最后一个带 ts 的事件 ts - 第一个）；无带 ts 事件返回 0。
fn segment_ts_span(seg: &[RecordEvent]) -> u64 {
    let first = seg.iter().find_map(event_ts_opt);
    let last = seg.iter().rev().find_map(event_ts_opt);
    match (first, last) {
        (Some(f), Some(l)) => l.saturating_sub(f),
        _ => 0,
    }
}

fn event_ts_opt(ev: &RecordEvent) -> Option<u64> {
    match ev {
        RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => None,
        other => Some(event_ts(other)),
    }
}

/// 提取事件 ts_ms（Loop/ScaleGap 无 ts，返回 0——调用方不会走到这）。
fn event_ts(ev: &RecordEvent) -> u64 {
    match ev {
        RecordEvent::Motion { ts_ms, .. }
        | RecordEvent::Button { ts_ms, .. }
        | RecordEvent::Key { ts_ms, .. }
        | RecordEvent::Mark { ts_ms, .. } => *ts_ms,
        RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => 0,
    }
}

/// 复制事件并把 ts 加偏移（循环展开的重复段用；坐标/按钮/键内容不变）。
fn shift_ts(ev: &RecordEvent, off: u64) -> RecordEvent {
    match ev {
        RecordEvent::Motion { x, y, ts_ms, interp } => RecordEvent::Motion {
            x: *x,
            y: *y,
            ts_ms: ts_ms.saturating_add(off),
            interp: *interp,
        },
        RecordEvent::Button { btn, pressed, ts_ms } => RecordEvent::Button {
            btn: *btn,
            pressed: *pressed,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Key { combo, pressed, ts_ms } => RecordEvent::Key {
            combo: combo.clone(),
            pressed: *pressed,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Mark { start, ts_ms } => RecordEvent::Mark {
            start: *start,
            ts_ms: ts_ms.saturating_add(off),
        },
        RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => ev.clone(),
    }
}

/// Motion interp 插值：interp=true 的 Motion 与「下一个 Motion 事件」之间
/// 按时间细分多步（每 16ms 一步，clamp 1..=64），不只录端点。
///
/// 中间事件（Button/Key/Mark）不阻断插值——找的是下一个 Motion 事件。
fn interp_expand(out: &[PlannedEvent]) -> Vec<PlannedEvent> {
    let mut result: Vec<PlannedEvent> = Vec::with_capacity(out.len());
    for (i, p) in out.iter().enumerate() {
        result.push(PlannedEvent {
            event: p.event.clone(),
            t_ms: p.t_ms,
        });
        let RecordEvent::Motion { x, y, interp: true, .. } = &p.event else {
            continue;
        };
        let Some(next) = out[i + 1..]
            .iter()
            .find(|q| matches!(q.event, RecordEvent::Motion { .. }))
        else {
            continue;
        };
        let RecordEvent::Motion { x: nx, y: ny, .. } = &next.event else {
            unreachable!("上面已按 Motion 过滤");
        };
        let span = next.t_ms - p.t_ms;
        if span <= 0.0 {
            continue;
        }
        let steps = ((span / 16.0).ceil() as usize).clamp(1, 64);
        for k in 1..steps {
            let f = k as f64 / steps as f64;
            result.push(PlannedEvent {
                event: RecordEvent::Motion {
                    x: x + (nx - x) * f,
                    y: y + (ny - y) * f,
                    ts_ms: 0, // 插值点不保留原始 ts（回放用 t_ms）
                    interp: false,
                },
                t_ms: p.t_ms + span * f,
            });
        }
    }
    result
}

/// 逐事件注入（按时间序 × pacing 等待；Button 用光标坐标；Mark 不注入）。
fn inject_plan(
    plan: &[PlannedEvent],
    target: &impl ReplayTarget,
    pacing: f32,
) -> Result<(), ReplayError> {
    let pacing = pacing.max(0.0) as f64;
    // 回放光标：Button 无坐标字段，用最近 Motion 事件坐标（DESIGN.md 6）。
    let mut cursor: (f64, f64) = (0.0, 0.0);
    let mut last_t: Option<f64> = None;
    for p in plan {
        // 按时间序等待（× pacing；首事件不等待；pacing<=0 全速注入）。
        if let Some(prev) = last_t {
            let delta = ((p.t_ms - prev) * pacing).max(0.0);
            if delta > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(delta / 1000.0));
            }
        }
        last_t = Some(p.t_ms);
        match &p.event {
            RecordEvent::Motion { x, y, .. } => {
                cursor = (*x, *y);
                target.inject_motion(*x, *y)?;
            }
            RecordEvent::Button { btn, pressed, .. } => {
                target.inject_button(cursor.0, cursor.1, *btn, *pressed)?;
            }
            RecordEvent::Key { combo, pressed, .. } => {
                target.inject_key(combo, *pressed)?;
            }
            RecordEvent::Mark { .. } => {} // 标记不注入（编辑/裁剪用）
            RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => {} // 展开阶段已处理
        }
    }
    Ok(())
}

// ------------------------------------------------------------------
// 键码映射（录制端：tap 的 evdev keycode -> KeyCombo.key）
// ------------------------------------------------------------------

/// 修饰键 keycode -> 修饰位（Linux evdev；左右同义）。
fn modifier_bit(keycode: u32) -> Option<ModMask> {
    match keycode {
        29 | 97 => Some(ModMask::CTRL),
        42 | 54 => Some(ModMask::SHIFT),
        56 | 100 => Some(ModMask::ALT),
        125 | 126 => Some(ModMask::SUPER),
        _ => None,
    }
}

/// keycode -> keysym 名/字符（内置 evdev 最小表，权威 keycode；与 proxy/input.rs
/// 的 keycode_for_key 同思路）。未收录的键 fallback "keycode:N"，回放时 proxy
/// 会报 unknown key——录制不丢数据，回放明确报错。
///
/// Phase 5 公开：control 注入后端（Injection::Key 的 evdev keycode -> KeyCombo）
/// 复用本权威表（别用 30+(ch-'a') 线性算，那是 Phase 3 修过的非连续字母 bug）。
pub fn keycode_to_key(keycode: u32) -> String {
    if let Some(&(_, name)) = KEYCODE_TO_KEY.iter().find(|&&(c, _)| c == keycode) {
        return name.to_string();
    }
    tracing::warn!("recording: unmapped evdev keycode {keycode}, fallback \"keycode:{keycode}\"");
    format!("keycode:{keycode}")
}

/// 常用 evdev keycode -> keysym 名（Linux input-event-codes.h 权威值；
/// 修饰键 29/42/54/56/97/100/125/126 在 modifier_bit 单独处理，不在此表）。
const KEYCODE_TO_KEY: &[(u32, &str)] = &[
    (1, "escape"),
    (2, "1"),
    (3, "2"),
    (4, "3"),
    (5, "4"),
    (6, "5"),
    (7, "6"),
    (8, "7"),
    (9, "8"),
    (10, "9"),
    (11, "0"),
    (12, "minus"),
    (13, "equal"),
    (14, "backspace"),
    (15, "tab"),
    (16, "q"),
    (17, "w"),
    (18, "e"),
    (19, "r"),
    (20, "t"),
    (21, "y"),
    (22, "u"),
    (23, "i"),
    (24, "o"),
    (25, "p"),
    (26, "bracketleft"),
    (27, "bracketright"),
    (28, "enter"),
    (30, "a"),
    (31, "s"),
    (32, "d"),
    (33, "f"),
    (34, "g"),
    (35, "h"),
    (36, "j"),
    (37, "k"),
    (38, "l"),
    (39, "semicolon"),
    (40, "apostrophe"),
    (41, "grave"),
    (43, "backslash"),
    (44, "z"),
    (45, "x"),
    (46, "c"),
    (47, "v"),
    (48, "b"),
    (49, "n"),
    (50, "m"),
    (51, "comma"),
    (52, "dot"),
    (53, "slash"),
    (57, "space"),
    (58, "capslock"),
    (59, "f1"),
    (60, "f2"),
    (61, "f3"),
    (62, "f4"),
    (63, "f5"),
    (64, "f6"),
    (65, "f7"),
    (66, "f8"),
    (67, "f9"),
    (68, "f10"),
    (69, "numlock"),
    (70, "scrolllock"),
    (71, "kp7"),
    (72, "kp8"),
    (73, "kp9"),
    (74, "kpminus"),
    (75, "kp4"),
    (76, "kp5"),
    (77, "kp6"),
    (78, "kpplus"),
    (79, "kp1"),
    (80, "kp2"),
    (81, "kp3"),
    (82, "kp0"),
    (83, "kpdot"),
    (87, "f11"),
    (88, "f12"),
    (99, "sysrq"),
    (102, "home"),
    (103, "up"),
    (104, "pageup"),
    (105, "left"),
    (106, "right"),
    (107, "end"),
    (108, "down"),
    (109, "pagedown"),
    (110, "insert"),
    (111, "delete"),
    (113, "mute"),
    (114, "volumedown"),
    (115, "volumeup"),
    (116, "power"),
    (119, "pause"),
    (127, "compose"),
    (142, "sleep"),
    (143, "wakeup"),
];