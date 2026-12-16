// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! build.rs —— 两件事：
//!
//! 1. **构建时间戳**（保留原有功能）：debug feature 开启时把 UTC 时间写进
//!    AUTOMATE_BUILD_TIME env，运行期可见（启动日志 / port 目录 info.json）。
//!    feature gate 隔离见 DESIGN.md 8.9（release 不注入）。
//!
//! 2. **wayland 接口定义表生成**（主人裁定 2026-12-11：自实现 wayland 支持，
//!    防供应链攻击 + 尽可能少第三方依赖）：从**宿主机的 wayland xml** 读取协议
//!    定义（核心 `/usr/share/wayland/wayland.xml` + 扩展
//!    `/usr/share/wayland-protocols/**/*.xml`），自写解析器提取
//!    interface / request / event / arg / enum，生成 Rust 静态接口定义表到
//!    OUT_DIR/wayland_interfaces.rs（src/proxy/interface.rs include! 它）。
//!
//!    接口升级（宿主机 wayland-protocols 包更新）后重新编译即可同步——xml 是
//!    协议事实标准、由包管理器校验，不引入 wayland-scanner / wayland-protocols
//!    crate。生成器自写（不依赖第三方 xml 解析库）。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 生成的 wayland 接口定义表文件名（src/proxy/interface.rs include! 同名文件）。
const GENERATED_INTERFACE_TABLE_FILE: &str = "wayland_interfaces.rs";
/// interface 缺省版本号（xml 未写 version 属性时采用）。
const DEFAULT_INTERFACE_VERSION: u32 = 1;
/// request/event 缺省起始版本（xml 未写 since 属性时采用）。
const DEFAULT_MEMBER_SINCE: u32 = 1;
/// 一天秒数（60 * 60 * 24，构建时间戳用）。
const SECS_PER_DAY: i64 = 86_400;
/// 一小时秒数（60 * 60，构建时间戳用）。
const SECS_PER_HOUR: i64 = 3_600;
/// 一分钟秒数（构建时间戳用）。
const SECS_PER_MINUTE: i64 = 60;

// ---------------------------------------------------------------------------
// 构建时间戳（原有功能）
// ---------------------------------------------------------------------------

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

fn emit_build_time() {
    if std::env::var_os("CARGO_FEATURE_DEBUG").is_none() {
        // debug feature 关（默认/release）：不注入 AUTOMATE_BUILD_TIME。
        return;
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before epoch")
        .as_secs() as i64;
    let days = secs.div_euclid(SECS_PER_DAY);
    let tod = secs.rem_euclid(SECS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let stamp = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        tod / SECS_PER_HOUR,
        (tod % SECS_PER_HOUR) / SECS_PER_MINUTE,
        tod % SECS_PER_MINUTE
    );
    println!("cargo:rustc-env=AUTOMATE_BUILD_TIME={stamp}");
}

// ---------------------------------------------------------------------------
// xml 解析器（自写，不依赖第三方 xml crate）
// ---------------------------------------------------------------------------

/// wayland xml 标签扫描器。wayland xml 格式规整（wayland-scanner 生成），
/// 只需识别标签 / 属性 / 文本，无需完整 xml 树。
struct Scanner<'a> {
    input: &'a str,
    pos: usize,
}

/// 一个 xml 标签（开 / 闭 / 自闭合）及其属性串。
#[derive(Debug)]
struct Tag<'a> {
    name: &'a str,
    /// 属性原文（key="value" 序列），自闭合标签属性也在其中。
    attrs: &'a str,
    self_closing: bool,
    closing: bool,
}

impl<'a> Scanner<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    /// 下一个标签；跳过空白 / 文本 / 注释 / 声明 / DOCTYPE。到文件尾返回 None。
    fn next_tag(&mut self) -> Option<Tag<'a>> {
        loop {
            // 跳到下一个 '<'
            let lt = self.input[self.pos..].find('<')? + self.pos;
            // '<' 与标签名之间的文本忽略（直接继续扫描标签）
            self.pos = lt;
            let rest = &self.input[self.pos..];

            if rest.starts_with("<!--") {
                // 注释：跳到 '-->'
                self.pos += 4;
                if let Some(end) = self.input[self.pos..].find("-->") {
                    self.pos += end + 3;
                }
                continue;
            }
            if rest.starts_with("<?") {
                // 处理声明（<?xml ... ?>）：跳到 '?>'
                self.pos += 2;
                if let Some(end) = self.input[self.pos..].find("?>") {
                    self.pos += end + 2;
                }
                continue;
            }
            if rest.starts_with("<!") {
                // DOCTYPE 等：跳到 '>'
                self.pos += 2;
                if let Some(end) = self.input[self.pos..].find('>') {
                    self.pos += end + 1;
                }
                continue;
            }

            // 真标签：<name attrs> / </name> / <name attrs/>
            let closing = rest.starts_with("</");
            let start = if closing { self.pos + 2 } else { self.pos + 1 };
            // 标签名：到空白或 '>' 或 '/'
            let mut name_end = start;
            let bytes = self.input.as_bytes();
            while name_end < bytes.len() {
                let c = bytes[name_end];
                if c == b' ' || c == b'\t' || c == b'\n' || c == b'\r' || c == b'>' || c == b'/' {
                    break;
                }
                name_end += 1;
            }
            let name = &self.input[start..name_end];
            // 属性区：到 '>' 或 '/>'
            let mut attr_end = name_end;
            let mut self_closing = false;
            while attr_end < bytes.len() {
                if bytes[attr_end] == b'>' {
                    attr_end += 1;
                    break;
                }
                if bytes[attr_end] == b'/' && attr_end + 1 < bytes.len() && bytes[attr_end + 1] == b'>'
                {
                    self_closing = true;
                    attr_end += 2;
                    break;
                }
                attr_end += 1;
            }
            let attrs = self.input[name_end..attr_end.saturating_sub(if self_closing { 2 } else { 1 })]
                .trim();
            self.pos = attr_end;
            return Some(Tag { name, attrs, self_closing, closing });
        }
    }
}

/// 从属性串提取 key="value" 或 key='value'。
///
/// key 必须是完整属性名：前面是边界（开头 / 空白 / 引号），防止子串误匹配
/// （如 `deprecated-since="3"` 会被 find("since") 命中，若不检查前边界会把
/// deprecated-since 的值当 since 返回——zxdg_output_v1.done 的 since 就曾被
/// 误解析成 3，导致版本裁剪事件表错位）。
fn attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = attrs;
    loop {
        let idx = rest.find(key)?;
        // key 前必须是边界：字符串开头 / 空白 / 引号（属性值结束）。
        let prev_ok = idx == 0
            || matches!(
                rest.as_bytes().get(idx - 1).copied(),
                Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b'"') | Some(b'\'') | Some(b'=')
            );
        if !prev_ok {
            // 这个匹配不是目标属性（key 是别的属性名的子串），继续找。
            rest = &rest[idx + key.len()..];
            if rest.is_empty() {
                return None;
            }
            continue;
        }
        // key 后必须是 =（属性值），且值带引号（或无引号到空白）。
        let after = &rest[idx + key.len()..];
        let after = after.trim_start();
        if let Some(val) = after.strip_prefix('=') {
            let val = val.trim_start();
            let mut val = val;
            let quote = val.chars().next()?;
            if quote == '"' || quote == '\'' {
                val = &val[1..];
                if let Some(end) = val.find(quote) {
                    return Some(&val[..end]);
                }
            }
            // 无引号属性值（到空白）
            let end = val.find(|c: char| c.is_whitespace()).unwrap_or(val.len());
            return Some(&val[..end]);
        }
        // 这个匹配不是目标属性（比如 key 是别的属性的子串），继续找
        rest = &rest[idx + key.len()..];
        if rest.is_empty() {
            return None;
        }
    }
}

/// 解析出的参数类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    Int,
    Uint,
    Fixed,
    Str,
    Array,
    Object,
    NewId,
    Fd,
}

impl ArgKind {
    fn from_xml(t: &str) -> Option<ArgKind> {
        Some(match t {
            "int" => ArgKind::Int,
            "uint" => ArgKind::Uint,
            "fixed" => ArgKind::Fixed,
            "string" => ArgKind::Str,
            "array" => ArgKind::Array,
            "object" => ArgKind::Object,
            "new_id" => ArgKind::NewId,
            "fd" => ArgKind::Fd,
            _ => return None,
        })
    }

    fn rust_name(self) -> &'static str {
        match self {
            ArgKind::Int => "Int",
            ArgKind::Uint => "Uint",
            ArgKind::Fixed => "Fixed",
            ArgKind::Str => "Str",
            ArgKind::Array => "Array",
            ArgKind::Object => "Object",
            ArgKind::NewId => "NewId",
            ArgKind::Fd => "Fd",
        }
    }
}

/// 解析出的一个参数。
struct ParsedArg {
    kind: ArgKind,
    /// object / new_id 的子接口名（其余为空）。
    child: String,
}

/// 解析出的一个 request 或 event。
struct ParsedMember {
    name: String,
    since: u32,
    args: Vec<ParsedArg>,
}

/// 解析出的一个 interface。
struct ParsedInterface {
    name: String,
    version: u32,
    requests: Vec<ParsedMember>,
    events: Vec<ParsedMember>,
}

/// 解析一个 xml 文档里的所有 interface。
fn parse_protocol(xml: &str, out: &mut Vec<ParsedInterface>) {
    let mut scanner = Scanner::new(xml);
    while let Some(tag) = scanner.next_tag() {
        if !tag.closing && tag.name == "interface" && !tag.self_closing {
            if let Some(iface) = parse_interface(&mut scanner, &tag) {
                out.push(iface);
            }
        }
    }
}

/// wayland.xml 1.26 的 `wl_registry.bind` 定义只列了 (name, id) 2 个 arg，
/// 但 **wire 实际格式是 4 args**（name uint / interface string / version uint /
/// new_id）：wayland-scanner 1.26 生成的 `wl_registry_bind` marshal 代码同样
/// 传 4 个 wire 参数（`name, interface->name, version, NULL`），es2gears 的
/// libwayland client 与 KWin server 实测均按 4 args 交互（WAYLAND_DEBUG +
/// 直连对照确认）。
///
/// 生成表若不修正，proxy 解析 client 的 bind 消息会按 2 args signature 错位
/// ——把 interface 字符串的长度字段当 new_id 读（实测 NewId(14) = "wl_compositor\0"
/// 的长度），bind 转发彻底错乱、client 卡死在 sync 循环。修正为 wire 实际格式。
fn fix_registry_bind_wire(interfaces: &mut [ParsedInterface]) {
    for iface in interfaces.iter_mut() {
        if iface.name != "wl_registry" {
            continue;
        }
        for req in iface.requests.iter_mut() {
            if req.name != "bind" {
                continue;
            }
            req.args = vec![
                ParsedArg { kind: ArgKind::Uint, child: String::new() },
                ParsedArg { kind: ArgKind::Str, child: String::new() },
                ParsedArg { kind: ArgKind::Uint, child: String::new() },
                ParsedArg { kind: ArgKind::NewId, child: String::new() },
            ];
        }
    }
}

/// 解析一个 <interface> 元素（scanner 当前在 interface 开始标签之后）。
fn parse_interface(scanner: &mut Scanner<'_>, open: &Tag<'_>) -> Option<ParsedInterface> {
    let name = attr(open.attrs, "name")?.to_string();
    let version = attr(open.attrs, "version").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_INTERFACE_VERSION);
    let mut requests: Vec<ParsedMember> = Vec::new();
    let mut events: Vec<ParsedMember> = Vec::new();

    loop {
        let tag = scanner.next_tag()?;
        if tag.closing && tag.name == "interface" {
            break;
        }
        if tag.closing {
            continue;
        }
        match tag.name {
            "request" | "event" => {
                let member_name = attr(tag.attrs, "name").unwrap_or("").to_string();
                let since = attr(tag.attrs, "since").and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_MEMBER_SINCE);
                let args = parse_args(scanner, tag.self_closing);
                let member = ParsedMember { name: member_name, since, args };
                if tag.name == "request" {
                    requests.push(member);
                } else {
                    events.push(member);
                }
            }
            "enum" | "description" => {
                // enum 的 entry / description 文本：跳过其内容（到对应闭合标签）。
                if !tag.self_closing {
                    skip_element(scanner, tag.name);
                }
            }
            _ => {
                if !tag.self_closing {
                    // 未知元素（如 arg 不应出现在这层）：跳过内容防止错位。
                    skip_element(scanner, tag.name);
                }
            }
        }
    }
    Some(ParsedInterface { name, version, requests, events })
}

/// 解析一个 request/event 内部的 <arg> 列表。
/// open 是该 request/event 的开始标签；self_closing 表示它无内容（无 arg）。
fn parse_args(scanner: &mut Scanner<'_>, self_closing: bool) -> Vec<ParsedArg> {
    let mut args: Vec<ParsedArg> = Vec::new();
    if self_closing {
        return args;
    }
    loop {
        let Some(tag) = scanner.next_tag() else { break };
        if tag.closing {
            // 遇到 request/event 的闭合标签，结束。
            break;
        }
        if tag.name == "arg" {
            if let Some(kind_str) = attr(tag.attrs, "type") {
                if let Some(kind) = ArgKind::from_xml(kind_str) {
                    let child = attr(tag.attrs, "interface").unwrap_or("").to_string();
                    args.push(ParsedArg { kind, child });
                }
            }
            // arg 是自闭合标签，无需处理内容。
        } else if !tag.self_closing {
            // description 等：跳过内容。
            skip_element(scanner, tag.name);
        }
    }
    args
}

/// 跳过一个元素的内容（到对应的闭合标签），处理嵌套同名标签。
fn skip_element(scanner: &mut Scanner<'_>, name: &str) {
    let mut depth = 1u32;
    while depth > 0 {
        let Some(tag) = scanner.next_tag() else { break };
        if tag.closing {
            if tag.name == name {
                depth -= 1;
            }
        } else if !tag.self_closing && tag.name == name {
            depth += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// 代码生成
// ---------------------------------------------------------------------------

/// 收集宿主机 xml 源：核心 wayland.xml + wayland-protocols 下所有 xml。
fn collect_xml_sources() -> Vec<PathBuf> {
    let mut sources: Vec<PathBuf> = Vec::new();
    let core = Path::new("/usr/share/wayland/wayland.xml");
    if core.exists() {
        sources.push(core.to_path_buf());
    }
    let proto_dir = Path::new("/usr/share/wayland-protocols");
    if proto_dir.exists() {
        collect_xml_recursive(proto_dir, &mut sources);
    }
    sources
}

fn collect_xml_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_xml_recursive(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("xml") {
            out.push(path);
        }
    }
}

/// 生成接口定义表 Rust 代码。
fn gen_code(interfaces: &[ParsedInterface]) -> String {
    let mut code = String::new();
    code.push_str("// @generated by build.rs —— 从宿主机 wayland xml 生成，勿手改。\n\n");
    code.push_str(
        "/// wire 参数类型（与 xml <arg type> 对应）。\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq)]\n\
         pub enum ArgType {\n",
    );
    for k in [
        ArgKind::Int,
        ArgKind::Uint,
        ArgKind::Fixed,
        ArgKind::Str,
        ArgKind::Array,
        ArgKind::Object,
        ArgKind::NewId,
        ArgKind::Fd,
    ] {
        match k {
            ArgKind::Object => {
                let _ = writeln!(code, "    Object(&'static str),");
            }
            ArgKind::NewId => {
                let _ = writeln!(code, "    NewId(&'static str),");
            }
            _ => {
                let _ = writeln!(code, "    {},", k.rust_name());
            }
        }
    }
    code.push_str("}\n\n");

    code.push_str(
        "/// 一个 request 或 event 的定义。\n\
         #[derive(Debug)]\n\
         pub struct MemberDef {\n\
         \x20   pub name: &'static str,\n\
         \x20   /// 声明顺序（request / event 各自从 0 计数 = wire opcode）。\n\
         \x20   pub opcode: u32,\n\
         \x20   pub since: u32,\n\
         \x20   pub args: &'static [ArgType],\n\
         }\n\n",
    );
    code.push_str(
        "/// 一个接口的定义。\n\
         #[derive(Debug)]\n\
         pub struct InterfaceDef {\n\
         \x20   pub name: &'static str,\n\
         \x20   pub version: u32,\n\
         \x20   pub requests: &'static [MemberDef],\n\
         \x20   pub events: &'static [MemberDef],\n\
         }\n\n",
    );
    code.push_str("pub static ALL_INTERFACES: &[InterfaceDef] = &[\n");

    for iface in interfaces {
        let _ = writeln!(code, "    InterfaceDef {{");
        let _ = writeln!(code, "        name: {},", rust_str(&iface.name));
        let _ = writeln!(code, "        version: {},", iface.version);
        let _ = writeln!(code, "        requests: &[");
        for (i, req) in iface.requests.iter().enumerate() {
            write_member(&mut code, req, i as u32);
        }
        code.push_str("        ],\n");
        let _ = writeln!(code, "        events: &[");
        for (i, ev) in iface.events.iter().enumerate() {
            write_member(&mut code, ev, i as u32);
        }
        code.push_str("        ],\n");
        code.push_str("    },\n");
    }
    code.push_str("];\n");
    code
}

fn write_member(code: &mut String, m: &ParsedMember, opcode: u32) {
    let _ = writeln!(code, "            MemberDef {{");
    let _ = writeln!(code, "                name: {},", rust_str(&m.name));
    let _ = writeln!(code, "                opcode: {opcode},");
    let _ = writeln!(code, "                since: {},", m.since);
    let _ = writeln!(code, "                args: &[{}],", {
        if m.args.is_empty() {
            String::new()
        } else {
            m.args
                .iter()
                .map(|a| {
                    let base = a.kind.rust_name();
                    if a.kind == ArgKind::Object || a.kind == ArgKind::NewId {
                        // Object/NewId variant 带 &str 参数：child 空时用 &""。
                        format!("ArgType::{base}(&{})", rust_str(&a.child))
                    } else {
                        format!("ArgType::{base}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
    });
    code.push_str("            },\n");
}

fn rust_str(s: &str) -> String {
    format!("{:?}", s)
}

fn generate_interface_table() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    let sources = collect_xml_sources();
    if sources.is_empty() {
        panic!(
            "no wayland xml found (expected /usr/share/wayland/wayland.xml + \
             /usr/share/wayland-protocols/**/*.xml); install the `wayland` and \
             `wayland-protocols` packages"
        );
    }

    let mut interfaces: Vec<ParsedInterface> = Vec::new();
    for path in &sources {
        let Ok(xml) = std::fs::read_to_string(path) else { continue };
        parse_protocol(&xml, &mut interfaces);
        println!("cargo:rerun-if-changed={}", path.display());
    }
    // wire 格式修正（xml 定义与 wire 实际不一致的接口，见 fix_registry_bind_wire）。
    fix_registry_bind_wire(&mut interfaces);

    // 按接口名去重：同名接口保留先出现的（核心 wayland.xml 在前，stable 扩展次之，
    // unstable 最后——wayland-protocols 稳定化时会删 unstable 重复，正常无冲突）。
    let mut seen = std::collections::HashSet::new();
    interfaces.retain(|i| seen.insert(i.name.clone()));

    let code = gen_code(&interfaces);
    let out_path = Path::new(&out_dir).join(GENERATED_INTERFACE_TABLE_FILE);
    std::fs::write(&out_path, code).expect("write wayland_interfaces.rs");
    eprintln!(
        "automate build.rs: generated {} interface definitions from {} xml sources",
        interfaces.len(),
        sources.len()
    );
}

fn main() {
    emit_build_time();
    generate_interface_table();
}
