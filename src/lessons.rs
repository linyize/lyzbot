//! 经验教训（lessons）：踩坑的经过 + 分析，跨集群共享的「故障志」。
//!
//! 与 incidents 互补：incident 是自动采集的**现象**（指纹/次数/节点），
//! lesson 是模型/人写的**经过、根因、修法**，可通过 `fingerprint` 关联到 incident 指纹。
//!
//! 存储：`<data_dir>/lessons/lessons.jsonl`（append-only，多进程并发安全）+ 可读副本
//! `<data_dir>/lessons/md/<id>.md`（每次记录覆盖）。不含对话正文/凭据（session 一律脱敏）。
//!
//! 结构（schema=1）：`{id, ts, updated_ts, node, nodes, version, role, status, severity,
//! tags[], fingerprint, title, symptom, process, root_cause, fix, session}`
//! - `id` = md5(规范化 title) 前 12 hex：同 title 再记录 = 更新（保留首次 ts，更新 updated_ts）；
//! - `status`: open | fixed | workaround | wontfix（默认 open）
//! - `severity`: low | medium | high（默认 medium）
//! - 更新时只覆盖非空字段，空字段沿用旧值（先标 open 记录经过，之后补 fix/status 不用重写全文）。

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;
/// 各正文字段截断上限（字符）
pub const MAX_FIELD_CHARS: usize = 4000;
pub const MAX_TITLE_CHARS: usize = 200;

pub const STATUSES: &[&str] = &["open", "fixed", "workaround", "wontfix"];
pub const SEVERITIES: &[&str] = &["low", "medium", "high"];

// ───────────────────────── 记录结构 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Lesson {
    #[serde(default)]
    pub id: String,
    /// 首次记录时间
    #[serde(default)]
    pub ts: u64,
    /// 最近更新时间
    #[serde(default)]
    pub updated_ts: u64,
    #[serde(default)]
    pub node: String,
    /// 参与节点（跨节点合并时并集）
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 关联 incidents 指纹（可空）
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub title: String,
    /// 现象
    #[serde(default)]
    pub symptom: String,
    /// 经过（怎么排查的、试了什么）
    #[serde(default)]
    pub process: String,
    /// 分析/根因
    #[serde(default)]
    pub root_cause: String,
    /// 结论/修法/绕过
    #[serde(default)]
    pub fix: String,
    /// 会话标识（脱敏，只留前缀）
    #[serde(default)]
    pub session: String,
}

/// `record_lesson` 入参（各字段都可省略，title 必填）
#[derive(Debug, Clone, Deserialize, Default)]
pub struct LessonInput {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub symptom: String,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub root_cause: String,
    #[serde(default)]
    pub fix: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub role: String,
}

// ───────────────────────── 路径 / 工具 ─────────────────────────

pub fn lessons_dir(base: &Path) -> PathBuf {
    base.join("lessons")
}

pub fn jsonl_path(base: &Path) -> PathBuf {
    lessons_dir(base).join("lessons.jsonl")
}

pub fn md_path(base: &Path, id: &str) -> PathBuf {
    lessons_dir(base).join("md").join(format!("{id}.md"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clamp(s: &str, max: usize) -> String {
    let t: String = s.trim().chars().take(max).collect();
    t
}

/// 规范化 title（小写 + 空白折叠），用于同坑去重指纹
fn norm_title(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// lesson id：md5(规范化 title) 前 12 hex（同 title 再记 = 更新同一条）
pub fn lesson_id(title: &str) -> String {
    use md5::{Digest, Md5};
    let d = format!("{:x}", Md5::digest(norm_title(title).as_bytes()));
    d[..12].to_string()
}

fn norm_status(s: &str) -> Option<String> {
    let v = s.trim().to_lowercase();
    if v.is_empty() {
        return None;
    }
    if STATUSES.contains(&v.as_str()) {
        Some(v)
    } else {
        Some(v) // 未知值保留原样（向后兼容），仅校验用
    }
}

// ───────────────────────── 写入 ─────────────────────────

/// 写一条 lesson（同 title 已有 → 更新：保留首次 ts，非空字段覆盖，空字段沿用旧值）。
/// 返回写入后的完整记录。失败（title 为空 / 没有任何正文）返回 Err 原因。
pub fn record_lesson(base: &Path, input: &LessonInput) -> Result<Lesson, String> {
    record_lesson_id(base, input, None)
}

/// 同 `record_lesson`，但可显式指定 id（更新历史记录时保持原 id，避免 title 与 id 不一致时产生新条目）
pub fn record_lesson_id(base: &Path, input: &LessonInput, id_override: Option<&str>) -> Result<Lesson, String> {
    let title = clamp(&input.title, MAX_TITLE_CHARS);
    if title.is_empty() {
        return Err("title 不能为空".into());
    }
    let symptom = clamp(&input.symptom, MAX_FIELD_CHARS);
    let process = clamp(&input.process, MAX_FIELD_CHARS);
    let root_cause = clamp(&input.root_cause, MAX_FIELD_CHARS);
    let fix = clamp(&input.fix, MAX_FIELD_CHARS);
    if symptom.is_empty() && process.is_empty() && root_cause.is_empty() && fix.is_empty() {
        return Err("至少要给 symptom / process / root_cause / fix 之一".into());
    }
    let id = id_override.filter(|x| !x.is_empty()).map(|x| x.to_string()).unwrap_or_else(|| lesson_id(&title));
    let now = now_unix();
    let old = read_all(base, 0).into_iter().find(|l| l.id == id);
    let mut tags: Vec<String> = input
        .tags
        .iter()
        .map(|t| clamp(t, 32))
        .filter(|t| !t.is_empty())
        .take(8)
        .collect();
    tags.dedup();
    if !tags.is_empty() {
        tags.sort();
        tags.dedup();
    }
    let existing_tag_pick = |cond: bool, newv: String, oldv: &str, fallback: &str| -> String {
        if cond && !newv.is_empty() {
            newv
        } else if !oldv.is_empty() {
            oldv.to_string()
        } else {
            fallback.to_string()
        }
    };
    let (old_ts, old_status, old_sev, old_tags, old_sym, old_proc, old_rc, old_fix, old_fp, old_sess) =
        match &old {
            Some(o) => (
                o.ts,
                o.status.clone(),
                o.severity.clone(),
                o.tags.clone(),
                o.symptom.clone(),
                o.process.clone(),
                o.root_cause.clone(),
                o.fix.clone(),
                o.fingerprint.clone(),
                o.session.clone(),
            ),
            None => Default::default(),
        };
    let status = {
        let v = norm_status(&input.status).unwrap_or_default();
        existing_tag_pick(!v.is_empty(), v, &old_status, "open")
    };
    let severity = {
        let v = input.severity.trim().to_lowercase();
        existing_tag_pick(!v.is_empty(), v, &old_sev, "medium")
    };
    let lesson = Lesson {
        id: id.clone(),
        ts: if old_ts > 0 { old_ts } else { now },
        updated_ts: now,
        node: crate::link::local_hostname(),
        nodes: {
            let mut n = vec![crate::link::local_hostname()];
            if let Some(o) = &old {
                for x in &o.nodes {
                    if !n.contains(x) {
                        n.push(x.clone());
                    }
                }
            }
            n
        },
        version: crate::update::current_version().to_string(),
        role: input.role.trim().to_string(),
        status,
        severity,
        tags: if tags.is_empty() { old_tags } else { tags },
        fingerprint: existing_tag_pick(
            !input.fingerprint.trim().is_empty(),
            clamp(&input.fingerprint, 40),
            &old_fp,
            "",
        ),
        title: title.clone(),
        symptom: existing_tag_pick(!symptom.is_empty(), symptom, &old_sym, ""),
        process: existing_tag_pick(!process.is_empty(), process, &old_proc, ""),
        root_cause: existing_tag_pick(!root_cause.is_empty(), root_cause, &old_rc, ""),
        fix: existing_tag_pick(!fix.is_empty(), fix, &old_fix, ""),
        session: {
            let s = input.session.trim();
            if s.is_empty() {
                old_sess
            } else {
                crate::incidents::mask_session(s)
            }
        },
    };
    let p = jsonl_path(base);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let line = serde_json::to_string(&lesson).map_err(|e| format!("序列化失败: {e}"))?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .and_then(|mut f| writeln!(f, "{line}"))
        .map_err(|e| format!("写 {} 失败: {e}", p.display()))?;
    // 可读副本（覆盖）
    let mp = md_path(base, &id);
    if let Some(dir) = mp.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&mp, lesson_markdown(&lesson));
    Ok(lesson)
}

/// 一条 lesson 的 Markdown 渲染（导出/可读副本用）
pub fn lesson_markdown(l: &Lesson) -> String {
    let mut s = format!("# {}\n\n", l.title);
    s.push_str(&format!(
        "- id: `{}` · status: {} · severity: {} · node: {} · updated: {}\n",
        l.id,
        l.status,
        l.severity,
        l.node,
        fmt_ts(l.updated_ts)
    ));
    if !l.tags.is_empty() {
        s.push_str(&format!("- tags: {}\n", l.tags.join(", ")));
    }
    if !l.fingerprint.is_empty() {
        s.push_str(&format!("- incident fingerprint: `{}`\n", l.fingerprint));
    }
    if !l.version.is_empty() {
        s.push_str(&format!("- version: {}\n", l.version));
    }
    s.push('\n');
    for (name, body) in [
        ("现象", &l.symptom),
        ("经过", &l.process),
        ("根因", &l.root_cause),
        ("修法", &l.fix),
    ] {
        if !body.trim().is_empty() {
            s.push_str(&format!("## {name}\n\n{}\n\n", body.trim()));
        }
    }
    s
}

pub fn fmt_ts(ts: u64) -> String {
    // 简易 UTC 日期（只用于可读输出，不引时区库）
    let days = ts / 86400;
    let (mut y, mut d) = (1970i64, days as i64);
    loop {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let yd = if leap { 366 } else { 365 };
        if d < yd {
            break;
        }
        d -= yd;
        y += 1;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let ml = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut m = 0usize;
    while m < 12 && d >= ml[m] as i64 {
        d -= ml[m] as i64;
        m += 1;
    }
    format!("{y:04}-{:02}-{:02}", m + 1, d + 1)
}

// ───────────────────────── 读取 / 合并 ─────────────────────────

/// 读 JSONL（取文件尾 <=MAX_READ_BYTES），按 id 去重保留 updated_ts 最新，按天数过滤
pub fn read_all(base: &Path, days: u64) -> Vec<Lesson> {
    let p = jsonl_path(base);
    let Ok(meta) = std::fs::metadata(&p) else {
        return vec![];
    };
    let mut txt = String::new();
    if meta.len() > MAX_READ_BYTES {
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(mut f) = std::fs::File::open(&p) {
            let start = meta.len() - MAX_READ_BYTES;
            if f.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = Vec::with_capacity(MAX_READ_BYTES as usize);
                let _ = f.read_to_end(&mut buf);
                txt = String::from_utf8_lossy(&buf).into_owned();
                if let Some(i) = txt.find('\n') {
                    txt = txt[i + 1..].to_string();
                }
            }
        }
    } else {
        txt = std::fs::read_to_string(&p).unwrap_or_default();
    }
    let mut map: std::collections::HashMap<String, Lesson> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for l in txt.lines().filter_map(|l| serde_json::from_str::<Lesson>(l).ok()) {
        let mut x = l;
        if x.id.is_empty() {
            x.id = lesson_id(&x.title);
        }
        if x.updated_ts == 0 {
            x.updated_ts = x.ts;
        }
        if x.nodes.is_empty() && !x.node.is_empty() {
            x.nodes = vec![x.node.clone()];
        }
        match map.get(&x.id) {
            Some(prev) if prev.updated_ts > x.updated_ts => {}
            Some(prev) => {
                // 保留首次 ts（取更早非零者）；nodes 并集
                let mut y = x.clone();
                y.ts = if prev.ts > 0 { prev.ts } else { x.ts };
                for n in &prev.nodes {
                    if !y.nodes.contains(n) {
                        y.nodes.push(n.clone());
                    }
                }
                map.insert(x.id.clone(), y);
            }
            None => {
                order.push(x.id.clone());
                map.insert(x.id.clone(), x);
            }
        }
    }
    let cutoff = if days == 0 { 0 } else { now_unix().saturating_sub(days.saturating_mul(86400)) };
    let mut out: Vec<Lesson> = order
        .into_iter()
        .filter_map(|k| map.remove(&k))
        .filter(|l| l.updated_ts >= cutoff)
        .collect();
    out.sort_by(|a, b| b.updated_ts.cmp(&a.updated_ts));
    out
}

/// 跨节点合并：按 id 去重，正文取 updated_ts 最新的那条，ts 取最小，nodes 并集
pub fn merge_lessons(all: &[Lesson]) -> Vec<Lesson> {
    let mut map: std::collections::HashMap<String, Lesson> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for l in all {
        let mut x = l.clone();
        if x.id.is_empty() {
            x.id = lesson_id(&x.title);
        }
        if x.updated_ts == 0 {
            x.updated_ts = x.ts;
        }
        if x.nodes.is_empty() && !x.node.is_empty() {
            x.nodes = vec![x.node.clone()];
        }
        match map.get_mut(&x.id) {
            Some(prev) => {
                let mut merged_nodes = prev.nodes.clone();
                for n in &x.nodes {
                    if !merged_nodes.contains(n) {
                        merged_nodes.push(n.clone());
                    }
                }
                let ts_min = if prev.ts > 0 && x.ts > 0 { prev.ts.min(x.ts) } else { prev.ts.max(x.ts) };
                if x.updated_ts > prev.updated_ts {
                    *prev = x;
                }
                prev.ts = if ts_min > 0 { ts_min } else { prev.ts };
                prev.nodes = merged_nodes;
                if prev.nodes.is_empty() && !prev.node.is_empty() {
                    prev.nodes = vec![prev.node.clone()];
                }
            }
            None => {
                order.push(x.id.clone());
                map.insert(x.id.clone(), x);
            }
        }
    }
    let mut out: Vec<Lesson> = order.into_iter().filter_map(|k| map.remove(&k)).collect();
    out.sort_by(|a, b| b.updated_ts.cmp(&a.updated_ts));
    out
}

/// 聚合 JSON（dashboard `/api/lessons` 与 `lyzbot lessons --json` 用）
pub fn summary_json(base: &Path, days: u64, limit: usize) -> serde_json::Value {
    let ls = read_all(base, days);
    let total = ls.len();
    let count = |s: &str| ls.iter().filter(|l| l.status == s).count();
    let counts = serde_json::json!({
        "open": count("open"), "fixed": count("fixed"),
        "workaround": count("workaround"), "wontfix": count("wontfix"),
    });
    let shown: Vec<Lesson> = ls.into_iter().take(limit.max(1)).collect();
    serde_json::json!({
        "schema": SCHEMA_VERSION,
        "ok": true,
        "node": crate::link::local_hostname(),
        "version": crate::update::current_version(),
        "generated_at": now_unix(),
        "days": days,
        "total": total,
        "counts": counts,
        "lessons": shown,
        "legend": legend(),
    })
}

pub fn legend() -> serde_json::Value {
    serde_json::json!({
        "status": STATUSES,
        "severity": SEVERITIES,
        "fields": ["id", "ts", "updated_ts", "node", "nodes", "version", "role", "status",
                   "severity", "tags", "fingerprint", "title", "symptom", "process",
                   "root_cause", "fix", "session"],
    })
}

/// 文本报告（`lyzbot lessons` 用）
pub fn report_text(base: &Path, days: u64) -> String {
    let ls = read_all(base, days);
    if ls.is_empty() {
        return format!("无经验记录（最近 {days} 天；文件 {}）", jsonl_path(base).display());
    }
    let mut out = format!("经验记录 {} 条（最近 {} 天）：\n", ls.len(), if days == 0 { 0 } else { days });
    for l in &ls {
        let nodes = if l.nodes.is_empty() { l.node.clone() } else { l.nodes.join(",") };
        out.push_str(&format!(
            "\n[{}|{}] {} ({}) node={} updated={}\n",
            l.status,
            l.severity,
            l.title,
            l.id,
            nodes,
            fmt_ts(l.updated_ts)
        ));
        if !l.tags.is_empty() {
            out.push_str(&format!("  tags: {}\n", l.tags.join(", ")));
        }
        if !l.fingerprint.is_empty() {
            out.push_str(&format!("  fingerprint: {}\n", l.fingerprint));
        }
        for (name, body) in [("现象", &l.symptom), ("经过", &l.process), ("根因", &l.root_cause), ("修法", &l.fix)] {
            if !body.is_empty() {
                out.push_str(&format!("  {name}: {}\n", body.replace('\n', "\n    ")));
            }
        }
    }
    out
}

/// 从 LessonInput 解析 tags：接受 JSON 数组或逗号/顿号分隔字符串
pub fn parse_tags(v: &serde_json::Value, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(serde_json::Value::String(s)) => s
            .split([',', '，', ';', '；'])
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        _ => vec![],
    }
}


// ───────────────────────── 半自动草稿（incidents + 失败工具调用 → 模型写 lesson 草稿） ─────────────────────────

/// 失败工具调用聚合行（run_draft 输入）
#[derive(Debug, Clone, Default)]
pub struct FailureRow {
    pub tool: String,
    pub state: String,
    pub args_preview: String,
    pub count: usize,
    pub max_dur_ms: u64,
}

/// 把失败调用按 (tool, state, args 前 80 字) 聚合成计数行（count 降序，限 limit）
pub fn aggregate_failures(rows: &[(String, String, String, String, u64)], limit: usize) -> Vec<FailureRow> {
    let mut map: std::collections::HashMap<(String, String, String), FailureRow> = std::collections::HashMap::new();
    for (_sess, tool, state, args, dur) in rows {
        let key = (tool.clone(), state.clone(), clamp(args, 80));
        let e = map.entry(key).or_insert_with(|| FailureRow {
            tool: tool.clone(),
            state: state.clone(),
            args_preview: clamp(args, 80),
            ..Default::default()
        });
        e.count += 1;
        e.max_dur_ms = e.max_dur_ms.max(*dur);
    }
    let mut v: Vec<FailureRow> = map.into_values().collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then(b.max_dur_ms.cmp(&a.max_dur_ms)));
    v.truncate(limit.max(1));
    v
}

fn days_label(days: u64) -> String {
    if days == 0 {
        "全部".to_string()
    } else {
        format!("{days} 天")
    }
}

/// 草稿复盘请求的 messages（incidents 组 + 失败调用聚合 → 让模型输出 JSON 数组）
pub fn draft_messages(incidents: &[crate::incidents::Group], failures: &[FailureRow], days: u64) -> Vec<crate::model::Message> {
    let sys = "你是 lyzbot 的故障复盘助手。给你最近一段时间的故障统计（incidents：按指纹聚合的 panic/hang/crash-loop/timeout 等）和失败的工具调用统计。\n找出其中「值得沉淀为经验教训」的坑，写成 0~3 条 lesson，供以后的会话参考。\n要求：\n1) 只写数据里能支持的内容，绝不编造没出现的报错/结论；\n2) title 用一句话点名这个坑（同坑用同 title，方便去重）；\n3) symptom=现象，process=经过/排查路径，root_cause=根因分析，fix=修法（数据里看不出来就留空字符串，别瞎猜）；\n4) tags=1~4 个短标签；若某条对应某个 incident，把它的 fingerprint 填进该条；\n5) severity 取 low|medium|high；status 统一写 open（草稿待确认）。\n只输出一个 JSON 数组（不要 markdown 代码块、不要其它文字）；没有值得写的就输出 []。";
    let mut usr = format!("【统计窗口】最近 {}\n\n【incidents（按指纹聚合，共 {} 组）】\n", days_label(days), incidents.len());
    if incidents.is_empty() {
        usr.push_str("（无）\n");
    }
    for g in incidents {
        usr.push_str(&format!(
            "- x{} kind={} fp={} roles={} nodes={} last={} :: {} fields={}\n",
            g.count,
            g.kind,
            g.fingerprint,
            g.roles.join(","),
            g.nodes.join(","),
            fmt_ts(g.last_ts),
            clamp(&g.summary, 200),
            clamp(&g.fields.to_string(), 200)
        ));
    }
    usr.push_str(&format!("\n【失败工具调用（聚合，共 {} 组）】\n", failures.len()));
    if failures.is_empty() {
        usr.push_str("（无）\n");
    }
    for f in failures {
        usr.push_str(&format!(
            "- x{} tool={} state={} max_dur={}ms :: {}\n",
            f.count,
            f.tool,
            f.state,
            f.max_dur_ms,
            f.args_preview.replace(['\n', '\r'], " ")
        ));
    }
    vec![
        crate::model::Message::system(sys),
        crate::model::Message::text("user", &usr),
    ]
}

/// 解析模型返回的草稿 JSON（容忍 ```json 代码块/前后杂文字；接受数组或单个对象）。
/// 每项字段同 LessonInput；status 强制 open（草稿），tags 字符串/数组都收。
pub fn parse_draft_json(text: &str) -> Result<Vec<LessonInput>, String> {
    let t = text.trim();
    // 去 markdown 代码围栏
    let t = if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_alphabetic());
        let rest = rest.trim_start();
        rest.trim_end().trim_end_matches("```").trim()
    } else {
        t
    };
    // 取最外层 [ ... ]，没有数组再找 { ... }
    let (lo, hi) = if let (Some(a), Some(b)) = (t.find('['), t.rfind(']')) {
        if a < b {
            (a, b)
        } else {
            return Err(format!("没找到 JSON 内容: {}", clamp(t, 120)));
        }
    } else if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
        if a < b {
            (a, b)
        } else {
            return Err(format!("没找到 JSON 内容: {}", clamp(t, 120)));
        }
    } else {
        return Err(format!("没找到 JSON 内容: {}", clamp(t, 120)));
    };
    let v: serde_json::Value =
        serde_json::from_str(&t[lo..=hi]).map_err(|e| format!("草稿 JSON 解析失败: {e}"))?;
    let arr = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(_) => vec![v],
        _ => return Err("草稿 JSON 既不是数组也不是对象".into()),
    };
    let mut out = Vec::new();
    for item in arr {
        let mut inp = LessonInput::default();
        inp.title = item.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.symptom = item.get("symptom").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.process = item.get("process").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.root_cause = item.get("root_cause").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.fix = item.get("fix").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.fingerprint = item.get("fingerprint").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.severity = item.get("severity").and_then(|x| x.as_str()).unwrap_or("").to_string();
        inp.tags = parse_tags(&item, "tags");
        inp.status = "open".to_string();
        inp.role = "draft".to_string();
        inp.session.clear();
        if !inp.title.trim().is_empty() {
            out.push(inp);
        }
    }
    Ok(out)
}

/// 落盘草稿：加 auto-draft 标签、status 强制 open；同 id 已存在且 !force 则跳过（不覆盖已有内容）。
/// 返回 (新写入, 跳过说明)
pub fn apply_drafts(base: &Path, drafts: &[LessonInput], force: bool) -> (Vec<Lesson>, Vec<String>) {
    let existing: std::collections::HashSet<String> = read_all(base, 0).into_iter().map(|l| l.id).collect();
    let mut written = Vec::new();
    let mut skipped = Vec::new();
    for d in drafts {
        if d.title.trim().is_empty() {
            continue;
        }
        let id = lesson_id(&d.title);
        if existing.contains(&id) && !force {
            skipped.push(format!("已存在同 title lesson，跳过: {} ({id})", d.title));
            continue;
        }
        let mut inp = d.clone();
        inp.status = "open".to_string();
        if inp.role.trim().is_empty() {
            inp.role = "draft".to_string();
        }
        if !inp.tags.iter().any(|t| t == "auto-draft") {
            inp.tags.push("auto-draft".to_string());
        }
        match record_lesson(base, &inp) {
            Ok(l) => written.push(l),
            Err(e) => skipped.push(format!("写入失败 {}: {e}", d.title)),
        }
    }
    (written, skipped)
}

/// 草稿运行结果（CLI 输出用）
#[derive(Debug, Default)]
pub struct DraftReport {
    pub incidents: usize,
    pub failures: usize,
    pub drafts: Vec<Lesson>,
    pub skipped: Vec<String>,
    pub raw_empty: bool,
}

/// 半自动草稿：聚合最近 days 天的 incidents + 失败工具调用 → 调模型写草稿 lesson（status=open, tag=auto-draft）
pub async fn run_draft(
    base: &Path,
    cfg: &crate::config::Config,
    days: u64,
    force: bool,
) -> Result<DraftReport, String> {
    let incs = crate::incidents::groups_of(base, days);
    // 外部环境类不参与草稿（默认也没采集；万一采集了也过滤掉）
    let incs: Vec<crate::incidents::Group> = incs
        .into_iter()
        .filter(|g| {
            serde_json::from_value::<crate::incidents::Kind>(serde_json::json!(g.kind))
                .map(|k| !k.is_external())
                .unwrap_or(true)
        })
        .take(40)
        .collect();
    let mut failures: Vec<FailureRow> = Vec::new();
    let db = cfg.db_path();
    let cutoff = if days == 0 { 0i64 } else { now_unix().saturating_sub(days.saturating_mul(86400)) as i64 };
    if db.exists() {
        match crate::store::Store::open(&db) {
            Ok(st) => match st.tool_calls_failed_since(cutoff, 500) {
                Ok(rows) => failures = aggregate_failures(&rows, 30),
                Err(e) => tracing::warn!("读失败工具调用失败: {e}"),
            },
            Err(e) => tracing::warn!("打开 db 失败（跳过失败调用统计）: {e}"),
        }
    }
    let mut rep = DraftReport { incidents: incs.len(), failures: failures.len(), ..Default::default() };
    if incs.is_empty() && failures.is_empty() {
        return Ok(rep);
    }
    let msgs = draft_messages(&incs, &failures, days);
    let r = crate::model::chat(&cfg.model, &msgs, vec![])
        .await
        .map_err(|e| format!("模型调用失败: {e}"))?;
    let text = r.content.unwrap_or_default();
    let drafts = parse_draft_json(&text)?;
    if drafts.is_empty() {
        rep.raw_empty = true;
        return Ok(rep);
    }
    let (written, skipped) = apply_drafts(base, &drafts, force);
    rep.drafts = written;
    rep.skipped = skipped;
    Ok(rep)
}


/// dashboard 写操作用：按 id 改一条已有 lesson 的 status / severity（其余字段保持不变，追加一条更新记录）
pub fn set_lesson_state(
    base: &Path,
    id: &str,
    status: Option<&str>,
    severity: Option<&str>,
) -> Result<Lesson, String> {
    let cur = read_all(base, 0)
        .into_iter()
        .find(|l| l.id == id)
        .ok_or_else(|| "未找到该 lesson".to_string())?;
    let mut inp = LessonInput {
        title: cur.title.clone(),
        status: cur.status.clone(),
        severity: cur.severity.clone(),
        tags: cur.tags.clone(),
        fingerprint: cur.fingerprint.clone(),
        symptom: cur.symptom.clone(),
        process: cur.process.clone(),
        root_cause: cur.root_cause.clone(),
        fix: cur.fix.clone(),
        session: cur.session.clone(),
        role: cur.role.clone(),
    };
    if let Some(st) = status {
        let v = st.trim().to_lowercase();
        if !STATUSES.contains(&v.as_str()) {
            return Err(format!("status 非法（应为 {}）", STATUSES.join("/")));
        }
        inp.status = v;
    }
    if let Some(sev) = severity {
        let v = sev.trim().to_lowercase();
        if !SEVERITIES.contains(&v.as_str()) {
            return Err(format!("severity 非法（应为 {}）", SEVERITIES.join("/")));
        }
        inp.severity = v;
    }
    if status.is_none() && severity.is_none() {
        return Err("至少给 status 或 severity".into());
    }
    record_lesson_id(base, &inp, Some(&cur.id))
}


// ───────────────────────── 每天自动草稿定时任务的安装（systemd / launchd / 计划任务） ─────────────────────────

/// 定时任务名（systemd unit / launchd label / Windows 计划任务名都用它）
pub const DRAFT_TIMER_NAME: &str = "lyzbot-lessons-draft";

fn draft_log_path(base: &Path) -> PathBuf {
    lessons_dir(base).join("draft.log")
}

/// 当前可执行文件路径（写进定时任务）
fn current_exe_str() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "lyzbot".to_string())
}

/// systemd user timer 文本（纯函数，可单测）：每天 hour:minute 跑 `exe lessons --draft --days 1`
pub fn systemd_draft_units(exe: &str, log: &str, hour: u32, minute: u32) -> (String, String) {
    let esc = |s: &str| -> String {
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+=".contains(c)) {
            s.to_string()
        } else {
            format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
        }
    };
    let service = format!(
        r#"[Unit]
Description=lyzbot lessons 半自动草稿（incidents+失败工具调用 → 模型写草稿 lesson）
After=network-online.target

[Service]
Type=oneshot
ExecStart={} lessons --draft --days 1
StandardOutput=append:{}
StandardError=append:{}
"#,
        esc(exe),
        log,
        log
    );
    let timer = format!(
        r#"[Unit]
Description=每天 {hour:02}:{minute:02} 跑 lyzbot lessons --draft

[Timer]
OnCalendar=*-*-* {hour:02}:{minute:02}:00
Persistent=true
RandomizedDelaySec=300

[Install]
WantedBy=timers.target
"#
    );
    (service, timer)
}

/// macOS LaunchAgent plist（StartCalendarInterval 触发；纯函数）
pub fn launchd_draft_plist(label: &str, exe: &str, log: &str, hour: u32, minute: u32) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>lessons</string>
    <string>--draft</string>
    <string>--days</string>
    <string>1</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>{hour}</integer>
    <key>Minute</key>
    <integer>{minute}</integer>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#,
        label = esc(label),
        exe = esc(exe),
        log = esc(log),
        hour = hour,
        minute = minute
    )
}

/// Windows 包装脚本（schtasks 调它；纯函数）
pub fn windows_draft_cmd(exe: &str, log: &str) -> String {
    format!("@echo off\r\n\"{exe}\" lessons --draft --days 1 >> \"{log}\" 2>&1\r\n")
}

/// 是否已装（Linux 看 timer 文件；macOS 看 plist；Windows 看标记文件）
pub fn draft_timer_installed() -> bool {
    if cfg!(target_os = "linux") {
        crate::service::systemd_user_dir().join(format!("{DRAFT_TIMER_NAME}.timer")).is_file()
    } else if cfg!(target_os = "macos") {
        crate::service::launch_agents_dir().join(format!("com.lyzbot.lessons-draft.plist")).is_file()
    } else {
        draft_log_path(&crate::config::home_dir_default()).parent().map(|d| d.join(".draft_timer")).map(|p| p.is_file()).unwrap_or(false)
    }
}

/// 装每天 09:00 的草稿定时任务（幂等；Linux systemd user timer / macOS LaunchAgent / Windows schtasks）。
/// 返回人类可读结果。失败返回 Err 说明（不 panic）。
pub fn install_draft_timer() -> Result<String, String> {
    let base = crate::config::home_dir_default();
    let log = draft_log_path(&base);
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败 {}: {e}", dir.display()))?;
    }
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&log);
    let exe = current_exe_str();
    let log_s = log.to_string_lossy().to_string();
    let (hour, minute) = (9u32, 0u32);
    if cfg!(target_os = "linux") {
        let dir = crate::service::systemd_user_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("建 systemd 目录失败: {e}"))?;
        let (svc, tmr) = systemd_draft_units(&exe, &log_s, hour, minute);
        std::fs::write(dir.join(format!("{DRAFT_TIMER_NAME}.service")), svc).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(format!("{DRAFT_TIMER_NAME}.timer")), tmr).map_err(|e| e.to_string())?;
        let run = |args: &[&str]| -> Result<std::process::Output, String> {
            std::process::Command::new("systemctl")
                .arg("--user")
                .args(args)
                .output()
                .map_err(|e| format!("执行 systemctl 失败: {e}"))
        };
        let _ = run(&["daemon-reload"]);
        let o = run(&["enable", "--now", &format!("{DRAFT_TIMER_NAME}.timer")])?;
        if !o.status.success() {
            return Err(format!(
                "systemctl --user enable --now 失败: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Ok(format!(
            "已安装 systemd user timer：{}（每天 {hour:02}:{minute:02} 跑 lessons --draft --days 1，日志 {}）",
            dir.join(format!("{DRAFT_TIMER_NAME}.timer")).display(),
            log.display()
        ))
    } else if cfg!(target_os = "macos") {
        let dir = crate::service::launch_agents_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("建 LaunchAgents 目录失败: {e}"))?;
        let label = "com.lyzbot.lessons-draft";
        let plist = dir.join(format!("{label}.plist"));
        let xml = launchd_draft_plist(label, &exe, &log_s, hour, minute);
        std::fs::write(&plist, xml).map_err(|e| e.to_string())?;
        let uid = String::from_utf8_lossy(
            &std::process::Command::new("id").arg("-u").output().map_err(|e| e.to_string())?.stdout,
        )
        .trim()
        .to_string();
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}"), &plist.to_string_lossy()])
            .output();
        let o = std::process::Command::new("launchctl")
            .args(["bootstrap", &format!("gui/{uid}"), &plist.to_string_lossy()])
            .output()
            .map_err(|e| format!("执行 launchctl 失败: {e}"))?;
        if !o.status.success() {
            return Err(format!(
                "launchctl bootstrap 失败: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Ok(format!(
            "已安装 LaunchAgent：{}（每天 {hour:02}:{minute:02}，日志 {}）",
            plist.display(),
            log.display()
        ))
    } else if cfg!(target_os = "windows") {
        let cmd_path = lessons_dir(&base).join("draft.cmd");
        std::fs::write(&cmd_path, windows_draft_cmd(&exe, &log_s)).map_err(|e| e.to_string())?;
        let o = std::process::Command::new("schtasks")
            .args([
                "/Create",
                "/F",
                "/SC",
                "DAILY",
                "/ST",
                &format!("{hour:02}:{minute:02}"),
                "/TN",
                DRAFT_TIMER_NAME,
                "/TR",
                &cmd_path.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("执行 schtasks 失败: {e}"))?;
        if !o.status.success() {
            return Err(format!(
                "schtasks /Create 失败: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        let _ = std::fs::write(lessons_dir(&base).join(".draft_timer"), "1");
        Ok(format!(
            "已安装 Windows 计划任务 {DRAFT_TIMER_NAME}（每天 {hour:02}:{minute:02} 跑 {}）",
            cmd_path.display()
        ))
    } else {
        Err("当前平台不支持自动安装定时任务".into())
    }
}

/// 启动时兜底：未装且没被 LYZBOT_NO_AUTO_DRAFT_TIMER 禁用 → 装一次（幂等；失败只记日志）
pub fn ensure_draft_timer_quiet() {
    if matches!(std::env::var("LYZBOT_NO_AUTO_DRAFT_TIMER").ok().as_deref(), Some("1") | Some("true")) {
        return;
    }
    if draft_timer_installed() {
        return;
    }
    match install_draft_timer() {
        Ok(msg) => tracing::info!("自动安装 lessons 草稿定时任务: {msg}"),
        Err(e) => tracing::warn!("自动安装 lessons 草稿定时任务失败: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "lyzbot-lesson-{tag}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn inp(title: &str) -> LessonInput {
        LessonInput { title: title.into(), ..Default::default() }
    }

    #[test]
    fn record_requires_title_and_body() {
        let d = tmpdir("req");
        assert!(record_lesson(&d, &inp("")).is_err());
        assert!(record_lesson(&d, &inp("只有标题")).is_err());
        let mut i = inp("有正文");
        i.root_cause = "根因".into();
        assert!(record_lesson(&d, &i).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn same_title_updates_keeps_ts_and_merges_fields() {
        let d = tmpdir("upd");
        let mut a = inp("ROCm 下 llama.cpp 编译失败");
        a.symptom = "hipcc 报错".into();
        a.process = "试了两版".into();
        let l1 = record_lesson(&d, &a).unwrap();
        assert_eq!(l1.status, "open");
        assert_eq!(l1.severity, "medium");
        // 再记同 title（大小写/空白不同+不同分隔符）：只补 fix/status
        let mut b = inp("  rocm 下 llama.cpp   编译失败 ");
        b.status = "fixed".into();
        b.fix = "换 ROCm 6.2".into();
        let l2 = record_lesson(&d, &b).unwrap();
        assert_eq!(l2.id, l1.id);
        assert_eq!(l2.status, "fixed");
        assert_eq!(l2.symptom, "hipcc 报错", "空字段应沿用旧值");
        assert_eq!(l2.fix, "换 ROCm 6.2");
        assert_eq!(l2.ts, l1.ts, "首次 ts 保留");
        let all = read_all(&d, 0);
        assert_eq!(all.len(), 1, "同 title 去重为一条");
        assert!(md_path(&d, &l1.id).is_file());
        let md = std::fs::read_to_string(md_path(&d, &l1.id)).unwrap();
        assert!(md.contains("## 现象") && md.contains("## 修法"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn days_filter_and_session_masked() {
        let d = tmpdir("days");
        let mut a = inp("很旧的坑");
        a.process = "x".into();
        let l = record_lesson(&d, &a).unwrap();
        // 手工把 jsonl 里该条时间改到 30 天前
        let p = jsonl_path(&d);
        let txt = std::fs::read_to_string(&p).unwrap();
        let old = now_unix() - 30 * 86400;
        let txt = txt.replace(&format!("\"ts\":{}", l.ts), &format!("\"ts\":{old}"))
            .replace(&format!("\"updated_ts\":{}", l.updated_ts), &format!("\"updated_ts\":{old}"));
        std::fs::write(&p, txt).unwrap();
        assert!(read_all(&d, 7).is_empty());
        assert_eq!(read_all(&d, 0).len(), 1);

        let mut b = inp("会话脱敏");
        b.process = "y".into();
        b.session = "qq:c2c:18E1BDD1SECRET".into();
        let lb = record_lesson(&d, &b).unwrap();
        assert_eq!(lb.session, "qq:c2c:…");
        assert!(!serde_json::to_string(&lb).unwrap().contains("SECRET"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merge_across_nodes_keeps_newest_body() {
        let a = Lesson {
            id: "aaa".into(),
            ts: 100,
            updated_ts: 100,
            node: "A".into(),
            nodes: vec!["A".into()],
            status: "open".into(),
            title: "t".into(),
            root_cause: "old".into(),
            ..Default::default()
        };
        let mut b = a.clone();
        b.updated_ts = 200;
        b.node = "B".into();
        b.nodes = vec!["B".into()];
        b.status = "fixed".into();
        b.root_cause = "new".into();
        let m = merge_lessons(&[a.clone(), b]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].root_cause, "new");
        assert_eq!(m[0].ts, 100, "ts 取最早");
        assert_eq!(m[0].nodes, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn summary_json_shape() {
        let d = tmpdir("sum");
        let mut a = inp("坑一");
        a.process = "p".into();
        a.tags = vec!["borrow".into(), "rust".into()];
        a.fingerprint = "abc123def456".into();
        record_lesson(&d, &a).unwrap();
        let j = summary_json(&d, 7, 50);
        assert_eq!(j["total"], 1);
        assert_eq!(j["counts"]["open"], 1);
        assert_eq!(j["lessons"][0]["tags"][0], "borrow");
        assert_eq!(j["lessons"][0]["fingerprint"], "abc123def456");
        assert_eq!(j["legend"]["status"][0], "open");
        let txt = report_text(&d, 7);
        assert!(txt.contains("坑一") && txt.contains("经过: p"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn set_lesson_state_updates_status_and_validates() {
        let d = tmpdir("state");
        let mut a = inp("状态可改的坑");
        a.process = "过程".into();
        let l = record_lesson(&d, &a).unwrap();
        let l2 = set_lesson_state(&d, &l.id, Some("fixed"), None).unwrap();
        assert_eq!(l2.status, "fixed");
        assert_eq!(l2.process, "过程", "其余字段保持");
        assert_eq!(l2.ts, l.ts);
        assert!(set_lesson_state(&d, &l.id, Some("bogus"), None).is_err());
        assert!(set_lesson_state(&d, "000000000000", Some("fixed"), None).is_err());
        assert!(set_lesson_state(&d, &l.id, None, None).is_err());
        let l3 = set_lesson_state(&d, &l.id, None, Some("high")).unwrap();
        assert_eq!(l3.status, "fixed");
        assert_eq!(l3.severity, "high");
        assert_eq!(read_all(&d, 0).len(), 1, "更新不产生新条目");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn record_lesson_id_preserves_explicit_id() {
        let d = tmpdir("idkeep");
        let mut a = inp("标题甲");
        a.process = "p".into();
        let l = record_lesson_id(&d, &a, Some("deadbeef1234")).unwrap();
        assert_eq!(l.id, "deadbeef1234");
        // 更新同 id 不产生新条目
        let mut b = inp("标题甲");
        b.fix = "f".into();
        let l2 = record_lesson_id(&d, &b, Some("deadbeef1234")).unwrap();
        assert_eq!(l2.id, "deadbeef1234");
        let all = read_all(&d, 0);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].process, "p");
        assert_eq!(all[0].fix, "f");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn draft_timer_texts() {
        let (svc, tmr) = systemd_draft_units("/usr/bin/lyzbot", "/home/u/.lyzbot/lessons/draft.log", 9, 5);
        assert!(svc.contains("Type=oneshot"));
        assert!(svc.contains("ExecStart=/usr/bin/lyzbot lessons --draft --days 1"));
        assert!(svc.contains("StandardOutput=append:/home/u/.lyzbot/lessons/draft.log"));
        assert!(tmr.contains("OnCalendar=*-*-* 09:05:00"));
        assert!(tmr.contains("Persistent=true"));
        assert!(tmr.contains("WantedBy=timers.target"));
        // 带空格的路径要加引号
        let (svc2, _) = systemd_draft_units("/opt/my app/lyzbot", "/log", 9, 0);
        assert!(svc2.contains("ExecStart=\"/opt/my app/lyzbot\" lessons --draft --days 1"));
        let plist = launchd_draft_plist("com.lyzbot.lessons-draft", "/usr/bin/lyzbot", "/l/draft.log", 9, 0);
        assert!(plist.contains("<integer>9</integer>") && plist.contains("<integer>0</integer>"));
        assert!(plist.contains("<string>lessons</string>"));
        assert!(plist.contains("<key>StartCalendarInterval</key>"));
        let cmd = windows_draft_cmd("C:\\lyzbot.exe", "C:\\log.txt");
        assert!(cmd.contains("\"C:\\lyzbot.exe\" lessons --draft --days 1 >> \"C:\\log.txt\" 2>&1"));
        assert!(cmd.starts_with("@echo off\r\n"));
    }

    #[test]
    fn parse_draft_json_handles_fence_and_single_object() {
        let t = "好的，草稿如下：\n```json\n[{\"title\":\"A 坑\",\"symptom\":\"报错\",\"tags\":\"x, y\",\"fingerprint\":\"abc123\",\"severity\":\"high\"}]\n```\n以上。";
        let v = parse_draft_json(t).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].title, "A 坑");
        assert_eq!(v[0].tags, vec!["x", "y"]);
        assert_eq!(v[0].fingerprint, "abc123");
        assert_eq!(v[0].status, "open", "status 强制 open");
        assert_eq!(v[0].role, "draft");
        // 单对象
        let v = parse_draft_json("{\"title\":\"B\",\"root_cause\":\"r\"}").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].root_cause, "r");
        // 空数组
        assert!(parse_draft_json("[]").unwrap().is_empty());
        // 垃圾
        assert!(parse_draft_json("没有 json").is_err());
        // 缺 title 的项被丢
        let v = parse_draft_json("[{\"title\":\"\",\"symptom\":\"s\"},{\"title\":\"C\",\"fix\":\"f\"}]").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].title, "C");
    }

    #[test]
    fn apply_drafts_skips_existing_unless_force() {
        let d = tmpdir("draft");
        let mut a = inp("已有坑");
        a.process = "人工写的过程".into();
        let l = record_lesson(&d, &a).unwrap();
        let mut d1 = inp("已有坑");
        d1.process = "草稿内容".into();
        d1.status = "fixed".into();
        let mut d2 = inp("全新坑");
        d2.root_cause = "新根因".into();
        let (w, sk) = apply_drafts(&d, &[d1.clone(), d2.clone()], false);
        assert_eq!(w.len(), 1, "只写新坑");
        assert_eq!(w[0].tags, vec!["auto-draft"]);
        assert_eq!(w[0].status, "open");
        assert_eq!(sk.len(), 1);
        assert!(sk[0].contains(&l.id));
        // 已有内容未被覆盖
        let old = read_all(&d, 0).into_iter().find(|x| x.id == l.id).unwrap();
        assert_eq!(old.process, "人工写的过程");
        // force 覆盖
        let (w, _) = apply_drafts(&d, std::slice::from_ref(&d1), true);
        assert_eq!(w.len(), 1);
        let old = read_all(&d, 0).into_iter().find(|x| x.id == l.id).unwrap();
        assert_eq!(old.process, "草稿内容");
        assert_eq!(old.status, "open", "force 也强制 open（草稿）");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn aggregate_failures_and_draft_messages() {
        let rows = vec![
            ("s1".to_string(), "terminal".to_string(), "done".to_string(), "{\"command\":\"bad cmd\"}".to_string(), 30u64),
            ("s2".to_string(), "terminal".to_string(), "done".to_string(), "{\"command\":\"bad cmd\"}".to_string(), 50),
            ("s1".to_string(), "web_fetch".to_string(), "interrupted".to_string(), "{}".to_string(), 0),
        ];
        let agg = aggregate_failures(&rows, 10);
        assert_eq!(agg.len(), 2);
        assert_eq!(agg[0].tool, "terminal");
        assert_eq!(agg[0].count, 2);
        assert_eq!(agg[0].max_dur_ms, 50);
        let incs = vec![crate::incidents::Group {
            fingerprint: "fp1234567890".into(),
            kind: "panic".into(),
            count: 3,
            roles: vec!["qq".into()],
            versions: vec!["0.6.2".into()],
            nodes: vec!["TY".into()],
            first_ts: 1,
            last_ts: 2,
            summary: "boom".into(),
            fields: serde_json::json!({"location": "x.rs:1"}),
        }];
        let msgs = draft_messages(&incs, &agg, 1);
        assert_eq!(msgs.len(), 2);
        let sys = msgs[0].content.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string();
        assert!(sys.contains("JSON 数组"));
        let usr = msgs[1].content.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string();
        assert!(usr.contains("fp1234567890") && usr.contains("x2 tool=terminal"));
        // 空素材也给占位
        let m2 = draft_messages(&[], &[], 7);
        let u2 = m2[1].content.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string();
        assert!(u2.contains("（无）"));
    }

    #[test]
    fn parse_tags_accepts_array_and_string() {
        let v = serde_json::json!({"tags": "a, b，c"});
        assert_eq!(parse_tags(&v, "tags"), vec!["a", "b", "c"]);
        let v = serde_json::json!({"tags": ["x", "y"]});
        assert_eq!(parse_tags(&v, "tags"), vec!["x", "y"]);
    }
}
