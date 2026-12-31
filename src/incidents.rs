//! 故障采集（incidents）：规范化、结构化的故障记录。
//!
//! 所有故障类都走同一套结构：
//! `{ts, kind, role, version, node, fingerprint, summary, fields}`
//! - `kind`：固定枚举（见 [`Kind`]），每种 kind 有固定的 `fields` 字段集（见 [`Kind::fields`]）；
//! - `summary`：一行人类可读摘要（也参与指纹计算，数字归一化）；
//! - `fields`：结构化字段（各 kind 命名规范固定，可直接程序消费）；
//! - `fingerprint` = md5(kind + 归一化 summary) 前 12 hex，聚合/去重用。
//!
//! 存储：`<data_dir>/incidents/incidents.jsonl`（append-only JSON 行，多进程并发安全），
//! 进程内同指纹 60s 节流；只存结构化故障，**不含对话正文/记忆/凭据**（session 一律脱敏）。
//!
//! 采集点（统一用本模块的 `record_*` 函数，别在别处手拼 JSON）：
//! panic hook、hang 看门狗、supervise（crash-loop/spawn-fail）、
//! turn-timeout、model-error/model-all-failed/model-dsml/stream-interrupted、
//! channel-reconnect、cron-fail。

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub const MAX_DETAIL: usize = 400;
pub const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;
/// 同一指纹在进程内的最小记录间隔（秒）：防 channel-reconnect 之类风暴把文件刷爆
pub const THROTTLE_SECS: u64 = 60;
/// 导出 JSON 的 schema 版本（字段变动时 +1）
pub const SCHEMA_VERSION: u32 = 1;

// ───────────────────────── 故障类型（固定枚举） ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// 进程 panic（fields: message, location, frames）
    Panic,
    /// 事件循环冻结 >30s（fields: stalled_secs）
    Hang,
    /// 子进程快速退出反复重启（fields: exit_code, uptime_secs, quick_failures）
    CrashLoop,
    /// 子进程拉起失败（fields: error）
    SpawnFail,
    /// 单轮超过时间预算被强制收尾（fields: budget_secs, session）
    TurnTimeout,
    /// 模型 API 重试耗尽（fields: stage, error）
    ModelError,
    /// 主+兜底模型全部失败（fields: stage, error）
    ModelAllFailed,
    /// 模型把工具调用写进正文（DSML），已抢救（fields: stream, rescued）
    ModelDsml,
    /// 流式中断重试耗尽（fields: attempts, error）
    StreamInterrupted,
    /// 通道断线重连（fields: channel, reason）
    ChannelReconnect,
    /// 定时任务执行失败（fields: cron_id, error）
    CronFail,
    /// 未知/旧格式
    #[serde(other)]
    #[default]
    Unknown,
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Panic => "panic",
            Kind::Hang => "hang",
            Kind::CrashLoop => "crash-loop",
            Kind::SpawnFail => "spawn-fail",
            Kind::TurnTimeout => "turn-timeout",
            Kind::ModelError => "model-error",
            Kind::ModelAllFailed => "model-all-failed",
            Kind::ModelDsml => "model-dsml",
            Kind::StreamInterrupted => "stream-interrupted",
            Kind::ChannelReconnect => "channel-reconnect",
            Kind::CronFail => "cron-fail",
            Kind::Unknown => "unknown",
        }
    }

    /// 该 kind 的结构化字段规范（导出 legend / 文档 / 校验用）
    pub fn fields(&self) -> &'static [&'static str] {
        match self {
            Kind::Panic => &["message", "location", "frames"],
            Kind::Hang => &["stalled_secs"],
            Kind::CrashLoop => &["exit_code", "uptime_secs", "quick_failures"],
            Kind::SpawnFail => &["error"],
            Kind::TurnTimeout => &["budget_secs", "session"],
            Kind::ModelError => &["stage", "error"],
            Kind::ModelAllFailed => &["stage", "error"],
            Kind::ModelDsml => &["stream", "rescued"],
            Kind::StreamInterrupted => &["attempts", "error"],
            Kind::ChannelReconnect => &["channel", "reason"],
            Kind::CronFail => &["cron_id", "error"],
            Kind::Unknown => &[],
        }
    }

    /// 是否外部环境类（网络抖动/上游 API 故障/模型质量/cron 连带失败）：
    /// 默认**不采集**，免得刷屏干扰；`LYZBOT_INCIDENTS_EXTERNAL=1` 才记录（排查网络/上游问题时开）
    pub fn is_external(&self) -> bool {
        matches!(
            self,
            Kind::ModelError
                | Kind::ModelAllFailed
                | Kind::ModelDsml
                | Kind::StreamInterrupted
                | Kind::ChannelReconnect
                | Kind::CronFail
        )
    }

    pub fn all() -> &'static [Kind] {
        &[
            Kind::Panic,
            Kind::Hang,
            Kind::CrashLoop,
            Kind::SpawnFail,
            Kind::TurnTimeout,
            Kind::ModelError,
            Kind::ModelAllFailed,
            Kind::ModelDsml,
            Kind::StreamInterrupted,
            Kind::ChannelReconnect,
            Kind::CronFail,
        ]
    }
}

// ───────────────────────── 记录结构 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incident {
    #[serde(default)]
    pub ts: u64,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub node: String,
    #[serde(default)]
    pub fingerprint: String,
    /// 一行摘要（人读；参与指纹）
    #[serde(default)]
    pub summary: String,
    /// 结构化字段（各 kind 见 Kind::fields）
    #[serde(default)]
    pub fields: serde_json::Value,
}

/// 聚合后的一组（同 fingerprint）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Group {
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub first_ts: u64,
    #[serde(default)]
    pub last_ts: u64,
    /// 样例摘要
    #[serde(default)]
    pub summary: String,
    /// 样例结构化字段
    #[serde(default)]
    pub fields: serde_json::Value,
}

// ───────────────────────── 路径 / 工具 ─────────────────────────

pub fn incidents_dir(base: &Path) -> PathBuf {
    base.join("incidents")
}

pub fn jsonl_path(base: &Path) -> PathBuf {
    incidents_dir(base).join("incidents.jsonl")
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clamp_detail(s: &str) -> String {
    let t: String = s.chars().take(MAX_DETAIL).collect();
    t.replace(['\r', '\n'], " ")
}

fn norm_for_fp(s: &str) -> String {
    let mut out = String::new();
    let mut prev_hash = false;
    for c in s.chars().take(200) {
        if c.is_ascii_digit() {
            if !prev_hash {
                out.push('#');
                prev_hash = true;
            }
        } else {
            prev_hash = false;
            out.push(c);
        }
    }
    out
}

/// 故障指纹：kind + 归一化 summary 的 md5 前 12 hex（数字归一为 #，防“地址/端口/耗时”把同一坑分成多组）
pub fn fingerprint(kind: &str, summary: &str) -> String {
    use md5::{Digest, Md5};
    let d = format!("{:x}", Md5::digest(format!("{kind}|{}", norm_for_fp(summary))));
    d[..12].to_string()
}

fn throttle_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<std::collections::HashMap<String, u64>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn throttle_ok(fp: &str) -> bool {
    let mut g = throttle_map().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_unix();
    if let Some(&t) = g.get(fp) {
        if now.saturating_sub(t) < THROTTLE_SECS {
            return false;
        }
    }
    g.insert(fp.to_string(), now);
    true
}

#[cfg(test)]
pub fn reset_throttle() {
    throttle_map().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 故障记录里的会话标识脱敏：只留前缀（qq:c2c:… 之类），不把 openid/userid 写进 incidents
pub fn mask_session(s: &str) -> String {
    match s.split(':').take(2).collect::<Vec<_>>().as_slice() {
        [a, b] => format!("{a}:{b}:…"),
        _ => "…".to_string(),
    }
}

/// 外部环境类故障是否收集（默认关）：`LYZBOT_INCIDENTS_EXTERNAL=1` 开
pub fn external_enabled() -> bool {
    matches!(std::env::var("LYZBOT_INCIDENTS_EXTERNAL").ok().as_deref(), Some("1") | Some("true"))
}

/// 底层写盘：所有 record_* 最终都走这里（append JSONL；失败静默；同指纹 60s 节流）。
/// 外部环境类（Kind::is_external）默认丢弃，除非 LYZBOT_INCIDENTS_EXTERNAL=1。
pub fn record(base: &Path, kind: Kind, role: &str, summary: &str, fields: serde_json::Value) {
    if kind.is_external() && !external_enabled() {
        return;
    }
    let fp = fingerprint(kind.as_str(), summary);
    if !throttle_ok(&fp) {
        return;
    }
    let inc = Incident {
        ts: now_unix(),
        kind,
        role: role.to_string(),
        version: crate::update::current_version().to_string(),
        node: crate::link::local_hostname(),
        fingerprint: fp,
        summary: clamp_detail(summary),
        fields,
    };
    let p = jsonl_path(base);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(line) = serde_json::to_string(&inc) {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .and_then(|mut f| writeln!(f, "{line}"));
    }
}

// ───────────────────────── 各类故障的规范化记录入口 ─────────────────────────

pub fn record_panic(base: &Path, role: &str, message: &str, location: &str, frames: &[String]) {
    let summary = format!("{message} @ {location}");
    record(
        base,
        Kind::Panic,
        role,
        &summary,
        serde_json::json!({"message": clamp_detail(message), "location": location, "frames": frames}),
    );
}

pub fn record_hang(base: &Path, role: &str, stalled_secs: u64) {
    record(
        base,
        Kind::Hang,
        role,
        &format!("事件循环冻结（心跳停摆 >{stalled_secs}s）"),
        serde_json::json!({"stalled_secs": stalled_secs}),
    );
}

pub fn record_crash_loop(base: &Path, role: &str, exit_code: Option<i32>, uptime_secs: u64, quick_failures: usize) {
    record(
        base,
        Kind::CrashLoop,
        role,
        &format!(
            "exit code={} uptime={uptime_secs}s quick_failures={quick_failures}",
            exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        ),
        serde_json::json!({"exit_code": exit_code, "uptime_secs": uptime_secs, "quick_failures": quick_failures}),
    );
}

pub fn record_spawn_fail(base: &Path, role: &str, error: &str) {
    record(base, Kind::SpawnFail, role, error, serde_json::json!({"error": error}));
}

pub fn record_turn_timeout(base: &Path, session_raw: &str, budget_secs: u64) {
    let masked = mask_session(session_raw);
    record(
        base,
        Kind::TurnTimeout,
        "agent",
        &format!("单轮超过时间预算 {budget_secs}s 被强制收尾"),
        serde_json::json!({"budget_secs": budget_secs, "session": masked}),
    );
}

pub fn record_model_error(base: &Path, stage: &str, error: &str) {
    record(
        base,
        Kind::ModelError,
        "model",
        &format!("模型 API 重试耗尽（{stage}）: {error}"),
        serde_json::json!({"stage": stage, "error": clamp_detail(error)}),
    );
}

pub fn record_model_all_failed(base: &Path, stage: &str, error: &str) {
    record(
        base,
        Kind::ModelAllFailed,
        "model",
        &format!("{stage} 主+兜底全部失败: {error}"),
        serde_json::json!({"stage": stage, "error": clamp_detail(error)}),
    );
}

pub fn record_model_dsml(base: &Path, stream: bool, rescued: usize) {
    record(
        base,
        Kind::ModelDsml,
        "model",
        "模型把工具调用写进正文（DSML 标记），已抢救解析",
        serde_json::json!({"stream": stream, "rescued": rescued}),
    );
}

pub fn record_stream_interrupted(base: &Path, attempts: u32, error: &str) {
    record(
        base,
        Kind::StreamInterrupted,
        "model",
        &format!("流式中断重试耗尽: {error}"),
        serde_json::json!({"attempts": attempts, "error": clamp_detail(error)}),
    );
}

pub fn record_channel_reconnect(base: &Path, channel: &str, reason: &str) {
    record(
        base,
        Kind::ChannelReconnect,
        channel,
        &format!("channel {channel} 断开重连: {reason}"),
        serde_json::json!({"channel": channel, "reason": clamp_detail(reason)}),
    );
}

pub fn record_cron_fail(base: &Path, cron_id: i64, error: &str) {
    record(
        base,
        Kind::CronFail,
        "cron",
        &format!("cron 执行失败: {error}"),
        serde_json::json!({"cron_id": cron_id, "error": clamp_detail(error)}),
    );
}

// ───────────────────────── panic hook + hang 看门狗 ─────────────────────────

/// 进程角色（`lyzbot serve|qq|wecom|weixin|supervise ...` 的第一个参数）
fn role_from_argv() -> String {
    std::env::args()
        .nth(1)
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .unwrap_or_else(|| "lyzbot".into())
}

/// 全局 panic hook：任何 panic 都记一条 incident（含位置 + 自身栈帧摘要），再走原 hook（stderr 照旧）。
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(non-string payload)".into()
        };
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let frames: Vec<String> = bt
            .lines()
            .filter(|l| l.contains("lyzbot"))
            .filter(|l| !l.contains("Backtrace::force_capture"))
            .take(5)
            .map(|l| l.trim().to_string())
            .collect();
        record_panic(&crate::config::home_dir_default(), &role_from_argv(), &msg, &loc, &frames);
        prev(info);
    }));
}

/// 事件循环心跳看门狗（「卡死」探测）：tokio 侧每 2s 打一次心跳，独立 std 线程每 5s 检查；
/// 连续 30s 没心跳 = 事件循环冻结（运行时被阻塞/锁死/死循环）→ 记一条 `hang`。
/// 独立 OS 线程写盘不受 tokio 冻结影响。须在 tokio runtime 内调用（长驻角色进程开头）。
pub fn spawn_hang_watchdog(role: &str) {
    spawn_hang_watchdog_in(&crate::config::home_dir_default(), role);
}

/// 同 `spawn_hang_watchdog`，但显式指定数据目录（测试/多 profile 用；base 在启动时捕获，不受之后 env 变化影响）
pub fn spawn_hang_watchdog_in(base: &Path, role: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static HB: AtomicU64 = AtomicU64::new(0);
    let base = base.to_path_buf();
    let tick_secs: u64 = std::env::var("LYZBOT_WATCHDOG_TICK_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(5).max(1);
    let stall_secs: u64 = std::env::var("LYZBOT_WATCHDOG_STALL_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30).max(1);
    tokio::spawn(async {
        loop {
            HB.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
    let role = role.to_string();
    std::thread::Builder::new()
        .name("incident-watchdog".into())
        .spawn(move || {
            let base = base;
            let mut last = HB.load(Ordering::Relaxed);
            let mut stuck_since: Option<std::time::Instant> = None;
            let mut recorded = false;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(tick_secs));
                let cur = HB.load(Ordering::Relaxed);
                if cur == last {
                    let since = *stuck_since.get_or_insert_with(std::time::Instant::now);
                    if !recorded && since.elapsed().as_secs() >= stall_secs {
                        recorded = true;
                        record_hang(&base, &role, since.elapsed().as_secs());
                    }
                } else {
                    last = cur;
                    stuck_since = None;
                    recorded = false;
                }
            }
        })
        .ok();
}

// ───────────────────────── 读取 / 聚合 ─────────────────────────

/// 读 JSONL（取文件尾 <=MAX_READ_BYTES），按天数过滤
pub fn read_all(base: &Path, days: u64) -> Vec<Incident> {
    let p = jsonl_path(base);
    let Ok(meta) = std::fs::metadata(&p) else {
        return vec![];
    };
    let mut txt;
    if meta.len() > MAX_READ_BYTES {
        txt = String::new();
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(mut f) = std::fs::File::open(&p) {
            let start = meta.len() - MAX_READ_BYTES;
            if f.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = Vec::with_capacity(MAX_READ_BYTES as usize);
                let _ = f.read_to_end(&mut buf);
                txt = String::from_utf8_lossy(&buf).into_owned();
                // 丢掉第一行（可能被截半）
                if let Some(i) = txt.find('\n') {
                    txt = txt[i + 1..].to_string();
                }
            }
        }
    } else {
        txt = std::fs::read_to_string(&p).unwrap_or_default();
    }
    let cutoff = if days == 0 { 0 } else { now_unix().saturating_sub(days.saturating_mul(86400)) };
    txt.lines()
        .filter_map(|l| serde_json::from_str::<Incident>(l).ok())
        .filter(|i| i.ts >= cutoff)
        .map(|mut i| {
            if i.fingerprint.is_empty() {
                i.fingerprint = fingerprint(i.kind.as_str(), &i.summary);
            }
            i
        })
        .collect()
}

/// 按 fingerprint 聚合（count 降序）
pub fn group(incs: &[Incident]) -> Vec<Group> {
    let mut map: std::collections::HashMap<String, Group> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for i in incs {
        let e = map.entry(i.fingerprint.clone()).or_insert_with(|| {
            order.push(i.fingerprint.clone());
            Group {
                fingerprint: i.fingerprint.clone(),
                kind: i.kind.as_str().to_string(),
                first_ts: i.ts,
                last_ts: i.ts,
                summary: i.summary.clone(),
                fields: i.fields.clone(),
                ..Default::default()
            }
        });
        e.count += 1;
        e.first_ts = e.first_ts.min(i.ts);
        e.last_ts = e.last_ts.max(i.ts);
        if !i.role.is_empty() && !e.roles.contains(&i.role) {
            e.roles.push(i.role.clone());
        }
        if !i.version.is_empty() && !e.versions.contains(&i.version) {
            e.versions.push(i.version.clone());
        }
        if !i.node.is_empty() && !e.nodes.contains(&i.node) {
            e.nodes.push(i.node.clone());
        }
    }
    let mut out: Vec<Group> = order.into_iter().filter_map(|k| map.remove(&k)).collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_ts.cmp(&a.last_ts)));
    out
}

/// 本地聚合组
pub fn groups_of(base: &Path, days: u64) -> Vec<Group> {
    group(&read_all(base, days))
}

/// 跨节点合并：同 fingerprint 累加 count、并集 roles/versions/nodes、首末时间取极值
pub fn merge_groups(all: &[Group]) -> Vec<Group> {
    let mut map: std::collections::HashMap<String, Group> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for g in all {
        let e = map.entry(g.fingerprint.clone()).or_insert_with(|| {
            order.push(g.fingerprint.clone());
            let mut x = g.clone();
            x.count = 0;
            x.roles.clear();
            x.versions.clear();
            x.nodes.clear();
            x.first_ts = g.first_ts;
            x.last_ts = g.last_ts;
            x
        });
        e.count += g.count;
        if g.first_ts > 0 && (e.first_ts == 0 || g.first_ts < e.first_ts) {
            e.first_ts = g.first_ts;
        }
        e.last_ts = e.last_ts.max(g.last_ts);
        for r in &g.roles {
            if !e.roles.contains(r) {
                e.roles.push(r.clone());
            }
        }
        for v in &g.versions {
            if !e.versions.contains(v) {
                e.versions.push(v.clone());
            }
        }
        for n in &g.nodes {
            if !e.nodes.contains(n) {
                e.nodes.push(n.clone());
            }
        }
        if e.summary.is_empty() {
            e.summary = g.summary.clone();
        }
    }
    let mut out: Vec<Group> = order.into_iter().filter_map(|k| map.remove(&k)).collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_ts.cmp(&a.last_ts)));
    out
}

/// kind → 字段规范 legend（导出/文档用）
pub fn kind_legend() -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for k in Kind::all() {
        m.insert(
            k.as_str().to_string(),
            serde_json::json!({"fields": k.fields(), "external": k.is_external()}),
        );
    }
    serde_json::Value::Object(m)
}

/// 聚合 JSON（dashboard `/api/incidents` 与 `lyzbot incidents --json` 用）
pub fn summary_json(base: &Path, days: u64, limit: usize) -> serde_json::Value {
    let incs = read_all(base, days);
    let gs = group(&incs);
    let total: u64 = gs.iter().map(|g| g.count).sum();
    let uniq = gs.len();
    let shown: Vec<&Group> = gs.iter().take(limit.max(1)).collect();
    serde_json::json!({
        "schema": SCHEMA_VERSION,
        "ok": true,
        "node": crate::link::local_hostname(),
        "version": crate::update::current_version(),
        "generated_at": now_unix(),
        "days": days,
        "total": total,
        "uniq": uniq,
        "groups": shown,
    })
}

/// 文本报告（`lyzbot incidents` 用）
pub fn report_text(base: &Path, days: u64) -> String {
    let incs = read_all(base, days);
    let gs = group(&incs);
    if gs.is_empty() {
        return format!("无故障记录（最近 {days} 天；文件 {}）", jsonl_path(base).display());
    }
    let total: u64 = gs.iter().map(|g| g.count).sum();
    let mut out = format!("故障记录 {total} 条 / {uniq} 个指纹（最近 {days} 天）：\n", uniq = gs.len());
    for g in &gs {
        out.push_str(&format!(
            "  [{}] x{} {} role={} since={} last={}\n    {}\n    fields={}\n",
            g.fingerprint, g.count, g.kind, g.roles.join(","), g.first_ts, g.last_ts, g.summary, g.fields
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot-incident-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fingerprint_normalizes_numbers() {
        let a = fingerprint("panic", "timeout after 30s at port 1234");
        let b = fingerprint("panic", "timeout after 60s at port 9");
        assert_eq!(a, b, "数字应归一化");
        assert_eq!(a.len(), 12);
        let c = fingerprint("crash-loop", "timeout after 30s at port 1234");
        assert_ne!(a, c, "kind 不同指纹不同");
    }

    #[test]
    fn record_and_group_with_structured_fields() {
        reset_throttle();
        let d = tmpdir("grp");
        record_panic(&d, "wecom", "boom", "x.rs:10:2", &["f1".to_string()]);
        // 同指纹 60s 内被节流，不重复写
        record_panic(&d, "wecom", "boom", "x.rs:11:2", &[]);
        record_crash_loop(&d, "supervise", Some(1), 2, 1);
        let gs = groups_of(&d, 7);
        assert_eq!(gs.len(), 2);
        let pg = gs.iter().find(|g| g.kind == "panic").unwrap();
        assert_eq!(pg.count, 1, "同指纹应被节流");
        assert_eq!(pg.fields["location"], "x.rs:10:2");
        assert_eq!(pg.fields["message"], "boom");
        assert!(pg.fields["frames"].is_array());
        let cg = gs.iter().find(|g| g.kind == "crash-loop").unwrap();
        assert_eq!(cg.fields["exit_code"], 1);
        assert_eq!(cg.fields["uptime_secs"], 2);
        assert_eq!(read_all(&d, 7).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 合并成一个串行测试：hang 看门狗 / 外部类默认不记 / 全 kind 结构化字段——
    /// 这几项共享进程级 env 和指纹节流，并行跑会互相干扰（env 竞态 + 同指纹 60s 节流）
    #[tokio::test(flavor = "current_thread")]
    async fn watchdog_external_gating_and_all_kinds_serial() {
        // 1) hang 看门狗：阻塞唯一 worker 线程 → 独立 OS 线程看门狗应记 hang
        reset_throttle();
        let dh = tmpdir("hang");
        std::env::set_var("LYZBOT_WATCHDOG_TICK_SECS", "1");
        std::env::set_var("LYZBOT_WATCHDOG_STALL_SECS", "2");
        spawn_hang_watchdog_in(&dh, "test-role");
        std::thread::sleep(std::time::Duration::from_secs(6));
        std::env::remove_var("LYZBOT_WATCHDOG_TICK_SECS");
        std::env::remove_var("LYZBOT_WATCHDOG_STALL_SECS");
        let hs = groups_of(&dh, 1);
        assert!(
            hs.iter().any(|g| g.kind == "hang"
                && g.roles.contains(&"test-role".to_string())
                && g.fields["stalled_secs"].as_u64().unwrap_or(0) >= 2),
            "应记录 hang: {hs:?}"
        );

        // 2) 外部环境类默认不记；开了 LYZBOT_INCIDENTS_EXTERNAL=1 才记
        reset_throttle();
        std::env::remove_var("LYZBOT_INCIDENTS_EXTERNAL");
        let d = tmpdir("ext");
        record_channel_reconnect(&d, "qq", "ws closed");
        record_model_error(&d, "retry", "model api 500");
        record_cron_fail(&d, 7, "boom");
        assert!(groups_of(&d, 1).is_empty(), "外部类默认不应记录");
        record_hang(&d, "serve", 31);
        assert_eq!(groups_of(&d, 1).len(), 1, "自身问题类默认应记录");

        // 3) 全 kind 结构化字段齐备（外部类在 env 开启后）
        reset_throttle();
        std::env::set_var("LYZBOT_INCIDENTS_EXTERNAL", "1");
        let dk = tmpdir("kinds");
        record_hang(&dk, "serve", 31);
        record_spawn_fail(&dk, "wecom", "No such file");
        record_turn_timeout(&dk, "qq:c2c:18E1BDD1", 900);
        record_model_error(&dk, "retry", "model api 500");
        record_model_all_failed(&dk, "chat", "timeout");
        record_model_dsml(&dk, false, 2);
        record_stream_interrupted(&dk, 3, "eof");
        record_channel_reconnect(&dk, "qq", "ws closed");
        record_cron_fail(&dk, 7, "boom");
        std::env::remove_var("LYZBOT_INCIDENTS_EXTERNAL");
        let gs = groups_of(&dk, 1);
        assert_eq!(gs.len(), 9);
        for g in &gs {
            assert!(g.fields.is_object(), "{} 应有结构化 fields", g.kind);
            assert!(!g.summary.is_empty(), "{} 应有 summary", g.kind);
            let k: Kind = serde_json::from_value(serde_json::json!(g.kind)).unwrap();
            for f in k.fields() {
                assert!(g.fields.get(*f).is_some(), "{} 缺字段 {}", g.kind, f);
            }
        }
        let tt = gs.iter().find(|g| g.kind == "turn-timeout").unwrap();
        assert_eq!(tt.fields["session"], "qq:c2c:…");
        assert!(!serde_json::to_string(&gs).unwrap().contains("18E1BDD1"));
        let _ = std::fs::remove_dir_all(&dh);
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&dk);
    }

    #[test]
    fn legacy_line_without_fields_still_reads() {
        let d = tmpdir("legacy");
        std::fs::create_dir_all(incidents_dir(&d)).unwrap();
        std::fs::write(
            jsonl_path(&d),
            "{\"ts\":1,\"kind\":\"panic\",\"role\":\"x\",\"detail\":\"old style\",\"fingerprint\":\"abc\"}\n",
        )
        .unwrap();
        let v = read_all(&d, 0);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].kind, Kind::Panic);
        assert!(v[0].summary.is_empty());
        // 未知 kind → Unknown
        std::fs::write(jsonl_path(&d), "{\"ts\":1,\"kind\":\"weird-future-kind\",\"summary\":\"s\"}\n").unwrap();
        let v = read_all(&d, 0);
        assert_eq!(v[0].kind, Kind::Unknown);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn summary_json_shape() {
        reset_throttle();
        let d = tmpdir("sum");
        record_hang(&d, "serve", 31);
        let v = summary_json(&d, 7, 10);
        assert_eq!(v["schema"], SCHEMA_VERSION);
        assert_eq!(v["ok"], true);
        assert_eq!(v["uniq"], 1);
        assert_eq!(v["total"], 1);
        assert_eq!(v["groups"][0]["fields"]["stalled_secs"], 31);
        assert!(v["node"].is_string());
    }

    #[test]
    fn kind_legend_covers_all_kinds() {
        let lg = kind_legend();
        for k in Kind::all() {
            assert!(lg.get(k.as_str()).is_some(), "legend 缺 {}", k.as_str());
            assert!(!k.fields().is_empty());
        }
        assert_eq!(Kind::Panic.as_str(), "panic");
        assert_eq!(serde_json::to_value(Kind::ModelAllFailed).unwrap(), "model-all-failed");
    }

    #[test]
    fn merge_groups_sums_counts() {
        let a = Group { fingerprint: "f1".into(), kind: "panic".into(), count: 2, roles: vec!["wecom".into()], versions: vec!["0.6.3".into()], nodes: vec!["n1".into()], first_ts: 100, last_ts: 200, summary: "s".into(), fields: serde_json::json!({"message":"s"}) };
        let b = Group { fingerprint: "f1".into(), kind: "panic".into(), count: 3, roles: vec!["qq".into()], versions: vec!["0.6.2".into()], nodes: vec!["n2".into()], first_ts: 50, last_ts: 150, summary: "s2".into(), fields: serde_json::json!({"message":"s2"}) };
        let m = merge_groups(&[a, b]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].count, 5);
        assert_eq!(m[0].first_ts, 50);
        assert_eq!(m[0].last_ts, 200);
        assert_eq!(m[0].nodes, vec!["n1", "n2"]);
        assert_eq!(m[0].roles.len(), 2);
        assert_eq!(m[0].versions.len(), 2);
    }

    #[test]
    fn mask_session_keeps_channel_prefix() {
        assert_eq!(mask_session("qq:c2c:18E1BDD138D1A0314167A181B57F7F57"), "qq:c2c:…");
        assert_eq!(mask_session("wecom:single:zhangsan"), "wecom:single:…");
        assert_eq!(mask_session("local"), "…");
    }

}
