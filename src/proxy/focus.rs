// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! focus.rs —— 聚焦事件识别 + 状态跟踪 + 过滤/rec 命令钩子（rec 架构重构阶段 1/3）。
//!
//! 主人指令 2026-12-11（rec 架构重构）：automate 开指令处理子线程（兼管端口），
//! 主线程（每条 AppConn 的转发线程）负责转发 + 过滤。其中聚焦相关需求：
//! - **unfocus 过滤**：过滤 wl_pointer.leave / wl_keyboard.leave + KWin 窗口
//!   失活事件（阶段 3 实现过滤逻辑）；
//! - **focus/unfocus 生成 rec 命令**：rec 子线程响应，但不放入录制 json
//!   （阶段 3 实现）；
//! - **focus 默认不过滤、unfocus 默认过滤**，可配置（阶段 3 实现）。
//!
//! # 阶段 3 扩展（本模块新增，主人指令 2026-12-11）
//!
//! - [`FocusFilterPolicy`]：过滤策略枚举（default/none/all/focus/unfocus 五种
//!   预设 + 命令解析）；
//! - [`PolicyFocusFilter`]：[`FocusFilter`] trait 的默认实现（原子读写策略，
//!   跨线程安全：转发线程读判断、控制平面命令线程写修改）；
//! - [`FocusCommand`]：聚焦 rec 命令（focus/unfocus 识别后生成，交 rec 子线程
//!   响应；**不放入录制 json**）；
//! - 默认策略语义：`unfocus`（pointer.leave/keyboard.leave）**默认过滤**、
//!   `focus`（pointer.enter/keyboard.enter）**默认不过滤**（主人需求）。
//!
//! # 阶段 1 边界（本模块）
//!
//! 只做「识别 + 跟踪 + 接口设计」，**不实现过滤逻辑本身**：
//! - 识别：`classify_event` 按 iface.name + opcode 区分 enter/leave 事件；
//! - 跟踪：`FocusState` 承接真实输入 enter/leave 对 pointer/keyboard/focused
//!   surface 的状态更新（旧 conn.rs 三字段合并为状态结构）；
//! - 接口：`FocusFilter`（过滤钩子）+ `FocusRecorder`（rec 命令钩子）trait
//!   定义，阶段 3 接线实现。
//!
//! # KWin 窗口失活检测（评估结论见 /me/test/phase1-kwin-unfocus-eval.md）
//!
//! KWin（compositor）对 client 的窗口激活/失活信号就是标准 wayland 事件：
//! 窗口激活 → `wl_keyboard.enter`（实测日志 wl_debug_direct.log：
//! `wl_keyboard#16.enter(421458, wl_surface#7, ...)`）；窗口失活 →
//! `wl_keyboard.leave`（实测 `wl_keyboard#16.leave(421468, wl_surface#7)`）。
//! 指针进入/离开窗口另有 `wl_pointer.enter/leave`。因此阶段 1-3 的聚焦事件
//! 识别以 wl_pointer/wl_keyboard 的 enter/leave 为主（标准协议、零私有依赖）；
//! KWin 私有协议（org_kde_plasma_window_management 等）作为远期增强候选。
//!
//! # 复用边界
//!
//! 本模块只依赖 wire.rs 的 Argument 类型（同 crate proxy 模块内），不引用
//! automate 集成层类型（proxy 模块可整体提取为独立 crate）。

use std::sync::atomic::{AtomicBool, Ordering};

use super::object::NULL_ID;
use super::wire::Argument;

/// wayland 标准协议接口名（classify_event 聚焦识别用）。
const IFACE_WL_POINTER: &str = "wl_pointer";
const IFACE_WL_KEYBOARD: &str = "wl_keyboard";

// ------------------------------------------------------------------
// 聚焦事件标识（阶段 1：识别结果）
// ------------------------------------------------------------------

/// 聚焦事件类型（wire 识别结果标识）。
///
/// opcode 来源（wayland.xml 标准，宿主机 /usr/share/wayland/wayland.xml）：
/// - wl_pointer：enter=0 / leave=1 / motion=2 / button=3 / ...
/// - wl_keyboard：keymap=0 / enter=1 / leave=2 / key=3 / ...
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusEventKind {
    /// wl_pointer.enter（opcode 0）：指针进入 surface。
    PointerEnter,
    /// wl_pointer.leave（opcode 1）：指针离开 surface。
    PointerLeave,
    /// wl_keyboard.enter（opcode 1）：键盘进入 surface（窗口激活的主要信号）。
    KeyboardEnter,
    /// wl_keyboard.leave（opcode 2）：键盘离开 surface（窗口失活的主要信号）。
    KeyboardLeave,
}

impl FocusEventKind {
    /// 是否 focus 类事件（enter：进入/激活）。
    ///
    /// 阶段 3 过滤逻辑使用（FocusFilter 默认语义：unfocus 默认过滤、focus
    /// 默认不过滤）；阶段 1 只定义接口，接线前允许 dead_code。
    pub fn is_focus(self) -> bool {
        matches!(self, Self::PointerEnter | Self::KeyboardEnter)
    }

    /// 是否 unfocus 类事件（leave：离开/失活）。
    ///
    /// 阶段 3 过滤默认语义：unfocus 默认过滤、focus 默认不过滤。
    /// 接线前允许 dead_code（同 is_focus）。
    pub fn is_unfocus(self) -> bool {
        !self.is_focus()
    }
}

/// 聚焦事件（识别结果 + 关联 surface）。
///
/// `surface` 是 **app 面（server）surface id**（转发线程已 to_server 映射），
/// NULL_ID（0）表示事件无有效 surface（如指针事件 surface 参数为 null 的
/// 异常场景——标准协议不会出现，防御性处理）。阶段 3 的过滤 / rec 命令
/// 生成都需要 surface 信息（rec 命令语义：把窗口聚焦状态切到 surface X）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusEvent {
    /// 事件类型（focus/unfocus 标识）。
    pub kind: FocusEventKind,
    /// 关联的 app 面 surface id（NULL_ID = 无有效 surface）。
    pub surface: u32,
}

impl FocusEvent {
    /// 构造聚焦事件。
    pub fn new(kind: FocusEventKind, surface: u32) -> Self {
        Self { kind, surface }
    }

    /// 是否携带有效 surface（阶段 3 过滤/rec 命令可按需判断）。
    /// 接线前允许 dead_code（阶段 3 使用）。
    #[allow(dead_code)]
    pub fn has_surface(&self) -> bool {
        self.surface != NULL_ID
    }

    /// 事件类型标签（debug 日志用，如 "pointer.enter"）。
    pub(crate) fn kind_label(&self) -> &'static str {
        match self.kind {
            FocusEventKind::PointerEnter => "pointer.enter",
            FocusEventKind::PointerLeave => "pointer.leave",
            FocusEventKind::KeyboardEnter => "keyboard.enter",
            FocusEventKind::KeyboardLeave => "keyboard.leave",
        }
    }
}

// ------------------------------------------------------------------
// 事件识别（iface.name + opcode → FocusEventKind）
// ------------------------------------------------------------------

/// 按接口名 + opcode 识别聚焦事件（阶段 1 识别入口，forward_kwin_event 调用）。
///
/// 判断方式：iface.name + opcode 硬匹配（不用 interface.rs 的 event_def 查
/// event name——查表依赖 build.rs 生成表含 wl_pointer/wl_keyboard 完整事件，
/// 虽然实际含，但硬匹配语义最直接、零查找开销，且这两个接口的事件表在
/// wayland.xml 里是稳定标准，opcode 不会漂移）。
///
/// 返回 None = 非聚焦事件（motion/button/key/frame 等照常转发，不跟踪）。
pub fn classify_event(iface_name: &str, opcode: u16) -> Option<FocusEventKind> {
    match (iface_name, opcode) {
        // wl_pointer：enter=0 / leave=1。
        (IFACE_WL_POINTER, 0) => Some(FocusEventKind::PointerEnter),
        (IFACE_WL_POINTER, 1) => Some(FocusEventKind::PointerLeave),
        // wl_keyboard：enter=1 / leave=2。
        (IFACE_WL_KEYBOARD, 1) => Some(FocusEventKind::KeyboardEnter),
        (IFACE_WL_KEYBOARD, 2) => Some(FocusEventKind::KeyboardLeave),
        _ => None,
    }
}

/// 从事件消息 args 提取聚焦事件的 surface 参数。
///
/// wl_pointer.enter/leave 与 wl_keyboard.enter/leave 的 args 布局：
/// - enter：args[0] = serial（Uint），args[1] = surface（Object），
///   args[2..] = 坐标（enter 才有 Fixed / keys 数组）；
/// - leave：args[0] = serial（Uint），args[1] = surface（Object）。
/// 即 surface 恒为 args[1]（Object 类型）。非 Object / NULL_ID 返回 None。
pub fn surface_from_args(args: &[Argument]) -> Option<u32> {
    match args.get(1) {
        Some(Argument::Object(id)) if *id != NULL_ID => Some(*id),
        _ => None,
    }
}

// ------------------------------------------------------------------
// 聚焦状态跟踪（阶段 1：真实输入 enter/leave 更新）
// ------------------------------------------------------------------

/// 聚焦状态跟踪（pointer/keyboard 聚焦 + 综合聚焦 surface）。
///
/// 语义（沿用旧 conn.rs 三字段，合并为状态结构；赋值方 = 真实输入
/// forward_kwin_event 的聚焦识别（本阶段新增）+ 注入合成事件 input.rs）：
/// - `pointer_focus`：指针当前聚焦的 app 面 surface id（input.rs 注入路由：
///   ensure_pointer_focus 合成 enter/leave 时更新）；
/// - `keyboard_focus`：键盘当前路由的 app 面 surface id（input.rs 注入路由：
///   ensure_keyboard_focus 合成 enter/leave 时更新）；
/// - `focused_surface`：综合聚焦 surface（pointer/keyboard 合并语义：谁后
///   enter 谁综合聚焦；input.rs target_surface 注入选 surface +
///   AppConn::focused_surface() 对外返回稳定 id）。
///
/// 真实输入的 enter/leave 更新规则（阶段 1 新增，本结构 apply）：
/// - pointer.enter(surface) → pointer_focus = surface，focused_surface = surface
///   （指针聚焦 = 窗口被聚焦的强信号）；
/// - pointer.leave(surface) → pointer_focus 匹配则清空，focused_surface 回退
///   keyboard_focus（键盘还在聚焦则综合聚焦 = 键盘，否则清空）；
/// - keyboard.enter(surface) → keyboard_focus = surface，focused_surface = surface
///   （键盘聚焦 = 窗口激活，KWin 失活检测的主要信号）；
/// - keyboard.leave(surface) → keyboard_focus 匹配则清空，focused_surface 回退
///   pointer_focus（指针还在聚焦则综合聚焦 = 指针，否则清空）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FocusState {
    /// 指针当前聚焦的 app 面 surface id。
    pub pointer_focus: Option<u32>,
    /// 键盘当前路由的 app 面 surface id。
    pub keyboard_focus: Option<u32>,
    /// 综合聚焦 surface（pointer/keyboard 合并）。
    pub focused_surface: Option<u32>,
}

impl FocusState {
    /// 应用一个聚焦事件（真实输入 enter/leave 更新跟踪状态）。
    pub fn apply(&mut self, kind: FocusEventKind, surface: u32) {
        match kind {
            FocusEventKind::PointerEnter => {
                self.pointer_focus = Some(surface);
                self.focused_surface = Some(surface);
            }
            FocusEventKind::PointerLeave => {
                if self.pointer_focus == Some(surface) {
                    self.pointer_focus = None;
                }
                // 综合聚焦回退：键盘还聚焦则综合聚焦 = 键盘，否则清空。
                self.focused_surface = self.keyboard_focus.or(self.pointer_focus);
            }
            FocusEventKind::KeyboardEnter => {
                self.keyboard_focus = Some(surface);
                self.focused_surface = Some(surface);
            }
            FocusEventKind::KeyboardLeave => {
                if self.keyboard_focus == Some(surface) {
                    self.keyboard_focus = None;
                }
                // 综合聚焦回退：指针还聚焦则综合聚焦 = 指针，否则清空。
                self.focused_surface = self.pointer_focus.or(self.keyboard_focus);
            }
        }
    }

    /// 对象销毁清理：清掉所有指向该 surface 的聚焦状态（unlink_server 用）。
    ///
    /// 注意：conn.rs unlink_server 对 pointer/keyboard 对象另有「对象销毁时
    /// 清对应 focus」的既有语义（销毁 pointer 对象才清 pointer_focus），
    /// 本方法只兜底 focused_surface（三字段全清，重复清理无害）。
    pub fn clear_surface(&mut self, surface: u32) {
        if self.pointer_focus == Some(surface) {
            self.pointer_focus = None;
        }
        if self.keyboard_focus == Some(surface) {
            self.keyboard_focus = None;
        }
        if self.focused_surface == Some(surface) {
            self.focused_surface = None;
        }
    }
}

// ------------------------------------------------------------------
// 阶段 3 接线钩子接口（阶段 1 定义 trait；阶段 3 实现默认实现 + 接线）
// ------------------------------------------------------------------

/// 聚焦过滤钩子（阶段 3 接线：unfocus 默认过滤、focus 默认不过滤、可配置）。
///
/// 阶段 1 只定义接口（不实现逻辑）。阶段 3 在 forward_kwin_event 的聚焦
/// 识别处调用：Filter 拒绝的事件不转发给 app（阶段 1 已识别 + 跟踪，转发
/// 逻辑不变，只是多一道放行判断）。
///
/// 默认语义（阶段 3 参考实现 [`PolicyFocusFilter`]）：`kind.is_unfocus()` →
/// false（过滤）；`kind.is_focus()` → true（不过滤）。可配置覆盖（主人要求
/// 提供一条命令修改 focus/unfocus 的过滤行为）。
pub trait FocusFilter: Send + Sync {
    /// 是否放行该聚焦事件给 app（true = 转发；false = 过滤）。
    fn allow(&self, ev: &FocusEvent) -> bool;
}

/// 聚焦 rec 命令钩子（阶段 3 接线：focus/unfocus 生成 rec 命令，不放入录制 json）。
///
/// 阶段 3：聚焦识别后回调（生成 rec 命令交给 rec 子线程响应），与 TapSink
/// （录制 tap，record.rs 捕获输入事件）分离——rec 命令**不进** Recorder 的
/// events（录制 json 不记录），仅用于回放时重现窗口聚焦状态（主人需求：
/// 回放时保持游戏聚焦）。实现见 control/batch.rs 的 WorkerFocusRecorder
/// （聚焦事件 → [`FocusCommand`] → batch worker channel）。
pub trait FocusRecorder: Send + Sync {
    /// 聚焦事件回调（生成 rec 命令：[`FocusCommand`]::Focus / Unfocus）。
    fn on_focus(&self, ev: &FocusEvent);
}

// ------------------------------------------------------------------
// 阶段 3：过滤策略 + FocusFilter 默认实现
// ------------------------------------------------------------------

/// 聚焦过滤策略（可配置；控制平面 `focus filter <policy>` 命令修改）。
///
/// 主人需求：默认 `unfocus` 过滤、`focus` 不过滤，并提供一条命令修改
/// focus/unfocus 的过滤行为。策略枚举覆盖常见组合（全部预设 + 两个单边
/// 预设），命令解析用 [`FocusFilterPolicy::parse`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusFilterPolicy {
    /// 默认：focus（enter）不过滤、unfocus（leave）过滤。
    #[default]
    Default,
    /// 全不过滤（透传所有 enter/leave）。
    Pass,
    /// 全过滤（enter/leave 都过滤）。
    Block,
    /// 只过滤 focus（enter 过滤、leave 不过滤）。
    FocusOnly,
    /// 只过滤 unfocus（同 Default，显式别名）。
    UnfocusOnly,
}

impl FocusFilterPolicy {
    /// 策略名解析（控制平面 focus filter 命令；None = 未知策略名）。
    ///
    /// 支持的别名（大小写不敏感）：
    /// - `default` -> Default（默认：unfocus 过滤、focus 不过滤）；
    /// - `none` / `pass` -> Pass（全不过滤）；
    /// - `all` / `block` -> Block（全过滤）；
    /// - `focus` -> FocusOnly（只过滤 focus）；
    /// - `unfocus` -> UnfocusOnly（只过滤 unfocus，同 Default）。
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "none" | "pass" => Some(Self::Pass),
            "all" | "block" => Some(Self::Block),
            "focus" => Some(Self::FocusOnly),
            "unfocus" => Some(Self::UnfocusOnly),
            _ => None,
        }
    }

    /// 策略名（debug 日志 / focus show 状态查询用）。
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Pass => "none",
            Self::Block => "all",
            Self::FocusOnly => "focus",
            Self::UnfocusOnly => "unfocus",
        }
    }

    /// 是否过滤 focus 类事件（enter：PointerEnter / KeyboardEnter）。
    pub fn filters_focus(self) -> bool {
        matches!(self, Self::Block | Self::FocusOnly)
    }

    /// 是否过滤 unfocus 类事件（leave：PointerLeave / KeyboardLeave）。
    pub fn filters_unfocus(self) -> bool {
        matches!(self, Self::Default | Self::Block | Self::UnfocusOnly)
    }
}

/// [`FocusFilter`] trait 的默认实现：按 [`FocusFilterPolicy`] 决定放行。
///
/// 原子读写（AtomicBool）：转发线程热路径读判断（allow），控制平面命令线程
/// 写修改（set/policy），无锁跨线程安全。策略更新后 allow 立即生效（下一个
/// 聚焦事件按新策略判断）。
pub struct PolicyFocusFilter {
    /// 是否过滤 focus 类事件（AtomicBool：false = 放行）。
    filter_focus: AtomicBool,
    /// 是否过滤 unfocus 类事件（AtomicBool：false = 放行）。
    filter_unfocus: AtomicBool,
}

impl PolicyFocusFilter {
    /// 按策略构造（策略预设见 [`FocusFilterPolicy`]）。
    pub fn new(policy: FocusFilterPolicy) -> Self {
        Self {
            filter_focus: AtomicBool::new(policy.filters_focus()),
            filter_unfocus: AtomicBool::new(policy.filters_unfocus()),
        }
    }

    /// 更新策略（原子写；控制平面 focus filter 命令调用）。
    pub fn set(&self, policy: FocusFilterPolicy) {
        self.filter_focus.store(policy.filters_focus(), Ordering::Relaxed);
        self.filter_unfocus.store(policy.filters_unfocus(), Ordering::Relaxed);
    }

    /// 当前策略（原子读；状态查询/日志用。两次 load 之间若有并发 set 可能
    /// 读到混合值——策略修改是低频命令操作，可接受）。
    pub fn policy(&self) -> FocusFilterPolicy {
        let f = self.filter_focus.load(Ordering::Relaxed);
        let u = self.filter_unfocus.load(Ordering::Relaxed);
        match (f, u) {
            (false, false) => FocusFilterPolicy::Pass,
            (true, true) => FocusFilterPolicy::Block,
            (true, false) => FocusFilterPolicy::FocusOnly,
            (false, true) => FocusFilterPolicy::Default, // 同 UnfocusOnly
        }
    }
}

impl Default for PolicyFocusFilter {
    /// 默认策略：unfocus 过滤、focus 不过滤（主人需求）。
    fn default() -> Self {
        Self::new(FocusFilterPolicy::Default)
    }
}

impl FocusFilter for PolicyFocusFilter {
    fn allow(&self, ev: &FocusEvent) -> bool {
        if ev.kind.is_unfocus() {
            // unfocus（leave）：策略决定过滤与否。
            !self.filter_unfocus.load(Ordering::Relaxed)
        } else {
            // focus（enter）：策略决定过滤与否。
            !self.filter_focus.load(Ordering::Relaxed)
        }
    }
}

// ------------------------------------------------------------------
// 阶段 3：聚焦 rec 命令（focus/unfocus 识别后生成，交 rec 子线程响应）
// ------------------------------------------------------------------

/// 聚焦 rec 命令（阶段 3：focus/unfocus 识别生成；rec 子线程响应，
/// **不放入录制 json**——录制 json 只记录输入事件，聚焦命令仅用于回放时
/// 重现/保持窗口聚焦状态，见 control/batch.rs 的 worker 响应逻辑）。
///
/// `surface` = app 面（server）surface id（track_focus_event 的 to_server
/// 映射结果；rec 子线程响应用它合成 enter/leave 注入，或记录目标聚焦
/// surface 供回放期间恢复聚焦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusCommand {
    /// 聚焦/激活窗口（enter：窗口获得键盘/指针聚焦）。
    Focus { surface: u32 },
    /// 失活/取消聚焦（leave：窗口失去聚焦）。
    Unfocus { surface: u32 },
}

impl FocusCommand {
    /// 从聚焦事件生成 rec 命令（FocusRecorder 回调路径）。
    ///
    /// focus（enter）→ [`FocusCommand::Focus`]；unfocus（leave）→
    /// [`FocusCommand::Unfocus`]。
    pub fn from_focus_event(ev: &FocusEvent) -> Self {
        if ev.kind.is_focus() {
            Self::Focus { surface: ev.surface }
        } else {
            Self::Unfocus { surface: ev.surface }
        }
    }

    /// 是否聚焦类命令（Focus）。
    pub fn is_focus(self) -> bool {
        matches!(self, Self::Focus { .. })
    }

    /// 目标 surface（Focus / Unfocus 都携带）。
    pub fn surface(self) -> u32 {
        match self {
            Self::Focus { surface } | Self::Unfocus { surface } => surface,
        }
    }
}

// ------------------------------------------------------------------
// 单元测试
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 聚焦事件识别（opcode 区分）：wl_pointer enter/leave、wl_keyboard
    /// enter/leave 命中，其他 opcode / 其他接口不命中。
    #[test]
    fn classify_event_recognizes_enter_leave() {
        // wl_pointer：enter=0 / leave=1（motion=2/button=3 等不命中）。
        assert_eq!(classify_event("wl_pointer", 0), Some(FocusEventKind::PointerEnter));
        assert_eq!(classify_event("wl_pointer", 1), Some(FocusEventKind::PointerLeave));
        assert_eq!(classify_event("wl_pointer", 2), None); // motion
        assert_eq!(classify_event("wl_pointer", 3), None); // button
        assert_eq!(classify_event("wl_pointer", 5), None); // frame
        // wl_keyboard：enter=1 / leave=2（keymap=0/key=3 等不命中）。
        assert_eq!(classify_event("wl_keyboard", 1), Some(FocusEventKind::KeyboardEnter));
        assert_eq!(classify_event("wl_keyboard", 2), Some(FocusEventKind::KeyboardLeave));
        assert_eq!(classify_event("wl_keyboard", 0), None); // keymap
        assert_eq!(classify_event("wl_keyboard", 3), None); // key
        assert_eq!(classify_event("wl_keyboard", 4), None); // modifiers
        // 其他接口不命中（含 wl_surface / xdg_toplevel 等）。
        assert_eq!(classify_event("wl_surface", 0), None);
        assert_eq!(classify_event("xdg_toplevel", 0), None);
        assert_eq!(classify_event("wl_display", 0), None);
    }

    /// focus/unfocus 标识：enter = focus，leave = unfocus。
    #[test]
    fn focus_unfocus_classification() {
        assert!(FocusEventKind::PointerEnter.is_focus());
        assert!(FocusEventKind::KeyboardEnter.is_focus());
        assert!(!FocusEventKind::PointerLeave.is_focus());
        assert!(!FocusEventKind::KeyboardLeave.is_focus());
        assert!(FocusEventKind::PointerLeave.is_unfocus());
        assert!(FocusEventKind::KeyboardLeave.is_unfocus());
        assert!(!FocusEventKind::KeyboardEnter.is_unfocus());
    }

    /// surface 提取：args[1] 为 Object 时取出，NULL_ID / 非 Object / 缺参返回 None。
    #[test]
    fn surface_extraction_from_args() {
        // enter：serial, surface, x, y（surface 恒为 args[1]）。
        let enter = vec![Argument::Uint(1), Argument::Object(42), Argument::Fixed(0), Argument::Fixed(0)];
        assert_eq!(surface_from_args(&enter), Some(42));
        // leave：serial, surface。
        let leave = vec![Argument::Uint(1), Argument::Object(42)];
        assert_eq!(surface_from_args(&leave), Some(42));
        // NULL_ID surface（异常防御）→ None。
        let null_surface = vec![Argument::Uint(1), Argument::Object(0)];
        assert_eq!(surface_from_args(&null_surface), None);
        // 非 Object 参数 → None。
        let bad = vec![Argument::Uint(1), Argument::Uint(7)];
        assert_eq!(surface_from_args(&bad), None);
        // 缺 args[1] → None。
        assert_eq!(surface_from_args(&[Argument::Uint(1)]), None);
        assert_eq!(surface_from_args(&[]), None);
    }

    /// FocusEvent 基本属性。
    #[test]
    fn focus_event_properties() {
        let ev = FocusEvent::new(FocusEventKind::KeyboardLeave, 42);
        assert!(ev.has_surface());
        assert!(!ev.kind.is_focus());
        assert!(ev.kind.is_unfocus());
        let ev2 = FocusEvent::new(FocusEventKind::PointerEnter, NULL_ID);
        assert!(!ev2.has_surface());
        assert!(ev2.kind.is_focus());
    }

    /// pointer.enter → pointer_focus + focused_surface 更新。
    #[test]
    fn pointer_enter_updates_focus() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::PointerEnter, 100);
        assert_eq!(st.pointer_focus, Some(100));
        assert_eq!(st.focused_surface, Some(100));
        assert_eq!(st.keyboard_focus, None);
    }

    /// keyboard.enter → keyboard_focus + focused_surface 更新。
    #[test]
    fn keyboard_enter_updates_focus() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::KeyboardEnter, 200);
        assert_eq!(st.keyboard_focus, Some(200));
        assert_eq!(st.focused_surface, Some(200));
        assert_eq!(st.pointer_focus, None);
    }

    /// pointer.leave（匹配 surface）→ pointer_focus 清空；键盘未聚焦时综合聚焦清空。
    #[test]
    fn pointer_leave_clears_focus() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::PointerEnter, 100);
        st.apply(FocusEventKind::PointerLeave, 100);
        assert_eq!(st.pointer_focus, None);
        assert_eq!(st.focused_surface, None);
    }

    /// keyboard.leave（匹配 surface）→ keyboard_focus 清空；指针未聚焦时综合聚焦清空。
    #[test]
    fn keyboard_leave_clears_focus() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::KeyboardEnter, 200);
        st.apply(FocusEventKind::KeyboardLeave, 200);
        assert_eq!(st.keyboard_focus, None);
        assert_eq!(st.focused_surface, None);
    }

    /// leave 不匹配（surface 不同）→ 不清对应 focus（防御：leave 的 surface
    /// 与当前聚焦不一致时不误清）。
    #[test]
    fn leave_mismatch_keeps_focus() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::PointerEnter, 100);
        st.apply(FocusEventKind::PointerLeave, 200); // 不同 surface
        assert_eq!(st.pointer_focus, Some(100));
        assert_eq!(st.focused_surface, Some(100));
    }

    /// 综合聚焦回退：pointer.leave 后键盘还聚焦 → focused_surface = keyboard_focus。
    #[test]
    fn pointer_leave_falls_back_to_keyboard() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::KeyboardEnter, 200);
        st.apply(FocusEventKind::PointerEnter, 100); // 指针进入覆盖综合聚焦
        assert_eq!(st.focused_surface, Some(100));
        st.apply(FocusEventKind::PointerLeave, 100); // 指针离开 → 回退键盘
        assert_eq!(st.pointer_focus, None);
        assert_eq!(st.keyboard_focus, Some(200));
        assert_eq!(st.focused_surface, Some(200));
    }

    /// 综合聚焦回退：keyboard.leave 后指针还聚焦 → focused_surface = pointer_focus。
    #[test]
    fn keyboard_leave_falls_back_to_pointer() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::PointerEnter, 100);
        st.apply(FocusEventKind::KeyboardEnter, 200); // 键盘进入覆盖综合聚焦
        assert_eq!(st.focused_surface, Some(200));
        st.apply(FocusEventKind::KeyboardLeave, 200); // 键盘离开 → 回退指针
        assert_eq!(st.keyboard_focus, None);
        assert_eq!(st.pointer_focus, Some(100));
        assert_eq!(st.focused_surface, Some(100));
    }

    /// 焦点切换序列（模拟 KWin 窗口切换：先 leave 旧窗口再 enter 新窗口）。
    #[test]
    fn focus_switch_sequence() {
        let mut st = FocusState::default();
        // 窗口 A：指针 + 键盘都聚焦。
        st.apply(FocusEventKind::PointerEnter, 10);
        st.apply(FocusEventKind::KeyboardEnter, 10);
        assert_eq!(st.pointer_focus, Some(10));
        assert_eq!(st.keyboard_focus, Some(10));
        assert_eq!(st.focused_surface, Some(10));
        // 切到窗口 B：先 leave A（键盘/指针都清）再 enter B。
        st.apply(FocusEventKind::KeyboardLeave, 10);
        st.apply(FocusEventKind::PointerLeave, 10);
        assert_eq!(st.keyboard_focus, None);
        assert_eq!(st.pointer_focus, None);
        assert_eq!(st.focused_surface, None);
        st.apply(FocusEventKind::PointerEnter, 20);
        st.apply(FocusEventKind::KeyboardEnter, 20);
        assert_eq!(st.pointer_focus, Some(20));
        assert_eq!(st.keyboard_focus, Some(20));
        assert_eq!(st.focused_surface, Some(20));
    }

    /// clear_surface：对象销毁清理（unlink_server 兜底）。
    #[test]
    fn clear_surface_resets_tracking() {
        let mut st = FocusState::default();
        st.apply(FocusEventKind::PointerEnter, 10);
        st.apply(FocusEventKind::KeyboardEnter, 10);
        st.clear_surface(10);
        assert_eq!(st.pointer_focus, None);
        assert_eq!(st.keyboard_focus, None);
        assert_eq!(st.focused_surface, None);
        // 清理不相关的 surface 无影响。
        st.apply(FocusEventKind::PointerEnter, 10);
        st.clear_surface(20);
        assert_eq!(st.pointer_focus, Some(10));
        assert_eq!(st.focused_surface, Some(10));
    }

    // ------------------------------------------------------------------
    // 阶段 3：FocusFilterPolicy / PolicyFocusFilter / FocusCommand
    // ------------------------------------------------------------------

    /// 策略名解析：default/none/pass/all/block/focus/unfocus + 大小写不敏感。
    #[test]
    fn filter_policy_parse() {
        assert_eq!(FocusFilterPolicy::parse("default"), Some(FocusFilterPolicy::Default));
        assert_eq!(FocusFilterPolicy::parse("none"), Some(FocusFilterPolicy::Pass));
        assert_eq!(FocusFilterPolicy::parse("pass"), Some(FocusFilterPolicy::Pass));
        assert_eq!(FocusFilterPolicy::parse("all"), Some(FocusFilterPolicy::Block));
        assert_eq!(FocusFilterPolicy::parse("block"), Some(FocusFilterPolicy::Block));
        assert_eq!(FocusFilterPolicy::parse("focus"), Some(FocusFilterPolicy::FocusOnly));
        assert_eq!(FocusFilterPolicy::parse("unfocus"), Some(FocusFilterPolicy::UnfocusOnly));
        // 大小写不敏感。
        assert_eq!(FocusFilterPolicy::parse("ALL"), Some(FocusFilterPolicy::Block));
        assert_eq!(FocusFilterPolicy::parse("Default"), Some(FocusFilterPolicy::Default));
        // 未知策略名 -> None。
        assert_eq!(FocusFilterPolicy::parse("whatever"), None);
        assert_eq!(FocusFilterPolicy::parse(""), None);
    }

    /// 策略名回写（name() 与 parse() 一致）。
    #[test]
    fn filter_policy_name_roundtrip() {
        for policy in [
            FocusFilterPolicy::Default,
            FocusFilterPolicy::Pass,
            FocusFilterPolicy::Block,
            FocusFilterPolicy::FocusOnly,
            FocusFilterPolicy::UnfocusOnly,
        ] {
            assert_eq!(FocusFilterPolicy::parse(policy.name()), Some(policy));
        }
    }

    /// 默认策略语义（主人需求）：unfocus 过滤、focus 不过滤。
    #[test]
    fn default_policy_semantics() {
        let policy = FocusFilterPolicy::default();
        assert_eq!(policy, FocusFilterPolicy::Default);
        assert!(!policy.filters_focus()); // focus 不过滤
        assert!(policy.filters_unfocus()); // unfocus 过滤
        // 各策略的过滤位。
        assert!(FocusFilterPolicy::Pass.filters_focus() == false);
        assert!(FocusFilterPolicy::Pass.filters_unfocus() == false);
        assert!(FocusFilterPolicy::Block.filters_focus());
        assert!(FocusFilterPolicy::Block.filters_unfocus());
        assert!(FocusFilterPolicy::FocusOnly.filters_focus());
        assert!(!FocusFilterPolicy::FocusOnly.filters_unfocus());
        assert!(!FocusFilterPolicy::UnfocusOnly.filters_focus());
        assert!(FocusFilterPolicy::UnfocusOnly.filters_unfocus());
    }

    /// PolicyFocusFilter 默认实现：allow 判断（默认策略 + 配置后策略）。
    #[test]
    fn policy_focus_filter_allow() {
        let filter = PolicyFocusFilter::default();
        let enter = FocusEvent::new(FocusEventKind::PointerEnter, 10);
        let leave = FocusEvent::new(FocusEventKind::KeyboardLeave, 10);
        // 默认：focus 放行、unfocus 过滤。
        assert!(filter.allow(&enter));
        assert!(!filter.allow(&leave));
        // 配置为全不过滤（Pass）。
        filter.set(FocusFilterPolicy::Pass);
        assert!(filter.allow(&enter));
        assert!(filter.allow(&leave));
        assert_eq!(filter.policy(), FocusFilterPolicy::Pass);
        // 配置为全过滤（Block）。
        filter.set(FocusFilterPolicy::Block);
        assert!(!filter.allow(&enter));
        assert!(!filter.allow(&leave));
        assert_eq!(filter.policy(), FocusFilterPolicy::Block);
        // 只过滤 focus（FocusOnly）。
        filter.set(FocusFilterPolicy::FocusOnly);
        assert!(!filter.allow(&enter));
        assert!(filter.allow(&leave));
        // 只过滤 unfocus（UnfocusOnly = Default 语义）。
        filter.set(FocusFilterPolicy::UnfocusOnly);
        assert!(filter.allow(&enter));
        assert!(!filter.allow(&leave));
        assert_eq!(filter.policy(), FocusFilterPolicy::Default);
    }

    /// FocusCommand 生成：focus 事件 -> Focus 命令，unfocus 事件 -> Unfocus 命令。
    #[test]
    fn focus_command_from_event() {
        let enter = FocusEvent::new(FocusEventKind::PointerEnter, 10);
        let cmd = FocusCommand::from_focus_event(&enter);
        assert_eq!(cmd, FocusCommand::Focus { surface: 10 });
        assert!(cmd.is_focus());
        assert_eq!(cmd.surface(), 10);

        let leave = FocusEvent::new(FocusEventKind::KeyboardLeave, 20);
        let cmd = FocusCommand::from_focus_event(&leave);
        assert_eq!(cmd, FocusCommand::Unfocus { surface: 20 });
        assert!(!cmd.is_focus());
        assert_eq!(cmd.surface(), 20);
    }
}
