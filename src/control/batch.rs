//! batch.rs —— 指令处理子线程（rec 架构重构阶段 2：批量指令回放 + 录制保存）。
//!
//! 背景（rec 架构重构，见 DESIGN.md 4 线程模型）：
//! - 主线程（每条 AppConn 的转发线程）管 wayland 消息转发；批量指令的处理
//!   （循环展开 / sleep / 按时间序调度）放**独立子线程**（automate-play），子线程
//!   CPU 吃满 / sleep 到地老天荒都不影响转发线程与其他线程；
//! - 控制平面（TCP client 线程）收 `play <json>` 命令，解析 [`BatchPlan`] 后
//!   经 channel 交给子线程，**立即返回响应**（非阻塞）；
//! - 子线程做 loop 级循环展开（rec_core::replay::expand 处理一轮计划 +
//!   PlayScheduler 轮次计数）+ 绝对时间基准调度，每个事件经 conn.inject_*
//!   以模拟命令发给主线程（enqueue Action 入 conn.actions，转发线程 drain
//!   execute_step 后 send wl_pointer/wl_keyboard 给 app，DESIGN.md 4）；
//! - rec 录制保存（rec stop）也由本子线程做（events 快照 -> json 序列化 +
//!   落盘，rec_core::save_recording），控制平面经 reply channel 等结果
//!   （响应语义与旧同步保存一致）。
//!
//! 线程模型（参考 spawn_injection_consumer：独立线程 + channel 通信）：
//! - 控制平面持 [`BatchWorkerHandle`]（mpsc Sender + 全局 play_stop 标志）；
//! - worker 串行处理 job：Play job = 循环展开 + 调度 + 注入；Save job = 落盘；
//! - Play job 运行中**不阻塞等 recv**：事件之间 + sleep 分片（50ms）try_recv
//!   检查新 job——新 Play 抢占旧 job（恢复 input gate 后开新 job），Save
//!   就地处理不打断回放；
//! - 全局 play_stop 标志（stop 命令置位）：事件之间 + sleep 分片检查，当前
//!   job 立即退出（**无限循环保护**：loop=0 无限循环靠它退出）。
//!
//! 调度语义（与 rec_core::replay::inject_plan 对齐）：
//! - 绝对时间基准：job 启动时刻 + (round * round_span + t_ms) * pacing——
//!   漂移不累积；落后（注入耗时超过间隔）立即追赶；
//! - pacing 同 Recording.pacing（间隔倍率：1.0 原速，>1 放慢，<1 加速，0 全速）；
//! - Button 无坐标字段：用回放光标（最近 Motion 坐标，DESIGN.md 6 surface-local）；
//! - 回放期间 input gate 关闭（过滤真实输入），job 结束/被打断恢复（DESIGN.md 7.5）。

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvError, Sender, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};

use tracing::{info, warn};

use crate::{
    recording::{expand, rec_to_proxy_combo, save_recording, BatchPlan, PlannedEvent, RecordEvent},
    seat::ControlledApp,
};

// ---------------------------------------------------------------- job 类型与句柄

/// 指令处理子线程 job（控制平面 -> worker）。
pub enum WorkerJob {
    /// 批量指令回放（play 命令）：循环展开 + 按时间序调度 + conn.inject_* 注入。
    Play(BatchPlan),
    /// 录制保存（rec stop）：events 快照 -> json 序列化 + 落盘；
    /// reply 把结果回给控制平面 TCP 线程（响应语义与旧同步保存一致）。
    Save {
        events: Vec<RecordEvent>,
        path: PathBuf,
        reply: Sender<std::io::Result<()>>,
    },
}

/// 子线程发送端句柄（控制平面持有；Clone 跨 TCP 连接共享）。
#[derive(Clone)]
pub struct BatchWorkerHandle {
    tx: Sender<WorkerJob>,
    /// 全局回放停止标志（stop 命令置位；worker 事件之间 + sleep 分片检查）。
    ///
    /// 无限循环保护：loop=0 的 job 靠它退出（见 worker_main / sleep_interruptible）。
    play_stop: Arc<AtomicBool>,
}

impl BatchWorkerHandle {
    /// 提交批量指令回放 job（非阻塞；循环展开/调度/注入由子线程异步做）。
    ///
    /// 提交前清全局 stop 标志：stop 只停旧 job，不影响新提交的回放。
    pub fn submit_play(&self, plan: BatchPlan) -> std::io::Result<()> {
        self.play_stop.store(false, Ordering::SeqCst);
        self.tx.send(WorkerJob::Play(plan)).map_err(|_| channel_closed_err())
    }

    /// 提交录制保存 job 并**等待结果**（阻塞；保存是快速 IO，子线程序列化 + 落盘）。
    ///
    /// rec 录制子线程化（阶段 2 基础）：json 序列化/文件写不阻塞控制平面 TCP
    /// 线程的后续命令处理；worker 忙回放时 Save job 也在 50ms 内被认领
    /// （sleep 分片 try_recv），等待时间可控。
    pub fn submit_save(&self, events: Vec<RecordEvent>, path: PathBuf) -> std::io::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::Save { events, path, reply: reply_tx })
            .map_err(|_| channel_closed_err())?;
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "batch worker died before saving",
            )),
        }
    }

    /// 请求停止回放（无限循环保护：stop 命令调；worker 50ms 内响应）。
    pub fn request_stop(&self) {
        self.play_stop.store(true, Ordering::SeqCst);
    }
}

fn channel_closed_err() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::NotConnected,
        "batch worker channel closed",
    )
}

// ---------------------------------------------------------------- 回放调度状态机（纯逻辑）

/// 回放调度状态机：一轮展开计划 + 轮次计数 + 时间计算（**纯逻辑，无注入/IO**）。
///
/// 与 worker 主循环（sleep/注入/channel）分离，便于单元测试（不依赖
/// ControlledApp / 真实时间）。「循环展开 + 按时间序调度」的核心算法在这：
/// - 一轮计划 = [`expand`]（rec_core）：Loop/ScaleGap 编辑标记展开 + ScaleGap
///   间隔调整 + Motion interp 插值，输出 t_ms 相对轮起点；
/// - 轮次 = BatchPlan.loop：有限次数按 round 计数；无限（None）永不 finished
///   （靠 stop 标志退出）；
/// - 目标时间 = start + (round * round_span + t_ms) * pacing（绝对基准，
///   漂移不累积；pacing 语义同 Recording.pacing）。
#[derive(Debug)]
pub struct PlayScheduler {
    /// 循环次数（None = 无限循环）。
    loop_count: Option<usize>,
    /// 一轮播放计划（expand 输出：事件 + t_ms 相对轮起点）。
    round_plan: Vec<PlannedEvent>,
    /// 一轮时间跨度（最后一个事件的 t_ms；空计划 0.0）。
    round_span_ms: f64,
    /// 当前轮次（0 起）。
    round: u64,
    /// 轮内当前事件下标。
    idx: usize,
}

impl PlayScheduler {
    /// 建调度器（**循环展开在这做**：子线程调用，不阻塞控制平面/主线程）。
    pub fn new(plan: &BatchPlan) -> Self {
        let round_plan = expand(&plan.events);
        let round_span_ms = round_plan.last().map(|p| p.t_ms).unwrap_or(0.0).max(0.0);
        Self {
            loop_count: plan.r#loop.get(),
            round_plan,
            round_span_ms,
            round: 0,
            idx: 0,
        }
    }

    /// 计划是否为空（无可注入事件：job 应立即结束，防无限循环空转）。
    pub fn is_empty(&self) -> bool {
        self.round_plan.is_empty()
    }

    /// job 是否已结束（有限循环次数跑完）。无限循环永不结束（stop 退出）。
    pub fn finished(&self) -> bool {
        match self.loop_count {
            Some(total) => self.round as usize >= total,
            None => false,
        }
    }

    /// 当前要注入的事件（None = 已结束或空计划）。
    pub fn current(&self) -> Option<&PlannedEvent> {
        if self.finished() || self.is_empty() {
            return None;
        }
        self.round_plan.get(self.idx)
    }

    /// 当前事件的目标时刻（绝对）：start + (round * round_span + t_ms) * pacing。
    ///
    /// pacing 为间隔倍率（>1 放慢，<1 加速，0 全速）；clamp 到 [0, 1000] 防
    /// 畸形值（inf / 超大数）导致 Duration::from_secs_f64 溢出 panic——1000 倍
    /// 放慢已是极端，再大无意义。JSON 数字不可能是 NaN（serde_json 拒绝）。
    pub fn target_time(&self, start: Instant, pacing: f32) -> Instant {
        let t_ms = self.current().map(|p| p.t_ms).unwrap_or(0.0);
        let offset_ms = self.round as f64 * self.round_span_ms + t_ms;
        let scaled_ms = offset_ms * pacing.clamp(0.0, 1000.0) as f64;
        start + Duration::from_secs_f64(scaled_ms / 1000.0)
    }

    /// 推进到下一事件（轮末回卷：idx 归 0，round += 1）。
    pub fn advance(&mut self) {
        self.idx += 1;
        if self.idx >= self.round_plan.len() {
            self.idx = 0;
            self.round += 1;
        }
    }
}

// ---------------------------------------------------------------- worker 线程

/// 当前回放 job 状态（worker 内部）。
struct ActivePlay {
    /// 调度状态机（循环展开 + 轮次 + 时间计算）。
    sched: PlayScheduler,
    /// job 启动时刻（绝对调度基准）。
    start: Instant,
    /// 回放速度倍率（间隔缩放）。
    pacing: f32,
    /// 回放光标（Button 无坐标字段，用最近 Motion 坐标，同 rec_core 回放语义）。
    cursor: (f64, f64),
}

/// spawn 指令处理子线程（automate-play）：批量指令回放 + 录制保存。
///
/// 返回发送端句柄（控制平面用）；play_stop 为全局回放停止标志（stop 命令置位，
/// 无限循环保护——调用方与 worker 共享同一 Arc）。
pub fn spawn_batch_worker(app: ControlledApp, play_stop: Arc<AtomicBool>) -> BatchWorkerHandle {
    let (tx, rx) = mpsc::channel();
    let handle = BatchWorkerHandle {
        tx: tx.clone(),
        play_stop: play_stop.clone(),
    };
    std::thread::Builder::new()
        .name("automate-play".into())
        .spawn(move || {
            info!("batch worker started");
            worker_main(rx, app, play_stop);
            info!("batch worker exited");
        })
        .expect("could not start batch worker thread");
    handle
}

/// worker 主循环：job 调度 + Play job 逐步执行。
///
/// 状态：`active`（当前回放 job，None = 空闲）+ `pending`（sleep/处理期间
/// try_recv 认领的新 job，下轮处理）。
fn worker_main(rx: Receiver<WorkerJob>, app: ControlledApp, play_stop: Arc<AtomicBool>) {
    let mut active: Option<ActivePlay> = None;
    let mut pending: Option<WorkerJob> = None;

    loop {
        // ① 处理 pending job（Play sleep/事件处理期间认领的新 job）。
        if let Some(job) = pending.take() {
            match job {
                WorkerJob::Save { events, path, reply } => {
                    handle_save(events, path, reply);
                    // Save 不打断回放：当前 Play job 保留，继续调度。
                }
                WorkerJob::Play(plan) => {
                    // 新回放抢占旧 job：先恢复 input gate（旧 job 清理），再开新 job。
                    if active.take().is_some() {
                        app.set_input_gate(true);
                    }
                    active = Some(start_play(&app, plan));
                }
            }
            continue;
        }

        // ② 无当前 job：阻塞等新 job（空闲态）。
        if active.is_none() {
            match rx.recv() {
                Ok(WorkerJob::Save { events, path, reply }) => {
                    handle_save(events, path, reply);
                    continue;
                }
                Ok(WorkerJob::Play(plan)) => {
                    active = Some(start_play(&app, plan));
                    continue;
                }
                // channel 关闭（进程退出阶段：所有句柄 drop）：worker 退出。
                // 注：此时若还有 active job，input gate 不再恢复——进程退出期
                // app 连接已死，gate 状态无意义。
                Err(RecvError) => break,
            }
        }

        // ③ 有当前回放 job：非阻塞检查新 job（不阻塞回放调度）。
        match rx.try_recv() {
            Ok(job) => {
                pending = Some(job);
                continue;
            }
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }

        // ④ 全局 stop 标志（无限循环保护：stop 命令；事件之间检查）。
        if play_stop.load(Ordering::SeqCst) {
            info!("batch play stopped by stop flag");
            app.set_input_gate(true);
            active = None;
            continue;
        }

        // ⑤ 当前回放 job：算目标时刻 -> sleep（分片可中断）-> 注入 -> 推进。
        let target = {
            let act = active.as_ref().unwrap();
            match act.sched.current() {
                // 已结束（有限循环跑完）或空计划：job 结束，恢复 input gate。
                None => {
                    app.set_input_gate(true);
                    active = None;
                    continue;
                }
                Some(_) => act.sched.target_time(act.start, act.pacing),
            }
        };
        let now = Instant::now();
        if target > now {
            // sleep 到到期时刻（分片 50ms：stop 标志 / 新 job 都能快速响应）。
            match sleep_interruptible(target - now, &play_stop, &rx) {
                SleepWake::Done => {}
                SleepWake::Stopped => {
                    app.set_input_gate(true);
                    active = None;
                    continue;
                }
                SleepWake::Job(job) => {
                    pending = Some(job);
                    continue;
                }
            }
        }
        // 注入当前事件（模拟命令 -> 主线程：conn.inject_* 入队 Action）。
        let act = active.as_mut().unwrap();
        let ev = act.sched.round_plan[act.sched.idx].event.clone();
        if let Err(e) = inject_event(&app, &ev, &mut act.cursor) {
            // 注入失败（app 连接断开等）：job 结束（死连接注入不会恢复）。
            warn!("batch play inject failed, stop job: {e}");
            app.set_input_gate(true);
            active = None;
            continue;
        }
        act.sched.advance();
    }
}

/// 启动回放 job：关 input gate（回放期间过滤真实输入，DESIGN.md 7.5）+ 建调度器
/// （**循环展开在这做**：子线程内，不阻塞控制平面/主线程）。
fn start_play(app: &ControlledApp, plan: BatchPlan) -> ActivePlay {
    app.set_input_gate(false);
    let pacing = plan.pacing;
    let loop_desc = match plan.r#loop.get() {
        Some(k) => format!("{k}x"),
        None => "infinite".to_string(),
    };
    info!(
        "batch play start: {} events, loop={loop_desc}, pacing={pacing}",
        plan.events.len()
    );
    ActivePlay {
        sched: PlayScheduler::new(&plan),
        start: Instant::now(),
        pacing,
        cursor: (0.0, 0.0),
    }
}

/// 处理录制保存 job（worker 内）：json 序列化 + 落盘 + reply 回结果。
fn handle_save(events: Vec<RecordEvent>, path: PathBuf, reply: Sender<std::io::Result<()>>) {
    let result = save_recording(&path, &events);
    match &result {
        Ok(()) => info!("recording saved (batch worker): {}", path.display()),
        Err(e) => warn!("recording save failed (batch worker): {e}"),
    }
    // reply 失败（控制平面已断开）忽略：保存本身已完成。
    let _ = reply.send(result);
}

/// sleep 中断结果。
enum SleepWake {
    /// 睡满总时长。
    Done,
    /// 全局 stop 标志置位（无限循环保护退出）。
    Stopped,
    /// 新 job 到达（让位主循环处理；当前回放 job 保留）。
    Job(WorkerJob),
}

/// 分片 sleep：50ms 分片，每片检查全局 stop 标志 + 新 job（try_recv）。
///
/// 目的：无限循环回放期间 `stop` / 新 `play` / `rec stop` 保存 job 都能在
/// 50ms 内响应，不用等当前事件的长 sleep 睡完（子线程独立性的退出机制）。
fn sleep_interruptible(total: Duration, play_stop: &AtomicBool, rx: &Receiver<WorkerJob>) -> SleepWake {
    const FRAGMENT: Duration = Duration::from_millis(50);
    let deadline = Instant::now() + total;
    loop {
        if play_stop.load(Ordering::SeqCst) {
            return SleepWake::Stopped;
        }
        if let Ok(job) = rx.try_recv() {
            return SleepWake::Job(job);
        }
        let now = Instant::now();
        if now >= deadline {
            return SleepWake::Done;
        }
        std::thread::sleep((deadline - now).min(FRAGMENT));
    }
}

/// 注入单个事件（模拟命令 -> 主线程）：conn.inject_* 入队 Action 到 conn.actions，
/// 转发线程 drain execute_step 后 send wl_pointer/wl_keyboard 给 app（DESIGN.md 4）。
///
/// 坐标 surface-local（DESIGN.md 6）；Button 无坐标字段用回放光标（最近 Motion
/// 坐标）；KeyCombo rec_core -> proxy 按位转（recording::rec_to_proxy_combo）。
fn inject_event(app: &ControlledApp, ev: &RecordEvent, cursor: &mut (f64, f64)) -> Result<(), String> {
    match ev {
        RecordEvent::Motion { x, y, .. } => {
            *cursor = (*x, *y);
            app.conn().inject_motion(*x, *y).map_err(|e| e.to_string())
        }
        RecordEvent::Button { btn, pressed, .. } => {
            app.conn()
                .inject_button(cursor.0, cursor.1, *btn, *pressed)
                .map_err(|e| e.to_string())
        }
        RecordEvent::Key { combo, pressed, .. } => {
            let proxy_combo = rec_to_proxy_combo(combo);
            app.conn().inject_key(&proxy_combo, *pressed).map_err(|e| e.to_string())
        }
        // Mark/Loop/ScaleGap 不注入（expand 已消费 Loop/ScaleGap；Mark 是编辑标记）。
        RecordEvent::Mark { .. } | RecordEvent::Loop { .. } | RecordEvent::ScaleGap { .. } => Ok(()),
    }
}

// ---------------------------------------------------------------- 单元测试（调度状态机 + 句柄 channel）

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{LoopCount, RECORDING_VERSION};

    /// 最小事件样本。
    fn motion(ts: u64) -> RecordEvent {
        RecordEvent::Motion { x: 1.0, y: 2.0, ts_ms: ts, interp: false }
    }
    fn button(ts: u64) -> RecordEvent {
        RecordEvent::Button { btn: 0x110, pressed: true, ts_ms: ts }
    }
    /// 构造 BatchPlan（n = 0 即无限循环）。
    fn plan(events: Vec<RecordEvent>, n: usize) -> BatchPlan {
        BatchPlan {
            version: RECORDING_VERSION,
            r#loop: LoopCount::from_u64(n as u64),
            events,
            pacing: 1.0,
        }
    }

    /// 有限循环（loop=2）：事件序列 = 2 轮 × 3 事件；目标时间含轮偏移
    /// （round_span = 200ms：round1 偏移 200ms），时间单调。
    #[test]
    fn scheduler_finite_loop_schedule() {
        let p = plan(vec![motion(0), button(100), motion(200)], 2);
        let mut s = PlayScheduler::new(&p);
        assert!(!s.is_empty());
        assert!(!s.finished());
        let start = Instant::now();
        let mut targets = Vec::new();
        while !s.finished() {
            targets.push(s.target_time(start, 1.0));
            s.advance();
        }
        assert_eq!(targets.len(), 6);
        let ms = |t: Instant| t.duration_since(start).as_millis();
        // round0：0/100/200ms；round1：+200ms 偏移 = 200/300/400ms。
        assert_eq!(
            targets.iter().map(|t| ms(*t)).collect::<Vec<_>>(),
            vec![0, 100, 200, 200, 300, 400]
        );
    }

    /// 无限循环（loop=0）：永不 finished（靠 stop 退出）；轮偏移线性增长。
    #[test]
    fn scheduler_infinite_loop_never_finishes() {
        let p = plan(vec![motion(0), button(100)], 0);
        let mut s = PlayScheduler::new(&p);
        assert!(s.current().is_some());
        // 推进 200 步（每轮 2 事件 = 100 轮），仍不结束。
        for _ in 0..200 {
            s.advance();
        }
        assert!(!s.finished());
        // round=100，轮偏移 = 100 * span(100ms) = 10000ms（round_span 取最后事件 t_ms）。
        let start = Instant::now();
        assert_eq!(
            s.target_time(start, 1.0).duration_since(start),
            Duration::from_millis(10_000)
        );
    }

    /// 空计划（events 空）：is_empty + current None（job 立即结束，防空转）。
    #[test]
    fn scheduler_empty_plan() {
        let p = plan(vec![], 0);
        let s = PlayScheduler::new(&p);
        assert!(s.is_empty());
        assert!(s.current().is_none());
        // 无限循环 + 空计划也 current None（worker 据此立即结束 job）。
    }

    /// pacing 缩放：目标时间 = 轮内偏移 × pacing（2.0 = 间隔翻倍放慢）。
    #[test]
    fn scheduler_pacing_scale() {
        let mut p = plan(vec![motion(0), button(100)], 1);
        p.pacing = 2.0;
        let mut s = PlayScheduler::new(&p);
        s.advance(); // 到 button@100
        let start = Instant::now();
        // 偏移 100ms × pacing 2.0 = 200ms。
        assert_eq!(
            s.target_time(start, p.pacing).duration_since(start),
            Duration::from_millis(200)
        );
        // pacing=0 全速：偏移 × 0 = 0（target = start）。
        assert_eq!(s.target_time(start, 0.0), start);
    }

    /// Loop 编辑标记展开（expand 集成）：[Motion@0, Button@100, Loop{2}] ->
    /// 段重复 2 次（k=0 原段 + k=1 偏移段）= 4 事件，轮跨度 200ms。
    #[test]
    fn scheduler_loop_marker_expanded() {
        let events = vec![
            motion(0),
            button(100),
            RecordEvent::Loop { count: 2 },
        ];
        let s = PlayScheduler::new(&plan(events, 1));
        assert_eq!(s.round_plan.len(), 4);
        assert!((s.round_span_ms - 200.0).abs() < f64::EPSILON);
        // 展开后时间序列：0/100/100/200（重复段 ts 加偏移保证单调）。
        let ts: Vec<f64> = s.round_plan.iter().map(|p| p.t_ms).collect();
        assert_eq!(ts, vec![0.0, 100.0, 100.0, 200.0]);
    }

    /// 句柄 channel 关闭（worker 已死/进程退出期）：submit 报 NotConnected 错误。
    #[test]
    fn handle_channel_closed_errors() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let handle = BatchWorkerHandle { tx, play_stop: Arc::new(AtomicBool::new(false)) };
        assert!(handle.submit_play(plan(vec![motion(0)], 1)).is_err());
        assert!(handle.submit_save(vec![], PathBuf::from("/tmp/never.json")).is_err());
    }

    /// request_stop 置位全局标志；submit_play 清标志（新回放不受旧 stop 影响）。
    #[test]
    fn request_stop_and_submit_resets_flag() {
        let (tx, _rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = BatchWorkerHandle { tx, play_stop: stop.clone() };
        handle.request_stop();
        assert!(stop.load(Ordering::SeqCst));
        handle.submit_play(plan(vec![motion(0)], 1)).unwrap();
        assert!(!stop.load(Ordering::SeqCst));
    }
}
