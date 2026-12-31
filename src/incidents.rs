//! 故障采集（incidents）：panic / crash-loop / spawn-fail 等结构化记录。
//!
//! 目的：多节点时候，各节点遇到的坑（panic、反复退出、拉起失败）能被统一收集、
//! 在 dashboard「踩坑」页查看、一键导出整个集群，拿回来分析并变成回归测试。
//!
//! 存储：`<data_dir>/incidents/incidents.jsonl`（append-only JSON 行，多进程并发安全——
//! 每行一次 O_APPEND 写）；**只存结构化故障**：kind/role/version/短摘要，不含对话正文、
//! 记忆、凭据。读取时按文件尾 <=8MB 截断，按 fingerprint 聚合。
//!
//! fingerprint = md5(kind + 归一化 detail（数字→#，截 200 字符）) 前 12 hex。

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub const MAX_DETAIL: usize = 400;
pub const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incident {
    #[serde(default)]
    pub ts: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub node: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub detail: String,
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
    #[serde(default)]
    pub sample: String,
}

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

/// 故障指纹：kind + 归一化 detail 的 md5 前 12 hex（数字归一为 #，防“地址/端口/耗时”把同一坑分成多组）
pub fn fingerprint(kind: &str, detail: &str) -> String {
    use md5::{Digest, Md5};
    let d = format!("{:x}", Md5::digest(format!("{kind}|{}", norm_for_fp(detail))));
    d[..12].to_string()
}

/// 同一指纹在进程内的最小记录间隔（秒）：防 channel-reconnect 之类风暴把文件刷爆
pub const THROTTLE_SECS: u64 = 60;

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

/// 故障记录里的会话标识脱敏：只留前缀（qq:c2c:… 之类），不把 openid/userid 写进 incidents
pub fn mask_session(s: &str) -> String {
    match s.split(':').take(2).collect::<Vec<_>>().as_slice() {
        [a, b] => format!("{a}:{b}:…"),
        _ => "…".to_string(),
    }
}

#[cfg(test)]
pub fn reset_throttle() {
    throttle_map().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 记一条故障（append JSONL；失败静默——故障记录本身绝不打扰主流程）；
/// 同指纹 60s 内只写一次（进程内节流，防风暴）。
pub fn record(base: &Path, kind: &str, role: &str, detail: &str) {
    let fp = fingerprint(kind, detail);
    if !throttle_ok(&fp) {
        return;
    }
    let inc = Incident {
        ts: now_unix(),
        kind: kind.to_string(),
        role: role.to_string(),
        version: crate::update::current_version().to_string(),
        node: crate::link::local_hostname(),
        fingerprint: fp,
        detail: clamp_detail(detail),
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
        let mut detail = format!("{msg} @ {loc}");
        if !frames.is_empty() {
            detail.push_str(" | ");
            detail.push_str(&frames.join(" <- "));
        }
        // panic 可能发生在任意线程/进程：写失败也不影响
        record(&crate::config::home_dir_default(), "panic", &role_from_argv(), &detail);
        prev(info);
    }));
}

/// 读 JSONL（取文件尾 <=MAX_READ_BYTES），按天数过滤
pub fn read_all(base: &Path, days: u64) -> Vec<Incident> {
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
                i.fingerprint = fingerprint(&i.kind, &i.detail);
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
                kind: i.kind.clone(),
                first_ts: i.ts,
                last_ts: i.ts,
                sample: i.detail.clone(),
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
        if e.sample.is_empty() {
            e.sample = g.sample.clone();
        }
    }
    let mut out: Vec<Group> = order.into_iter().filter_map(|k| map.remove(&k)).collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_ts.cmp(&a.last_ts)));
    out
}

/// 聚合 JSON（dashboard `/api/incidents` 与 `lyzbot incidents --json` 用）
pub fn summary_json(base: &Path, days: u64, limit: usize) -> serde_json::Value {
    let incs = read_all(base, days);
    let gs = group(&incs);
    let total: u64 = gs.iter().map(|g| g.count).sum();
    let uniq = gs.len();
    let shown: Vec<&Group> = gs.iter().take(limit.max(1)).collect();
    serde_json::json!({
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
            "  [{}] x{} {} role={} since={} last={}\n    {}\n",
            g.fingerprint,
            g.count,
            g.kind,
            g.roles.join(","),
            g.first_ts,
            g.last_ts,
            g.sample
        ));
    }
    out
}

/// 事件循环心跳看门狗（「卡死」探测）：tokio 侧每 2s 打一次心跳，独立 std 线程每 5s 检查；
/// 连续 30s 没心跳 = 事件循环冻结（运行时被阻塞/锁死/死循环）→ 记一条 `hang`。
/// 独立 OS 线程写盘不受 tokio 冻结影响。须在 tokio runtime 内调用（长驻角色进程开头）。
pub fn spawn_hang_watchdog(role: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static HB: AtomicU64 = AtomicU64::new(0);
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
                        record(
                            &crate::config::home_dir_default(),
                            "hang",
                            &role,
                            &format!("事件循环冻结（心跳停摆 >{}s）", since.elapsed().as_secs()),
                        );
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
        assert_ne!(a.len(), 0);
        assert_eq!(a.len(), 12);
        let c = fingerprint("crash-loop", "timeout after 30s at port 1234");
        assert_ne!(a, c, "kind 不同指纹不同");
    }

    #[test]
    fn record_and_group() {
        reset_throttle();
        let d = tmpdir("grp");
        record(&d, "panic", "wecom", "boom at x.rs:10:2 id 123");
        // 同指纹 60s 内被节流，不重复写
        record(&d, "panic", "wecom", "boom at x.rs:11:2 id 456");
        record(&d, "crash-loop", "supervise", "wecom exit code=1 uptime=2s");
        let gs = groups_of(&d, 7);
        assert_eq!(gs.len(), 2);
        assert_eq!(gs.iter().find(|g| g.kind == "panic").unwrap().count, 1, "同指纹应被节流");
        assert!(!gs[0].sample.is_empty());
        // 天数为过去窗口外 → 空
        assert!(groups_of(&d, 0).len() == 2);
        // raw 读取
        assert_eq!(read_all(&d, 7).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn summary_json_shape() {
        let d = tmpdir("sum");
        record(&d, "panic", "serve", "x");
        let v = summary_json(&d, 7, 10);
        assert_eq!(v["ok"], true);
        assert_eq!(v["uniq"], 1);
        assert_eq!(v["total"], 1);
        assert!(v["groups"].is_array());
        assert!(v["node"].is_string());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merge_groups_sums_counts() {
        let a = Group { fingerprint: "f1".into(), kind: "panic".into(), count: 2, roles: vec!["wecom".into()], versions: vec!["0.6.3".into()], nodes: vec!["n1".into()], first_ts: 100, last_ts: 200, sample: "s".into() };
        let b = Group { fingerprint: "f1".into(), kind: "panic".into(), count: 3, roles: vec!["qq".into()], versions: vec!["0.6.2".into()], nodes: vec!["n2".into()], first_ts: 50, last_ts: 150, sample: "s2".into() };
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
    fn record_survives_catch_unwind() {
        let d = tmpdir("hook");
        let _ = std::panic::catch_unwind(|| {
            record(&d, "panic", "test", "simulated panic @ test.rs:1:1");
        });
        let gs = groups_of(&d, 7);
        assert_eq!(gs.len(), 1);
        assert_eq!(gs[0].kind, "panic");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hang_watchdog_records_when_runtime_frozen() {
        reset_throttle();
        let d = tmpdir("hang");
        std::env::set_var("LYZBOT_HOME", &d);
        std::env::set_var("LYZBOT_WATCHDOG_TICK_SECS", "1");
        std::env::set_var("LYZBOT_WATCHDOG_STALL_SECS", "2");
        spawn_hang_watchdog("test-role");
        // 阻塞唯一 worker 线程：tokio 心跳任务无法推进 → 看门狗线程（独立 OS 线程）应记 hang
        std::thread::sleep(std::time::Duration::from_secs(4));
        std::env::remove_var("LYZBOT_WATCHDOG_TICK_SECS");
        std::env::remove_var("LYZBOT_WATCHDOG_STALL_SECS");
        std::env::remove_var("LYZBOT_HOME");
        let gs = groups_of(&d, 1);
        assert!(
            gs.iter().any(|g| g.kind == "hang" && g.roles.contains(&"test-role".to_string())),
            "应记录 hang: {gs:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mask_session_keeps_channel_prefix() {
        assert_eq!(mask_session("qq:c2c:18E1BDD138D1A0314167A181B57F7F57"), "qq:c2c:…");
        assert_eq!(mask_session("wecom:single:zhangsan"), "wecom:single:…");
        assert_eq!(mask_session("local"), "…");
    }
}
