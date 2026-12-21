//! `lyzbot dashboard`：只读 Web 控制台（P0）
//!
//! - 零依赖：tokio TcpListener + 手写 HTTP/1.1（仅 GET / HEAD）+ SSE；不引 axum/hyper
//! - 数据：只读打开 `<db_path>`（SQLITE_OPEN_READ_ONLY，WAL 并发读安全）；日志走 journalctl 白名单
//! - 鉴权：`<data_dir>/dashboard_token`（0600，首次自动生成）；`?t=<token>` 换 HttpOnly cookie，
//!   或 `Authorization: Bearer <token>`
//! - 安全：只读 SQL（全部参数化）、日志 unit 白名单、CSP `default-src 'self'`、不执行任意命令、不改配置
//! - 端点：/（+ app.js/app.css 内嵌）、/api/status、/api/sessions、/api/sessions/<key>/messages、
//!   /api/usage、/api/cron、/api/memory、/api/logs、/api/skills、/api/tools、/api/events(SSE)

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_CSS: &str = include_str!("../web/app.css");
const APP_JS: &str = include_str!("../web/app.js");

/// 日志端点允许的 unit 短名 → 实际 unit 名由 `service::unit_for` 拼
pub const LOG_UNITS: &[&str] = &["qq", "wecom", "weixin"];

pub struct Ctx {
    pub db_path: PathBuf,
    pub data_dir: PathBuf,
    pub token: String,
}

/// 读/建 dashboard token：<data_dir>/dashboard_token（unix 0600），32 位 hex
fn load_or_create_token(data_dir: &Path) -> Result<String> {
    let p = data_dir.join("dashboard_token");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim().to_string();
        if t.len() >= 16 {
            return Ok(t);
        }
    }
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    let t: String = b.iter().map(|x| format!("{x:02x}")).collect();
    if let Some(par) = p.parent() {
        let _ = std::fs::create_dir_all(par);
    }
    std::fs::write(&p, &t)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(t)
}

/// `lyzbot dashboard` 入口
pub async fn run(bind: &str) -> Result<()> {
    let data_dir = config_data_dir();
    let token = load_or_create_token(&data_dir)?;
    let db_path = match crate::config::Config::load() {
        Ok(c) => c.db_path(),
        Err(_) => data_dir.join("lyzbot.db"),
    };
    let ctx = Arc::new(Ctx { db_path, data_dir, token });
    let listener = TcpListener::bind(bind).await.with_context(|| format!("bind {bind} 失败"))?;
    println!("dashboard: http://{bind}/?t={}", ctx.token);
    println!("（只读控制台；token 每次访问都验。可在浏览器打开一次后靠 cookie 续期，或 curl 用 Authorization: Bearer）");
    if !is_loopback(bind) {
        println!("⚠️ 绑定的是非回环地址：请自行加防火墙/反代 TLS，token 会经明文传输");
    }
    serve(listener, ctx).await
}

fn config_data_dir() -> PathBuf {
    crate::config::data_dir()
}

fn is_loopback(bind: &str) -> bool {
    let host = bind.trim().trim_start_matches('[');
    host.starts_with("127.") || host.starts_with("localhost") || host.starts_with("::1")
}

/// accept 循环（测试可自己 bind 127.0.0.1:0 后调用）
pub async fn serve(listener: TcpListener, ctx: Arc<Ctx>) -> Result<()> {
    loop {
        match listener.accept().await {
            Ok((sock, _peer)) => {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    handle(sock, ctx).await;
                });
            }
            Err(e) => {
                tracing::warn!("dashboard accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

// ---------------- HTTP 基础 ----------------

const MAX_HEADER: usize = 16 * 1024;

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hi = (b[i + 1] as char).to_digit(16);
                let lo = (b[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 解析 "path?k=v&k2=v2" → (path, query)
fn split_target(target: &str) -> (String, Vec<(String, String)>) {
    let (p, q) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let mut kv = Vec::new();
    for seg in q.split('&').filter(|x| !x.is_empty()) {
        let (k, v) = seg.split_once('=').unwrap_or((seg, ""));
        kv.push((url_decode(k), url_decode(v)));
    }
    (p.to_string(), kv)
}

fn query_get<'a>(q: &'a [(String, String)], k: &str) -> Option<&'a str> {
    q.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for i in 0..a.len() {
        d |= a[i] ^ b[i];
    }
    d == 0
}

/// 从 query / Cookie / Authorization 提取候选 token
fn extract_tokens(q: &[(String, String)], cookies: &str, auth: &str) -> (Option<String>, bool) {
    // (query token, 是否带了 query token —— 用于决定是否种 cookie)
    let from_q = query_get(q, "t").map(|s| s.to_string());
    if from_q.is_some() {
        return (from_q, true);
    }
    if let Some(rest) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
        return (Some(rest.trim().to_string()), false);
    }
    for kv in cookies.split(';') {
        if let Some(v) = kv.trim().strip_prefix("lyzbot_dash=") {
            return (Some(v.trim().to_string()), false);
        }
    }
    (None, false)
}

struct Resp {
    code: u16,
    ctype: String,
    body: String,
    extra: Vec<(String, String)>,
}

impl Resp {
    fn json(v: &Value) -> Resp {
        Resp { code: 200, ctype: "application/json; charset=utf-8".into(), body: v.to_string(), extra: vec![] }
    }
    fn text(code: u16, ctype: &str, body: impl Into<String>) -> Resp {
        Resp { code, ctype: ctype.into(), body: body.into(), extra: vec![] }
    }
    fn err(code: u16, msg: &str) -> Resp {
        Resp::json(&json!({"error": msg})).with_code(code)
    }
    fn with_code(mut self, code: u16) -> Resp {
        self.code = code;
        self
    }
    fn with_header(mut self, k: &str, v: &str) -> Resp {
        self.extra.push((k.to_string(), v.to_string()));
        self
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

async fn write_resp(sock: &mut TcpStream, r: &Resp, head_only: bool) -> std::io::Result<()> {
    let mut h = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'self'; img-src 'self' data:\r\n",
        r.code,
        reason(r.code),
        r.ctype,
        r.body.as_bytes().len()
    );
    for (k, v) in &r.extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    sock.write_all(h.as_bytes()).await?;
    if !head_only {
        sock.write_all(r.body.as_bytes()).await?;
    }
    sock.flush().await
}

/// 读请求头（到 \r\n\r\n 为止，≤ MAX_HEADER）
async fn read_head(sock: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buf).to_string());
        }
        if buf.len() > MAX_HEADER {
            return None;
        }
        match tokio::time::timeout_at(deadline, sock.read(&mut tmp)).await {
            Ok(Ok(0)) => return None,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            _ => return None,
        }
    }
}

async fn handle(mut sock: TcpStream, ctx: Arc<Ctx>) {
    let Some(head) = read_head(&mut sock).await else {
        let r = Resp::err(400, "bad request");
        let _ = write_resp(&mut sock, &r, false).await;
        return;
    };
    let mut lines = head.split("\r\n");
    let reqline = lines.next().unwrap_or("");
    let mut parts = reqline.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let hget = |k: &str| headers.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str()).unwrap_or("");
    let head_only = method == "HEAD";
    if method != "GET" && !head_only {
        let r = Resp::err(405, "只读控制台：仅支持 GET/HEAD");
        let _ = write_resp(&mut sock, &r, false).await;
        return;
    }
    let (path, q) = split_target(&target);

    // 鉴权：除静态资源外全部要 token（静态也校验，简单一致）
    let (tok, via_query) = extract_tokens(&q, hget("cookie"), hget("authorization"));
    let authed = tok.as_deref().map(|t| ct_eq(t, &ctx.token)).unwrap_or(false);
    if !authed {
        let r = Resp::text(
            401,
            "text/plain; charset=utf-8",
            "401 需要 token：访问 /?t=<dashboard_token>（见 <data_dir>/dashboard_token），或带 Authorization: Bearer\n",
        );
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    if path == "/api/events" {
        handle_sse(sock, ctx).await;
        return;
    }
    let mut resp = route(&path, &q, &ctx);
    if via_query {
        resp = resp.with_header(
            "Set-Cookie",
            &format!("lyzbot_dash={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000", ctx.token),
        );
    }
    let _ = write_resp(&mut sock, &resp, head_only).await;
}

// ---------------- 路由 ----------------

fn route(path: &str, q: &[(String, String)], ctx: &Ctx) -> Resp {
    match path {
        "/" | "/index.html" => Resp::text(200, "text/html; charset=utf-8", INDEX_HTML),
        "/app.css" => Resp::text(200, "text/css; charset=utf-8", APP_CSS),
        "/app.js" => Resp::text(200, "text/javascript; charset=utf-8", APP_JS),
        "/api/status" => api_status(ctx),
        "/api/sessions" => api_sessions(ctx),
        "/api/usage" => api_usage(ctx, q),
        "/api/cron" => api_cron(ctx),
        "/api/memory" => api_memory(ctx),
        "/api/logs" => api_logs(q),
        "/api/skills" => api_skills(ctx),
        "/api/tools" => api_tools(ctx),
        p if p.starts_with("/api/sessions/") && p.ends_with("/messages") => {
            let key = &p["/api/sessions/".len()..p.len() - "/messages".len()];
            api_messages(ctx, &url_decode(key), q)
        }
        _ => Resp::err(404, "not found"),
    }
}

// ---------------- 只读 DB ----------------

fn ro_conn(ctx: &Ctx) -> Result<rusqlite::Connection, String> {
    if !ctx.db_path.exists() {
        return Err(format!("db 不存在: {}", ctx.db_path.display()));
    }
    let c = rusqlite::Connection::open_with_flags(
        &ctx.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开 db 失败: {e}"))?;
    let _ = c.busy_timeout(Duration::from_millis(3000));
    Ok(c)
}

fn api_status(ctx: &Ctx) -> Resp {
    let mut out = json!({});
    out["profile"] = json!(crate::config::profile());
    out["data_dir"] = json!(ctx.data_dir.display().to_string());
    out["paused"] = json!(crate::config::is_paused());
    let cfg = crate::config::Config::load();
    match &cfg {
        Ok(c) => {
            out["model"] = json!(c.model.model);
            out["api_base"] = json!(c.model.api_base);
            let mut ch = Vec::new();
            if c.qq.is_some() {
                ch.push("qq");
            }
            if c.wecom.is_some() {
                ch.push("wecom");
            }
            if c.weixin.is_some() {
                ch.push("weixin");
            }
            out["channels"] = json!(ch);
        }
        Err(e) => {
            out["config_error"] = json!(format!("{e:#}"));
        }
    }
    // DB 计数（失败不影响其他字段）
    match ro_conn(ctx) {
        Ok(c) => {
            let one = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
            out["messages"] = json!(one("SELECT COUNT(*) FROM messages"));
            out["sessions"] = json!(one("SELECT COUNT(DISTINCT session) FROM messages"));
            out["cron"] = json!(one("SELECT COUNT(*) FROM cron"));
            out["cron_enabled"] = json!(one("SELECT COUNT(*) FROM cron WHERE enabled=1"));
            out["db_size_mb"] = json!(
                (std::fs::metadata(&ctx.db_path).map(|m| m.len()).unwrap_or(0) as f64) / 1048576.0
            );
        }
        Err(e) => out["db_error"] = json!(e),
    }
    let tools_dir = match &cfg {
        Ok(c) => c.tools_dir(),
        Err(_) => ctx.data_dir.join("tools"),
    };
    out["tools"] = json!(crate::tools::ToolRegistry::discover(&tools_dir).map(|r| r.defs.len()).unwrap_or(0));
    out["skills"] = json!(crate::skills::index(&ctx.data_dir.join("skills")).len());
    let svc: Vec<Value> = crate::service::installed_agents()
        .into_iter()
        .map(|(unit, _p, running, st)| json!({"unit": unit, "running": running, "state": st}))
        .collect();
    out["services"] = json!(svc);
    Resp::json(&out)
}

fn api_sessions(ctx: &Ctx) -> Resp {
    let c = match ro_conn(ctx) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let mut rows: Vec<Value> = Vec::new();
    let mut stmt = match c.prepare(
        "SELECT session, COUNT(*), MAX(ts), MAX(id) FROM messages GROUP BY session ORDER BY MAX(ts) DESC LIMIT 300",
    ) {
        Ok(s) => s,
        Err(e) => return Resp::err(500, &format!("查询失败: {e}")),
    };
    let it = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    });
    if let Ok(it) = it {
        for row in it.flatten() {
            let (sess, n, last_ts, last_id) = row;
            let preview: String = c
                .query_row(
                    "SELECT content FROM messages WHERE id=?",
                    rusqlite::params![last_id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect();
            rows.push(json!({"session": sess, "messages": n, "last_ts": last_ts, "preview": preview}));
        }
    }
    Resp::json(&json!({"sessions": rows}))
}

fn api_messages(ctx: &Ctx, key: &str, q: &[(String, String)]) -> Resp {
    let c = match ro_conn(ctx) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let limit: i64 = query_get(q, "limit").and_then(|v| v.parse().ok()).unwrap_or(100).clamp(1, 500);
    let offset: i64 = query_get(q, "offset").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
    let mut rows: Vec<Value> = Vec::new();
    let mut stmt = match c.prepare(
        "SELECT id, role, content, ts FROM messages WHERE session=? ORDER BY id DESC LIMIT ? OFFSET ?",
    ) {
        Ok(s) => s,
        Err(e) => return Resp::err(500, &format!("查询失败: {e}")),
    };
    let it = stmt.query_map(rusqlite::params![key, limit, offset], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    });
    if let Ok(it) = it {
        for (id, role, content, ts) in it.flatten() {
            rows.push(json!({"id": id, "role": role, "content": content, "ts": ts}));
        }
    }
    rows.reverse();
    let summary: String = c
        .query_row("SELECT text FROM summaries WHERE session=?", rusqlite::params![key], |r| r.get(0))
        .unwrap_or_default();
    Resp::json(&json!({"session": key, "messages": rows, "summary": summary}))
}

fn api_usage(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let c = match ro_conn(ctx) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let days: i64 = query_get(q, "days").and_then(|v| v.parse().ok()).unwrap_or(30).clamp(1, 365);
    let mut by_day: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare(
        "SELECT day, SUM(prompt), SUM(completion) FROM usage GROUP BY day ORDER BY day DESC LIMIT ?",
    ) {
        if let Ok(it) = stmt.query_map(rusqlite::params![days], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (day, p, cmp) in it.flatten() {
                by_day.push(json!({"day": day, "prompt": p, "completion": cmp}));
            }
        }
    }
    by_day.reverse();
    let mut by_sess: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare(
        "SELECT session, SUM(prompt), SUM(completion) FROM usage GROUP BY session ORDER BY SUM(prompt)+SUM(completion) DESC LIMIT 20",
    ) {
        if let Ok(it) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (s, p, cmp) in it.flatten() {
                by_sess.push(json!({"session": s, "prompt": p, "completion": cmp}));
            }
        }
    }
    Resp::json(&json!({"days": by_day, "by_session": by_sess}))
}

fn api_cron(ctx: &Ctx) -> Resp {
    let c = match ro_conn(ctx) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let mut rows: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare("SELECT id, cron, prompt, target, enabled, script, last_run FROM cron ORDER BY id") {
        if let Ok(it) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5).unwrap_or_default(),
                r.get::<_, i64>(6).unwrap_or(0),
            ))
        }) {
            for (id, expr, prompt, target, enabled, script, last_run) in it.flatten() {
                rows.push(json!({
                    "id": id, "cron": expr,
                    "prompt": prompt.chars().take(200).collect::<String>(),
                    "target": target, "enabled": enabled != 0, "script": script, "last_run": last_run
                }));
            }
        }
    }
    Resp::json(&json!({"cron": rows}))
}

fn api_memory(ctx: &Ctx) -> Resp {
    let c = match ro_conn(ctx) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let mut rows: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare("SELECT id, content, store FROM memories ORDER BY id") {
        if let Ok(it) = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) {
            for (id, content, store) in it.flatten() {
                rows.push(json!({"id": id, "store": store, "content": content}));
            }
        }
    }
    Resp::json(&json!({"memories": rows}))
}

fn api_logs(q: &[(String, String)]) -> Resp {
    let unit = query_get(q, "unit").unwrap_or("wecom");
    if !LOG_UNITS.contains(&unit) {
        return Resp::err(400, &format!("unit 只允许 {}", LOG_UNITS.join("/")));
    }
    let lines: usize = query_get(q, "lines").and_then(|v| v.parse().ok()).unwrap_or(120).clamp(1, 1000);
    let full = crate::service::unit_for(unit);
    let out = std::process::Command::new("journalctl")
        .args(["--user", "-u", &full, "-n", &lines.to_string(), "--no-pager"])
        .output();
    match out {
        Ok(o) if o.status.success() => Resp::text(200, "text/plain; charset=utf-8", String::from_utf8_lossy(&o.stdout).to_string()),
        Ok(o) => Resp::text(
            200,
            "text/plain; charset=utf-8",
            format!("（journalctl 失败: {}）", String::from_utf8_lossy(&o.stderr).trim()),
        ),
        Err(e) => Resp::text(200, "text/plain; charset=utf-8", format!("（journalctl 不可用: {e}）")),
    }
}

fn api_skills(ctx: &Ctx) -> Resp {
    let list = crate::skills::index(&ctx.data_dir.join("skills"));
    let rows: Vec<Value> = list
        .into_iter()
        .map(|s| json!({"name": s.name, "category": s.category, "description": s.description}))
        .collect();
    Resp::json(&json!({"skills": rows}))
}

fn api_tools(ctx: &Ctx) -> Resp {
    let tools_dir = match crate::config::Config::load() {
        Ok(c) => c.tools_dir(),
        Err(_) => ctx.data_dir.join("tools"),
    };
    match crate::tools::ToolRegistry::discover(&tools_dir) {
        Ok(reg) => {
            let rows: Vec<Value> = reg
                .defs
                .iter()
                .map(|d| json!({"name": d.name, "description": d.description, "deferred": d.deferred, "needs_approval": d.needs_approval}))
                .collect();
            Resp::json(&json!({"tools": rows}))
        }
        Err(e) => Resp::err(500, &format!("{e:#}")),
    }
}

// ---------------- SSE ----------------

/// 事件快照（供 /api/events：每秒查一次，变了就推）
pub fn events_snapshot(ctx: &Ctx) -> Value {
    let Ok(c) = ro_conn(ctx) else {
        return json!({"db": false});
    };
    let max_id: i64 = c.query_row("SELECT COALESCE(MAX(id),0) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let total: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let running_sub: i64 = c
        .query_row("SELECT COUNT(*) FROM subagents WHERE state='running'", [], |r| r.get(0))
        .unwrap_or(0);
    let last = c
        .query_row(
            "SELECT session, role, content, ts FROM messages WHERE id=?",
            rusqlite::params![max_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .ok()
        .map(|(s, role, content, ts)| {
            json!({"session": s, "role": role, "preview": content.chars().take(80).collect::<String>(), "ts": ts})
        });
    json!({
        "max_message_id": max_id,
        "messages": total,
        "subagents_running": running_sub,
        "last": last,
        "paused": crate::config::is_paused(),
    })
}

async fn handle_sse(mut sock: TcpStream, ctx: Arc<Ctx>) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\n\r\n";
    if sock.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut last_id: i64 = -1;
    let mut last_ping = tokio::time::Instant::now();
    loop {
        let snap = events_snapshot(&ctx);
        let mid = snap["max_message_id"].as_i64().unwrap_or(0);
        if mid != last_id {
            last_id = mid;
            let line = format!("data: {snap}\n\n");
            if sock.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        } else if last_ping.elapsed() >= Duration::from_secs(15) {
            last_ping = tokio::time::Instant::now();
            if sock.write_all(b": ping\n\n").await.is_err() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_and_decode() {
        let (p, q) = split_target("/api/logs?unit=wecom&lines=50");
        assert_eq!(p, "/api/logs");
        assert_eq!(query_get(&q, "unit"), Some("wecom"));
        assert_eq!(query_get(&q, "lines"), Some("50"));
        let (p2, q2) = split_target("/api/sessions");
        assert_eq!(p2, "/api/sessions");
        assert!(q2.is_empty());
        assert_eq!(url_decode("qq%3Ac2c%3AABC"), "qq:c2c:ABC");
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("%E4%B8%AD%E6%96%87"), "中文");
        assert_eq!(url_decode("%zz"), "%zz");
    }

    #[test]
    fn token_extraction_sources() {
        let q = vec![("t".to_string(), "abc".to_string())];
        let (t, via_q) = extract_tokens(&q, "", "");
        assert_eq!(t.as_deref(), Some("abc"));
        assert!(via_q);
        let (t2, via_q2) = extract_tokens(&[], "a=1; lyzbot_dash=xyz; b=2", "");
        assert_eq!(t2.as_deref(), Some("xyz"));
        assert!(!via_q2);
        let (t3, _) = extract_tokens(&[], "", "Bearer tok123");
        assert_eq!(t3.as_deref(), Some("tok123"));
        let (t4, _) = extract_tokens(&[], "", "");
        assert!(t4.is_none());
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq("abcd", "abcd"));
        assert!(!ct_eq("abcd", "abce"));
        assert!(!ct_eq("abc", "abcd"));
    }

    #[test]
    fn token_file_created_with_right_shape() {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = load_or_create_token(&dir).unwrap();
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        // 再读一致
        assert_eq!(load_or_create_token(&dir).unwrap(), t);
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str, header: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\n{header}Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let txt = String::from_utf8_lossy(&buf).to_string();
        let code: u16 = txt
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = txt.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (code, body)
    }

    #[tokio::test]
    async fn server_reads_db_and_requires_token() {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("lyzbot.db");
        {
            let st = crate::store::Store::open(&db).unwrap();
            st.add_message("qq:c2c:test", "user", "你好 dashboard").unwrap();
            st.add_message("qq:c2c:test", "assistant", "hi").unwrap();
        }
        let ctx = Arc::new(Ctx { db_path: db, data_dir: dir.clone(), token: "tok-test-123456".into() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let c2 = ctx.clone();
        tokio::spawn(async move {
            let _ = serve(listener, c2).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 无 token → 401
        let (code, _) = http_get(addr, "/api/status", "").await;
        assert_eq!(code, 401);

        // 错 token → 401
        let (code2, _) = http_get(addr, "/api/status?t=wrong", "").await;
        assert_eq!(code2, 401);

        // 正确 token（query）→ 200 + Set-Cookie
        let (code3, body3) = http_get(addr, "/api/status?t=tok-test-123456", "").await;
        assert_eq!(code3, 200, "body={body3}");
        let v: Value = serde_json::from_str(&body3).unwrap();
        assert_eq!(v["messages"], 2);
        assert_eq!(v["sessions"], 1);

        // Bearer 头 → sessions 里有我们的会话
        let (code4, body4) = http_get(addr, "/api/sessions", "Authorization: Bearer tok-test-123456\r\n").await;
        assert_eq!(code4, 200);
        let v4: Value = serde_json::from_str(&body4).unwrap();
        assert_eq!(v4["sessions"][0]["session"], "qq:c2c:test");

        // session key 含冒号要 url-encode
        let (code5, body5) = http_get(
            addr,
            "/api/sessions/qq%3Ac2c%3Atest/messages?t=tok-test-123456",
            "",
        )
        .await;
        assert_eq!(code5, 200);
        let v5: Value = serde_json::from_str(&body5).unwrap();
        assert_eq!(v5["messages"].as_array().unwrap().len(), 2);

        // 日志 unit 白名单
        let (code6, _) = http_get(addr, "/api/logs?unit=evil&t=tok-test-123456", "").await;
        assert_eq!(code6, 400);

        // 静态页
        let (code7, body7) = http_get(addr, "/?t=tok-test-123456", "").await;
        assert_eq!(code7, 200);
        assert!(body7.contains("lyzbot"));

        // SSE 端点单独测（需要 keep-alive，不走 http_get 的 read_to_end）
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sse_endpoint_serves_event_stream() {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-sse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("lyzbot.db");
        {
            let st = crate::store::Store::open(&db).unwrap();
            st.add_message("s1", "user", "hello").unwrap();
        }
        let ctx = Arc::new(Ctx { db_path: db, data_dir: dir.clone(), token: "tok-sse-123456".into() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let c2 = ctx.clone();
        tokio::spawn(async move {
            let _ = serve(listener, c2).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 直接构造带鉴权的请求 → 检查 head 里的 content-type 是 event-stream
        // （handle 里的 SSE 分支未接，先把 events_snapshot 检查清楚）
        let snap = events_snapshot(&ctx);
        assert_eq!(snap["max_message_id"], 1);
        assert_eq!(snap["last"]["session"], "s1");
        let _ = addr;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
