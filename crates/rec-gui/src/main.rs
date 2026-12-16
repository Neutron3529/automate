//! rec-gui —— automate 录制图形界面（iced）。
//!
//! 主人中期目标「编辑录制内容的图形界面」交付物（2026-12-11）：
//! - 连接控制平面（host/port 输入 + 端口发现（ports 文件夹） + 测试连接）；
//! - 发送录制命令（rec arm / mark start / mark end / stop / export）；
//! - 编辑录制结果（加载 JSON -> 事件列表 -> 删除/interp/移动/插入/Loop/ScaleGap/
//!   pacing/按 Mark 裁剪 -> 保存）；
//! - 重放录制结果（rec replay <path> [speed]，经控制平面注入）。
//!
//! 架构：只依赖 rec-core（录制/回放/编辑逻辑）+ iced；与 automate 解耦（TCP 控制
//! 平面协议，见 control.rs）。日后换图形界面框架（slint/gpui/tauri）只需重写本
//! crate，rec-core 与 automate 不动。
//!
//! 用法：cargo run -p rec-gui

mod control;
mod editor;

use iced::widget::{button, column, container, row, scrollable, text, text_input};
use iced::{Element, Task};

use rec_core::{KeyCombo, ModMask, RecordEvent, Recording};

// ------------------------------------------------------------------ 常量

/// 控制平面默认主机（连接输入框默认值 / placeholder）。
const DEFAULT_HOST: &str = "127.0.0.1";

/// 默认录制文件路径（录制编辑区输入框默认值）。
const DEFAULT_REC_PATH: &str = "/me/fakehome/automate/recording.json";

/// 日志缓冲行数上限（超出时丢弃最旧行）。
const MAX_LOG_LINES: usize = 500;

/// 演示插入按钮的键码（Linux input 码 BTN_LEFT = 0x110）。
const BTN_LEFT: u32 = 0x110;

// 控制平面 rec 命令（与 automate src/control/mod.rs 协议契约一致）。
/// rec arm：开始录制（进入待录）。
const REC_ARM: &str = "rec arm";
/// rec mark start：打起点标记。
const REC_MARK_START: &str = "rec mark start";
/// rec mark end：打终点标记。
const REC_MARK_END: &str = "rec mark end";
/// rec stop：结束录制。
const REC_STOP: &str = "rec stop";
/// rec export：导出录制。
const REC_EXPORT: &str = "rec export";
/// rec replay：重放录制（带 path [speed]）。
const REC_REPLAY: &str = "rec replay";

// UI 布局参数（字号）。
/// 标题字号。
const TITLE_FONT_SIZE: u32 = 18;
/// 事件列表字号。
const EVENT_FONT_SIZE: u32 = 13;
/// 日志字号。
const LOG_FONT_SIZE: u32 = 12;

// UI 布局参数（固定高度）。
/// 事件列表区高度。
const EVENT_LIST_HEIGHT: f32 = 220.0;
/// 日志区高度。
const LOG_VIEW_HEIGHT: f32 = 160.0;

// UI 布局参数（输入框宽度）。
/// host 输入框宽度。
const HOST_INPUT_WIDTH: u32 = 120;
/// port 输入框宽度。
const PORT_INPUT_WIDTH: u32 = 80;
/// 端口目录输入框宽度。
const PORT_DIR_INPUT_WIDTH: u32 = 200;
/// 自定义命令输入框宽度。
const CUSTOM_CMD_INPUT_WIDTH: u32 = 280;
/// speed 输入框宽度。
const SPEED_INPUT_WIDTH: u32 = 60;
/// 录制文件路径输入框宽度。
const REC_PATH_INPUT_WIDTH: u32 = 320;
/// key 输入框宽度。
const NEW_KEY_INPUT_WIDTH: u32 = 70;
/// 参数输入框宽度（loop count / gap factor / pacing 共用）。
const PARAM_INPUT_WIDTH: u32 = 60;

// UI 布局参数（间距/内边距）。
/// 行内元素间距（连接/命令/自定义/编辑/参数区共用）。
const ROW_SPACING: u32 = 8;
/// 事件列表行间距。
const EVENT_LIST_SPACING: u32 = 2;
/// 日志行间距。
const LOG_SPACING: u32 = 1;
/// 主列间距。
const COL_SPACING: u32 = 10;
/// 外边距。
const PADDING: u16 = 12;

fn main() -> iced::Result {
    iced::application(App::new, App::update, view).run()
}

// ------------------------------------------------------------------ 状态

struct App {
    // 连接
    host: String,
    port: String,
    port_dir: String,
    log: Vec<String>,
    connected: bool,
    // 录制编辑
    rec_path: String,
    recording: Option<Recording>,
    selected: Option<usize>,
    // 输入缓冲
    custom_cmd: String,
    replay_speed: String,
    loop_count: String,
    gap_factor: String,
    pacing: String,
    new_key: String,
}

#[derive(Debug, Clone)]
enum Message {
    HostChanged(String),
    PortChanged(String),
    PortDirChanged(String),
    CustomCmdChanged(String),
    RecPathChanged(String),
    ReplaySpeedChanged(String),
    LoopCountChanged(String),
    GapFactorChanged(String),
    PacingChanged(String),
    NewKeyChanged(String),
    DiscoverPort,
    TestConnect,
    /// 发送固定 rec 命令（arm / mark start / mark end / stop / export）。
    SendRec(&'static str),
    SendCustom,
    SendReplay,
    LoadRecording,
    SaveRecording,
    SelectEvent(usize),
    DeleteSelected,
    ToggleInterp,
    MoveSelectedUp,
    MoveSelectedDown,
    InsertMotion,
    InsertButton,
    InsertKey,
    /// 应用参数输入（loop count / gap factor / pacing）。
    ApplyParams,
    /// 按 Mark 起终点裁剪。
    TrimToMarks,
    ConnectDone(Result<Vec<String>, String>),
    CmdDone(Result<String, String>),
}

impl App {
    fn new() -> Self {
        let port_dir = control::DEFAULT_PORT_DIR.to_string();
        // 启动即发现端口（ports/ 文件夹有存活端口文件则填入；旧 port 文件已废弃）。
        let port = control::discover_port(&port_dir).unwrap_or_default();
        Self {
            host: DEFAULT_HOST.to_string(),
            port,
            port_dir,
            log: vec!["rec-gui 启动（连接控制平面 -> 录制命令 -> 编辑 -> 重放）".to_string()],
            connected: false,
            rec_path: DEFAULT_REC_PATH.to_string(),
            recording: None,
            selected: None,
            custom_cmd: String::new(),
            replay_speed: "1".to_string(),
            loop_count: "2".to_string(),
            gap_factor: "1".to_string(),
            pacing: "1".to_string(),
            new_key: "a".to_string(),
        }
    }

    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let drop = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..drop);
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::HostChanged(v) => self.host = v,
            Message::PortChanged(v) => self.port = v,
            Message::PortDirChanged(v) => self.port_dir = v,
            Message::CustomCmdChanged(v) => self.custom_cmd = v,
            Message::RecPathChanged(v) => self.rec_path = v,
            Message::ReplaySpeedChanged(v) => self.replay_speed = v,
            Message::LoopCountChanged(v) => self.loop_count = v,
            Message::GapFactorChanged(v) => self.gap_factor = v,
            Message::PacingChanged(v) => self.pacing = v,
            Message::NewKeyChanged(v) => self.new_key = v,
            Message::DiscoverPort => {
                match control::discover_port(&self.port_dir) {
                    Ok(port) => {
                        self.port = port.clone();
                        self.log(format!("发现端口: {port}（{}）", self.port_dir));
                    }
                    Err(e) => self.log(format!("发现端口失败: {e}")),
                }
            }
            Message::TestConnect => {
                let host = self.host.clone();
                let port = self.port.clone();
                return Task::perform(async move { control::test_connect(&host, &port) }, Message::ConnectDone);
            }
            Message::ConnectDone(res) => match res {
                Ok(banner) => {
                    self.connected = true;
                    self.log(format!("连接成功: {}", banner.join(" | ")));
                }
                Err(e) => {
                    self.connected = false;
                    self.log(format!("连接失败: {e}"));
                }
            },
            Message::SendRec(kind) => {
                let cmd = match kind {
                    "arm" => REC_ARM,
                    "mark start" => REC_MARK_START,
                    "mark end" => REC_MARK_END,
                    "stop" => REC_STOP,
                    "export" => REC_EXPORT,
                    _ => return Task::none(),
                };
                return self.send(cmd);
            }
            Message::SendCustom => {
                let cmd = self.custom_cmd.trim().to_string();
                if cmd.is_empty() {
                    self.log("自定义命令为空");
                    return Task::none();
                }
                return self.send(&cmd);
            }
            Message::SendReplay => {
                let path = self.rec_path.trim().to_string();
                let speed = self.replay_speed.trim().to_string();
                let cmd = if speed.is_empty() {
                    format!("{REC_REPLAY} {path}")
                } else {
                    format!("{REC_REPLAY} {path} {speed}")
                };
                return self.send(&cmd);
            }
            Message::LoadRecording => {
                let path = self.rec_path.trim().to_string();
                match editor::load_recording(&path) {
                    Ok(rec) => {
                        self.log(format!(
                            "加载录制: {} 事件（pacing={}）",
                            rec.events.len(),
                            rec.pacing
                        ));
                        self.recording = Some(rec);
                        self.selected = None;
                        self.pacing = self.recording.as_ref().map(|r| r.pacing.to_string()).unwrap_or_else(|| "1".to_string());
                    }
                    Err(e) => self.log(format!("加载失败: {e}")),
                }
            }
            Message::SaveRecording => {
                let path = self.rec_path.trim().to_string();
                match self.recording.as_ref() {
                    Some(rec) => match editor::save_recording(&path, rec) {
                        Ok(()) => self.log(format!("保存录制: {path}")),
                        Err(e) => self.log(format!("保存失败: {e}")),
                    },
                    None => self.log("没有可保存的录制（先加载）"),
                }
            }
            Message::SelectEvent(idx) => {
                self.selected = Some(idx);
                if let Some(rec) = &self.recording {
                    self.log(editor::event_line(rec, idx));
                }
            }
            Message::DeleteSelected => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if rec_core::edit::delete_event(rec, idx) {
                        self.log(format!("删除事件 {idx}"));
                        self.selected = None;
                    } else {
                        self.log(format!("删除失败: 下标 {idx} 越界"));
                    }
                }
            }
            Message::ToggleInterp => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if rec_core::edit::set_interp(rec, idx, !matches!(rec.events.get(idx), Some(RecordEvent::Motion { interp: true, .. }))) {
                        self.log(format!("切换 interp @ {idx}"));
                    } else {
                        self.log(format!("interp 切换失败: 事件 {idx} 不是 Motion"));
                    }
                }
            }
            Message::MoveSelectedUp => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if idx > 0 && rec_core::edit::move_event(rec, idx, idx - 1) {
                        self.selected = Some(idx - 1);
                        self.log(format!("移动事件 {idx} -> {}", idx - 1));
                    }
                }
            }
            Message::MoveSelectedDown => {
                if let (Some(rec), Some(idx)) = (self.recording.as_mut(), self.selected) {
                    if rec_core::edit::move_event(rec, idx, idx + 1) {
                        self.selected = Some(idx + 1);
                        self.log(format!("移动事件 {idx} -> {}", idx + 1));
                    }
                }
            }
            Message::InsertMotion => {
                if let Some(rec) = self.recording.as_mut() {
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Motion { x: 0.0, y: 0.0, ts_ms: 0, interp: false },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Motion @ {idx}"));
                }
            }
            Message::InsertButton => {
                if let Some(rec) = self.recording.as_mut() {
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Button { btn: BTN_LEFT, pressed: true, ts_ms: 0 },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Button(BTN_LEFT) @ {idx}"));
                }
            }
            Message::InsertKey => {
                if let Some(rec) = self.recording.as_mut() {
                    let key = self.new_key.trim().to_string();
                    if key.is_empty() {
                        self.log("插入 Key 失败: 键名为空");
                        return Task::none();
                    }
                    let idx = self.selected.unwrap_or(rec.events.len());
                    rec_core::edit::insert_event(
                        rec,
                        idx,
                        RecordEvent::Key {
                            combo: KeyCombo { modifiers: ModMask::EMPTY, key },
                            pressed: true,
                            ts_ms: 0,
                        },
                    );
                    self.selected = Some(idx);
                    self.log(format!("插入 Key @ {idx}"));
                }
            }
            Message::ApplyParams => {
                // 先收集日志消息（避免 as_mut 借用期间调 self.log 双重借用）。
                let mut msgs: Vec<String> = Vec::new();
                if let Some(rec) = self.recording.as_mut() {
                    // pacing（全局）。
                    if let Ok(p) = self.pacing.trim().parse::<f32>() {
                        rec_core::edit::set_pacing(rec, p);
                        msgs.push(format!("pacing = {p}"));
                    }
                    // 选中事件：Loop count / ScaleGap factor。
                    if let Some(idx) = self.selected {
                        if let Ok(c) = self.loop_count.trim().parse::<usize>() {
                            if rec_core::edit::set_loop_count(rec, idx, c) {
                                msgs.push(format!("Loop count = {c} @ {idx}"));
                            }
                        }
                        if let Ok(f) = self.gap_factor.trim().parse::<f32>() {
                            if rec_core::edit::set_scale_gap(rec, idx, f) {
                                msgs.push(format!("ScaleGap factor = {f} @ {idx}"));
                            }
                        }
                    }
                }
                for m in msgs {
                    self.log(m);
                }
            }
            Message::TrimToMarks => {
                if let Some(rec) = self.recording.as_mut() {
                    // 找 Mark start/end 的 ts，按 [start, end] 裁剪。
                    let marks: Vec<(bool, u64)> = rec
                        .events
                        .iter()
                        .filter_map(|ev| match ev {
                            RecordEvent::Mark { start, ts_ms } => Some((*start, *ts_ms)),
                            _ => None,
                        })
                        .collect();
                    let start = marks.iter().find(|(s, _)| !*s).map(|(_, t)| *t).unwrap_or(0);
                    let end = marks.iter().find(|(s, _)| *s).map(|(_, t)| *t).unwrap_or(u64::MAX);
                    if start > end {
                        self.log("裁剪失败: Mark 顺序不对（start 应 < end）");
                        return Task::none();
                    }
                    rec_core::edit::trim(rec, start, end);
                    self.selected = None;
                    self.log(format!("按 Mark 裁剪: [{start}, {end}]ms"));
                }
            }
            Message::CmdDone(res) => match res {
                Ok(resp) => self.log(format!("> {resp}")),
                Err(e) => self.log(format!("命令失败: {e}")),
            },
        }
        Task::none()
    }

    /// 发送命令（短连接，异步 Task）。
    fn send(&mut self, cmd: &str) -> Task<Message> {
        let host = self.host.clone();
        let port = self.port.clone();
        let cmd = cmd.to_string();
        self.log(format!("-> {cmd}"));
        Task::perform(async move { control::send_cmd(&host, &port, &cmd) }, Message::CmdDone)
    }
}

// ------------------------------------------------------------------ 视图

fn view(app: &App) -> Element<'_, Message> {
    let header = text("automate 录制 GUI（rec-gui）").size(TITLE_FONT_SIZE);

    // 连接区
    let conn = row![
        text("host"),
        text_input(DEFAULT_HOST, &app.host)
            .on_input(Message::HostChanged)
            .width(HOST_INPUT_WIDTH),
        text("port"),
        text_input("端口", &app.port)
            .on_input(Message::PortChanged)
            .width(PORT_INPUT_WIDTH),
        text("端口目录"),
        text_input(control::DEFAULT_PORT_DIR, &app.port_dir)
            .on_input(Message::PortDirChanged)
            .width(PORT_DIR_INPUT_WIDTH),
        button("发现端口").on_press(Message::DiscoverPort),
        button("测试连接").on_press(Message::TestConnect),
        text(if app.connected { "[已连接]" } else { "[未连接]" }),
    ]
    .spacing(ROW_SPACING);

    // 录制命令区
    let rec_cmds = row![
        button("rec arm").on_press(Message::SendRec("arm")),
        button("mark start").on_press(Message::SendRec("mark start")),
        button("mark end").on_press(Message::SendRec("mark end")),
        button("stop").on_press(Message::SendRec("stop")),
        button("export").on_press(Message::SendRec("export")),
    ]
    .spacing(ROW_SPACING);

    // 自定义命令 + 重放
    let custom = row![
        text_input("任意命令（clicker DSL）", &app.custom_cmd)
            .on_input(Message::CustomCmdChanged)
            .on_submit(Message::SendCustom)
            .width(CUSTOM_CMD_INPUT_WIDTH),
        button("发送").on_press(Message::SendCustom),
        text("speed"),
        text_input("1", &app.replay_speed)
            .on_input(Message::ReplaySpeedChanged)
            .width(SPEED_INPUT_WIDTH),
        button("重放").on_press(Message::SendReplay),
    ]
    .spacing(ROW_SPACING);

    // 编辑区：路径 + 加载/保存
    let edit_path = row![
        text_input("录制文件路径", &app.rec_path)
            .on_input(Message::RecPathChanged)
            .width(REC_PATH_INPUT_WIDTH),
        button("加载").on_press(Message::LoadRecording),
        button("保存").on_press(Message::SaveRecording),
    ]
    .spacing(ROW_SPACING);

    // 事件列表（点击选中）
    let event_list: Element<'_, Message> = match &app.recording {
        Some(rec) => {
            let mut col = column![].spacing(EVENT_LIST_SPACING);
            for (idx, ev) in rec.events.iter().enumerate() {
                let selected = app.selected == Some(idx);
                let line = format!("{} {}", if selected { ">" } else { " " }, rec_core::edit::event_summary(ev));
                let btn = button(text(line).size(EVENT_FONT_SIZE)).on_press(Message::SelectEvent(idx));
                col = col.push(btn);
            }
            scrollable(col).height(iced::Length::Fixed(EVENT_LIST_HEIGHT)).into()
        }
        None => text("（未加载录制：输入路径后点「加载」）").into(),
    };

    // 编辑操作
    let edit_ops = row![
        button("删除").on_press(Message::DeleteSelected),
        button("interp").on_press(Message::ToggleInterp),
        button("上移").on_press(Message::MoveSelectedUp),
        button("下移").on_press(Message::MoveSelectedDown),
        button("插入 Motion").on_press(Message::InsertMotion),
        button("插入 Button").on_press(Message::InsertButton),
        text_input("key", &app.new_key)
            .on_input(Message::NewKeyChanged)
            .width(NEW_KEY_INPUT_WIDTH),
        button("插入 Key").on_press(Message::InsertKey),
        button("按 Mark 裁剪").on_press(Message::TrimToMarks),
    ]
    .spacing(ROW_SPACING);

    // 参数编辑
    let params = row![
        text("loop"),
        text_input("count", &app.loop_count)
            .on_input(Message::LoopCountChanged)
            .width(PARAM_INPUT_WIDTH),
        text("gap"),
        text_input("factor", &app.gap_factor)
            .on_input(Message::GapFactorChanged)
            .width(PARAM_INPUT_WIDTH),
        text("pacing"),
        text_input("pacing", &app.pacing)
            .on_input(Message::PacingChanged)
            .width(PARAM_INPUT_WIDTH),
        button("应用参数").on_press(Message::ApplyParams),
    ]
    .spacing(ROW_SPACING);

    // 日志区
    let log: Element<'_, Message> = {
        let mut col = column![].spacing(LOG_SPACING);
        for line in app.log.iter().rev() {
            col = col.push(text(line.clone()).size(LOG_FONT_SIZE));
        }
        scrollable(col).height(iced::Length::Fixed(LOG_VIEW_HEIGHT)).into()
    };

    container(
        column![
            header,
            conn,
            rec_cmds,
            custom,
            edit_path,
            event_list,
            edit_ops,
            params,
            log,
        ]
        .spacing(COL_SPACING)
        .padding(PADDING),
    )
    .into()
}

// ------------------------------------------------------------------ 测试（editor 逻辑 + 编辑操作）

#[cfg(test)]
mod tests {
    use super::*;

    /// load/save round-trip：保存的录制加载回来结构一致。
    #[test]
    fn load_save_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rec-gui-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rec.json");
        let rec = Recording {
            version: rec_core::RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 1.0, y: 2.0, ts_ms: 0, interp: true },
                RecordEvent::Button { btn: 0x110, pressed: true, ts_ms: 100 },
            ],
            pacing: 1.5,
        };
        editor::save_recording(path.to_str().unwrap(), &rec).unwrap();
        let loaded = editor::load_recording(path.to_str().unwrap()).unwrap();
        assert_eq!(loaded, rec);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 编辑操作：interp / loop count / delete / pacing / trim（Mark 裁剪）。
    #[test]
    fn edit_ops() {
        let mut rec = Recording {
            version: rec_core::RECORDING_VERSION,
            events: vec![
                RecordEvent::Motion { x: 1.0, y: 2.0, ts_ms: 0, interp: false },
                RecordEvent::Button { btn: 0x110, pressed: true, ts_ms: 100 },
                RecordEvent::Loop { count: 2 },
            ],
            pacing: 1.0,
        };
        // interp 切换。
        assert!(rec_core::edit::set_interp(&mut rec, 0, true));
        assert!(matches!(rec.events[0], RecordEvent::Motion { interp: true, .. }));
        // loop count。
        assert!(rec_core::edit::set_loop_count(&mut rec, 2, 5));
        // 删除 Button。
        assert!(rec_core::edit::delete_event(&mut rec, 1));
        assert_eq!(rec.events.len(), 2);
        // pacing。
        rec_core::edit::set_pacing(&mut rec, 2.0);
        assert_eq!(rec.pacing, 2.0);
        // Mark 裁剪：加 Mark(50)/Mark(200)，trim(0, 150) 后 Motion/Loop/Mark(50) 保留，Mark(200) 删。
        rec.events.push(RecordEvent::Mark { start: true, ts_ms: 50 });
        rec.events.push(RecordEvent::Mark { start: false, ts_ms: 200 });
        rec_core::edit::trim(&mut rec, 0, 150);
        assert_eq!(rec.events.len(), 3);
        // 校验通过。
        assert!(rec_core::validate(&rec).is_empty());
    }

    /// validate 报错：版本非法 / pacing 非法。
    #[test]
    fn validate_bad() {
        let mut rec = Recording {
            version: 999,
            events: vec![],
            pacing: 1.0,
        };
        assert!(!rec_core::validate(&rec).is_empty());
        rec.version = rec_core::RECORDING_VERSION;
        rec.pacing = -1.0;
        assert!(!rec_core::validate(&rec).is_empty());
    }

    // ------------------------------------------------------------------
    // 端口发现（ports 文件夹存储，主人裁定 2026-12-11：port 单文件 -> ports/<port>）
    // ------------------------------------------------------------------

    /// discover_port：读 ports/ 文件夹（文件名 = 端口号，内容 = pid）：
    /// - 有效端口文件（内容 = 存活 pid）-> 返回端口号；
    /// - crash 残留（pid 不存活）-> 跳过；全部无效/无文件 -> Err；
    /// - 多端口文件 -> 返回最小端口号（升序第一个存活）。
    #[test]
    fn discover_port_reads_ports_folder() {
        let dir = std::env::temp_dir().join(format!("rec-gui-port-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ports")).unwrap();
        let dir_str = dir.to_str().unwrap().to_string();

        // 有效端口文件：内容 = 当前进程 pid（存活）。
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "41419");

        // crash 残留：内容 = 不存在 pid（u32::MAX 远超 pid_max，必不存活）-> 跳过；
        // 41419 仍存活，discover 返回 41419（残留文件不反映真实占用，不返回它）。
        std::fs::write(dir.join("ports").join("44135"), format!("{}\n", u32::MAX)).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "41419", "残留文件应被跳过");

        // 只剩残留文件（44135）：无存活端口 -> Err。
        std::fs::remove_file(dir.join("ports").join("41419")).unwrap();
        assert!(control::discover_port(&dir_str).is_err(), "全残留时应 Err");

        // 恢复有效端口 + 多端口：升序返回最小端口号（40000 < 41419）。
        std::fs::write(dir.join("ports").join("41419"), format!("{}\n", std::process::id())).unwrap();
        std::fs::write(dir.join("ports").join("40000"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        // 无效文件：内容非 pid（乱写）-> 跳过。
        std::fs::write(dir.join("ports").join("42000"), "not-a-pid\n").unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        // 非数字文件名（其他文件）-> 跳过。
        std::fs::write(dir.join("ports").join("readme.txt"), "x\n").unwrap();
        assert_eq!(control::discover_port(&dir_str).unwrap(), "40000");

        std::fs::remove_dir_all(&dir).ok();
    }
}
