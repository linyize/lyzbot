//! `lyzbot dashboard`：Web 控制台（P0 只读 + P1 写操作 + P2 多 profile/子代理/记忆编辑）
//!
//! - 零依赖：tokio TcpListener + 手写 HTTP/1.1（GET/HEAD/POST）+ SSE；不引 axum/hyper
//! - 数据：读用 `SQLITE_OPEN_READ_ONLY`；写（仅 `--allow-write` 时）只做固定几条 SQL：
//!   cron enable/disable、memory 改内容，以及读写 <dir>/PAUSED 标记（pause/resume）
//! - 鉴权：`<data_dir>/dashboard_token`（0600，首次自动生成）；`?t=<token>` 换 HttpOnly cookie，
//!   或 `Authorization: Bearer <token>`
//! - 写保护：POST 需 `--allow-write` + 自定义头 `X-Requested-With: lyzbot-dashboard`（配合 SameSite=Strict cookie 防 CSRF）
//! - 安全：参数化 SQL、日志 unit 白名单、CSP `default-src 'self'`、不执行任意命令、不改 config
//! - 端点：
//!   GET  /  /app.js /app.css
//!   GET  /api/status /api/sessions /api/sessions/<key>/messages /api/usage /api/cron[?full=1]
//!        /api/memory /api/logs /api/skills /api/tools /api/subagents /api/profiles /api/events(SSE)
//!        (POST) /api/profile/{use,create,rename,delete} —— 配置档管理（需 --all）
//!        /api/cron/run-result /api/model /api/approvals /api/extensions /api/doctor /api/env
//!   POST /api/pause /api/resume /api/cron/<id>/toggle /api/memory/<id>   （需 --allow-write）
//!        /api/cron/add /api/cron/<id>/edit|delete|run /api/sessions/delete
//!        /api/model（复用 /model 覆盖文件） /api/approvals/allow|rule/rm /api/approvals/rules
//!        /api/skills/toggle /api/plugins/toggle /api/service/restart （仅已安装 unit）
//!        /api/tools/toggle（工具停用/启用，写 <profile>/tools/.disabled）
//!   ?profile=<name> 对任意 api 生效（--all 时列出所有 profile）

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_CSS: &str = include_str!("../web/app.css");
const APP_JS: &str = include_str!("../web/app.js");
const MFA_HTML: &str = include_str!("../web/mfa.html");
const MFA_JS: &str = include_str!("../web/mfa.js");

/// 日志端点允许的 unit 短名
pub const LOG_UNITS: &[&str] = &["qq", "wecom", "weixin"];
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;
const CSRF_HEADER_VALUE: &str = "lyzbot-dashboard";
/// 联机节点注册表文件名（<data_dir>/nodes.toml）
pub const NODES_FILE: &str = "nodes.toml";

/// 联机只读节点（nodes.toml 的 [[nodes]]：name/url/token 或 token_file）
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub name: String,
    /// 远端 dashboard 的 base url，形如 http://127.0.0.1:8788（经 SSH 隧道/chisel 暴露，不支持 https）
    pub url: String,
    pub token: String,
}

pub struct Ctx {
    /// <LYZBOT_HOME 或 ~/.lyzbot>
    pub base: PathBuf,
    /// 当前 profile（"" = default）
    pub current: String,
    pub token: String,
    /// POST 写操作开关
    pub write: bool,
    /// 是否允许看其他 profile
    pub all: bool,
    /// 联机只读节点（空 = 不联机）
    pub nodes: Vec<Node>,
    /// 集群只读 token（nodes.toml 顶层 cluster_token）：任一节点用它可只读访问本节点；不能写
    pub cluster_token: Option<String>,
    /// 集群 token 是否也能读敏感端点（聊天正文 /api/sessions/<k>/messages、记忆 /api/memory、日志 /api/logs）
    /// 默认 false：集群 token 只覆盖元数据（status/sessions 列表/usage/cron/subagents/profiles/skills/tools/nodes）
    pub cluster_share_content: bool,
    /// 是否提供 Web UI（dashboard=true；`lyzbot serve` 服务端角色=false，只回 /api/*）
    pub ui: bool,
    /// 组网链路：节点 id → 已建立的 TLS 长连接（hub：入站客户端；客户端：`hub`）
    pub links: std::sync::Arc<crate::link::LinkRegistry>,
    /// 本节点唯一 id（[0-9a-f]{8,32}，仅链路启用时生成，<data_dir>/link_node_id）
    pub node_id: String,
    /// 本节点在集群里的别名（--link-name；仅客户端侧有，hub/未组网时为空）
    pub link_name: String,
}

/// `lyzbot dashboard` / `serve` 的组网链路参数（`--link-listen`/`--link-to`/…）
#[derive(Clone, Debug, Default)]
pub struct LinkOpts {
    /// hub 侧监听地址（如 0.0.0.0:8788）；TLS，客户端 --link-to 连进来
    pub listen: Option<String>,
    /// 客户端侧：主动连的 hub（host:port）
    pub to: Option<String>,
    /// 本节点在集群里的名字（--link-to 必填）
    pub name: String,
    /// 链路 token（默认取 nodes.toml 的 cluster_token）
    pub token: Option<String>,
    /// 固定 hub 证书 SHA-256 指纹（hex）；不给则 TOFU
    pub pin: Option<String>,
}

/// 集群 token 默认不覆盖的敏感端点（内容级数据）
pub fn cluster_sensitive_path(path: &str) -> bool {
    path == "/api/memory"
        || path == "/api/logs"
        || (path.starts_with("/api/sessions/") && path.ends_with("/messages"))
}

/// nodes.toml 整体：顶层 cluster_token + [[nodes]] 列表
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodesConfig {
    pub cluster_token: Option<String>,
    pub nodes: Vec<Node>,
}

/// 生成一个新 dashboard token（32 位 hex）
fn gen_dashboard_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 写 token 文件（0600）
fn save_token_file(p: &Path, t: &str) -> Result<(), String> {
    if let Some(par) = p.parent() {
        let _ = std::fs::create_dir_all(par);
    }
    std::fs::write(p, t).map_err(|e| format!("写 {} 失败: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 轮换 dashboard token：生成新 32 位 hex 覆盖写 <data_dir>/dashboard_token（0600）。
/// 旧 token / 旧 cookie 在 dashboard 重启后全部失效（token 在启动时读入内存）。
pub fn rotate_token(data_dir: &Path) -> Result<String, String> {
    let t = gen_dashboard_token();
    save_token_file(&data_dir.join("dashboard_token"), &t)?;
    Ok(t)
}

/// 读/建 dashboard token：<data_dir>/dashboard_token（0600），32 位 hex
fn load_or_create_token(data_dir: &Path) -> Result<String> {
    let p = data_dir.join("dashboard_token");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim().to_string();
        if t.len() >= 16 {
            return Ok(t);
        }
    }
    let t = gen_dashboard_token();
    save_token_file(&p, &t).map_err(std::io::Error::other)?;
    Ok(t)
}

/// 登录 cookie 的最大寿命（秒）：`[dashboard] cookie_max_age_days`，默认 30 天，夹在 1 天~3650 天
fn cookie_max_age_secs() -> u64 {
    let days = crate::config::Config::load()
        .ok()
        .and_then(|c| c.dashboard)
        .and_then(|d| d.cookie_max_age_days)
        .unwrap_or(30)
        .clamp(1, 3650);
    days * 86400
}

/// 反代 https 时（X-Forwarded-Proto: https）给 cookie 加 Secure
fn xfp_is_https(xfp: &str) -> bool {
    xfp.split(',')
        .next()
        .map(|p| p.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

/// 登录 cookie 头值
fn dash_cookie_header(token: &str, secure: bool) -> String {
    format!(
        "lyzbot_dash={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
        cookie_max_age_secs(),
        if secure { "; Secure" } else { "" }
    )
}

/// `lyzbot dashboard` / `lyzbot serve` 入口
/// ui=true 时同时提供 Web UI（客户端+服务端一体）；ui=false 时只回 /api/*（纯服务端角色）
/// insecure_plain_http：默认拒绝绑定非回环地址（只有明文 HTTP）；显式加 --insecure-plain-http 才放行
pub async fn run(
    bind: &str,
    write: bool,
    all: bool,
    nodes_path: Option<&str>,
    ui: bool,
    insecure_plain_http: bool,
    cluster_share_content: bool,
    link: LinkOpts,
) -> Result<()> {
    // 传输安全门禁：非回环绑定只有明文 HTTP，token 会明文过网 → 默认拒绝
    if !is_loopback(bind) && !insecure_plain_http {
        anyhow::bail!(
            "拒绝绑定非回环地址 {bind}：dashboard/serve 只有明文 HTTP，token 与聊天内容会明文过网。\n\
             建议改绑 127.0.0.1（默认）并用隧道访问（tailscale / WireGuard / ssh -L），\n\
             或确认风险后加 --insecure-plain-http 显式放行"
        );
    }
    let data_dir = crate::config::data_dir();
    // 启动时迁移：旧明文 TOTP secret 顺手加密（本 profile + --all 下各 profile 目录；幂等，已加密无操作）
    {
        let mut dirs = vec![data_dir.clone()];
        if let Ok(rd) = std::fs::read_dir(data_dir.join("profiles")) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    dirs.push(e.path());
                }
            }
        }
        for d in dirs {
            let _ = crate::totp::encrypt_secret_in_place(&d);
        }
    }
    let token = load_or_create_token(&data_dir)?;
    let base = crate::config::home_dir_default();
    let cfg = match nodes_path.filter(|p| !p.is_empty()) {
        Some(p) => load_nodes(Path::new(p)).map_err(|e| anyhow::anyhow!(e))?,
        None => {
            let def = data_dir.join(NODES_FILE);
            let base_def = crate::config::home_dir_default().join(NODES_FILE);
            if def.exists() {
                load_nodes(&def).map_err(|e| anyhow::anyhow!(e))?
            } else if base_def != def && base_def.exists() {
                // 粘性默认切到别的 profile 时 data_dir 变成 profiles/<名>，nodes.toml 仍在基目录
                load_nodes(&base_def).map_err(|e| anyhow::anyhow!(e))?
            } else {
                NodesConfig::default()
            }
        }
    };
    // --link-token 也可作 cluster token 来源（默认仍取 nodes.toml 的 cluster_token）
    let cluster_token = cfg.cluster_token.clone().or_else(|| {
        link.token.clone().filter(|s| !s.is_empty())
    });
    // 组网链路启用时生成本节点唯一 id（别名可重复，身份用 id）
    let link_on = link.listen.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
        || link.to.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
    let node_id = if link_on { crate::link::load_or_create_node_id(&data_dir)? } else { String::new() };
    let ctx = Arc::new(Ctx {
        base,
        current: crate::config::profile(),
        token,
        write,
        all,
        nodes: cfg.nodes,
        cluster_token,
        cluster_share_content,
        ui,
        links: Arc::new(crate::link::LinkRegistry::default()),
        node_id: node_id.clone(),
        link_name: link.name.clone(),
    });
    let listener = TcpListener::bind(bind).await.with_context(|| format!("bind {bind} 失败"))?;
    // 启动 banner 不回显 token 明文（journald/日志文件同用户可读；token 在 <data_dir>/dashboard_token，0600）
    let token_hint = crate::config::data_dir().join("dashboard_token").display().to_string();
    if ctx.ui {
        println!("dashboard: http://{bind}/?t=<dashboard_token>  （token 在 {token_hint}）");
    } else {
        println!("serve（只读 Node API，无 UI）: http://{bind}/api/status  （Bearer <dashboard_token> 或集群 token；token 在 {token_hint}）");
    }
    println!(
        "（{}；{}；{}；{}；token 在 <data_dir>/dashboard_token）",
        if write { "读写模式 --allow-write" } else { "只读模式（加 --allow-write 开 pause/resume/cron/memory 写操作）" },
        if all { "多 profile --all" } else { "仅当前 profile" },
        if ctx.nodes.is_empty() {
            "单机（no nodes.toml）".to_string()
        } else {
            format!(
                "联机只读节点 {} 个: {}",
                ctx.nodes.len(),
                ctx.nodes.iter().map(|n| format!("{}={}", n.name, n.url)).collect::<Vec<_>>().join(", ")
            )
        },
        if ctx.cluster_token.is_some() { "集群 token 已启用（只读互认）" } else { "无 cluster_token" }
    );
    if !is_loopback(bind) {
        println!("⚠️ 绑定的是非回环地址（已 --insecure-plain-http 放行）：明文 HTTP，请自行加隧道/防火墙/TLS 反代");
    }
    // ---- 组网链路（TLS 长连接）----
    if let Some(la) = link.listen.clone().filter(|s| !s.is_empty()) {
        if ctx.cluster_token.is_none() {
            anyhow::bail!("--link-listen 需要 cluster_token（nodes.toml 顶层 cluster_token，或 --link-token）");
        }
        let (cder, kder, fp) = crate::link::load_or_create_identity(&data_dir)?;
        let ll = TcpListener::bind(&la).await.with_context(|| format!("link-listen bind {la} 失败"))?;
        println!("link 监听 {la}（TLS1.3，自签 + 指纹固定）");
        println!("  证书指纹 SHA-256: {fp}");
        println!("  节点侧: lyzbot serve --link-to <本机公网:port> --link-name <节点名> --link-token <cluster_token> --link-pin {fp}");
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::link::serve_link_listener(ll, ctx2, cder, kder).await {
                tracing::error!("link 监听退出: {e}");
            }
        });
    }
    if let Some(to) = link.to.clone().filter(|s| !s.is_empty()) {
        if !valid_node_name(&link.name) || link.name == crate::link::HUB_NODE_NAME || link.name.is_empty() {
            anyhow::bail!("--link-name 非法: {:?}（--link-to 时必须给，[A-Za-z0-9_-]{{1,32}}，不能叫 local/hub）", link.name);
        }
        let Some(tok) = ctx.cluster_token.clone() else {
            anyhow::bail!("--link-to 需要 cluster_token（--link-token 或 nodes.toml 顶层 cluster_token）");
        };
        let opts = crate::link::LinkClientOpts {
            to,
            id: node_id.clone(),
            name: link.name.clone(),
            token: tok,
            pin: link.pin.clone().filter(|s| !s.is_empty()),
        };
        let ctx2 = ctx.clone();
        let pin_file = data_dir.join(crate::link::PIN_FILE);
        tokio::spawn(async move {
            crate::link::run_link_client(opts, ctx2, pin_file).await;
        });
    }
    serve(listener, ctx).await
}

fn is_loopback(bind: &str) -> bool {
    let host = bind.trim().trim_start_matches('[');
    host.starts_with("127.") || host.starts_with("localhost") || host.starts_with("::1")
}

/// accept 循环（测试可自己 bind 127.0.0.1:0 后调用）
pub async fn serve(listener: TcpListener, ctx: Arc<Ctx>) -> Result<()> {
    serve_until(listener, ctx, crate::shutdown_requested()).await
}

/// accept 循环 + 可注入的退出信号：SIGTERM/SIGINT 后立刻返回（让 systemd 立即收尸，不必等 TimeoutStopSec/SIGKILL）
pub async fn serve_until<F: std::future::Future<Output = ()>>(
    listener: TcpListener,
    ctx: Arc<Ctx>,
    shutdown: F,
) -> Result<()> {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("收到退出信号：dashboard/serve 退出");
                return Ok(());
            }
            r = listener.accept() => {
                match r {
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
    }
}

// ---------------- profile / 路径 ----------------

fn valid_prof(p: &str) -> bool {
    p.is_empty()
        || p == "default"
        || (p.len() <= 64 && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

fn cur_prof(ctx: &Ctx) -> &str {
    if ctx.current.is_empty() { "default" } else { ctx.current.as_str() }
}

/// profile（""/"default" = 根目录）→ 数据目录；非法名返回 None（防穿越）
/// 未开 --all 时只允许访问当前 profile（其余返回 None）
fn prof_dir(ctx: &Ctx, prof: &str) -> Option<PathBuf> {
    if !valid_prof(prof) {
        return None;
    }
    let norm = if prof.is_empty() { "default" } else { prof };
    if !ctx.all && norm != cur_prof(ctx) {
        return None;
    }
    Some(if norm == "default" {
        ctx.base.clone()
    } else {
        ctx.base.join("profiles").join(norm)
    })
}

/// prof_dir 返回 None 时给前端的状态码：非法名 400；未开 --all 的跨 profile 403
fn prof_reject(prof: &str) -> Resp {
    if !valid_prof(prof) {
        Resp::err(400, "profile 名非法")
    } else {
        Resp::err(403, "未开启 --all：只能访问当前 profile")
    }
}

// ---------------- 联机只读节点（nodes.toml + GET 代理） ----------------

pub fn valid_node_name(n: &str) -> bool {
    !n.is_empty()
        && n != "local"
        && n.len() <= 32
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 节点代理（`?node=`）与链路请求共同允许的只读端点
fn proxy_allowed(path: &str) -> bool {
    matches!(
        path,
        "/api/status"
            | "/api/sessions"
            | "/api/usage"
            | "/api/cron"
            | "/api/memory"
            | "/api/subagents"
            | "/api/profiles"
            | "/api/logs"
            | "/api/skills"
            | "/api/tools"
            | "/api/env"
            | "/api/incidents"
            | "/api/lessons"
    ) || (path.starts_with("/api/sessions/") && path.ends_with("/messages"))
}

/// "http://host[:port][/prefix]" → (host, port, prefix)
fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hp, prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, String::new()),
    };
    if hp.is_empty() {
        return None;
    }
    let (host, port) = match hp.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (hp.to_string(), 80),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, prefix))
}

/// 解析 nodes.toml：顶层 cluster_token（可选）+ [[nodes]] name/url/token（或 token_file，相对 nodes.toml 所在目录）
fn parse_nodes(text: &str, dir: &Path) -> Result<NodesConfig, String> {
    let v: toml::Value = toml::from_str(text).map_err(|e| format!("nodes.toml 解析失败: {e}"))?;
    let read_file_tok = |name: &str, p: &str| -> Result<String, String> {
        let p = if Path::new(p).is_absolute() { PathBuf::from(p) } else { dir.join(p) };
        std::fs::read_to_string(&p)
            .map_err(|e| format!("{name} 读 token_file 失败 ({}): {e}", p.display()))
            .map(|s| s.trim().to_string())
    };
    let mut cluster_token: Option<String> = None;
    if let Some(ct) = v.get("cluster_token").and_then(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        cluster_token = Some(ct);
    } else if let Some(p) = v.get("cluster_token_file").and_then(|x| x.as_str()) {
        cluster_token = Some(read_file_tok("cluster_token", p)?);
    }
    if let Some(ct) = &cluster_token {
        if ct.len() < 16 {
            return Err(format!("cluster_token 太短（需 >=16 字符）: {} 字符", ct.len()));
        }
    }
    let arr = v.get("nodes").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let mut out: Vec<Node> = Vec::new();
    for (i, it) in arr.iter().enumerate() {
        let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if !valid_node_name(&name) {
            return Err(format!("第 {} 个节点 name 非法（需 [A-Za-z0-9_-]{{1,32}} 且不能是 local）: {name:?}", i + 1));
        }
        if out.iter().any(|n| n.name == name) {
            return Err(format!("节点名重复: {name}"));
        }
        let url = it
            .get("url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_string();
        if parse_http_url(&url).is_none() {
            return Err(format!("节点 {name} 的 url 必须是 http://host[:port]（经本机隧道/回环，不支持 https）: {url:?}"));
        }
        let mut token = it.get("token").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if token.is_empty() {
            if let Some(p) = it.get("token_file").and_then(|x| x.as_str()) {
                token = read_file_tok(&format!("节点 {name}"), p)?;
            }
        }
        if token.len() < 16 {
            return Err(format!("节点 {name} 缺少 token（>=16 字符）或 token_file"));
        }
        out.push(Node { name, url, token });
    }
    Ok(NodesConfig { cluster_token, nodes: out })
}

fn load_nodes(path: &Path) -> Result<NodesConfig, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(path) {
            let mode = md.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                eprintln!("⚠️ {} 权限过宽（{:o}）：里面存着 token，建议 chmod 600", path.display(), mode);
            }
        }
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("读 {} 失败: {e}", path.display()))?;
    parse_nodes(&text, path.parent().unwrap_or(Path::new(".")))
}

fn q_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 联机代理读远端响应体的上限（防恶意/故障远端撑爆内存）
const MAX_REMOTE_BODY: usize = 4 * 1024 * 1024;

async fn node_get(host: &str, port: u16, path_and_query: &str, token: &str, wait_secs: u64) -> Result<(u16, String, String), String> {
    let fut = async {
        let mut s = TcpStream::connect((host, port)).await.map_err(|e| format!("连接 {host}:{port} 失败: {e}"))?;
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.map_err(|e| format!("发送失败: {e}"))?;
        let mut buf = Vec::new();
        loop {
            let mut chunk = [0u8; 8192];
            let n = s.read(&mut chunk).await.map_err(|e| format!("读取失败: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_REMOTE_BODY {
                return Err(format!("响应体超过上限 {}KB（远端异常？）", MAX_REMOTE_BODY / 1024));
            }
        }
        let txt = String::from_utf8_lossy(&buf).to_string();
        let (head, body) = txt.split_once("\r\n\r\n").ok_or_else(|| "响应格式异常".to_string())?;
        let code: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let ctype = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-type") { Some(v.trim().to_string()) } else { None }
            })
            .unwrap_or_else(|| "application/json; charset=utf-8".to_string());
        Ok((code, ctype, body.to_string()))
    };
    match tokio::time::timeout(Duration::from_secs(wait_secs), fut).await {
        Ok(r) => r,
        Err(_) => Err(format!("超时（{wait_secs}s）")),
    }
}

/// 最多几跳（node=a:b:c）
const MAX_HOPS: usize = 3;

// ---------------- 远程对话（组网链路 chat 帧；hub 端） ----------------

/// 按节点名/id 找组网链路连接（远程对话只支持 link 节点）
fn link_conn_for_node(ctx: &Ctx, name: &str) -> Result<Arc<crate::link::LinkConn>, Resp> {
    match ctx.links.resolve(name) {
        crate::link::Resolved::Found(c) => Ok(c),
        crate::link::Resolved::Ambiguous(list) => Err(Resp::err(
            400,
            &format!("节点别名重复: {name} 有 {} 个在线，请改用节点 id", list.len()),
        )),
        crate::link::Resolved::None => Err(Resp::err(
            404,
            &format!("节点 {name} 不在组网链路上（远程对话只支持 --link-to 连上来的节点）"),
        )),
    }
}

/// 给对话发一帧 chat 命令（send/approve/close/cancel）：
/// 本机对话（dashboard 同进程）走 node 侧进程内分派；链路节点发 link 帧
fn chat_send_cmd(ctx: &Ctx, cid: &str, frame: Value) -> Result<(), Resp> {
    let Some(node_id) = crate::remote_chat::hub_node_of(cid) else {
        return Err(Resp::err(404, "未知对话 cid（先 POST /api/node/chat/open）"));
    };
    if node_id == crate::remote_chat::LOCAL_NODE_ID {
        crate::remote_chat::local_cmd(frame);
        return Ok(());
    }
    let conn = ctx.links.get(&node_id).ok_or_else(|| Resp::err(502, "节点链路已断开"))?;
    conn.send_value(&frame);
    Ok(())
}

/// MFA 是否「曾经启用过」：armed 标记（记录过密钥指纹）或密钥文件在。
/// 删 secret 不会静默关闭 MFA——armed 在就仍要求验证码，但密钥没了 → 校验失败 403 + 审计（fail-closed）
fn mfa_ever_enabled(dir: &Path) -> bool {
    crate::totp::armed_fingerprint(dir).is_some() || crate::totp::secret_path(dir).exists()
}

/// 取 MFA 密钥并做完整性校验（fail-closed）：
/// - armed 指纹 ≠ 当前密钥指纹 → 403（疑似密钥被换）+ 审计 mfa_secret_mismatch
/// - armed 在但密钥缺失 → 403（疑似被删）+ 审计 mfa_secret_missing
/// - 没有 armed 但密钥在（老部署/手动放文件）→ 首次自动 armed（审计 mfa_armed）后放行
/// - 都没 → Err（要求先 totp init）
fn load_mfa_secret(dir: &Path, endpoint: &str, ip: &str) -> Result<String, &'static str> {
    match (crate::totp::load_secret(dir), crate::totp::armed_fingerprint(dir)) {
        (Some(sec), Some(fp)) => {
            if crate::totp::secret_fingerprint(&sec) != fp {
                dash_audit(dir, "mfa_secret_mismatch", json!({"endpoint": endpoint, "ip": ip, "fp_armed": fp, "fp_now": crate::totp::secret_fingerprint(&sec)}));
                return Err("虚拟 MFA 密钥与启用时指纹不一致（疑似被替换/重置）：按 fail-closed 拒绝；确认是本人操作后跑 `lyzbot totp init --force` 重设并重新录入验证器");
            }
            // 上一版（已 armed 但 secret 还是明文）在这条路径也要自动迁成加密存储
            let _ = crate::totp::encrypt_secret_in_place(dir);
            Ok(sec)
        }
        (Some(sec), None) => {
            if let Ok(fp) = crate::totp::arm_secret(dir, &sec) {
                dash_audit(dir, "mfa_armed", json!({"fp": fp, "endpoint": endpoint, "ip": ip}));
            }
            // 旧明文 secret 顺手迁成加密存储（失败不影响验证）
            let _ = crate::totp::encrypt_secret_in_place(dir);
            Ok(sec)
        }
        (None, Some(_)) => {
            dash_audit(dir, "mfa_secret_missing", json!({"endpoint": endpoint, "ip": ip}));
            Err("先前已启用虚拟 MFA，但密钥文件缺失或无法解密（疑似被删/被改/换 key）：按 fail-closed 拒绝；恢复密钥文件或跑 `lyzbot totp init --force` 重设")
        }
        (None, None) => Err("开启了虚拟 MFA 但还没有密钥：先跑 `lyzbot totp init` 生成"),
    }
}

/// 开新远程对话是否要求虚拟 MFA（TOTP）：配置 `[link] chat_require_mfa = true` 强制；
/// 或已启用过（armed 标记 / `<data_dir>/dashboard_totp.secret` 存在）
fn chat_mfa_required(dir: &Path) -> bool {
    let cfg_on = crate::config::Config::load()
        .ok()
        .and_then(|c| c.link)
        .map(|l| l.chat_require_mfa)
        .unwrap_or(false);
    cfg_on || mfa_ever_enabled(dir)
}

/// dashboard 写操作是否要求虚拟 MFA：配置 `[link] write_require_mfa = true`，
/// 或 <data_dir>/dashboard_write_mfa 存在（文件标记，存在即开；删文件即关）
fn write_mfa_required(dir: &Path) -> bool {
    let cfg_on = crate::config::Config::load()
        .ok()
        .and_then(|c| c.link)
        .map(|l| l.write_require_mfa)
        .unwrap_or(false);
    cfg_on || dir.join("dashboard_write_mfa").exists()
}

/// 写操作 MFA 校验（请求头 `X-TOTP: <6 位验证码>`）：None = 放行；Some(Resp) = 拒绝。
/// /api/node/chat/open 自己校验（body totp），这里跳过。失败记审计（带 IP）。
fn write_mfa_gate(path: &str, q: &[(String, String)], ctx: &Ctx, code_hdr: &str, ip: &str) -> Option<Resp> {
    if path == "/api/node/chat/open" {
        return None;
    }
    let prof = prof_param(ctx, q);
    let dir = prof_dir(ctx, &prof)?;
    if !write_mfa_required(&dir) {
        return None;
    }
    let now = unix_now();
    if let Some(wait) = crate::totp::mfa_blocked(now) {
        dash_audit(&dir, "mfa_fail", json!({"endpoint": path, "reason": "blocked", "ip": ip}));
        return Some(Resp::err(429, &format!("MFA 失败次数过多，请 {wait}s 后再试")));
    }
    let secret = match load_mfa_secret(&dir, path, ip) {
        Ok(sec) => sec,
        Err(msg) => return Some(Resp::err(403, msg)),
    };
    let code = code_hdr.trim();
    if code.is_empty() {
        return Some(Resp::err(403, "写操作需要虚拟 MFA 验证码：请求头加 X-TOTP: <6 位验证码>"));
    }
    if crate::totp::verify_step(&dir, &secret, code, now).is_none() {
        crate::totp::mfa_fail(now);
        dash_audit(&dir, "mfa_fail", json!({"endpoint": path, "reason": "bad_code", "ip": ip}));
        return Some(Resp::err(403, "MFA 验证码错误或已用过（同一个 30s 验证码只能用一次）"));
    }
    crate::totp::mfa_ok();
    None
}

/// POST /api/node/chat/open {node, totp?} → {cid}；随后 GET /api/node/chat/stream?cid= 收事件
/// 开启了虚拟 MFA（见 chat_mfa_required）时，新会话必须带 body `"totp": "<6 位验证码>"`；
/// 同一 30s 验证码只能用一次（防重放）；连续错 5 次封 60s 起（防枚举）
fn node_chat_open(bv: &Value, ctx: &Ctx, dir: &Path, ip: &str) -> Resp {
    let name = bv.get("node").and_then(|x| x.as_str()).unwrap_or("").trim();
    if name.is_empty() {
        return Resp::err(400, "body 需要 {\"node\": \"<节点名或 id>\"}");
    }
    // 本机节点：dashboard 同进程直接跑 agent（session = web:<cid>），不经组网链路；
    // dashboard 已过 token + CSRF，本机会话不再额外要虚拟 MFA
    if name == crate::remote_chat::LOCAL_NODE_ID || name == "本机" {
        let cid = crate::remote_chat::new_cid();
        crate::remote_chat::hub_open(&cid, crate::remote_chat::LOCAL_NODE_ID);
        crate::remote_chat::local_cmd(json!({"t": "chat", "op": "open", "cid": cid}));
        dash_audit(dir, "chat_open", json!({"node": "local", "cid": cid, "ip": ip}));
        return Resp::json(&json!({"ok": true, "cid": cid, "node": "本机", "node_id": "local"}));
    }
    if chat_mfa_required(dir) {
        let now = unix_now();
        if let Some(wait) = crate::totp::mfa_blocked(now) {
            dash_audit(dir, "mfa_fail", json!({"endpoint": "/api/node/chat/open", "reason": "blocked", "ip": ip}));
            return Resp::err(429, &format!("MFA 失败次数过多，请 {wait}s 后再试"));
        }
        let secret = match load_mfa_secret(dir, "/api/node/chat/open", ip) {
            Ok(sec) => sec,
            Err(msg) => return Resp::err(403, msg),
        };
        let code = bv.get("totp").and_then(|x| x.as_str()).unwrap_or("").trim();
        if code.is_empty() {
            return Resp::err(403, "需要虚拟 MFA 验证码：body 加 {\"totp\": \"<6 位验证码>\"}");
        }
        if crate::totp::verify_step(dir, &secret, code, now).is_none() {
            crate::totp::mfa_fail(now);
            dash_audit(dir, "mfa_fail", json!({"endpoint": "/api/node/chat/open", "reason": "bad_code", "ip": ip}));
            return Resp::err(403, "MFA 验证码错误或已用过（同一个 30s 验证码只能用一次）");
        }
        crate::totp::mfa_ok();
    }
    let conn = match link_conn_for_node(ctx, name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let cid = crate::remote_chat::new_cid();
    crate::remote_chat::hub_open(&cid, &conn.id);
    conn.send_value(&json!({"t": "chat", "op": "open", "cid": cid}));
    dash_audit(dir, "chat_open", json!({"node": conn.name, "cid": cid, "ip": ip}));
    Resp::json(&json!({"ok": true, "cid": cid, "node": conn.name, "node_id": conn.id}))
}

/// 单条消息上限（字节）与发送限速：每 cid 10s 内最多 10 条（防灌爆/刷屏）
const CHAT_SEND_MAX_BYTES: usize = 32 * 1024;
const CHAT_SEND_WINDOW_SECS: u64 = 10;
const CHAT_SEND_MAX_PER_WINDOW: u32 = 10;

fn chat_send_rates() -> &'static std::sync::Mutex<std::collections::HashMap<String, (u32, u64)>> {
    static M: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (u32, u64)>>,
    > = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 发送限速：Ok=放行；Err(还等几秒)
fn chat_send_gate(cid: &str, now: u64) -> Result<(), u64> {
    let mut m = chat_send_rates().lock().unwrap();
    if m.len() > 512 {
        m.retain(|_, (_, t0)| now.saturating_sub(*t0) <= CHAT_SEND_WINDOW_SECS);
        if m.len() > 1024 {
            m.clear();
        }
    }
    let e = m.entry(cid.to_string()).or_insert((0, now));
    if now.saturating_sub(e.1) >= CHAT_SEND_WINDOW_SECS {
        *e = (0, now);
    }
    e.0 = e.0.saturating_add(1);
    if e.0 > CHAT_SEND_MAX_PER_WINDOW {
        let wait = CHAT_SEND_WINDOW_SECS.saturating_sub(now.saturating_sub(e.1)).max(1);
        Err(wait)
    } else {
        Ok(())
    }
}

/// POST /api/node/chat/send {cid, text}
fn node_chat_send(bv: &Value, ctx: &Ctx) -> Resp {
    let cid = bv.get("cid").and_then(|x| x.as_str()).unwrap_or("");
    if !crate::remote_chat::valid_cid(cid) {
        return Resp::err(400, "cid 非法");
    }
    let text = bv.get("text").and_then(|x| x.as_str()).unwrap_or("");
    if text.trim().is_empty() {
        return Resp::err(400, "body 需要 {\"cid\": .., \"text\": \"<消息>\"}");
    }
    if text.len() > CHAT_SEND_MAX_BYTES {
        return Resp::err(413, &format!("消息过长（上限 {} KB）", CHAT_SEND_MAX_BYTES / 1024));
    }
    if let Err(wait) = chat_send_gate(cid, unix_now()) {
        return Resp::err(429, &format!("发送过快：10 秒内最多 {CHAT_SEND_MAX_PER_WINDOW} 条，请 {wait}s 后再试"))
            .with_header("Retry-After", &wait.to_string());
    }
    if let Err(r) = chat_send_cmd(ctx, cid, json!({"t": "chat", "op": "send", "cid": cid, "text": text})) {
        return r;
    }
    Resp::json(&json!({"ok": true}))
}

/// POST /api/node/chat/approve {cid, decision: allow_once|allow_always|deny}
fn node_chat_approve(bv: &Value, ctx: &Ctx) -> Resp {
    let cid = bv.get("cid").and_then(|x| x.as_str()).unwrap_or("");
    if !crate::remote_chat::valid_cid(cid) {
        return Resp::err(400, "cid 非法");
    }
    let d = bv.get("decision").and_then(|x| x.as_str()).unwrap_or("");
    if !matches!(d, "allow_once" | "allow_always" | "deny") {
        return Resp::err(400, "decision 只能是 allow_once / allow_always / deny");
    }
    if let Err(r) = chat_send_cmd(ctx, cid, json!({"t": "chat", "op": "approve", "cid": cid, "decision": d})) {
        return r;
    }
    Resp::json(&json!({"ok": true}))
}

/// POST /api/node/chat/close {cid}
fn node_chat_close(bv: &Value, ctx: &Ctx) -> Resp {
    let cid = bv.get("cid").and_then(|x| x.as_str()).unwrap_or("");
    if !crate::remote_chat::valid_cid(cid) {
        return Resp::err(400, "cid 非法");
    }
    if crate::remote_chat::hub_node_of(cid).is_some() {
        let _ = chat_send_cmd(ctx, cid, json!({"t": "chat", "op": "close", "cid": cid}));
    }
    crate::remote_chat::hub_close(cid);
    Resp::json(&json!({"ok": true}))
}

/// GET /api/node/chat/stream?cid= → SSE：把节点 chat_ev 逐个 `data:` 推给网页
async fn handle_node_chat_sse(mut sock: TcpStream, cid: String) {
    let Some(mut rx) = crate::remote_chat::hub_take_stream(&cid) else {
        let r = Resp::err(404, "未知对话 cid（先 POST /api/node/chat/open 再连 stream；stream 只能连一次）");
        let _ = write_resp(&mut sock, &r, false).await;
        return;
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\n\r\n";
    if sock.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(v) => {
                    if sock.write_all(format!("data: {v}\n\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            _ = tokio::time::sleep(Duration::from_secs(15)) => {
                if sock.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
            }
        }
    }
    crate::remote_chat::hub_close(&cid);
}

/// 节点代理超时（秒）：默认 5s；`/api/env` 放宽到 30s——Windows 节点冷采集（PowerShell CIM）
/// 约 6s，5s 必然超时（TTL 过期那次同步重采每个周期复现一次 502「链路不可达: 超时（5s）」）。
/// 注：节点端 TTL 过期已改 stale-while-revalidate（见 src/env.rs），此超时只为兜住冷采集。
fn proxy_timeout_secs(path: &str) -> u64 {
    if path.starts_with("/api/env") {
        30
    } else {
        5
    }
}

/// 联机只读代理：chain = "a" 或 "a:b"（多跳）；只放行只读 GET 白名单端点，
/// 参数透传（去掉 t/node，剩余跳数以 node=<rest> 加回），远端 token 由服务端带上
async fn proxy_node(path: &str, q: &[(String, String)], ctx: &Ctx, chain: &str) -> Resp {
    let hops: Vec<&str> = chain.split(':').collect();
    if hops.is_empty() || hops.len() > MAX_HOPS {
        return Resp::err(400, &format!("节点链最多 {MAX_HOPS} 跳: {chain}"));
    }
    for h in &hops {
        if !valid_node_name(h) {
            return Resp::err(400, &format!("节点名非法: {h}"));
        }
    }
    for i in 0..hops.len() {
        if hops[i + 1..].contains(&hops[i]) {
            return Resp::err(400, &format!("节点链有环: {chain}"));
        }
    }
    let name = hops[0];
    if !proxy_allowed(path) {
        return Resp::err(400, &format!("节点代理不支持该端点: {path}"));
    }
    let target = proxy_target(path, q, &hops);
    let wait_secs = proxy_timeout_secs(path);
    // 组网链路节点（TLS 长连接）优先于 nodes.toml 里的 http 节点；先按节点 id，再按别名（唯一才命中）
    match ctx.links.resolve(name) {
        crate::link::Resolved::Found(conn) => {
            return match conn.request(&target, Duration::from_secs(wait_secs)).await {
                Ok(r) => Resp::text(r.code, &r.ctype, r.body),
                Err(e) => Resp::err(502, &format!("节点 {} 链路不可达: {e}", name)),
            };
        }
        crate::link::Resolved::Ambiguous(list) => {
            let cands: Vec<String> = list
                .iter()
                .map(|c| format!("{}（别名 {}，host {}）", c.id, c.name, c.host))
                .collect();
            return Resp::err(
                400,
                &format!("节点别名重复: {name} 有 {} 个在线，请改用节点 id（?node=<id>）: {}", list.len(), cands.join(", ")),
            );
        }
        crate::link::Resolved::None => {}
    }
    let Some(node) = ctx.nodes.iter().find(|n| n.name == name) else {
        return Resp::err(404, &format!("未知节点: {name}（请在 nodes.toml 里登记，或 --link-to/--link-listen 建立链路）"));
    };
    let Some((host, port, prefix)) = parse_http_url(&node.url) else {
        return Resp::err(500, &format!("节点 {} 的 url 非法", node.name));
    };
    let full = format!("{prefix}{target}");
    match node_get(&host, port, &full, &node.token, wait_secs).await {
        Ok((code, ctype, body)) => Resp::text(code, &ctype, body),
        Err(e) => Resp::err(502, &format!("节点 {} 不可达: {e}", node.name)),
    }
}

/// 把 `path` + 透传参数 + 剩余跳数（node=<rest>）拼成远端请求目标
fn proxy_target(path: &str, q: &[(String, String)], hops: &[&str]) -> String {
    let mut parts: Vec<String> = q
        .iter()
        .filter(|(k, _)| k != "t" && k != "node")
        .map(|(k, v)| format!("{}={}", q_encode(k), q_encode(v)))
        .collect();
    if hops.len() > 1 {
        parts.push(format!("node={}", q_encode(&hops[1..].join(":"))));
    }
    let qs = parts.join("&");
    format!("{path}{}", if qs.is_empty() { String::new() } else { format!("?{qs}") })
}

fn prof_param(ctx: &Ctx, q: &[(String, String)]) -> String {
    let p = query_get(q, "profile").unwrap_or("");
    if p.is_empty() {
        ctx.current.clone()
    } else {
        p.to_string()
    }
}

// ---------------- HTTP 基础 ----------------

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

// ---------------- 登录失败限速（防 token 暴力尝试） ----------------

/// 60s 窗口内失败这么多次 → 封
const LOGIN_FAIL_MAX: u32 = 5;
const LOGIN_WINDOW_SECS: u64 = 60;
const LOGIN_BLOCK_BASE_SECS: u64 = 60;
const LOGIN_BLOCK_MAX_SECS: u64 = 900;

/// ip → (窗口内失败次数, 窗口起点 unix 秒, 封禁到 unix 秒)
fn login_fails() -> &'static Mutex<HashMap<std::net::IpAddr, (u32, u64, u64)>> {
    static M: OnceLock<Mutex<HashMap<std::net::IpAddr, (u32, u64, u64)>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 客户端标识 IP：优先 X-Forwarded-For 第一项（nginx 反代场景；nginx 默认覆写客户端自带的 XFF），
/// 否则 TCP peer。**本机回环 + 无 XFF = 本机操作员直连，不限速**（返回 None）
fn client_ip_for_limit(peer: Option<std::net::IpAddr>, xff: &str) -> Option<std::net::IpAddr> {
    if let Some(first) = xff.split(',').next().map(str::trim).filter(|x| !x.is_empty()) {
        if let Ok(ip) = first.parse::<std::net::IpAddr>() {
            return Some(ip);
        }
    }
    match peer {
        Some(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// 是否封禁中：Err(还需等待秒数)
fn login_blocked(ip: &std::net::IpAddr, now: u64) -> Result<(), u64> {
    let m = login_fails().lock().unwrap();
    match m.get(ip) {
        Some((_, _, until)) if *until > now => Err(*until - now),
        _ => Ok(()),
    }
}

/// 记一次登录失败；达到阈值起封禁（60s × 2^(超阈次数)，封顶 15 分钟）
fn login_fail(ip: &std::net::IpAddr, now: u64) {
    let mut m = login_fails().lock().unwrap();
    let e = m.entry(*ip).or_insert((0, now, 0));
    if now.saturating_sub(e.1) > LOGIN_WINDOW_SECS {
        // 新窗口：失败次数清零（封禁中不清）
        e.0 = 0;
        e.1 = now;
        if e.2 <= now {
            e.2 = 0;
        }
    }
    e.0 = e.0.saturating_add(1);
    if e.0 >= LOGIN_FAIL_MAX {
        let over = e.0 - LOGIN_FAIL_MAX;
        let secs = LOGIN_BLOCK_BASE_SECS
            .saturating_mul(1u64 << over.min(4))
            .min(LOGIN_BLOCK_MAX_SECS);
        e.2 = now + secs;
    }
}

/// 登录成功：清掉该 IP 的失败记录
fn login_ok(ip: &std::net::IpAddr) {
    login_fails().lock().unwrap().remove(ip);
}

/// 从 query / Cookie / Authorization 提取候选 token
fn extract_tokens(q: &[(String, String)], cookies: &str, auth: &str) -> (Option<String>, bool, bool) {
    // (候选 token, 是否带了 query token —— 用于决定是否种 cookie, 是否来自 cookie)
    let from_q = query_get(q, "t").map(|s| s.to_string());
    if from_q.is_some() {
        return (from_q, true, false);
    }
    if let Some(rest) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
        return (Some(rest.trim().to_string()), false, false);
    }
    for kv in cookies.split(';') {
        if let Some(v) = kv.trim().strip_prefix("lyzbot_dash=") {
            return (Some(v.trim().to_string()), false, true);
        }
    }
    (None, false, false)
}

/// 从 Cookie 头取某个 cookie 的值
fn cookie_val(cookies: &str, name: &str) -> Option<String> {
    for kv in cookies.split(';') {
        if let Some(v) = kv.trim().strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// 登录二次验证（虚拟 MFA）是否生效：`[dashboard] login_mfa` 显式开关优先；
/// 不设时节点有 TOTP 密钥（<dir>/dashboard_totp.secret，`lyzbot totp init` 生成）就默认开启
fn login_mfa_required(dir: &Path) -> bool {
    let cfg = crate::config::Config::load()
        .ok()
        .and_then(|c| c.dashboard)
        .and_then(|d| d.login_mfa);
    match cfg {
        Some(v) => v,
        None => mfa_ever_enabled(dir),
    }
}

/// 过了虚拟 MFA 之后的会话 cookie 值（带 .mfa 后缀，与裸 token 区分：
/// 开启登录 MFA 后，裸 token cookie 一律不认，逼着走一次 /mfa 验证）
fn dash_session_value(token: &str) -> String {
    format!("{token}.mfa")
}

/// 等待输入验证码阶段的临时 cookie 名（5 分钟生命周期）
const PENDING_COOKIE: &str = "lyzbot_dash_pending";

/// pending cookie 头值（/?t= 校验通过、还没过 MFA）
fn dash_pending_header(token: &str, secure: bool) -> String {
    format!(
        "{PENDING_COOKIE}={token}.pending; HttpOnly; SameSite=Strict; Path=/; Max-Age=300{}",
        if secure { "; Secure" } else { "" }
    )
}

/// 清除 pending cookie
fn dash_pending_clear_header(secure: bool) -> String {
    format!(
        "{PENDING_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    )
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
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

async fn write_resp(sock: &mut TcpStream, r: &Resp, head_only: bool) -> std::io::Result<()> {
    let mut h = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'self'; img-src 'self' data:; frame-ancestors 'none'\r\n",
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

/// 读请求头（到 \r\n\r\n 为止，≤ MAX_HEADER）；返回 (head 文本, \r\n\r\n 之后已读到的字节)
async fn read_head(sock: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            return Some((head, buf[pos + 4..].to_vec()));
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

/// 把 POST body 读满 content_length（已有 rest 部分）
async fn read_body(sock: &mut TcpStream, mut rest: Vec<u8>, content_length: usize) -> Option<Vec<u8>> {
    if content_length > MAX_BODY {
        return None;
    }
    while rest.len() < content_length {
        let mut tmp = [0u8; 4096];
        match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => rest.extend_from_slice(&tmp[..n]),
            _ => break,
        }
    }
    rest.truncate(content_length);
    Some(rest)
}

async fn handle(mut sock: TcpStream, ctx: Arc<Ctx>) {
    let peer_ip = sock.peer_addr().ok().map(|a| a.ip());
    let Some((head, rest)) = read_head(&mut sock).await else {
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
    if method != "GET" && !head_only && method != "POST" {
        let r = Resp::err(405, "仅支持 GET/HEAD/POST");
        let _ = write_resp(&mut sock, &r, false).await;
        return;
    }
    let (path, q) = split_target(&target);

    // 登录失败限速（防暴力猜 token）：封禁中的 IP 一律 429（本机回环直连不限）
    let lim_ip = client_ip_for_limit(peer_ip, hget("x-forwarded-for"));
    let ip_s = lim_ip.map(|i| i.to_string()).unwrap_or_else(|| "local".to_string());
    // 审计用目录（登录失败/封禁/MFA 失败/写操作都记 <dir>/audit.jsonl，带 IP）
    let audit_dir = {
        let prof = prof_param(&ctx, &q);
        prof_dir(&ctx, &prof)
    };
    if let Some(ip) = &lim_ip {
        let now = unix_now();
        if let Err(wait) = login_blocked(ip, now) {
            if let Some(d) = &audit_dir {
                dash_audit(d, "login_blocked", json!({"ip": ip_s}));
            }
            let r = Resp::text(429, "text/plain; charset=utf-8", format!("429 登录失败次数过多，请 {wait}s 后再试"))
                .with_header("Retry-After", &wait.to_string());
            let _ = write_resp(&mut sock, &r, head_only).await;
            return;
        }
    }

    // 鉴权（所有方法）：本机 dashboard_token，或集群只读 token（cluster_token）
    let (tok, via_query, from_cookie) = extract_tokens(&q, hget("cookie"), hget("authorization"));
    // 登录二次验证（虚拟 MFA）：开启时 cookie 只认过了 MFA 的会话值（token.mfa），裸 token cookie 不算。
    // 门禁属于 dashboard 本体（cookie 由它签发 → 看 ctx.base 的 TOTP/配置），不看被查询的 profile 目录：
    // 0.7.0/0.7.1 按 profile 目录判定，切到没有 TOTP 密钥的 profile → mfa_gate=false → token.mfa 拿去比裸 token → 401 →
    // SSE 重连风暴 → login_fail 5 次后整机 IP 封 60s（连 /、/mfa 都 429）
    let mfa_gate = login_mfa_required(&ctx.base);
    let own_ok = match tok.as_deref() {
        Some(t) if from_cookie => {
            // token.mfa 是更强的会话凭证，永远接受；裸 token 只在未开 MFA 时接受
            ct_eq(t, &dash_session_value(&ctx.token)) || (!mfa_gate && ct_eq(t, &ctx.token))
        }
        Some(t) => ct_eq(t, &ctx.token),
        None => false,
    };
    let cluster_ok = ctx
        .cluster_token
        .as_deref()
        .map(|c| tok.as_deref().map(|t| ct_eq(t, c)).unwrap_or(false))
        .unwrap_or(false);
    // ---- 登录二次验证（虚拟 MFA）端点：未过 MFA 前只认 pending cookie ----
    // 页面 /?t= → 302 /mfa（带 5 分钟 pending cookie）→ 输 6 位码 POST /api/login/mfa → 发正式会话 cookie（token.mfa）
    if ctx.ui && method == "GET" && path == "/mfa" {
        let pending_ok = cookie_val(hget("cookie"), PENDING_COOKIE)
            .as_deref()
            .map(|v| ct_eq(v, &format!("{}.pending", ctx.token)))
            .unwrap_or(false);
        let session_ok = cookie_val(hget("cookie"), "lyzbot_dash")
            .as_deref()
            .map(|v| ct_eq(v, &dash_session_value(&ctx.token)))
            .unwrap_or(false);
        let r = if mfa_gate && (pending_ok || session_ok) {
            Resp::text(200, "text/html; charset=utf-8", MFA_HTML)
        } else {
            Resp::text(401, "text/plain; charset=utf-8", "401 需要先通过 /?t=<dashboard_token> 登录")
        };
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    if ctx.ui && method == "GET" && path == "/mfa.js" {
        let r = Resp::text(200, "text/javascript; charset=utf-8", MFA_JS);
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    // /mfa 页面要加载 /app.css：未过 MFA 前带着 pending cookie 也放行样式表（无敏感数据）
    if ctx.ui && method == "GET" && path == "/app.css" {
        let pending_ok = cookie_val(hget("cookie"), PENDING_COOKIE)
            .as_deref()
            .map(|v| ct_eq(v, &format!("{}.pending", ctx.token)))
            .unwrap_or(false);
        let session_ok = cookie_val(hget("cookie"), "lyzbot_dash")
            .as_deref()
            .map(|v| ct_eq(v, &dash_session_value(&ctx.token)))
            .unwrap_or(false);
        if mfa_gate && (pending_ok || session_ok) {
            let r = Resp::text(200, "text/css; charset=utf-8", APP_CSS);
            let _ = write_resp(&mut sock, &r, head_only).await;
            return;
        }
    }
    if method == "POST" && path == "/api/login/mfa" {
        let r = login_mfa_post(
            &mut sock,
            rest,
            hget("content-length"),
            hget("cookie"),
            hget("x-requested-with"),
            xfp_is_https(hget("x-forwarded-proto")),
            &ctx,
            audit_dir.as_deref(),
            &ip_s,
        )
        .await;
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    if !own_ok && !cluster_ok {
        // 带了本机会话形状的 cookie（token.mfa / token，值等于本机 token）仍被拒 → 多半是前端/配置问题，
        // 不计 login_fail：否则一个 UI bug 会把整台机器的 IP 封 60s（连 /、/mfa 都打不开）
        let session_shaped = cookie_val(hget("cookie"), "lyzbot_dash")
            .as_deref()
            .map(|v| ct_eq(v, &dash_session_value(&ctx.token)) || ct_eq(v, &ctx.token))
            .unwrap_or(false);
        if let Some(ip) = &lim_ip {
            if !session_shaped {
                login_fail(ip, unix_now());
            }
        }
        if let Some(d) = &audit_dir {
            dash_audit(d, "login_fail", json!({"ip": ip_s, "path": path}));
        }
        let r = Resp::text(
            401,
            "text/plain; charset=utf-8",
            "401 需要 token：访问 /?t=<dashboard_token>（见 <data_dir>/dashboard_token），或带 Authorization: Bearer <token>",
        );
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    if let Some(ip) = &lim_ip {
        login_ok(ip);
    }
    // 页面用 `/?t=<token>` 首次登录：换完 cookie 立刻 302 到不带 token 的 URL（token 不进浏览器历史/日志）。
    // 只对 UI 角色且本机（非 ?node= 远端）生效；serve 角色无 UI（应 404）、远端节点页（应 400）走原路由
    let remote_node_q = query_get(&q, "node").map(|n| !n.is_empty() && n != "local").unwrap_or(false);
    if via_query && own_ok && ctx.ui && !remote_node_q && (path == "/" || path == "/index.html") {
        let secure = xfp_is_https(hget("x-forwarded-proto"));
        let session_val = dash_session_value(&ctx.token);
        if mfa_gate {
            let has_session = cookie_val(hget("cookie"), "lyzbot_dash")
                .as_deref()
                .map(|v| ct_eq(v, &session_val))
                .unwrap_or(false);
            if !has_session {
                if let Some(d) = &audit_dir {
                    dash_audit(d, "login_mfa_pending", json!({"ip": ip_s}));
                }
                let r = Resp::text(302, "text/plain; charset=utf-8", "需要虚拟 MFA 验证码，跳转到 /mfa")
                    .with_header("Location", "/mfa")
                    .with_header("Set-Cookie", &dash_pending_header(&ctx.token, secure));
                let _ = write_resp(&mut sock, &r, head_only).await;
                return;
            }
        }
        if let Some(d) = &audit_dir {
            dash_audit(d, "login_ok", json!({"ip": ip_s, "via": "query_redirect"}));
        }
        let cookie_v = if mfa_gate { session_val } else { ctx.token.clone() };
        let r = Resp::text(302, "text/plain; charset=utf-8", "已登录，跳转到 /")
            .with_header("Location", "/")
            .with_header("Set-Cookie", &dash_cookie_header(&cookie_v, secure));
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }
    // 集群 token 只覆盖元数据端点：聊天正文/记忆/日志默认不共享（对端加 --cluster-share-content 才开放）
    if cluster_ok && !own_ok && !ctx.cluster_share_content && cluster_sensitive_path(&path) {
        let r = Resp::err(
            403,
            "集群 token 不覆盖敏感端点（聊天正文 /api/sessions/<k>/messages、记忆 /api/memory、日志 /api/logs）：\
             对端启动时加 --cluster-share-content 才开放，或用本机 dashboard_token",
        );
        let _ = write_resp(&mut sock, &r, head_only).await;
        return;
    }

    let mut resp = if method == "POST" {
        if !own_ok {
            Resp::err(403, "集群 token 只读：写操作需要本机 dashboard_token")
        } else if query_get(&q, "node").map(|n| !n.is_empty() && n != "local").unwrap_or(false) {
            Resp::err(403, "只读联机：远端节点暂不支持写操作")
        } else if !ctx.write {
            Resp::err(403, "只读模式：启动时加 --allow-write 才能写操作")
        } else if hget("x-requested-with") != CSRF_HEADER_VALUE {
            Resp::err(403, "缺少 X-Requested-With: lyzbot-dashboard（CSRF 保护）")
        } else if let Some(r) = write_mfa_gate(&path, &q, &ctx, hget("x-totp"), &ip_s) {
            // 写操作虚拟 MFA（[link] write_require_mfa=true 或 <dir>/dashboard_write_mfa 存在）
            r
        } else {
            let cl: usize = hget("content-length").parse().unwrap_or(0);
            match read_body(&mut sock, rest, cl).await {
                Some(body) => post_route(&path, &body, &q, &ctx, &ip_s),
                None => Resp::err(413, "body 过大或读取失败"),
            }
        }
    } else if path == "/api/events" {
        if let Some(n) = query_get(&q, "node") {
            if !n.is_empty() && n != "local" {
                let r = Resp::err(400, "SSE 只支持本地节点（远端是只读拉取，不做长连接）");
                let _ = write_resp(&mut sock, &r, head_only).await;
                return;
            }
        }
        let prof = prof_param(&ctx, &q);
        if prof_dir(&ctx, &prof).is_none() {
            let r = prof_reject(&prof);
            let _ = write_resp(&mut sock, &r, true).await;
            return;
        }
        handle_sse(sock, ctx, prof).await;
        return;
    } else if path == "/api/node/chat/stream" {
        let cid = query_get(&q, "cid").unwrap_or_default();
        if !crate::remote_chat::valid_cid(&cid) {
            let r = Resp::err(400, "cid 非法");
            let _ = write_resp(&mut sock, &r, head_only).await;
            return;
        }
        handle_node_chat_sse(sock, cid.to_string()).await;
        return;
    } else if path == "/api/incidents/export" {
        api_incidents_export(&q, &ctx).await
    } else if let Some(n) = query_get(&q, "node").filter(|n| !n.is_empty() && *n != "local") {
        proxy_node(&path, &q, &ctx, n).await
    } else if path == "/api/nodes" {
        api_nodes(&q, &ctx).await
    } else {
        route(&path, &q, &ctx)
    };
    if via_query && !mfa_gate {
        resp = resp.with_header(
            "Set-Cookie",
            &dash_cookie_header(&ctx.token, xfp_is_https(hget("x-forwarded-proto"))),
        );
    }
    let _ = write_resp(&mut sock, &resp, head_only).await;
}

/// POST /api/login/mfa：虚拟 MFA 验证码换正式会话 cookie。
/// 需要 pending cookie（/?t= 换来的 5 分钟临时 cookie）或已过 MFA 的会话 cookie；CSRF 头同其他写操作。
async fn login_mfa_post(
    sock: &mut TcpStream,
    rest: Vec<u8>,
    content_len: &str,
    cookies: &str,
    csrf: &str,
    secure: bool,
    ctx: &Ctx,
    dir: Option<&Path>,
    ip: &str,
) -> Resp {
    if csrf != CSRF_HEADER_VALUE {
        return Resp::err(403, "缺少 X-Requested-With: lyzbot-dashboard（CSRF 保护）");
    }
    let pending_val = format!("{}.pending", ctx.token);
    let pending_ok = cookie_val(cookies, PENDING_COOKIE)
        .as_deref()
        .map(|v| ct_eq(v, &pending_val))
        .unwrap_or(false);
    let session_ok = cookie_val(cookies, "lyzbot_dash")
        .as_deref()
        .map(|v| ct_eq(v, &dash_session_value(&ctx.token)))
        .unwrap_or(false);
    if !pending_ok && !session_ok {
        return Resp::err(401, "登录已过期：重新打开 /?t=<dashboard_token>");
    }
    let Some(dir) = dir else {
        return Resp::err(400, "profile 名非法");
    };
    if !login_mfa_required(dir) {
        return Resp::err(403, "未开启登录二次验证（虚拟 MFA）");
    }
    let cl: usize = content_len.parse().unwrap_or(0);
    let Some(body) = read_body(sock, rest, cl).await else {
        return Resp::err(413, "body 过大或读取失败");
    };
    let bv: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let code = bv.get("code").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let now = unix_now();
    if let Some(wait) = crate::totp::mfa_blocked(now) {
        dash_audit(dir, "mfa_fail", json!({"endpoint": "/api/login/mfa", "reason": "blocked", "ip": ip}));
        return Resp::err(429, &format!("MFA 失败次数过多，请 {wait}s 后再试"));
    }
    let secret = match load_mfa_secret(dir, "/api/login/mfa", ip) {
        Ok(sec) => sec,
        Err(msg) => return Resp::err(403, msg),
    };
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) || crate::totp::verify_step(dir, &secret, &code, now).is_none() {
        crate::totp::mfa_fail(now);
        dash_audit(dir, "mfa_fail", json!({"endpoint": "/api/login/mfa", "reason": "bad_code", "ip": ip}));
        return Resp::err(403, "MFA 验证码错误或已用过（同一个 30s 验证码只能用一次）");
    }
    crate::totp::mfa_ok();
    dash_audit(dir, "login_mfa_ok", json!({"ip": ip}));
    Resp::json(&json!({ "ok": true }))
        .with_header("Set-Cookie", &dash_cookie_header(&dash_session_value(&ctx.token), secure))
        .with_header("Set-Cookie", &dash_pending_clear_header(secure))
}

// ---------------- GET 路由 ----------------

fn route(path: &str, q: &[(String, String)], ctx: &Ctx) -> Resp {
    match path {
        "/" | "/index.html" if ctx.ui => Resp::text(200, "text/html; charset=utf-8", INDEX_HTML),
        "/app.css" if ctx.ui => Resp::text(200, "text/css; charset=utf-8", APP_CSS),
        "/app.js" if ctx.ui => Resp::text(200, "text/javascript; charset=utf-8", APP_JS),
        "/api/status" => api_status(ctx, q),
        "/api/sessions" => api_sessions(ctx, q),
        "/api/usage" => api_usage(ctx, q),
        "/api/cron" => api_cron(ctx, q),
        "/api/memory" => api_memory(ctx, q),
        "/api/subagents" => api_subagents(ctx, q),
        "/api/profiles" => api_profiles(ctx),
        "/api/logs" => api_logs(ctx, q),
        "/api/skills" => api_skills(ctx, q),
        "/api/tools" => api_tools(ctx, q),
        "/api/env" => api_env(q),
        "/api/incidents" => api_incidents(ctx, q),
        "/api/lessons" => api_lessons(ctx, q),
        "/api/cron/run-result" => api_cron_run_result(ctx, q),
        "/api/model" => api_model(ctx, q),
        "/api/approvals" => api_approvals(ctx, q),
        "/api/extensions" => api_extensions(ctx, q),
        "/api/doctor" => api_doctor(),
        "/api/node/chat/mfa" => {
            let prof = prof_param(ctx, q);
            match prof_dir(ctx, &prof) {
                Some(dir) => Resp::json(&json!({ "required": chat_mfa_required(&dir) })),
                None => prof_reject(&prof),
            }
        }
        p if p.starts_with("/api/sessions/") && p.ends_with("/messages") => {
            let key = &p["/api/sessions/".len()..p.len() - "/messages".len()];
            api_messages(ctx, q, &url_decode(key))
        }
        _ => Resp::err(404, "not found"),
    }
}

/// 链路请求（来自对端 TLS 长连接）→ 本地只读响应
pub fn make_link_handler(ctx: Arc<Ctx>) -> crate::link::Handler {
    Arc::new(move |path: String| {
        let ctx = ctx.clone();
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = crate::link::FrameResp> + Send>> =
            Box::pin(async move { link_dispatch(&ctx, &path).await });
        fut
    })
}

/// 链路只读分派：只放行只读白名单端点；敏感端点受 --cluster-share-content 控制；
/// `?profile=` 等其他参数照常走各 handler 的 --all 门禁
async fn link_dispatch(ctx: &Ctx, target: &str) -> crate::link::FrameResp {
    let (path, q) = split_target(target);
    let resp = if path == "/api/nodes" {
        api_nodes(&q, ctx).await
    } else if proxy_allowed(&path) {
        if cluster_sensitive_path(&path) && !ctx.cluster_share_content {
            Resp::err(
                403,
                "集群 token 不覆盖敏感端点（聊天正文 /api/sessions/<k>/messages、记忆 /api/memory、日志 /api/logs）：\
                 对端启动时加 --cluster-share-content 才开放，或用本机 dashboard_token",
            )
        } else {
            route(&path, &q, ctx)
        }
    } else {
        Resp::err(404, &format!("链路只读端点不支持: {path}"))
    };
    crate::link::FrameResp { code: resp.code, ctype: resp.ctype, body: resp.body }
}

// ---------------- DB 连接 ----------------

fn ro_conn(db: &Path) -> Result<rusqlite::Connection, String> {
    if !db.exists() {
        return Err(format!("db 不存在: {}", db.display()));
    }
    let c = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开 db 失败: {e}"))?;
    let _ = c.busy_timeout(Duration::from_millis(3000));
    Ok(c)
}

/// 写连接（仅 --allow-write 路径）
fn rw_conn(db: &Path) -> Result<rusqlite::Connection, String> {
    let c = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("打开 db 失败: {e}"))?;
    let _ = c.busy_timeout(Duration::from_millis(5000));
    Ok(c)
}

/// 轻量解析某 profile 的 config.toml（不依赖全局 profile 状态）
fn read_cfg_light(dir: &Path) -> Result<Value, String> {
    let p = dir.join("config.toml");
    let txt = std::fs::read_to_string(&p).map_err(|e| format!("读 config.toml 失败: {e}"))?;
    let v: toml::Value = toml::from_str(&txt).map_err(|e| format!("config.toml 解析失败: {e}"))?;
    let model = v
        .get("model")
        .and_then(|m| m.get("model"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let api_base = v
        .get("model")
        .and_then(|m| m.get("api_base"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let effort = v
        .get("model")
        .and_then(|m| m.get("reasoning_effort"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let mut ch: Vec<&str> = Vec::new();
    for k in ["qq", "wecom", "weixin"] {
        if v.get(k).map(|x| x.is_table()).unwrap_or(false) {
            ch.push(k);
        }
    }
    Ok(json!({"model": model, "api_base": api_base, "channels": ch, "reasoning_effort": effort}))
}

// ---------------- GET 处理 ----------------

fn api_status(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let prof = prof_param(ctx, q);
    let Some(dir) = prof_dir(ctx, &prof) else {
        return prof_reject(&prof);
    };
    let mut out = json!({});
    out["profile"] = json!(if prof.is_empty() { "default".to_string() } else { prof.clone() });
    out["data_dir"] = json!(dir.display().to_string());
    out["paused"] = json!(dir.join("PAUSED").exists());
    out["write"] = json!(ctx.write);
    out["all"] = json!(ctx.all);
    // profile.toml 元数据（展示名/描述，CLI `profile describe` / rename default 设置）
    let meta = crate::profile::read_meta(&dir);
    if !meta.display_name.is_empty() {
        out["display_name"] = json!(meta.display_name);
    }
    if !meta.description.is_empty() {
        out["description"] = json!(meta.description);
    }
    match read_cfg_light(&dir) {
        Ok(v) => {
            out["model"] = v["model"].clone();
            out["api_base"] = v["api_base"].clone();
            out["channels"] = v["channels"].clone();
        }
        Err(e) => out["config_error"] = json!(e),
    }
    let db = dir.join("lyzbot.db");
    match ro_conn(&db) {
        Ok(c) => {
            let one = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
            out["messages"] = json!(one("SELECT COUNT(*) FROM messages"));
            out["sessions"] = json!(one("SELECT COUNT(DISTINCT session) FROM messages"));
            out["cron"] = json!(one("SELECT COUNT(*) FROM cron"));
            out["cron_enabled"] = json!(one("SELECT COUNT(*) FROM cron WHERE enabled=1"));
            out["subagents_running"] = json!(one("SELECT COUNT(*) FROM subagents WHERE state='running'"));
            out["db_size_mb"] = json!((std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0) as f64) / 1048576.0);
        }
        Err(e) => out["db_error"] = json!(e),
    }
    out["tools"] = json!(crate::tools::ToolRegistry::discover(&dir.join("tools")).map(|r| r.defs.len()).unwrap_or(0));
    out["skills"] = json!(crate::skills::index(&dir.join("skills")).len());
    let svc: Vec<Value> = crate::service::installed_agents()
        .into_iter()
        .map(|(unit, _p, running, st)| json!({"unit": unit, "running": running, "state": st}))
        .collect();
    out["services"] = json!(svc);
    Resp::json(&out)
}

fn api_profiles(ctx: &Ctx) -> Resp {
    // 摘要逻辑（元数据/技能数/运行状态/墓碑/凭据冲突）统一在 profile.rs，与 CLI `profile list` 同源
    Resp::json(&crate::profile::dashboard_profiles(&ctx.base, ctx.all, cur_prof(ctx)))
}

/// 节点清单：local + 配置的直连节点；`?tree=1` 时 BFS 展开各节点的 peers（多跳，最多 MAX_HOPS 跳），
/// 展开用各节点自己在 /api/nodes 里报的 url + 集群 token（没有 cluster_token 就只列直连）
async fn api_nodes(q: &[(String, String)], ctx: &Ctx) -> Resp {
    let tree = query_get(q, "tree").map(|v| v == "1" || v == "true").unwrap_or(false);
    let mut local = json!({
        "name": "local", "local": true, "url": "", "chain": "",
        "host": crate::link::local_hostname()
    });
    if !ctx.link_name.is_empty() {
        local["alias"] = json!(ctx.link_name);
    }
    let mut out = vec![local];
    let mut seen: Vec<String> = Vec::new();
    for n in &ctx.nodes {
        seen.push(n.name.clone());
        out.push(json!({"name": n.name, "local": false, "url": n.url, "chain": n.name}));
    }
    // 组网链路节点（TLS 长连接）：hub 上是入站客户端，客户端上是 hub。
    // name 是别名（可重复）；id 唯一；chain=id（路由用，?node=<id>）
    for c in ctx.links.all() {
        if seen.iter().any(|s| s == &c.id) {
            continue;
        }
        seen.push(c.id.clone());
        out.push(json!({
            "name": c.name, "local": false, "url": "",
            "chain": c.id, "id": c.id, "link": true,
            "peer": c.peer, "host": c.host,
        }));
    }
    if tree {
        if let Some(ct) = ctx.cluster_token.clone() {
            // 只向"本节点已登记节点的 host 集合"内展开：邻居上报的陌生地址不访问、也不发集群 token（防 SSRF/诱导外泄）
            let known_hosts: Vec<String> = ctx
                .nodes
                .iter()
                .filter_map(|n| parse_http_url(&n.url).map(|(h, _, _)| h.to_ascii_lowercase()))
                .collect();
            let host_ok = |h: &str| known_hosts.iter().any(|k| k == &h.to_ascii_lowercase());
            // 待展开队列：(chain, url)；每项最多 2s，失败只跳过展开
            let mut frontier: Vec<(String, String)> = ctx.nodes.iter().map(|n| (n.name.clone(), n.url.clone())).collect();
            while !frontier.is_empty() {
                let mut next: Vec<(String, String)> = Vec::new();
                for (chain, url) in frontier {
                    let hops = chain.split(':').count();
                    if hops >= MAX_HOPS {
                        continue;
                    }
                    let Some((host, port, prefix)) = parse_http_url(&url) else { continue };
                    if !host_ok(&host) {
                        continue;
                    }
                    let Ok((code, _, body)) = node_get(&host, port, &format!("{prefix}/api/nodes"), &ct, 2).await else {
                        continue;
                    };
                    if code != 200 {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&body) else { continue };
                    for ent in v["nodes"].as_array().cloned().unwrap_or_default() {
                        if ent["local"].as_bool().unwrap_or(false) {
                            continue;
                        }
                        let Some(name) = ent["name"].as_str() else { continue };
                        if !valid_node_name(name) || seen.iter().any(|s| s == name) {
                            continue;
                        }
                        let Some(curl) = ent["url"].as_str() else { continue };
                        let Some((chost, _, _)) = parse_http_url(curl) else { continue };
                        if !host_ok(&chost) {
                            continue;
                        }
                        seen.push(name.to_string());
                        let c = format!("{chain}:{name}");
                        out.push(json!({"name": name, "local": false, "url": curl, "chain": c}));
                        next.push((c, curl.to_string()));
                    }
                }
                frontier = next;
            }
        }
    }
    Resp::json(&json!({"nodes": out, "cluster": ctx.cluster_token.is_some()}))
}

fn api_sessions(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let c = match ro_conn(&dir.join("lyzbot.db")) {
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
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
    });
    if let Ok(it) = it {
        for row in it.flatten() {
            let (sess, n, last_ts, last_id) = row;
            let preview: String = c
                .query_row("SELECT content FROM messages WHERE id=?", rusqlite::params![last_id], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect();
            rows.push(json!({"session": sess, "messages": n, "last_ts": last_ts, "preview": preview}));
        }
    }
    Resp::json(&json!({"sessions": rows}))
}

fn api_messages(ctx: &Ctx, q: &[(String, String)], key: &str) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let c = match ro_conn(&dir.join("lyzbot.db")) {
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
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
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
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let c = match ro_conn(&dir.join("lyzbot.db")) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let days: i64 = query_get(q, "days").and_then(|v| v.parse().ok()).unwrap_or(30).clamp(1, 365);
    let mut by_day: Vec<Value> = Vec::new();
    if let Ok(mut stmt) =
        c.prepare("SELECT day, SUM(prompt), SUM(completion) FROM usage GROUP BY day ORDER BY day DESC LIMIT ?")
    {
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

fn api_cron(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    // ?full=1：prompt 不截断（编辑表单需要完整文本）
    let full = query_get(q, "full").map(|v| v == "1" || v == "true").unwrap_or(false);
    let c = match ro_conn(&dir.join("lyzbot.db")) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let mut rows: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare("SELECT id, cron, prompt, target, enabled, script, last_run FROM cron ORDER BY id")
    {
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
                    "prompt": if full { prompt.clone() } else { prompt.chars().take(200).collect::<String>() },
                    "target": target, "enabled": enabled != 0, "script": script,
                    // last_run 统一暴露 Unix 秒（0=从未运行）；last_run_min 保留库内分钟计数兼容旧消费方
                    "last_run": if last_run > 0 { last_run * 60 } else { 0 },
                    "last_run_min": last_run
                }));
            }
        }
    }
    Resp::json(&json!({"cron": rows}))
}

fn api_memory(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let c = match ro_conn(&dir.join("lyzbot.db")) {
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

fn api_subagents(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let c = match ro_conn(&dir.join("lyzbot.db")) {
        Ok(c) => c,
        Err(e) => return Resp::err(500, &e),
    };
    let mut rows: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = c.prepare(
        "SELECT id, session, goal, state, substr(result,1,600), created_at, updated_at FROM subagents ORDER BY updated_at DESC LIMIT 100",
    ) {
        if let Ok(it) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4).unwrap_or_default(),
                r.get::<_, i64>(5).unwrap_or(0),
                r.get::<_, i64>(6).unwrap_or(0),
            ))
        }) {
            for (id, session, goal, state, result, created_at, updated_at) in it.flatten() {
                rows.push(json!({
                    "id": id, "session": session, "goal": goal.chars().take(200).collect::<String>(),
                    "state": state, "result": result, "created_at": created_at, "updated_at": updated_at
                }));
            }
        }
    }
    Resp::json(&json!({"subagents": rows}))
}

fn api_logs(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let unit = query_get(q, "unit").unwrap_or("wecom");
    if !LOG_UNITS.contains(&unit) {
        return Resp::err(400, &format!("unit 只允许 {}", LOG_UNITS.join("/")));
    }
    let lines: usize = query_get(q, "lines").and_then(|v| v.parse().ok()).unwrap_or(120).clamp(1, 1000);
    #[cfg(windows)]
    {
        // Windows 没有 journalctl：读启动器重定向的日志文件（<data_dir>/logs/<unit>.log，见 INSTALL-windows §5）
        let dir = prof_dir(ctx, &prof_param(ctx, q)).unwrap_or_else(crate::config::data_dir);
        if let Some((p, t)) = crate::service::tail_unit_log(&dir, unit, lines) {
            return Resp::text(
                200,
                "text/plain; charset=utf-8",
                format!("（日志文件: {}）\n{t}", p.display()),
            );
        }
        return Resp::text(
            200,
            "text/plain; charset=utf-8",
            format!(
                "（未找到 Windows 日志文件 {}：Windows 没有 journalctl，日志来自启动器重定向（INSTALL-windows.md §5 的 launch-*.ps1 把 `lyzbot {unit}` 输出写入 logs/{unit}.log）；若你是手工在终端里跑的，日志在终端窗口里）",
                dir.join("logs").join(format!("{unit}.log")).display()
            ),
        );
    }
    #[cfg(not(windows))]
    {
    let full = crate::service::unit_for(unit);
    let out = std::process::Command::new("journalctl")
        .args(["--user", "-u", &full, "-n", &lines.to_string(), "--no-pager"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            Resp::text(200, "text/plain; charset=utf-8", String::from_utf8_lossy(&o.stdout).to_string())
        }
        Ok(o) => Resp::text(
            200,
            "text/plain; charset=utf-8",
            format!("（journalctl 失败: {}）", String::from_utf8_lossy(&o.stderr).trim()),
        ),
        Err(e) => Resp::text(200, "text/plain; charset=utf-8", format!("（journalctl 不可用: {e}）")),
    }
    }
}

fn api_skills(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let list = crate::skills::index(&dir.join("skills"));
    let rows: Vec<Value> = list
        .into_iter()
        .map(|s| json!({"name": s.name, "category": s.category, "description": s.description}))
        .collect();
    Resp::json(&json!({"skills": rows}))
}

/// 写操作审计：dashboard 所有写端点记一条（落 <dir>/audit.jsonl）
fn dash_audit(dir: &Path, op: &str, mut fields: Value) {
    if let Some(o) = fields.as_object_mut() {
        o.insert("op".to_string(), json!(op));
    }
    crate::audit::log_to(dir, "dashboard", "dashboard", fields);
}

/// 去掉 ANSI 转义（cron 子进程 stderr 里的 tracing 颜色）
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for c2 in it.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 供应商名合法性（用作 /model <name> 与 config 表项）
fn valid_provider_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        && !n.eq_ignore_ascii_case("reset")
}

/// 编辑 config.toml 的 [[model.providers]]（toml_edit 保留注释/格式；写前校验能解析成 Config；备份 .bak）
fn edit_providers_in_config(path: &Path, input: &Value, remove: bool) -> Result<(), String> {
    let txt = std::fs::read_to_string(path).map_err(|e| format!("读 config.toml 失败: {e}"))?;
    let mut doc: toml_edit::DocumentMut = txt
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("config.toml 解析失败: {e}"))?;
    let name = input.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return Err("缺 name".into());
    }
    let Some(model_tbl) = doc.get_mut("model").and_then(|m| m.as_table_mut()) else {
        return Err("config.toml 里没有 [model] 表".into());
    };
    let providers_item = model_tbl
        .entry("providers")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    let Some(aot) = providers_item.as_array_of_tables_mut() else {
        return Err("config.toml 的 model.providers 不是 [[model.providers]] 表数组，无法安全编辑".into());
    };
    let idx = aot.iter().position(|t| {
        t.get("name")
            .and_then(|i| i.as_str())
            .map(|n| n.trim().eq_ignore_ascii_case(&name))
            .unwrap_or(false)
    });
    if remove {
        let Some(i) = idx else {
            return Err(format!("未找到供应商「{name}」"));
        };
        aot.remove(i);
    } else {
        use toml_edit::value;
        let api_base = input.get("api_base").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let model_name = input.get("model").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if !(api_base.starts_with("http://") || api_base.starts_with("https://")) {
            return Err("api_base 要以 http:// 或 https:// 开头".into());
        }
        if model_name.is_empty() {
            return Err("model 不能为空".into());
        }
        let eff = input
            .get("reasoning_effort")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !eff.is_empty() && !["none", "low", "high", "max"].contains(&eff.as_str()) {
            return Err("reasoning_effort 只允许 none/low/high/max（留空=不设）".into());
        }
        let tier = input.get("tier").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let key_in = input.get("api_key").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let t = match idx {
            Some(i) => aot.get_mut(i).ok_or("providers 索引越界")?,
            None => {
                aot.push(toml_edit::Table::new());
                let n = aot.len();
                aot.get_mut(n - 1).ok_or("providers push 失败")?
            }
        };
        t["name"] = value(name.as_str());
        t["api_base"] = value(api_base.as_str());
        t["model"] = value(model_name.as_str());
        // api_key：编辑时留空 = 保留旧值；新建时留空写空串
        if !key_in.is_empty() || !t.contains_key("api_key") {
            t["api_key"] = value(key_in.as_str());
        }
        if eff.is_empty() {
            t.remove("reasoning_effort");
        } else {
            t["reasoning_effort"] = value(eff.as_str());
        }
        if let Some(wt) = input.get("web_tools").and_then(|x| x.as_bool()) {
            t["web_tools"] = value(wt);
        }
        if tier.is_empty() {
            t.remove("tier");
        } else {
            t["tier"] = value(tier.as_str());
        }
    }
    let out = doc.to_string();
    // 写前校验：能重新解析成 Config 才落盘（防止把配置写坏）
    toml::from_str::<crate::config::Config>(&out)
        .map_err(|e| format!("改动后 config.toml 校验失败（未写入）: {e}"))?;
    let _ = std::fs::copy(path, path.with_extension("toml.bak"));
    std::fs::write(path, out).map_err(|e| format!("写 config.toml 失败: {e}"))?;
    Ok(())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 校验 cron 输入（与 `lyzbot cron add` 同规则）
fn check_cron_input(expr: &str, prompt: &str, target: &str, script: &str) -> Result<(), String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err("cron 表达式要 5 个字段：分 时 日 月 周（例：\"30 9 * * *\" 每天 9:30）".into());
    }
    for f in &fields {
        if !f.chars().all(|c| c.is_ascii_digit() || "*/,-".contains(c)) {
            return Err(format!("cron 字段非法: {f}"));
        }
    }
    if !(target.starts_with("qq:")
        || target.starts_with("wecom:")
        || target.starts_with("weixin:")
        || target == "local")
    {
        return Err("target 要以 qq: / wecom: / weixin: 开头（如 qq:c2c:<openid>），或 \"local\"".into());
    }
    if prompt.trim().is_empty() && script.trim().is_empty() {
        return Err("prompt 与 script 至少给一个".into());
    }
    if !script.trim().is_empty() {
        let n = script.trim();
        if n.contains("..") || n.starts_with('/') || n.contains('\\') {
            return Err("script 必须是 <data_dir>/scripts/ 下的相对文件名".into());
        }
    }
    Ok(())
}

fn cron_run_file(dir: &Path, id: i64) -> PathBuf {
    dir.join("cron").join(format!(".run-{id}.json"))
}

/// 手动立即执行的结果（前端轮询）：<dir>/cron/.run-<id>.json
fn api_cron_run_result(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let Some(id) = query_get(q, "id").and_then(|v| v.parse::<i64>().ok()).filter(|v| *v > 0) else {
        return Resp::err(400, "id 非法");
    };
    match std::fs::read_to_string(cron_run_file(&dir, id))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        Some(v) => Resp::json(&v),
        None => Resp::json(&json!({"never": true, "running": false})),
    }
}

/// GET /api/model：生效模型 + 覆盖状态（model_override.json/.txt）+ 配置里的 providers 列表
fn api_model(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let cfgv = match read_cfg_light(&dir) {
        Ok(v) => v,
        Err(e) => return Resp::err(500, &e),
    };
    let mut providers: Vec<Value> = Vec::new();
    if let Ok(txt) = std::fs::read_to_string(dir.join("config.toml")) {
        if let Ok(tv) = toml::from_str::<toml::Value>(&txt) {
            if let Some(arr) = tv
                .get("model")
                .and_then(|m| m.get("providers"))
                .and_then(|x| x.as_array())
            {
                for it in arr {
                    let g = |k: &str| it.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    if g("name").is_empty() {
                        continue;
                    }
                    providers.push(json!({
                        "name": g("name"), "model": g("model"),
                        "api_base": g("api_base"), "tier": g("tier"),
                        "reasoning_effort": g("reasoning_effort"),
                        "web_tools": it.get("web_tools").and_then(|x| x.as_bool()).unwrap_or(false),
                        "has_key": !g("api_key").is_empty()
                    }));
                }
            }
        }
    }
    let json_ov = std::fs::read_to_string(dir.join("model_override.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<crate::model::ModelOverride>(&s).ok());
    let txt_ov = std::fs::read_to_string(dir.join("model_override.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cfg_model = cfgv["model"].as_str().unwrap_or("").to_string();
    let cfg_base = cfgv["api_base"].as_str().unwrap_or("").to_string();
    let cfg_effort = cfgv["reasoning_effort"].as_str().unwrap_or("").to_string();
    let cfg_effort_opt = if cfg_effort.is_empty() { None } else { Some(cfg_effort.clone()) };
    let (override_v, eff_model, eff_base, eff_effort) = if let Some(o) = json_ov {
        (
            json!({"kind": "provider", "model": o.model, "api_base": o.api_base,
                   "reasoning_effort": o.reasoning_effort}),
            o.model.clone(),
            o.api_base.clone(),
            o.reasoning_effort.clone(),
        )
    } else if let Some(m) = txt_ov {
        (
            json!({"kind": "model", "model": m}),
            m.clone(),
            cfg_base.clone(),
            cfg_effort_opt.clone(),
        )
    } else {
        (Value::Null, cfg_model.clone(), cfg_base.clone(), cfg_effort_opt.clone())
    };
    Resp::json(&json!({
        "model": eff_model, "api_base": eff_base,
        "reasoning_effort": eff_effort,
        "config_model": cfg_model, "config_api_base": cfg_base,
        "config_reasoning_effort": cfg_effort_opt,
        "override": override_v, "providers": providers
    }))
}

/// GET /api/approvals：审批白名单（工具 / 规则）+ execpolicy.rules 文本
fn api_approvals(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let mut tools: Vec<Value> = Vec::new();
    let mut rules: Vec<Value> = Vec::new();
    if let Ok(c) = ro_conn(&dir.join("lyzbot.db")) {
        if let Ok(mut st) = c.prepare("SELECT tool, ts FROM approve_allow ORDER BY tool") {
            if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (t, ts) in it.flatten() {
                    tools.push(json!({"tool": t, "ts": ts}));
                }
            }
        }
        if let Ok(mut st) = c.prepare("SELECT key, reason, ts FROM approve_rule_allow ORDER BY key") {
            if let Ok(it) = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            }) {
                for (k, reason, ts) in it.flatten() {
                    rules.push(json!({"key": k, "reason": reason, "ts": ts}));
                }
            }
        }
    }
    let rf = dir.join("execpolicy.rules");
    let text = std::fs::read_to_string(&rf).unwrap_or_default();
    Resp::json(&json!({
        "tools": tools, "rules": rules,
        "rules_file": text, "rules_path": rf.display().to_string()
    }))
}

/// 已停用技能扫描（<name>.md.disabled）
fn disabled_skills(sdir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut dirs: Vec<(String, PathBuf)> = vec![(String::new(), sdir.to_path_buf())];
    if let Ok(rd) = std::fs::read_dir(sdir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(n) = p.file_name().and_then(|x| x.to_str()) {
                    if !n.starts_with('.') {
                        dirs.push((n.to_string(), p));
                    }
                }
            }
        }
    }
    for (cat, d) in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(base) = f.strip_suffix(".md.disabled") {
                let mut name = base.to_string();
                if name.eq_ignore_ascii_case("SKILL") && !cat.is_empty() {
                    name = cat.clone();
                }
                if !name.is_empty() {
                    out.push((name, cat.clone()));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// GET /api/extensions：技能（含已停用）+ 插件启停状态
fn api_extensions(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let Some(dir) = prof_dir(ctx, &prof_param(ctx, q)) else {
        return prof_reject(&prof_param(ctx, q));
    };
    let sdir = dir.join("skills");
    let mut skills: Vec<Value> = Vec::new();
    for s in crate::skills::index(&sdir) {
        skills.push(json!({"name": s.name, "category": s.category, "description": s.description, "enabled": true}));
    }
    for (name, cat) in disabled_skills(&sdir) {
        skills.push(json!({"name": name, "category": cat, "description": "", "enabled": false}));
    }
    skills.sort_by(|a, b| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")));
    let plugins: Vec<Value> = crate::plugins::scan(&dir)
        .into_iter()
        .map(|(n, _p, en)| json!({"name": n, "enabled": en}))
        .collect();
    Resp::json(&json!({"skills": skills, "plugins": plugins}))
}

/// GET /api/doctor：跑 `lyzbot doctor` 自检（只读诊断）
fn api_doctor() -> Resp {
    let Ok(exe) = std::env::current_exe() else {
        return Resp::err(500, "找不到自身可执行文件");
    };
    match std::process::Command::new(exe).arg("doctor").output() {
        Ok(o) => {
            let mut txt = String::from_utf8_lossy(&o.stdout).to_string();
            let err = String::from_utf8_lossy(&o.stderr);
            if !err.trim().is_empty() {
                txt.push_str("\n[stderr]\n");
                txt.push_str(&err);
            }
            let txt: String = txt.chars().take(65536).collect();
            Resp::json(&json!({"ok": o.status.success(), "output": txt}))
        }
        Err(e) => Resp::err(500, &format!("执行 doctor 失败: {e}")),
    }
}

fn api_tools(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let prof = prof_param(ctx, q);
    let Some(dir) = prof_dir(ctx, &prof) else {
        return prof_reject(&prof);
    };
    let tdir = dir.join("tools");
    let reg = match crate::tools::ToolRegistry::discover_all(&tdir) {
        Ok(r) => r,
        Err(e) => return Resp::err(500, &format!("{e:#}")),
    };
    let disabled = crate::tools::disabled_tool_names(&tdir);
    let mut rows: Vec<Value> = reg
        .defs
        .iter()
        .map(|d| {
            let enabled = !disabled.iter().any(|n| n == &d.name);
            let (av, reason) = if enabled {
                tool_availability(ctx, &dir, d)
            } else {
                (None, "已停用".to_string())
            };
            let source = if d.native {
                "native"
            } else if d.mcp.is_some() {
                "mcp"
            } else {
                "json"
            };
            json!({
                "name": d.name,
                "description": d.description,
                "deferred": d.deferred,
                "needs_approval": d.needs_approval,
                "source": source,
                "enabled": enabled,
                "available": av,
                "reason": reason,
            })
        })
        .collect();
    // 禁用名单里已不存在的名字（工具被删/换机器）也列出来，方便在 UI 里清理
    for n in &disabled {
        if !reg.defs.iter().any(|d| &d.name == n) {
            rows.push(json!({
                "name": n,
                "description": "",
                "deferred": false,
                "needs_approval": false,
                "source": "",
                "enabled": false,
                "available": null,
                "reason": "已停用（该工具当前不存在，可点启用清理）",
            }));
        }
    }
    rows.sort_by(|a, b| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")));
    Resp::json(&json!({
        "tools": rows,
        "disabled_file": tdir.join(crate::tools::TOOLS_DISABLED_FILE).display().to_string(),
    }))
}

/// 在 PATH 里找可执行文件（Windows 额外试 PATHEXT 后缀；带路径分隔符则直接看该路径）
fn which_prog(prog: &str) -> bool {
    if prog.contains('/') || prog.contains('\\') {
        return Path::new(prog).is_file();
    }
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    } else {
        vec![String::new()]
    };
    if let Some(paths) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&paths) {
            for ext in &exts {
                if d.join(format!("{prog}{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// 工具在当前环境是否可用 → (Some(true/false), 原因)；None = 无法判定（MCP 依赖 server 可达）
fn tool_availability(ctx: &Ctx, prof_dir: &Path, d: &crate::tools::ToolDef) -> (Option<bool>, String) {
    if d.mcp.is_some() {
        return (None, "MCP 工具（依赖 server 可达）".into());
    }
    if d.native {
        match d.name.as_str() {
            "ssh_exec" => {
                let reg_path = ctx.base.join("machines.json");
                let ok_reg = std::fs::read_to_string(&reg_path)
                    .ok()
                    .map(|t| match serde_json::from_str::<Value>(&t) {
                        Ok(Value::Array(a)) => !a.is_empty(),
                        Ok(Value::Object(o)) => o
                            .get("machines")
                            .and_then(|m| m.as_array())
                            .map(|a| !a.is_empty())
                            .unwrap_or(false),
                        _ => false,
                    })
                    .unwrap_or(false);
                if !ok_reg {
                    return (Some(false), format!("未登记远程机器（{} 不存在或为空）", reg_path.display()));
                }
                if !which_prog("ssh") {
                    return (Some(false), "本机找不到 ssh 命令".into());
                }
                return (Some(true), String::new());
            }
            "web_search" => {
                let key_env = std::env::var("DEEPSEEK_API_KEY").map(|s| !s.trim().is_empty()).unwrap_or(false);
                let key_cfg = std::fs::read_to_string(prof_dir.join("config.toml"))
                    .ok()
                    .and_then(|t| toml::from_str::<toml::Value>(&t).ok())
                    .and_then(|v| {
                        v.get("model")
                            .and_then(|m| m.get("api_key"))
                            .and_then(|x| x.as_str())
                            .map(|s| !s.trim().is_empty())
                    })
                    .unwrap_or(false);
                if !key_env && !key_cfg {
                    return (Some(false), "模型 api_key 为空（web_search 走模型接口 /v1/tools/search）".into());
                }
                return (Some(true), String::new());
            }
            _ => return (Some(true), String::new()),
        }
    }
    // JSON 子进程工具：解释器存在 + 脚本存在
    let prog = d.command.first().map(|s| s.as_str()).unwrap_or("");
    if prog.is_empty() {
        return (Some(false), "command 为空".into());
    }
    if !which_prog(prog) {
        return (Some(false), format!("解释器不存在: {prog}"));
    }
    if let Some(script) = d.command.get(1) {
        let s = script.trim();
        let looks_like_path =
            s.contains('/') || s.contains('\\') || s.ends_with(".py") || s.ends_with(".js") || s.ends_with(".sh");
        if looks_like_path && !Path::new(s).is_file() {
            return (Some(false), format!("脚本不存在: {s}"));
        }
    }
    (Some(true), String::new())
}

/// 本机环境快照（硬件配置/OS/硬件状态）；按需采集 + 60s TTL 缓存（见 src/env.rs）；`?refresh=1` 强制重采。
/// 只读元数据 → 不属敏感端点，集群 token 可读；经 `?node=` / link 链路代理即可看远程节点。
fn api_env(q: &[(String, String)]) -> Resp {
    let refresh = matches!(query_get(q, "refresh").as_deref(), Some("1") | Some("true"));
    Resp::json(&crate::env::snapshot(refresh))
}

/// 本机故障记录（panic/crash-loop/spawn-fail）按指纹聚合；`?days=7&limit=200`
fn api_incidents(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let prof = prof_param(ctx, q);
    let Some(dir) = prof_dir(ctx, &prof) else {
        return prof_reject(&prof);
    };
    let days = query_get(q, "days").and_then(|v| v.parse::<u64>().ok()).unwrap_or(7);
    let limit = query_get(q, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(200).clamp(1, 500);
    Resp::json(&crate::incidents::summary_json(&dir, days, limit))
}

/// 本机经验教训（踩坑的经过+分析）；`?days=30&limit=200`
fn api_lessons(ctx: &Ctx, q: &[(String, String)]) -> Resp {
    let prof = prof_param(ctx, q);
    let Some(dir) = prof_dir(ctx, &prof) else {
        return prof_reject(&prof);
    };
    let days = query_get(q, "days").and_then(|v| v.parse::<u64>().ok()).unwrap_or(30);
    let limit = query_get(q, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(200).clamp(1, 500);
    Resp::json(&crate::lessons::summary_json(&dir, days, limit))
}

/// 集群级故障导出：本机 + nodes.toml 直连节点 + 组网链路节点，各自拉 `/api/incidents`，
/// 合并成 `{nodes:[{node,ok,groups|error}], merged:[跨节点按 fingerprint 合并的组]}`。
/// 只读；不含对话正文（incident 里只有 kind/role/version/短摘要）。
async fn api_incidents_export(q: &[(String, String)], ctx: &Ctx) -> Resp {
    let days = query_get(q, "days").and_then(|v| v.parse::<u64>().ok()).unwrap_or(7);
    let limit = query_get(q, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(500).clamp(1, 500);
    let mut merged: Vec<crate::incidents::Group> = Vec::new();
    let mut nodes_out: Vec<serde_json::Value> = Vec::new();
    // 本机（dashboard 的 base 目录；--all 时不跨 profile 扫）
    let local_groups = crate::incidents::groups_of(&ctx.base, days);
    merged.extend(local_groups.clone());
    nodes_out.push(json!({
        "node": "local", "ok": true, "host": crate::link::local_hostname(),
        "groups": local_groups
    }));
    let parse_groups = |body: &str| -> Result<Vec<crate::incidents::Group>, String> {
        let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("解析失败: {e}"))?;
        let g = v.get("groups").cloned().unwrap_or(json!([]));
        serde_json::from_value::<Vec<crate::incidents::Group>>(g).map_err(|e| format!("groups 格式错: {e}"))
    };
    for n in &ctx.nodes {
        let Some((host, port, prefix)) = parse_http_url(&n.url) else {
            nodes_out.push(json!({"node": n.name, "ok": false, "error": "url 非法"}));
            continue;
        };
        let target = format!("{prefix}/api/incidents?days={days}&limit={limit}");
        match node_get(&host, port, &target, &n.token, 5).await {
            Ok((200, _, body)) => match parse_groups(&body) {
                Ok(mut gs) => {
                    // 节点自己报的 host 更真实
                    let sv: serde_json::Value = serde_json::from_str(&body).unwrap_or(json!(null));
                    let hostname = sv.get("node").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    for x in &mut gs {
                        if !hostname.is_empty() && !x.nodes.iter().any(|h| h == &hostname) && x.nodes.is_empty() {
                            x.nodes.push(hostname.clone());
                        }
                    }
                    merged.extend(gs.clone());
                    nodes_out.push(json!({"node": n.name, "ok": true, "host": hostname, "groups": gs}));
                }
                Err(e) => nodes_out.push(json!({"node": n.name, "ok": false, "error": e})),
            },
            Ok((code, _, _)) => nodes_out.push(json!({"node": n.name, "ok": false, "error": format!("HTTP {code}")})),
            Err(e) => nodes_out.push(json!({"node": n.name, "ok": false, "error": e})),
        }
    }
    for c in ctx.links.all() {
        let target = format!("/api/incidents?days={days}&limit={limit}");
        match c.request(&target, Duration::from_secs(5)).await {
            Ok(r) if r.code == 200 => match parse_groups(&r.body) {
                Ok(gs) => {
                    let sv: serde_json::Value = serde_json::from_str(&r.body).unwrap_or(json!(null));
                    let hostname = sv.get("node").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    merged.extend(gs.clone());
                    nodes_out.push(json!({"node": c.name, "ok": true, "host": hostname, "groups": gs}));
                }
                Err(e) => nodes_out.push(json!({"node": c.name, "ok": false, "error": e})),
            },
            Ok(r) => nodes_out.push(json!({"node": c.name, "ok": false, "error": format!("HTTP {}", r.code)})),
            Err(e) => nodes_out.push(json!({"node": c.name, "ok": false, "error": e})),
        }
    }
    let mg = crate::incidents::merge_groups(&merged);
    // 经验教训（lessons）：本机 + 各节点 /api/lessons 拉回合并（同 id 取 updated_ts 最新，nodes 并集）
    let mut all_lessons: Vec<crate::lessons::Lesson> = crate::lessons::read_all(&ctx.base, days);
    let local_lessons = all_lessons.clone();
    let mut lesson_nodes: Vec<serde_json::Value> = vec![json!({
        "node": "local", "ok": true, "host": crate::link::local_hostname(), "lessons": local_lessons
    })];
    let parse_lessons = |body: &str| -> Result<Vec<crate::lessons::Lesson>, String> {
        let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("解析失败: {e}"))?;
        let g = v.get("lessons").cloned().unwrap_or(json!([]));
        serde_json::from_value::<Vec<crate::lessons::Lesson>>(g).map_err(|e| format!("lessons 格式错: {e}"))
    };
    for n in &ctx.nodes {
        let Some((host, port, prefix)) = parse_http_url(&n.url) else {
            lesson_nodes.push(json!({"node": n.name, "ok": false, "error": "url 非法"}));
            continue;
        };
        let target = format!("{prefix}/api/lessons?days={days}&limit={limit}");
        match node_get(&host, port, &target, &n.token, 5).await {
            Ok((200, _, body)) => match parse_lessons(&body) {
                Ok(ls) => {
                    let sv: serde_json::Value = serde_json::from_str(&body).unwrap_or(json!(null));
                    let hostname = sv.get("node").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    all_lessons.extend(ls.clone());
                    lesson_nodes.push(json!({"node": n.name, "ok": true, "host": hostname, "lessons": ls}));
                }
                Err(e) => lesson_nodes.push(json!({"node": n.name, "ok": false, "error": e})),
            },
            Ok((code, _, _)) => lesson_nodes.push(json!({"node": n.name, "ok": false, "error": format!("HTTP {code}")})),
            Err(e) => lesson_nodes.push(json!({"node": n.name, "ok": false, "error": e})),
        }
    }
    for c in ctx.links.all() {
        let target = format!("/api/lessons?days={days}&limit={limit}");
        match c.request(&target, Duration::from_secs(5)).await {
            Ok(r) if r.code == 200 => match parse_lessons(&r.body) {
                Ok(ls) => {
                    let sv: serde_json::Value = serde_json::from_str(&r.body).unwrap_or(json!(null));
                    let hostname = sv.get("node").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    all_lessons.extend(ls.clone());
                    lesson_nodes.push(json!({"node": c.name, "ok": true, "host": hostname, "lessons": ls}));
                }
                Err(e) => lesson_nodes.push(json!({"node": c.name, "ok": false, "error": e})),
            },
            Ok(r) => lesson_nodes.push(json!({"node": c.name, "ok": false, "error": format!("HTTP {}", r.code)})),
            Err(e) => lesson_nodes.push(json!({"node": c.name, "ok": false, "error": e})),
        }
    }
    let merged_lessons = crate::lessons::merge_lessons(&all_lessons);
    Resp::json(&json!({
        "schema": crate::incidents::SCHEMA_VERSION,
        "ok": true,
        "generated_at": crate::incidents::summary_json(&ctx.base, days, 1)["generated_at"],
        "days": days,
        "nodes": nodes_out,
        "merged": mg,
        "kinds": crate::incidents::kind_legend(),
        "lessons": { "nodes": lesson_nodes, "merged": merged_lessons },
        "lesson_legend": crate::lessons::legend(),
    }))
}

// ---------------- POST 写操作（仅 --allow-write；调用方已验 token + CSRF 头） ----------------

fn post_route(path: &str, body: &[u8], q: &[(String, String)], ctx: &Ctx, ip: &str) -> Resp {
    if let Some(n) = query_get(q, "node") {
        if !n.is_empty() && n != "local" {
            return Resp::err(403, "只读联机：远端节点暂不支持写操作");
        }
    }
    let prof = prof_param(ctx, q);
    let Some(dir) = prof_dir(ctx, &prof) else {
        return prof_reject(&prof);
    };
    let bv: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match path {
        // ---- 远程对话（组网链路 chat 帧；hub 端）----
        "/api/node/chat/open" => node_chat_open(&bv, ctx, &dir, ip),
        "/api/node/chat/send" => node_chat_send(&bv, ctx),
        "/api/node/chat/approve" => node_chat_approve(&bv, ctx),
        "/api/node/chat/close" => node_chat_close(&bv, ctx),
        // ---- 配置档管理：设/清粘性默认（base 级状态，跨 profile → 必须 --all；写门禁在 handle 已验）----
        "/api/profile/use" => {
            if !ctx.all {
                return Resp::err(403, "设置粘性默认需要 --all（跨 profile 管理）");
            }
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "body 需要 {\"name\": \"<profile 名|default>\"}");
            }
            if name == "default" {
                return match crate::config::clear_sticky_profile(&ctx.base) {
                    Ok(_) => {
                        dash_audit(&ctx.base, "profile_use", json!({"name": "default"}));
                        Resp::json(&json!({"ok": true, "sticky": "default"}))
                    }
                    Err(e) => Resp::err(500, &format!("清除粘性默认失败: {e}")),
                };
            }
            let Some(n) = crate::config::valid_profile_name(&name) else {
                return Resp::err(400, "profile 名非法");
            };
            let pdir = ctx.base.join("profiles").join(&n);
            if !(pdir.join("config.toml").is_file() && !pdir.join(".deleted").exists()) {
                return Resp::err(404, &format!("profile「{n}」不存在"));
            }
            match crate::config::set_sticky_profile(&ctx.base, &n) {
                Ok(_) => {
                    dash_audit(&ctx.base, "profile_use", json!({"name": n}));
                    Resp::json(&json!({"ok": true, "sticky": n}))
                }
                Err(e) => Resp::err(500, &format!("写粘性默认失败: {e}")),
            }
        }
        // ---- 配置档管理：新建（空白/克隆/全量克隆）----
        "/api/profile/create" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "body 需要 {\"name\": \"<新 profile 名>\"}");
            }
            // 规范名必须与请求名一致（否则 ../x 会被静默规范化成 x 建出来，API 要明确拒绝）
            let norm = crate::profile::normalize_name(&name);
            if norm != name {
                return Resp::err(
                    400,
                    &format!("profile 名不规范：规范化后为「{norm}」，请直接使用规范名（小写字母/数字/_/-，≤64）"),
                );
            }
            let mode = bv.get("mode").and_then(|x| x.as_str()).unwrap_or("blank");
            if !matches!(mode, "blank" | "clone" | "clone_all") {
                return Resp::err(400, "mode 只能是 blank | clone | clone_all");
            }
            // blank 模式不指定 clone_from（否则 profile::create 的 want_clone 为真会顺带复制 soul/skills）
            let from = if mode == "blank" {
                String::new()
            } else {
                bv.get("from")
                    .and_then(|x| x.as_str())
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "default".to_string())
            };
            let clone_channels = bv.get("clone_channels").and_then(|x| x.as_bool()).unwrap_or(false);
            let no_credentials = bv.get("no_credentials").and_then(|x| x.as_bool()).unwrap_or(false);
            let o = crate::profile::CreateOpts {
                clone: mode == "clone" || mode == "clone_all",
                clone_all: mode == "clone_all",
                clone_from: from.clone(),
                clone_channels,
                no_credentials,
                no_alias: true,
                description: bv.get("description").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            };
            match crate::profile::create(&ctx.base, &name, &o, None) {
                Ok(lines) => {
                    dash_audit(
                        &ctx.base,
                        "profile_create",
                        json!({"name": name, "mode": mode, "from": from}),
                    );
                    Resp::json(&json!({"ok": true, "name": name, "mode": mode, "from": from, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        // ---- 配置档管理：改名（default 则改展示名）----
        "/api/profile/rename" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let from = bv.get("from").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let to = bv.get("to").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if from.is_empty() || to.is_empty() {
                return Resp::err(400, "body 需要 {\"from\": \"...\", \"to\": \"...\"}");
            }
            if crate::profile::normalize_name(&from) != "default" {
                let norm = crate::profile::normalize_name(&to);
                if norm != to {
                    return Resp::err(
                        400,
                        &format!("目标名不规范：规范化后为「{norm}」，请直接使用规范名（小写字母/数字/_/-，≤64）"),
                    );
                }
            }
            match crate::profile::rename(&ctx.base, &from, &to, None) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_rename", json!({"from": from, "to": to}));
                    Resp::json(&json!({"ok": true, "from": from, "to": to, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        // ---- 配置档管理：删除（破坏性：body 需 confirm == name 双重确认）----
        "/api/profile/delete" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "body 需要 {\"name\": \"<profile 名>\", \"confirm\": \"<同名确认>\"}");
            }
            let confirm = bv.get("confirm").and_then(|x| x.as_str()).unwrap_or("").trim();
            if confirm != name {
                return Resp::err(400, "删除需确认：body 的 confirm 必须与 name 相同");
            }
            if name == "default" {
                return Resp::err(400, "default 是基础目录本身，不能删除");
            }
            match crate::profile::delete(&ctx.base, &name, true, None) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_delete", json!({"name": name}));
                    Resp::json(&json!({"ok": true, "name": name, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        // ---- 配置档管理：命令别名（~/.local/bin wrapper；alias add/remove 同源）----
        "/api/profile/alias/add" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let alias = bv.get("alias").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let prof = bv.get("profile").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if alias.is_empty() || prof.is_empty() {
                return Resp::err(400, "body 需要 {\"alias\": \"...\", \"profile\": \"...\"}");
            }
            let lb = crate::profile::local_bin_dir_for_api();
            match crate::profile::alias_add(&ctx.base, &lb, &alias, &prof) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_alias_add", json!({"alias": alias, "profile": prof}));
                    Resp::json(&json!({"ok": true, "alias": alias, "profile": prof, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        "/api/profile/alias/remove" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let alias = bv.get("alias").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if alias.is_empty() {
                return Resp::err(400, "body 需要 {\"alias\": \"...\"}");
            }
            let lb = crate::profile::local_bin_dir_for_api();
            match crate::profile::alias_remove(&lb, &alias) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_alias_remove", json!({"alias": alias}));
                    Resp::json(&json!({"ok": true, "alias": alias, "lines": lines}))
                }
                Err(e) => Resp::err(400, &format!("{e:#}")),
            }
        }
        // ---- 配置档管理：导出（tar.gz 落 <base>/profile-exports；<=8MB 内嵌 b64 供浏览器下载）----
        "/api/profile/export" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "body 需要 {\"name\": \"<profile 名>\"}");
            }
            match crate::profile::export(&ctx.base, &name, None) {
                Ok(lines) => {
                    // 从首行 "✅ 已导出 profile「n」→ <path>（x KB）" 取路径（导出目录可能回退到 ~/.lyzbot-profile-exports）
                    let pstr = lines
                        .first()
                        .and_then(|l| l.split("→ ").nth(1))
                        .and_then(|r| r.split('（').next())
                        .map(|x| x.trim().to_string())
                        .unwrap_or_default();
                    let path = std::path::PathBuf::from(&pstr);
                    let fname = path
                        .file_name()
                        .map(|x| x.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    dash_audit(&ctx.base, "profile_export", json!({"name": name, "file": fname, "size": size}));
                    let mut v = json!({"ok": true, "name": name, "file": fname, "path": pstr, "size": size, "lines": lines});
                    if size <= 8 * 1024 * 1024 {
                        if let Ok(bytes) = std::fs::read(&path) {
                            use base64::Engine as _;
                            v["b64"] = json!(base64::engine::general_purpose::STANDARD.encode(&bytes));
                        }
                    }
                    Resp::json(&v)
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        // ---- 配置档管理：从 tar.gz 导入（path = dashboard 所在机器上的档案路径）----
        "/api/profile/import" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let path = bv.get("path").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if path.is_empty() {
                return Resp::err(400, "body 需要 {\"path\": \"<dashboard 机器上的 tar.gz 路径>\", \"name\"?: \"...\"}");
            }
            let name_opt = bv.get("name").and_then(|x| x.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
            match crate::profile::import_profile(&ctx.base, &path, name_opt.as_deref(), None) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_import", json!({"path": path, "name": name_opt}));
                    Resp::json(&json!({"ok": true, "path": path, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        // ---- 配置档管理：改/清描述（profile describe 同源）----
        "/api/profile/describe" => {
            if !ctx.all {
                return Resp::err(403, "管理配置档需要 --all（跨 profile 管理）");
            }
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "body 需要 {\"name\": \"<profile 名>\", \"text\": \"<描述，空串=清除>\"}");
            }
            let Some(text_v) = bv.get("text") else {
                return Resp::err(400, "body 需要 {\"name\": \"...\", \"text\": \"...\"}（text 空串=清除）");
            };
            let text = text_v.as_str().unwrap_or("").trim().to_string();
            match crate::profile::describe(&ctx.base, &name, &[text.clone()]) {
                Ok(lines) => {
                    dash_audit(&ctx.base, "profile_describe", json!({"name": name, "text": text}));
                    Resp::json(&json!({"ok": true, "name": name, "description": text, "lines": lines}))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("不存在") {
                        Resp::err(404, &msg)
                    } else {
                        Resp::err(400, &msg)
                    }
                }
            }
        }
        "/api/pause" => {
            let reason = bv.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = std::fs::create_dir_all(&dir);
            match std::fs::write(dir.join("PAUSED"), format!("paused_at_unix={secs}\nreason={reason}\n")) {
                Ok(_) => Resp::json(&json!({"ok": true, "paused": true})),
                Err(e) => Resp::err(500, &format!("写 PAUSED 失败: {e}")),
            }
        }
        "/api/resume" => {
            let p = dir.join("PAUSED");
            if p.exists() {
                match std::fs::remove_file(&p) {
                    Ok(_) => Resp::json(&json!({"ok": true, "paused": false})),
                    Err(e) => Resp::err(500, &format!("删 PAUSED 失败: {e}")),
                }
            } else {
                Resp::json(&json!({"ok": true, "paused": false, "note": "本来就未暂停"}))
            }
        }
        p if p.starts_with("/api/cron/") && p.ends_with("/toggle") => {
            let id_str = &p["/api/cron/".len()..p.len() - "/toggle".len()];
            let Ok(id) = id_str.parse::<i64>() else {
                return Resp::err(400, "cron id 非法");
            };
            let Some(en) = bv.get("enabled").and_then(|x| x.as_bool()) else {
                return Resp::err(400, "body 需要 {\"enabled\": true|false}");
            };
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute("UPDATE cron SET enabled=? WHERE id=?", rusqlite::params![en as i64, id]) {
                    Ok(0) => Resp::err(404, "未找到该 cron 任务"),
                    Ok(_) => Resp::json(&json!({"ok": true, "id": id, "enabled": en})),
                    Err(e) => Resp::err(500, &format!("更新失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        p if p.starts_with("/api/memory/") => {
            let id_str = &p["/api/memory/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return Resp::err(400, "memory id 非法");
            };
            let Some(content) = bv.get("content").and_then(|x| x.as_str()) else {
                return Resp::err(400, "body 需要 {\"content\": \"...\"}");
            };
            if content.trim().is_empty() {
                return Resp::err(400, "content 不能为空");
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute(
                    "UPDATE memories SET content=? WHERE id=?",
                    rusqlite::params![content, id],
                ) {
                    Ok(0) => Resp::err(404, "未找到该记忆"),
                    Ok(_) => Resp::json(&json!({"ok": true, "id": id})),
                    Err(e) => Resp::err(500, &format!("更新失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        p if p.starts_with("/api/lessons/") => {
            let id = p["/api/lessons/".len()..].trim_matches('/');
            if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Resp::err(400, "lesson id 非法");
            }
            let status = bv.get("status").and_then(|x| x.as_str());
            let severity = bv.get("severity").and_then(|x| x.as_str());
            match crate::lessons::set_lesson_state(&dir, id, status, severity) {
                Ok(l) => {
                    dash_audit(&dir, "lesson_update", json!({"id": id, "status": l.status, "severity": l.severity}));
                    Resp::json(&json!({"ok": true, "lesson": l}))
                }
                Err(e) if e.contains("未找到") => Resp::err(404, &e),
                Err(e) if e.contains("非法") || e.contains("至少") => Resp::err(400, &e),
                Err(e) => Resp::err(500, &e),
            }
        }
        "/api/cron/add" => {
            let cron = bv.get("cron").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let prompt = bv.get("prompt").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let target = bv.get("target").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let script = bv.get("script").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if let Err(e) = check_cron_input(&cron, &prompt, &target, &script) {
                return Resp::err(400, &e);
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute(
                    "INSERT INTO cron(cron, prompt, target, enabled, last_run, script) VALUES (?1,?2,?3,1,?4,?5)",
                    rusqlite::params![cron, prompt, target, crate::cron::minute_key(), script],
                ) {
                    Ok(_) => {
                        let id = c.last_insert_rowid();
                        dash_audit(&dir, "cron_add", json!({"id": id, "cron": cron, "target": target}));
                        Resp::json(&json!({"ok": true, "id": id}))
                    }
                    Err(e) => Resp::err(500, &format!("添加失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        p if p.starts_with("/api/cron/") && p.ends_with("/edit") => {
            let Some(id) = p["/api/cron/".len()..p.len() - "/edit".len()].parse::<i64>().ok() else {
                return Resp::err(400, "cron id 非法");
            };
            let cron = bv.get("cron").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let prompt = bv.get("prompt").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let target = bv.get("target").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let script = bv.get("script").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if let Err(e) = check_cron_input(&cron, &prompt, &target, &script) {
                return Resp::err(400, &e);
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute(
                    "UPDATE cron SET cron=?2, prompt=?3, target=?4, script=?5, last_run=?6 WHERE id=?1",
                    rusqlite::params![id, cron, prompt, target, script, crate::cron::minute_key()],
                ) {
                    Ok(0) => Resp::err(404, "未找到该定时任务"),
                    Ok(_) => {
                        dash_audit(&dir, "cron_edit", json!({"id": id, "cron": cron, "target": target}));
                        Resp::json(&json!({"ok": true, "id": id}))
                    }
                    Err(e) => Resp::err(500, &format!("更新失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        p if p.starts_with("/api/cron/") && p.ends_with("/delete") => {
            let Some(id) = p["/api/cron/".len()..p.len() - "/delete".len()].parse::<i64>().ok() else {
                return Resp::err(400, "cron id 非法");
            };
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute("DELETE FROM cron WHERE id=?1", rusqlite::params![id]) {
                    Ok(0) => Resp::err(404, "未找到该定时任务"),
                    Ok(_) => {
                        let _ = std::fs::remove_file(cron_run_file(&dir, id));
                        dash_audit(&dir, "cron_delete", json!({"id": id}));
                        Resp::json(&json!({"ok": true, "id": id}))
                    }
                    Err(e) => Resp::err(500, &format!("删除失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        p if p.starts_with("/api/cron/") && p.ends_with("/run") => {
            let Some(id) = p["/api/cron/".len()..p.len() - "/run".len()].parse::<i64>().ok() else {
                return Resp::err(400, "cron id 非法");
            };
            let exists = ro_conn(&dir.join("lyzbot.db"))
                .ok()
                .and_then(|c| {
                    c.query_row("SELECT COUNT(*) FROM cron WHERE id=?1", rusqlite::params![id], |r| {
                        r.get::<_, i64>(0)
                    })
                    .ok()
                })
                .unwrap_or(0)
                > 0;
            if !exists {
                return Resp::err(404, "未找到该定时任务");
            }
            let rf = cron_run_file(&dir, id);
            let now = now_secs();
            if let Some(v) = std::fs::read_to_string(&rf)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            {
                let started = v["started"].as_i64().unwrap_or(0);
                if v["running"].as_bool().unwrap_or(false) && now - started < 1800 {
                    return Resp::err(409, "该任务上一次手动执行仍在运行，稍后再试");
                }
            }
            let Ok(exe) = std::env::current_exe() else {
                return Resp::err(500, "找不到自身可执行文件");
            };
            let _ = std::fs::create_dir_all(dir.join("cron"));
            let _ = std::fs::write(&rf, json!({"running": true, "started": now}).to_string());
            let prof_name = if prof.is_empty() { "default".to_string() } else { prof.clone() };
            std::thread::spawn(move || {
                // 单测（cfg(test)）里 current_exe 是测试二进制：改成 echo stub，避免递归跑测试
                let mut cmd = if cfg!(test) {
                    let mut c = std::process::Command::new("sh");
                    c.arg("-c").arg(format!("echo mock cron run {id}"));
                    c
                } else {
                    let mut c = std::process::Command::new(exe);
                    if prof_name != "default" {
                        c.arg("--profile").arg(&prof_name);
                    }
                    c.arg("cron").arg("run").arg(id.to_string());
                    c
                };
                let (ok, mut text) = match cmd.output() {
                    Ok(o) => {
                        let mut t = String::from_utf8_lossy(&o.stdout).to_string();
                        let e = String::from_utf8_lossy(&o.stderr);
                        if !e.trim().is_empty() {
                            t.push_str("\n[stderr]\n");
                            t.push_str(&e);
                        }
                        (o.status.success(), t)
                    }
                    Err(e) => (false, format!("执行失败: {e}")),
                };
                text = strip_ansi(&text).chars().take(20000).collect();
                let _ = std::fs::write(
                    &rf,
                    json!({"running": false, "ok": ok, "started": now, "finished": now_secs(), "output": text})
                        .to_string(),
                );
            });
            dash_audit(&dir, "cron_run", json!({"id": id}));
            Resp::json(&json!({"started": true}))
        }
        "/api/sessions/delete" => {
            let session = bv.get("session").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if session.trim().is_empty() {
                return Resp::err(400, "缺 session");
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => {
                    let mut deleted = 0usize;
                    for t in ["messages", "summaries", "session_ctx", "session_flags", "goals", "tool_calls", "subagents"] {
                        if let Ok(n) = c.execute(&format!("DELETE FROM {t} WHERE session=?1"), rusqlite::params![session]) {
                            deleted += n;
                        }
                    }
                    dash_audit(&dir, "session_delete", json!({"session": session, "rows": deleted}));
                    Resp::json(&json!({"ok": true, "deleted": deleted}))
                }
                Err(e) => Resp::err(500, &e),
            }
        }
        "/api/model" => {
            let arg = bv.get("arg").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if arg.is_empty() || arg.len() > 200 || arg.contains('\n') || arg.contains('\r') {
                return Resp::err(400, "缺 arg（供应商名 / 模型名 / reset）");
            }
            let txt = match std::fs::read_to_string(dir.join("config.toml")) {
                Ok(t) => t,
                Err(e) => return Resp::err(500, &format!("读 config.toml 失败: {e}")),
            };
            let cfg: crate::config::Config = match toml::from_str(&txt) {
                Ok(c) => c,
                Err(e) => return Resp::err(500, &format!("config.toml 解析失败: {e}")),
            };
            match crate::model_command_in(&dir, &format!("/model {arg}"), &cfg) {
                Some(msg) if msg.starts_with("写入失败") => Resp::err(500, &msg),
                Some(msg) => {
                    dash_audit(&dir, "model", json!({"arg": arg}));
                    Resp::json(&json!({"ok": true, "message": msg}))
                }
                None => Resp::err(400, "无效的 /model 参数"),
            }
        }
        "/api/model/provider" => {
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if !valid_provider_name(&name) {
                return Resp::err(400, "供应商名非法（[A-Za-z0-9._-] 1-32 字符，不能叫 reset）");
            }
            match edit_providers_in_config(&dir.join("config.toml"), &bv, false) {
                Ok(_) => {
                    dash_audit(&dir, "model_provider_save", json!({"name": name}));
                    Resp::json(&json!({
                        "ok": true, "name": name,
                        "message": "已写入 config.toml（.bak 已备份）；重启服务后成为默认，也可以点「切换」立即生效"
                    }))
                }
                Err(e) => Resp::err(400, &e),
            }
        }
        "/api/model/provider/rm" => {
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                return Resp::err(400, "缺 name");
            }
            match edit_providers_in_config(&dir.join("config.toml"), &bv, true) {
                Ok(_) => {
                    dash_audit(&dir, "model_provider_rm", json!({"name": name}));
                    Resp::json(&json!({"ok": true, "name": name, "message": "已从 config.toml 删除该供应商（.bak 已备份）"}))
                }
                Err(e) => Resp::err(400, &e),
            }
        }
        "/api/model/effort" => {
            let effort = bv
                .get("effort")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !["default", "none", "low", "high", "max"].contains(&effort.as_str()) {
                return Resp::err(400, "effort 只允许 default/none/low/high/max");
            }
            let jp = dir.join("model_override.json");
            let tp = dir.join("model_override.txt");
            let cur = std::fs::read_to_string(&jp)
                .ok()
                .and_then(|s| serde_json::from_str::<crate::model::ModelOverride>(&s).ok());
            let mut from_txt = false;
            let mut o = match cur {
                Some(o) => o,
                None => {
                    if effort == "default" {
                        return Resp::json(&json!({
                            "ok": true, "message": "当前没有 override，思考强度已按 config 默认"
                        }));
                    }
                    let txt = match std::fs::read_to_string(dir.join("config.toml")) {
                        Ok(t) => t,
                        Err(e) => return Resp::err(500, &format!("读 config.toml 失败: {e}")),
                    };
                    let cfg: crate::config::Config = match toml::from_str(&txt) {
                        Ok(c) => c,
                        Err(e) => return Resp::err(500, &format!("config.toml 解析失败: {e}")),
                    };
                    let name_only = std::fs::read_to_string(&tp)
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    from_txt = name_only.is_some();
                    crate::model::ModelOverride {
                        api_base: cfg.model.api_base.clone(),
                        api_key: cfg.model.api_key.clone(),
                        model: name_only.unwrap_or_else(|| cfg.model.model.clone()),
                        reasoning_effort: None,
                        web_tools: cfg.model.web_tools,
                        tier: cfg.model.tier.clone(),
                    }
                }
            };
            o.reasoning_effort = if effort == "default" {
                None
            } else {
                Some(effort.clone())
            };
            let js = match serde_json::to_string_pretty(&o) {
                Ok(j) => j,
                Err(e) => return Resp::err(500, &format!("序列化失败: {e}")),
            };
            if let Err(e) = std::fs::write(&jp, js) {
                return Resp::err(500, &format!("写 model_override.json 失败: {e}"));
            }
            if from_txt {
                let _ = std::fs::remove_file(&tp);
            }
            dash_audit(&dir, "model_effort", json!({"effort": effort}));
            let msg = if effort == "default" {
                "思考强度已清（override 不再指定，回服务器默认）".to_string()
            } else {
                format!("思考强度已设为 {effort}（新对话立即生效）")
            };
            Resp::json(&json!({"ok": true, "effort": if effort == "default" { Value::Null } else { json!(effort) }, "message": msg}))
        }
        "/api/approvals/allow/rm" => {
            let tool = bv.get("tool").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if tool.trim().is_empty() {
                return Resp::err(400, "缺 tool");
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute("DELETE FROM approve_allow WHERE tool=?1", rusqlite::params![tool]) {
                    Ok(n) => {
                        dash_audit(&dir, "approve_allow_rm", json!({"tool": tool}));
                        Resp::json(&json!({"ok": true, "removed": n > 0}))
                    }
                    Err(e) => Resp::err(500, &format!("删除失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        "/api/approvals/rule/rm" => {
            let key = bv.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if key.trim().is_empty() {
                return Resp::err(400, "缺 key");
            }
            match rw_conn(&dir.join("lyzbot.db")) {
                Ok(c) => match c.execute("DELETE FROM approve_rule_allow WHERE key=?1", rusqlite::params![key]) {
                    Ok(n) => {
                        dash_audit(&dir, "approve_rule_rm", json!({"key": key}));
                        Resp::json(&json!({"ok": true, "removed": n > 0}))
                    }
                    Err(e) => Resp::err(500, &format!("删除失败: {e}")),
                },
                Err(e) => Resp::err(500, &e),
            }
        }
        "/api/approvals/rules" => {
            let content = bv.get("content").and_then(|x| x.as_str()).unwrap_or("");
            if content.len() > 65536 {
                return Resp::err(400, "rules 文本过长（>64KB）");
            }
            let rf = dir.join("execpolicy.rules");
            if rf.exists() {
                let _ = std::fs::copy(&rf, dir.join("execpolicy.rules.bak"));
            }
            match std::fs::write(&rf, content) {
                Ok(_) => {
                    dash_audit(&dir, "execpolicy_rules", json!({"bytes": content.len()}));
                    Resp::json(&json!({"ok": true, "path": rf.display().to_string()}))
                }
                Err(e) => Resp::err(500, &format!("写 rules 失败: {e}")),
            }
        }
        "/api/tools/toggle" => {
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let enabled = bv.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            if name.is_empty()
                || name.len() > 64
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Resp::err(400, "工具名非法");
            }
            let tdir = dir.join("tools");
            let mut names = crate::tools::disabled_tool_names(&tdir);
            if enabled {
                if !names.iter().any(|n| n == &name) {
                    return Resp::err(404, "该工具不在禁用名单");
                }
                names.retain(|n| n != &name);
            } else {
                let exists = names.iter().any(|n| n == &name)
                    || crate::tools::ToolRegistry::discover(&tdir)
                        .map(|r| r.defs.iter().any(|d| d.name == name))
                        .unwrap_or(false);
                if !exists {
                    return Resp::err(404, "未找到该工具");
                }
                if !names.iter().any(|n| n == &name) {
                    names.push(name.clone());
                }
            }
            match crate::tools::write_disabled_tool_names(&tdir, &names) {
                Ok(_) => {
                    dash_audit(
                        &dir,
                        if enabled { "tool_enable" } else { "tool_disable" },
                        json!({"name": name}),
                    );
                    Resp::json(&json!({
                        "ok": true, "name": name, "enabled": enabled,
                        "note": "下一轮对话生效（工具清单每次对话开始时重新发现）"
                    }))
                }
                Err(e) => Resp::err(500, &format!("写禁用名单失败: {e}")),
            }
        }
        "/api/skills/toggle" => {
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let enabled = bv.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            if name.is_empty() || name.len() > 128 || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Resp::err(400, "技能名非法");
            }
            let sdir = dir.join("skills");
            if enabled {
                let mut dirs: Vec<PathBuf> = vec![sdir.clone()];
                if let Ok(rd) = std::fs::read_dir(&sdir) {
                    for e in rd.flatten() {
                        if e.path().is_dir() {
                            dirs.push(e.path());
                        }
                    }
                }
                let mut found: Option<PathBuf> = None;
                for d in &dirs {
                    let cand = d.join(format!("{name}.md.disabled"));
                    if cand.is_file() {
                        found = Some(cand);
                        break;
                    }
                    if d.file_name().and_then(|x| x.to_str()) == Some(name.as_str()) {
                        let sk = d.join("SKILL.md.disabled");
                        if sk.is_file() {
                            found = Some(sk);
                            break;
                        }
                    }
                }
                let Some(src) = found else {
                    return Resp::err(404, "没找到对应的停用技能文件");
                };
                let fname = src.file_name().unwrap_or_default().to_string_lossy().to_string();
                let Some(new_name) = fname.strip_suffix(".disabled") else {
                    return Resp::err(500, "文件名异常");
                };
                match std::fs::rename(&src, src.with_file_name(new_name)) {
                    Ok(_) => {
                        dash_audit(&dir, "skill_enable", json!({"name": name}));
                        Resp::json(&json!({"ok": true, "name": name, "enabled": true}))
                    }
                    Err(e) => Resp::err(500, &format!("启用失败: {e}")),
                }
            } else {
                let Some((src, _cat)) = crate::skills::locate(&sdir, &name) else {
                    return Resp::err(404, "没找到该技能");
                };
                let mut os = src.clone().into_os_string();
                os.push(".disabled");
                match std::fs::rename(&src, PathBuf::from(os)) {
                    Ok(_) => {
                        dash_audit(&dir, "skill_disable", json!({"name": name}));
                        Resp::json(&json!({"ok": true, "name": name, "enabled": false}))
                    }
                    Err(e) => Resp::err(500, &format!("停用失败: {e}")),
                }
            }
        }
        "/api/plugins/toggle" => {
            let name = bv.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let enabled = bv.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            if name.is_empty() || name.len() > 128 || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Resp::err(400, "插件名非法");
            }
            if !crate::plugins::scan(&dir).iter().any(|(n, _, _)| n == &name) {
                return Resp::err(404, "没找到该插件");
            }
            let marker = dir.join("plugins").join(&name).join("disabled");
            if enabled {
                match std::fs::remove_file(&marker) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Resp::err(500, &format!("启用失败: {e}")),
                }
                dash_audit(&dir, "plugin_enable", json!({"name": name}));
                Resp::json(&json!({"ok": true, "name": name, "enabled": true}))
            } else {
                match std::fs::write(&marker, "") {
                    Ok(_) => {
                        dash_audit(&dir, "plugin_disable", json!({"name": name}));
                        Resp::json(&json!({"ok": true, "name": name, "enabled": false}))
                    }
                    Err(e) => Resp::err(500, &format!("停用失败: {e}")),
                }
            }
        }
        "/api/service/restart" => {
            let unit = bv.get("unit").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let known: Vec<String> = crate::service::installed_agents().into_iter().map(|(u, _, _, _)| u).collect();
            if unit.is_empty() || !known.contains(&unit) {
                return Resp::err(404, &format!("未知服务（已安装: {}）", known.join(", ")));
            }
            match crate::service::restart_unit(&unit) {
                Ok(msg) => {
                    dash_audit(&dir, "service_restart", json!({"unit": unit}));
                    Resp::json(&json!({"ok": true, "message": msg}))
                }
                Err(e) => Resp::err(500, &format!("{e:#}")),
            }
        }
        _ => Resp::err(404, "未知写端点"),
    }
}

// ---------------- SSE ----------------

fn snapshot_for(ctx: &Ctx, prof: &str) -> Value {
    let Some(dir) = prof_dir(ctx, prof) else {
        return json!({"db": false});
    };
    let db = dir.join("lyzbot.db");
    let Ok(c) = ro_conn(&db) else {
        return json!({"db": false, "paused": dir.join("PAUSED").exists()});
    };
    let max_id: i64 = c.query_row("SELECT COALESCE(MAX(id),0) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let total: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let running_sub: i64 = c
        .query_row("SELECT COUNT(*) FROM subagents WHERE state='running'", [], |r| r.get(0))
        .unwrap_or(0);
    let last = c
        .query_row("SELECT session, role, content, ts FROM messages WHERE id=?", rusqlite::params![max_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })
        .ok()
        .map(|(s, role, content, ts)| {
            json!({"session": s, "role": role, "preview": content.chars().take(80).collect::<String>(), "ts": ts})
        });
    json!({
        "max_message_id": max_id,
        "messages": total,
        "subagents_running": running_sub,
        "last": last,
        "paused": dir.join("PAUSED").exists(),
    })
}

/// 事件快照（当前 profile）
pub fn events_snapshot(ctx: &Ctx) -> Value {
    snapshot_for(ctx, &ctx.current)
}

async fn handle_sse(mut sock: TcpStream, ctx: Arc<Ctx>, prof: String) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\n\r\n";
    if sock.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut last_id: i64 = -1;
    let mut last_ping = tokio::time::Instant::now();
    loop {
        let snap = snapshot_for(&ctx, &prof);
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

    fn mk_ctx(base: PathBuf, token: &str, write: bool, all: bool) -> Ctx {
        Ctx {
            base,
            current: String::new(),
            token: token.to_string(),
            write,
            all,
            nodes: Vec::new(),
            cluster_token: None,
            cluster_share_content: false,
            ui: true,
            links: std::sync::Arc::new(crate::link::LinkRegistry::default()),
            node_id: String::new(),
            link_name: String::new(),
        }
    }

    fn mk_ctx_cur(base: PathBuf, token: &str, write: bool, all: bool, current: &str) -> Ctx {
        Ctx {
            base,
            current: current.to_string(),
            token: token.to_string(),
            write,
            all,
            nodes: Vec::new(),
            cluster_token: None,
            cluster_share_content: false,
            ui: true,
            links: std::sync::Arc::new(crate::link::LinkRegistry::default()),
            node_id: String::new(),
            link_name: String::new(),
        }
    }

    /// 带 cluster_token + 节点列表的 ctx
    fn mk_ctx_nodes(base: PathBuf, token: &str, cluster: Option<&str>, nodes: Vec<Node>) -> Ctx {
        let mut c = mk_ctx(base, token, false, false);
        c.nodes = nodes;
        c.cluster_token = cluster.map(|s| s.to_string());
        c
    }

    #[test]
    fn parse_target_and_decode() {
        let (p, q) = split_target("/api/logs?unit=wecom&lines=50");
        assert_eq!(p, "/api/logs");
        assert_eq!(query_get(&q, "unit"), Some("wecom"));
        let (p2, q2) = split_target("/api/sessions?profile=work");
        assert_eq!(p2, "/api/sessions");
        assert_eq!(query_get(&q2, "profile"), Some("work"));
        let (p3, q3) = split_target("/api/sessions");
        assert_eq!(p3, "/api/sessions");
        assert!(q3.is_empty());
        assert_eq!(url_decode("qq%3Ac2c%3AABC"), "qq:c2c:ABC");
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("%E4%B8%AD%E6%96%87"), "中文");
        assert_eq!(url_decode("%zz"), "%zz");
    }

    #[test]
    fn token_extraction_sources() {
        let q = vec![("t".to_string(), "abc".to_string())];
        let (t, via_q, _) = extract_tokens(&q, "", "");
        assert_eq!(t.as_deref(), Some("abc"));
        assert!(via_q);
        let (t2, via_q2, c2) = extract_tokens(&[], "a=1; lyzbot_dash=xyz; b=2", "");
        assert_eq!(t2.as_deref(), Some("xyz"));
        assert!(!via_q2);
        assert!(c2);
        let (t3, _, _) = extract_tokens(&[], "", "Bearer tok123");
        assert_eq!(t3.as_deref(), Some("tok123"));
        let (t4, _, _) = extract_tokens(&[], "", "");
        assert!(t4.is_none());
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq("abcd", "abcd"));
        assert!(!ct_eq("abcd", "abce"));
        assert!(!ct_eq("abc", "abcd"));
    }

    #[test]
    fn profile_names_are_validated() {
        assert!(valid_prof(""));
        assert!(valid_prof("default"));
        assert!(valid_prof("work_1"));
        assert!(!valid_prof("../etc"));
        assert!(!valid_prof("a/b"));
        assert!(!valid_prof("中文"));
        let ctx = mk_ctx(PathBuf::from("/base"), "t", false, false);
        assert_eq!(prof_dir(&ctx, "").unwrap(), PathBuf::from("/base"));
        assert_eq!(prof_dir(&ctx, "default").unwrap(), PathBuf::from("/base"));
        assert!(prof_dir(&ctx, "work").is_none(), "未开 --all 不能访问其它 profile");
        assert!(prof_dir(&ctx, "../x").is_none());
        // --all 才允许看别的 profile
        let ctx_all = mk_ctx(PathBuf::from("/base"), "t", false, true);
        assert_eq!(prof_dir(&ctx_all, "work").unwrap(), PathBuf::from("/base/profiles/work"));
        assert!(prof_dir(&ctx_all, "../x").is_none());
        // 当前 profile 是 work 时，未开 --all 也只允许 work
        let ctx_w = mk_ctx_cur(PathBuf::from("/base"), "t", false, false, "work");
        assert_eq!(prof_dir(&ctx_w, "work").unwrap(), PathBuf::from("/base/profiles/work"));
        assert!(prof_dir(&ctx_w, "default").is_none());
        // 长度边界
        assert!(valid_prof(&"a".repeat(64)));
        assert!(!valid_prof(&"a".repeat(65)));
    }

    #[test]
    fn token_file_created_with_right_shape() {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = load_or_create_token(&dir).unwrap();
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(load_or_create_token(&dir).unwrap(), t);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------- 网络端到端 ----------------

    async fn http_req(addr: std::net::SocketAddr, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.as_bytes().len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let txt = String::from_utf8_lossy(&buf).to_string();
        let code: u16 = txt.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let body = txt.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (code, body)
    }

    #[tokio::test]
    async fn profiles_enriched_fields_and_notices() {
        let base = mk_base("profenrich");
        let w = base.join("profiles").join("workx");
        std::fs::create_dir_all(w.join("skills")).unwrap();
        std::fs::write(w.join("skills/demo.md"), "# demo").unwrap();
        // 与 default 共用 qq.app_id → 凭据冲突警告；带 profile.toml 元数据
        std::fs::write(
            w.join("config.toml"),
            "[model]\nmodel='m2'\napi_base='https://y/v1'\n\n[qq]\napp_id='a'\nclient_secret='topsecret-qq-999'\n",
        )
        .unwrap();
        let st = crate::store::Store::open(&w.join("lyzbot.db")).unwrap();
        st.add_message("qq:c2c:wx", "user", "hi work").unwrap();
        std::fs::write(
            w.join("profile.toml"),
            "display_name = '工作机'\ndescription = '负责企微'
",
        )
        .unwrap();
        // 墓碑躯壳（上次删除未完成）
        let dead = base.join("profiles/deadx");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join(".deleted"), "deleted_at=x\n").unwrap();

        // --all：列出全部 + 未完成删除 + 冲突警告（不泄露密钥值）
        let addr = start_server(mk_ctx(base.clone(), "tok-pe-123456", false, true)).await;
        let tok = "t=tok-pe-123456";
        let (c, b) = http_req(addr, "GET", &format!("/api/profiles?{tok}"), "", "").await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let names: Vec<&str> = v["profiles"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"workx") && names.contains(&"default"), "{names:?}");
        assert!(!names.contains(&"deadx"), "墓碑不列为 profile: {names:?}");
        assert_eq!(v["unfinished"], json!(["deadx"]));
        let warns = v["warnings"].as_array().unwrap();
        // 只有配置里同值、没有两个 profile 的 qq 角色同时在跑 → 不再误报（B 方案）
        assert!(warns.is_empty(), "无双方通道角色在跑时不应报警（避免占位/残留凭据误报）: {b}");
        assert!(!b.contains("topsecret-qq-999"), "警告不得泄露密钥");
        assert_eq!(v["profiles"][0]["name"], "default");
        assert_eq!(v["profiles"][0]["base_dir"], true, "default 是基目录（隐式）");
        let wp = v["profiles"].as_array().unwrap().iter().find(|p| p["name"] == "workx").unwrap();
        assert_eq!(wp["display_name"], "工作机");
        assert_eq!(wp["description"], "负责企微");
        assert_eq!(wp["skills"], 1);
        assert_eq!(wp["running"], false);
        assert_eq!(wp["channels"], json!(["qq"]));
        assert_eq!(wp["messages"], 1);
        assert_eq!(wp["model"], "m2");

        // /api/status 带元数据
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&profile=workx"), "", "").await;
        assert_eq!(c, 200, "{b}");
        let sv: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(sv["display_name"], "工作机");
        assert_eq!(sv["description"], "负责企微");
        let _ = sv;

        // 未开 --all：只列当前 profile，不给跨 profile 的提示（保密边界）
        let addr2 = start_server(mk_ctx(base.clone(), "tok-pe-654321", false, false)).await;
        let (c, b) = http_req(addr2, "GET", "/api/profiles?t=tok-pe-654321", "", "").await;
        assert_eq!(c, 200, "{b}");
        let v2: Value = serde_json::from_str(&b).unwrap();
        let names2: Vec<&str> = v2["profiles"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names2, vec!["default"]);
        assert_eq!(v2["unfinished"], json!([]));
        assert_eq!(v2["warnings"], json!([]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn profile_use_sets_clears_sticky_and_gates() {
        let base = mk_base("profuse");
        let w = base.join("profiles").join("wuse");
        std::fs::create_dir_all(&w).unwrap();
        std::fs::write(w.join("config.toml"), "[model]\nmodel='m2'\napi_base='https://y/v1'\n").unwrap();
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";
        // write+all：可设/清粘性默认
        let addr = start_server(mk_ctx(base.clone(), "tok-pu-123456", true, true)).await;
        let tok = "t=tok-pu-123456";
        let (c, b) = http_req(addr, "POST", &format!("/api/profile/use?{tok}"), csrf, r#"{"name":"wuse"}"#).await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["sticky"], "wuse");
        assert_eq!(std::fs::read_to_string(base.join("active_profile")).unwrap().trim(), "wuse");
        // /api/profiles 带 sticky
        let (_, bp) = http_req(addr, "GET", &format!("/api/profiles?{tok}"), "", "").await;
        let vp: Value = serde_json::from_str(&bp).unwrap();
        assert_eq!(vp["sticky"], "wuse");
        // 审计
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("profile_use"), "{audit}");
        // 不存在的 profile → 404；非法名 → 400
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/use?{tok}"), csrf, r#"{"name":"ghost"}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/use?{tok}"), csrf, r#"{"name":"../x"}"#).await;
        assert_eq!(c, 400);
        // default = 清除
        let (c, b) = http_req(addr, "POST", &format!("/api/profile/use?{tok}"), csrf, r#"{"name":"default"}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(!base.join("active_profile").exists(), "default 应删粘性文件");
        // 未开 --all → 403（即使可写）
        let addr2 = start_server(mk_ctx(base.clone(), "tok-pu-654321", true, false)).await;
        let (c, _) = http_req(addr2, "POST", "/api/profile/use?t=tok-pu-654321", csrf, r#"{"name":"wuse"}"#).await;
        assert_eq!(c, 403);
        // 只读 → 403
        let addr3 = start_server(mk_ctx(base.clone(), "tok-pu-111111", false, true)).await;
        let (c, _) = http_req(addr3, "POST", "/api/profile/use?t=tok-pu-111111", csrf, r#"{"name":"wuse"}"#).await;
        assert_eq!(c, 403);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn profile_crud_endpoints_and_gates() {
        let base = mk_base("profcrud");
        let units = base.join("units");
        std::fs::create_dir_all(&units).unwrap();
        std::env::set_var("LYZBOT_PROFILE_SERVICE_DIRS", &units);
        std::fs::write(
            base.join("config.toml"),
            "[model]\nmodel='m1'\napi_base='https://x/v1'\napi_key='k'\n\n[qq]\napp_id='a'\nclient_secret='s'\n",
        )
        .unwrap();
        std::fs::write(base.join("soul.md"), "人设：测试档").unwrap();
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";
        let addr = start_server(mk_ctx(base.clone(), "tok-pc-123456", true, true)).await;
        let tok = "t=tok-pc-123456";
        // 新建 clone（源 default）：拿到 profile 目录 + config
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/create?{tok}"),
            csrf,
            r#"{"name":"pnew","mode":"clone","from":"default","description":"测试档"}"#,
        )
        .await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["name"], "pnew");
        let pd = base.join("profiles").join("pnew");
        assert!(pd.join("config.toml").is_file());
        // 克隆默认剥离通道段（源 default 有 [qq]，新 profile 不应有）
        let cfg = std::fs::read_to_string(pd.join("config.toml")).unwrap();
        assert!(cfg.contains("[model]"), "{cfg}");
        assert!(!cfg.contains("[qq]"), "克隆应剥离通道凭据: {cfg}");
        // 重名 → 400；非法名 → 400；坏 mode → 400
        let (c1, _) = http_req(addr, "POST", &format!("/api/profile/create?{tok}"), csrf, r#"{"name":"pnew","mode":"blank"}"#).await;
        assert_eq!(c1, 400);
        let (c2, _) = http_req(addr, "POST", &format!("/api/profile/create?{tok}"), csrf, r#"{"name":"../x","mode":"blank"}"#).await;
        assert_eq!(c2, 400);
        let (c3, _) = http_req(addr, "POST", &format!("/api/profile/create?{tok}"), csrf, r#"{"name":"pm2","mode":"weird"}"#).await;
        assert_eq!(c3, 400);
        // 改名 pnew → prename
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/rename?{tok}"),
            csrf,
            r#"{"from":"pnew","to":"prename"}"#,
        )
        .await;
        assert_eq!(c, 200, "{b}");
        assert!(!base.join("profiles/pnew").exists());
        assert!(base.join("profiles/prename/config.toml").is_file());
        // 不存在 → 404
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/rename?{tok}"), csrf, r#"{"from":"ghost","to":"g2"}"#).await;
        assert_eq!(c, 404);
        // describe：set / 缺 text 字段 400 / 空串清除 / 不存在 404
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/describe?{tok}"),
            csrf,
            r#"{"name":"prename","text":"远程编排说明"}"#,
        )
        .await;
        assert_eq!(c, 200, "{b}");
        assert!(std::fs::read_to_string(base.join("profiles/prename/profile.toml")).unwrap().contains("远程编排说明"));
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/describe?{tok}"), csrf, r#"{"name":"prename"}"#).await;
        assert_eq!(c, 400, "缺 text 字段不能当成清除");
        assert!(std::fs::read_to_string(base.join("profiles/prename/profile.toml")).unwrap().contains("远程编排说明"));
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/describe?{tok}"), csrf, r#"{"name":"prename","text":""}"#).await;
        assert_eq!(c, 200);
        assert!(!std::fs::read_to_string(base.join("profiles/prename/profile.toml")).unwrap_or_default().contains("远程编排说明"));
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/describe?{tok}"), csrf, r#"{"name":"ghost","text":"x"}"#).await;
        assert_eq!(c, 404);
        // 删除：confirm 不匹配 → 400 且目录仍在
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/delete?{tok}"), csrf, r#"{"name":"prename","confirm":"wrong"}"#).await;
        assert_eq!(c, 400);
        assert!(base.join("profiles/prename").is_dir());
        // default 不可删
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/delete?{tok}"), csrf, r#"{"name":"default","confirm":"default"}"#).await;
        assert_eq!(c, 400);
        // 正常删除（confirm == name）
        let (c, b) = http_req(addr, "POST", &format!("/api/profile/delete?{tok}"), csrf, r#"{"name":"prename","confirm":"prename"}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(!base.join("profiles/prename").exists());
        // ---- P2：create 高级选项 / alias / export / import ----
        let lbdir = base.join("localbin");
        std::fs::create_dir_all(&lbdir).unwrap();
        std::env::set_var("LYZBOT_PROFILE_LOCAL_BIN", &lbdir);
        // clone + clone_channels=true：保留源 [qq] 段（默认剥，见上文）
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/create?{tok}"),
            csrf,
            r#"{"name":"pch","mode":"clone","from":"default","clone_channels":true}"#,
        )
        .await;
        assert_eq!(c, 200, "{b}");
        assert!(std::fs::read_to_string(base.join("profiles/pch/config.toml")).unwrap().contains("[qq]"));
        // blank + no_credentials=true：api_key 清空；blank 不复制 soul/skills
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/create?{tok}"),
            csrf,
            r#"{"name":"pnc","mode":"blank","no_credentials":true}"#,
        )
        .await;
        assert_eq!(c, 200, "{b}");
        let cfg = std::fs::read_to_string(base.join("profiles/pnc/config.toml")).unwrap();
        assert!(cfg.contains("[model]"), "{cfg}");
        assert!(!cfg.contains("api_key='k'"), "no_credentials 应清空 api_key: {cfg}");
        assert!(!base.join("profiles/pnc/soul.md").exists(), "blank 模式不应复制 soul.md");
        // clone 模式应复制 soul.md（pch 是上面 clone 建的）
        assert!(base.join("profiles/pch/soul.md").is_file(), "clone 应复制 soul.md");
        // no_credentials 与 clone 同用 → 400
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/create?{tok}"), csrf, r#"{"name":"pbad","mode":"clone","no_credentials":true}"#).await;
        assert_eq!(c, 400);
        // alias add（写 wrapper）→ /api/profiles 的 aliases 列出 → remove
        let (c, b) = http_req(addr, "POST", &format!("/api/profile/alias/add?{tok}"), csrf, r#"{"alias":"pchx","profile":"pch"}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(lbdir.join("pchx").is_file());
        let (_, bp) = http_req(addr, "GET", &format!("/api/profiles?{tok}"), "", "").await;
        let vp: Value = serde_json::from_str(&bp).unwrap();
        assert!(
            vp["aliases"].as_array().unwrap().iter().any(|a| a["alias"] == "pchx" && a["profile"] == "pch"),
            "{bp}"
        );
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/alias/add?{tok}"), csrf, r#"{"alias":"zz","profile":"ghost"}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/alias/remove?{tok}"), csrf, r#"{"alias":"pchx"}"#).await;
        assert_eq!(c, 200);
        assert!(!lbdir.join("pchx").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/alias/remove?{tok}"), csrf, r#"{"alias":"pchx"}"#).await;
        assert_eq!(c, 400, "不存在的别名 400");
        // export → 落盘 + b64 内嵌；再 import 成新 profile
        let (c, b) = http_req(addr, "POST", &format!("/api/profile/export?{tok}"), csrf, r#"{"name":"pch"}"#).await;
        assert_eq!(c, 200, "{b}");
        let ve: Value = serde_json::from_str(&b).unwrap();
        assert!(ve["b64"].as_str().map(|x| x.len() > 100).unwrap_or(false), "应内嵌 b64");
        let epath = ve["path"].as_str().unwrap().to_string();
        assert!(std::path::Path::new(&epath).is_file(), "{epath}");
        let esc_path = epath.replace('\\', "\\\\");
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/profile/import?{tok}"),
            csrf,
            &format!(r#"{{"path":"{esc_path}","name":"pimp"}}"#),
        )
        .await;
        assert_eq!(c, 200, "{b}");
        assert!(base.join("profiles/pimp/config.toml").is_file());
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/import?{tok}"), csrf, r#"{"path":"/nonexistent.tar.gz"}"#).await;
        assert_eq!(c, 404);
        std::env::remove_var("LYZBOT_PROFILE_LOCAL_BIN");
        // 审计含全部动作
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("profile_create") && audit.contains("profile_rename") && audit.contains("profile_delete"), "{audit}");
        assert!(
            audit.contains("profile_alias_add") && audit.contains("profile_alias_remove") && audit.contains("profile_export") && audit.contains("profile_import"),
            "{audit}"
        );
        // 未开 --all → 403；只读 → 403
        let addr2 = start_server(mk_ctx(base.clone(), "tok-pc-654321", true, false)).await;
        let (c, _) = http_req(addr2, "POST", "/api/profile/create?t=tok-pc-654321", csrf, r#"{"name":"x1","mode":"blank"}"#).await;
        assert_eq!(c, 403);
        let addr3 = start_server(mk_ctx(base.clone(), "tok-pc-111111", false, true)).await;
        let (c, _) = http_req(addr3, "POST", "/api/profile/create?t=tok-pc-111111", csrf, r#"{"name":"x1","mode":"blank"}"#).await;
        assert_eq!(c, 403);
        // 缺 CSRF → 403
        let (c, _) = http_req(addr, "POST", &format!("/api/profile/create?{tok}"), "", r#"{"name":"x1","mode":"blank"}"#).await;
        assert_eq!(c, 403);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn mk_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::store::Store::open(&dir.join("lyzbot.db")).unwrap();
        st.add_message("qq:c2c:test", "user", "你好 dashboard").unwrap();
        st.add_message("qq:c2c:test", "assistant", "hi").unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[model]\nmodel='m1'\napi_base='https://x/v1'\n\n[qq]\napp_id='a'\n",
        )
        .unwrap();
        dir
    }

    async fn start_server(ctx: Ctx) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = Arc::new(ctx);
        tokio::spawn(async move {
            let _ = serve(listener, ctx).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        addr
    }

    #[test]
    fn strip_ansi_removes_color_codes() {
        assert_eq!(strip_ansi("\u{1b}[33m WARN\u{1b}[0m ok"), " WARN ok");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\u{1b}"), "");
    }

    #[tokio::test]
    async fn serve_exits_on_shutdown_signal() {
        // 回归：SIGTERM 后 serve 必须退出（否则 systemd restart 卡到 TimeoutStopSec/SIGKILL）
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = mk_base("shutdown");
        let ctx = Arc::new(mk_ctx(base, "tok-shutdown-123456", false, false));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let h = tokio::spawn(async move {
            let _ = serve_until(listener, ctx, async move {
                let _ = rx.await;
            })
            .await;
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        tx.send(()).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(2), h).await;
        assert!(res.is_ok(), "serve 收到退出信号后没有退出");
    }

    #[tokio::test]
    async fn reads_db_and_requires_token() {
        let base = mk_base("read");
        let addr = start_server(mk_ctx(base.clone(), "tok-test-123456", false, false)).await;

        let (code, _) = http_req(addr, "GET", "/api/status", "", "").await;
        assert_eq!(code, 401);
        let (code2, _) = http_req(addr, "GET", "/api/status?t=wrong", "", "").await;
        assert_eq!(code2, 401);

        let (code3, body3) = http_req(addr, "GET", "/api/status?t=tok-test-123456", "", "").await;
        assert_eq!(code3, 200, "body={body3}");
        let v: Value = serde_json::from_str(&body3).unwrap();
        assert_eq!(v["messages"], 2);
        assert_eq!(v["sessions"], 1);
        assert_eq!(v["model"], "m1");
        assert_eq!(v["channels"], json!(["qq"]));
        assert_eq!(v["write"], false);

        let (code4, body4) = http_req(addr, "GET", "/api/sessions", "Authorization: Bearer tok-test-123456\r\n", "").await;
        assert_eq!(code4, 200);
        let v4: Value = serde_json::from_str(&body4).unwrap();
        assert_eq!(v4["sessions"][0]["session"], "qq:c2c:test");

        let (code5, body5) =
            http_req(addr, "GET", "/api/sessions/qq%3Ac2c%3Atest/messages?t=tok-test-123456", "", "").await;
        assert_eq!(code5, 200);
        let v5: Value = serde_json::from_str(&body5).unwrap();
        assert_eq!(v5["messages"].as_array().unwrap().len(), 2);

        let (code6, _) = http_req(addr, "GET", "/api/logs?unit=evil&t=tok-test-123456", "", "").await;
        assert_eq!(code6, 400);

        // 页面 `/?t=`：换 cookie 后 302 到不带 token 的 /（token 不进浏览器历史）；带 cookie 再取页面 200
        let (code7, _) = http_req(addr, "GET", "/?t=tok-test-123456", "", "").await;
        assert_eq!(code7, 302);
        let (code7b, body7) =
            http_req(addr, "GET", "/", "Cookie: lyzbot_dash=tok-test-123456\r\n", "").await;
        assert_eq!(code7b, 200);
        assert!(body7.contains("lyzbot"));

        // 只读模式下 POST → 403，且不产生 PAUSED
        let (code8, body8) = http_req(
            addr,
            "POST",
            "/api/pause?t=tok-test-123456",
            "X-Requested-With: lyzbot-dashboard\r\n",
            "{}",
        )
        .await;
        assert_eq!(code8, 403, "body={body8}");
        assert!(!base.join("PAUSED").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn write_ops_pause_cron_memory() {
        let base = mk_base("write");
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','hi','local',1,'')", [])
                .unwrap();
            c.execute("INSERT INTO memories(content,ts,store) VALUES('旧内容',1,'memory')", []).unwrap();
        }

        let addr = start_server(mk_ctx(base.clone(), "tok-w-123456", true, false)).await;
        let tok = "t=tok-w-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // 缺少 CSRF 头 → 403
        let (c0, _) = http_req(addr, "POST", &format!("/api/pause?{tok}"), "", "{}").await;
        assert_eq!(c0, 403);

        // pause → PAUSED 文件出现
        let (c1, b1) = http_req(addr, "POST", &format!("/api/pause?{tok}"), csrf, r#"{"reason":"test"}"#).await;
        assert_eq!(c1, 200, "body={b1}");
        assert!(base.join("PAUSED").exists());
        let txt = std::fs::read_to_string(base.join("PAUSED")).unwrap();
        assert!(txt.contains("reason=test"));

        // resume → 文件消失；再 resume 幂等
        let (c2, _) = http_req(addr, "POST", &format!("/api/resume?{tok}"), csrf, "{}").await;
        assert_eq!(c2, 200);
        assert!(!base.join("PAUSED").exists());
        let (c3, b3) = http_req(addr, "POST", &format!("/api/resume?{tok}"), csrf, "{}").await;
        assert_eq!(c3, 200);
        assert!(b3.contains("本来就未暂停"));

        // cron toggle：1 → false
        let (c4, b4) =
            http_req(addr, "POST", &format!("/api/cron/1/toggle?{tok}"), csrf, r#"{"enabled":false}"#).await;
        assert_eq!(c4, 200, "body={b4}");
        let (_, b5) = http_req(addr, "GET", &format!("/api/cron?{tok}"), "", "").await;
        let v5: Value = serde_json::from_str(&b5).unwrap();
        assert_eq!(v5["cron"][0]["enabled"], false);
        let (c6, _) =
            http_req(addr, "POST", &format!("/api/cron/999/toggle?{tok}"), csrf, r#"{"enabled":true}"#).await;
        assert_eq!(c6, 404);

        // memory 改内容
        let (c7, b7) =
            http_req(addr, "POST", &format!("/api/memory/1?{tok}"), csrf, r#"{"content":"新内容"}"#).await;
        assert_eq!(c7, 200, "body={b7}");
        let (_, b8) = http_req(addr, "GET", &format!("/api/memory?{tok}"), "", "").await;
        let v8: Value = serde_json::from_str(&b8).unwrap();
        assert_eq!(v8["memories"][0]["content"], "新内容");
        let (c9, _) = http_req(addr, "POST", &format!("/api/memory/1?{tok}"), csrf, r#"{"content":"  "}"#).await;
        assert_eq!(c9, 400);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn local_control_cron_model_approvals_extensions() {
        let base = mk_base("ctl");
        {
            std::fs::write(
                base.join("config.toml"),
                "[model]\nmodel='m1'\napi_base='https://x/v1'\napi_key='k0'\n[[model.providers]]\nname='qwen4'\napi_base='http://127.0.0.1:8083/v1'\napi_key='k'\nmodel='qwen4-35b'\n",
            )
            .unwrap();
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO approve_allow(tool,ts) VALUES('echo',1)", []).unwrap();
            c.execute("INSERT INTO approve_rule_allow(key,reason,ts) VALUES('rm x','测试',1)", []).unwrap();
        }
        std::fs::write(base.join("execpolicy.rules"), "# 注释行\n").unwrap();
        let sdir = base.join("skills").join("cat1");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(sdir.join("demo.md"), "---\ndescription: demo skill\n---\nbody\n").unwrap();
        std::fs::write(sdir.join("off.md.disabled"), "---\ndescription: off skill\n---\n").unwrap();
        let pdir = base.join("plugins").join("p1");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("disabled"), "").unwrap();

        let addr = start_server(mk_ctx(base.clone(), "tok-c-ctl-123456", true, false)).await;
        let tok = "t=tok-c-ctl-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // ---- cron add 校验 + 添加 ----
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/add?{tok}"), csrf, r#"{"cron":"0 9 * *","prompt":"x","target":"local"}"#).await;
        assert_eq!(c, 400, "4 字段 cron 应 400");
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/add?{tok}"), csrf, r#"{"cron":"0 9 * * *","prompt":"x","target":"bad"}"#).await;
        assert_eq!(c, 400, "非法 target 应 400");
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/add?{tok}"), csrf, r#"{"cron":"0 9 * * *","prompt":"","target":"local"}"#).await;
        assert_eq!(c, 400, "无 prompt 无 script 应 400");
        let long_prompt = "p".repeat(250);
        let body = json!({"cron":"30 9 * * *","prompt":long_prompt,"target":"local","script":""}).to_string();
        let (c, b) = http_req(addr, "POST", &format!("/api/cron/add?{tok}"), csrf, &body).await;
        assert_eq!(c, 200, "body={b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let id = v["id"].as_i64().unwrap();
        // full=1 不截断，默认截 200
        let (_, bf) = http_req(addr, "GET", &format!("/api/cron?full=1&{tok}"), "", "").await;
        let vf: Value = serde_json::from_str(&bf).unwrap();
        assert_eq!(vf["cron"][0]["prompt"].as_str().unwrap().chars().count(), 250);
        let (_, bt) = http_req(addr, "GET", &format!("/api/cron?{tok}"), "", "").await;
        let vt: Value = serde_json::from_str(&bt).unwrap();
        assert_eq!(vt["cron"][0]["prompt"].as_str().unwrap().chars().count(), 200);

        // ---- cron edit + delete ----
        let body = json!({"cron":"0 8 * * *","prompt":"新提示词","target":"local","script":""}).to_string();
        let (c, b) = http_req(addr, "POST", &format!("/api/cron/{id}/edit?{tok}"), csrf, &body).await;
        assert_eq!(c, 200, "body={b}");
        let (_, bt) = http_req(addr, "GET", &format!("/api/cron?{tok}"), "", "").await;
        let vt: Value = serde_json::from_str(&bt).unwrap();
        assert_eq!(vt["cron"][0]["cron"], "0 8 * * *");
        assert_eq!(vt["cron"][0]["prompt"], "新提示词");
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/999/edit?{tok}"), csrf, &body).await;
        assert_eq!(c, 404);

        // ---- cron 手动立即执行（子进程在测试里会快速退出，结果文件落盘）----
        let (c, b) = http_req(addr, "POST", &format!("/api/cron/{id}/run?{tok}"), csrf, "{}").await;
        assert_eq!(c, 200, "body={b}");
        let mut done = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let (_, br) = http_req(addr, "GET", &format!("/api/cron/run-result?id={id}&{tok}"), "", "").await;
            let vr: Value = serde_json::from_str(&br).unwrap();
            if vr["running"] == false {
                done = true;
                assert!(vr.get("output").is_some(), "结果应带 output: {br}");
                assert!(
                    vr["output"].as_str().unwrap_or("").contains("mock cron run"),
                    "测试桩应产生输出: {br}"
                );
                break;
            }
        }
        assert!(done, "run-result 应最终 running=false");
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/999/run?{tok}"), csrf, "{}").await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/{id}/delete?{tok}"), csrf, "{}").await;
        assert_eq!(c, 200);
        assert!(!cron_run_file(&base, id).exists(), "删除任务应清掉 run 结果文件");
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/{id}/delete?{tok}"), csrf, "{}").await;
        assert_eq!(c, 404);

        // ---- 会话删除 ----
        let (c, b) = http_req(addr, "POST", &format!("/api/sessions/delete?{tok}"), csrf, r#"{"session":"qq:c2c:test"}"#).await;
        assert_eq!(c, 200, "body={b}");
        let (_, bs) = http_req(addr, "GET", &format!("/api/sessions?{tok}"), "", "").await;
        let vs: Value = serde_json::from_str(&bs).unwrap();
        assert_eq!(vs["sessions"].as_array().unwrap().len(), 0, "删后会话为空: {bs}");
        let (c, _) = http_req(addr, "POST", &format!("/api/sessions/delete?{tok}"), csrf, r#"{"session":""}"#).await;
        assert_eq!(c, 400);

        // ---- 模型切换（复用 /model：写 model_override.json）----
        let (_, bm) = http_req(addr, "GET", &format!("/api/model?{tok}"), "", "").await;
        let vm: Value = serde_json::from_str(&bm).unwrap();
        assert_eq!(vm["model"], "m1");
        assert_eq!(vm["providers"][0]["name"], "qwen4");
        assert!(vm["override"].is_null());
        let (c, b) = http_req(addr, "POST", &format!("/api/model?{tok}"), csrf, r#"{"arg":"qwen4"}"#).await;
        assert_eq!(c, 200, "body={b}");
        let (_, bm) = http_req(addr, "GET", &format!("/api/model?{tok}"), "", "").await;
        let vm: Value = serde_json::from_str(&bm).unwrap();
        assert_eq!(vm["model"], "qwen4-35b");
        assert_eq!(vm["override"]["kind"], "provider");
        let (c, _) = http_req(addr, "POST", &format!("/api/model?{tok}"), csrf, r#"{"arg":"reset"}"#).await;
        assert_eq!(c, 200);
        assert!(!base.join("model_override.json").exists());
        let (_, bm) = http_req(addr, "GET", &format!("/api/model?{tok}"), "", "").await;
        let vm: Value = serde_json::from_str(&bm).unwrap();
        assert_eq!(vm["model"], "m1");
        assert!(vm["override"].is_null());
        let (c, _) = http_req(addr, "POST", &format!("/api/model?{tok}"), csrf, r#"{"arg":""}"#).await;
        assert_eq!(c, 400);

        // ---- 供应商 CRUD（写 config.toml，toml_edit 保留结构；写前校验）----
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/model/provider?{tok}"),
            csrf,
            r#"{"name":"local-qwen","api_base":"http://127.0.0.1:9000/v1","api_key":"sk-x","model":"qwen-x","reasoning_effort":"high","web_tools":true,"tier":"t1"}"#,
        )
        .await;
        assert_eq!(c, 200, "body={b}");
        let cfg_txt = std::fs::read_to_string(base.join("config.toml")).unwrap();
        assert!(cfg_txt.contains("local-qwen"), "{cfg_txt}");
        assert!(base.join("config.toml.bak").exists(), "改 config 前应备份");
        let (_, bm) = http_req(addr, "GET", &format!("/api/model?{tok}"), "", "").await;
        let vm: Value = serde_json::from_str(&bm).unwrap();
        let pv = vm["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "local-qwen")
            .cloned()
            .unwrap();
        assert_eq!(pv["reasoning_effort"], "high");
        assert_eq!(pv["web_tools"], true);
        assert_eq!(pv["has_key"], true);
        assert!(!bm.contains("sk-x"), "不得泄漏 api_key: {bm}");
        // 编辑：api_key 留空保留旧值；reasoning_effort 留空删字段
        let (c, b) = http_req(
            addr,
            "POST",
            &format!("/api/model/provider?{tok}"),
            csrf,
            r#"{"name":"local-qwen","api_base":"http://127.0.0.1:9001/v1","api_key":"","model":"qwen-y","reasoning_effort":"","web_tools":false}"#,
        )
        .await;
        assert_eq!(c, 200, "body={b}");
        let cfg_txt = std::fs::read_to_string(base.join("config.toml")).unwrap();
        assert!(cfg_txt.contains("qwen-y") && cfg_txt.contains("sk-x"), "{cfg_txt}");
        assert!(!cfg_txt.contains("reasoning_effort"), "留空应删掉字段: {cfg_txt}");
        // 非法输入
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/model/provider?{tok}"),
            csrf,
            r#"{"name":"bad name!","api_base":"x","model":"m"}"#,
        )
        .await;
        assert_eq!(c, 400);
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/model/provider?{tok}"),
            csrf,
            r#"{"name":"ok","api_base":"ftp://x","model":"m"}"#,
        )
        .await;
        assert_eq!(c, 400);
        // 删除
        let (c, b) = http_req(addr, "POST", &format!("/api/model/provider/rm?{tok}"), csrf, r#"{"name":"local-qwen"}"#).await;
        assert_eq!(c, 200, "body={b}");
        assert!(!std::fs::read_to_string(base.join("config.toml")).unwrap().contains("local-qwen"));
        let (c, _) = http_req(addr, "POST", &format!("/api/model/provider/rm?{tok}"), csrf, r#"{"name":"local-qwen"}"#).await;
        assert_eq!(c, 400);

        // ---- 思考强度（写 model_override.json 的 reasoning_effort）----
        let (c, b) = http_req(addr, "POST", &format!("/api/model/effort?{tok}"), csrf, r#"{"effort":"default"}"#).await;
        assert_eq!(c, 200, "body={b}");
        assert!(!base.join("model_override.json").exists(), "无 override 时 default 不应建文件");
        let (c, b) = http_req(addr, "POST", &format!("/api/model/effort?{tok}"), csrf, r#"{"effort":"high"}"#).await;
        assert_eq!(c, 200, "body={b}");
        let (_, bm) = http_req(addr, "GET", &format!("/api/model?{tok}"), "", "").await;
        let vm: Value = serde_json::from_str(&bm).unwrap();
        assert_eq!(vm["reasoning_effort"], "high");
        assert_eq!(vm["model"], "m1");
        let (c, _) = http_req(addr, "POST", &format!("/api/model/effort?{tok}"), csrf, r#"{"effort":"low"}"#).await;
        assert_eq!(c, 200);
        let o: Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("model_override.json")).unwrap()).unwrap();
        assert_eq!(o["reasoning_effort"], "low");
        assert_eq!(o["model"], "m1");
        let (c, _) = http_req(addr, "POST", &format!("/api/model/effort?{tok}"), csrf, r#"{"effort":"default"}"#).await;
        assert_eq!(c, 200);
        let o: Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("model_override.json")).unwrap()).unwrap();
        assert!(o.get("reasoning_effort").map(|x| x.is_null()).unwrap_or(true));
        let (c, _) = http_req(addr, "POST", &format!("/api/model/effort?{tok}"), csrf, r#"{"effort":"turbo"}"#).await;
        assert_eq!(c, 400);

        // ---- 审批白名单：查看 / 删除 / 规则文件保存 ----
        let (_, ba) = http_req(addr, "GET", &format!("/api/approvals?{tok}"), "", "").await;
        let va: Value = serde_json::from_str(&ba).unwrap();
        assert_eq!(va["tools"][0]["tool"], "echo");
        assert_eq!(va["rules"][0]["key"], "rm x");
        assert!(va["rules_file"].as_str().unwrap().contains("注释行"));
        let (c, _) = http_req(addr, "POST", &format!("/api/approvals/allow/rm?{tok}"), csrf, r#"{"tool":"echo"}"#).await;
        assert_eq!(c, 200);
        let (_, ba) = http_req(addr, "GET", &format!("/api/approvals?{tok}"), "", "").await;
        let va: Value = serde_json::from_str(&ba).unwrap();
        assert!(va["tools"].as_array().unwrap().is_empty());
        let (c, _) = http_req(addr, "POST", &format!("/api/approvals/rule/rm?{tok}"), csrf, r#"{"key":"rm x"}"#).await;
        assert_eq!(c, 200);
        let (c, _) = http_req(addr, "POST", &format!("/api/approvals/rules?{tok}"), csrf, r#"{"content":"allow ls\n"}"#).await;
        assert_eq!(c, 200);
        assert_eq!(std::fs::read_to_string(base.join("execpolicy.rules")).unwrap(), "allow ls\n");
        assert!(base.join("execpolicy.rules.bak").exists(), "保存前应备份旧 rules");

        // ---- 扩展：技能/插件启停 ----
        let (_, be) = http_req(addr, "GET", &format!("/api/extensions?{tok}"), "", "").await;
        let ve: Value = serde_json::from_str(&be).unwrap();
        let sk = |name: &str| ve["skills"].as_array().unwrap().iter().find(|x| x["name"] == name).cloned();
        assert_eq!(sk("demo").unwrap()["enabled"], true);
        assert_eq!(sk("off").unwrap()["enabled"], false);
        assert_eq!(ve["plugins"][0]["name"], "p1");
        assert_eq!(ve["plugins"][0]["enabled"], false);
        let (c, b) = http_req(addr, "POST", &format!("/api/skills/toggle?{tok}"), csrf, r#"{"name":"demo","enabled":false}"#).await;
        assert_eq!(c, 200, "body={b}");
        assert!(sdir.join("demo.md.disabled").exists());
        let (c, b) = http_req(addr, "POST", &format!("/api/skills/toggle?{tok}"), csrf, r#"{"name":"demo","enabled":true}"#).await;
        assert_eq!(c, 200, "body={b}");
        assert!(sdir.join("demo.md").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/skills/toggle?{tok}"), csrf, r#"{"name":"nope","enabled":false}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", &format!("/api/skills/toggle?{tok}"), csrf, r#"{"name":"../x","enabled":false}"#).await;
        assert_eq!(c, 400);
        let (c, b) = http_req(addr, "POST", &format!("/api/plugins/toggle?{tok}"), csrf, r#"{"name":"p1","enabled":true}"#).await;
        assert_eq!(c, 200, "body={b}");
        assert!(!pdir.join("disabled").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/plugins/toggle?{tok}"), csrf, r#"{"name":"p1","enabled":false}"#).await;
        assert_eq!(c, 200);
        assert!(pdir.join("disabled").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/plugins/toggle?{tok}"), csrf, r#"{"name":"nope","enabled":true}"#).await;
        assert_eq!(c, 404);

        // ---- 服务重启：未知 unit 404（不会真去重启）----
        let (c, _) = http_req(addr, "POST", &format!("/api/service/restart?{tok}"), csrf, r#"{"unit":"evil.service"}"#).await;
        assert_eq!(c, 404);

        // ---- doctor ----
        let (c, bd) = http_req(addr, "GET", &format!("/api/doctor?{tok}"), "", "").await;
        assert_eq!(c, 200, "body={bd}");
        let vd: Value = serde_json::from_str(&bd).unwrap();
        assert!(vd.get("output").is_some());

        // ---- 写操作都应有审计记录 ----
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("cron_add"), "audit 缺 cron_add: {audit}");
        assert!(audit.contains("session_delete"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn profiles_subagents_and_sse_snapshot() {
        let base = mk_base("prof");
        let work = base.join("profiles").join("work");
        std::fs::create_dir_all(&work).unwrap();
        let st2 = crate::store::Store::open(&work.join("lyzbot.db")).unwrap();
        st2.add_message("wecom:single:u", "user", "hi work").unwrap();
        std::fs::write(
            work.join("config.toml"),
            "[model]\nmodel='m2'\napi_base='https://y/v1'\n\n[wecom]\nbot_id='b'\n",
        )
        .unwrap();
        std::fs::write(work.join("PAUSED"), "paused_at_unix=1\nreason=x\n").unwrap();
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute(
                "INSERT INTO subagents(id,session,goal,context,schema,state,result,created_at,updated_at) VALUES('s1','qq:c2c:test','调研 X','','','done','结果 Y',1,2)",
                [],
            )
            .unwrap();
        }

        let addr = start_server(mk_ctx(base.clone(), "tok-p-123456", false, true)).await;
        let tok = "t=tok-p-123456";

        let (c1, b1) = http_req(addr, "GET", &format!("/api/profiles?{tok}"), "", "").await;
        assert_eq!(c1, 200);
        let v1: Value = serde_json::from_str(&b1).unwrap();
        let names: Vec<String> = v1["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["default".to_string(), "work".to_string()]);
        let workp = v1["profiles"].as_array().unwrap().iter().find(|p| p["name"] == "work").unwrap();
        assert_eq!(workp["paused"], true);
        assert_eq!(workp["messages"], 1);

        let (c2, b2) = http_req(addr, "GET", &format!("/api/status?{tok}&profile=work"), "", "").await;
        assert_eq!(c2, 200);
        let v2: Value = serde_json::from_str(&b2).unwrap();
        assert_eq!(v2["profile"], "work");
        assert_eq!(v2["paused"], true);
        assert_eq!(v2["model"], "m2");
        assert_eq!(v2["channels"], json!(["wecom"]));

        let (c3, b3) = http_req(addr, "GET", &format!("/api/sessions?{tok}&profile=work"), "", "").await;
        assert_eq!(c3, 200);
        let v3: Value = serde_json::from_str(&b3).unwrap();
        assert_eq!(v3["sessions"][0]["session"], "wecom:single:u");

        // 非法 profile → 400
        let (c4, _) = http_req(addr, "GET", &format!("/api/sessions?{tok}&profile=../etc"), "", "").await;
        assert_eq!(c4, 400);

        // subagents
        let (c5, b5) = http_req(addr, "GET", &format!("/api/subagents?{tok}"), "", "").await;
        assert_eq!(c5, 200);
        let v5: Value = serde_json::from_str(&b5).unwrap();
        assert_eq!(v5["subagents"][0]["id"], "s1");
        assert_eq!(v5["subagents"][0]["state"], "done");
        assert_eq!(v5["subagents"][0]["result"], "结果 Y");

        // SSE 快照（函数级）
        let ctx = mk_ctx(base.clone(), "tok-p-123456", false, true);
        let snap = events_snapshot(&ctx);
        assert_eq!(snap["max_message_id"], 2);
        assert_eq!(snap["last"]["session"], "qq:c2c:test");

        // SSE 走真 HTTP 且能吃 ?profile=（--all）：work 的快照与 default 不同
        let txt = sse_first_data(addr, &format!("/api/events?{tok}&profile=work")).await;
        assert!(txt.contains("text/event-stream"), "{txt}");
        let fd = txt.split("data: ").nth(1).unwrap_or("").lines().next().unwrap_or("");
        let snap_w: Value = serde_json::from_str(fd).unwrap();
        assert_eq!(snap_w["max_message_id"], 1);
        assert_eq!(snap_w["messages"], 1);
        assert_eq!(snap_w["paused"], true);

        let _ = std::fs::remove_dir_all(&base);
    }

    // ---------------- 补齐：--all 门禁 / 跨 profile 写隔离 / 协议边界 / 其余端点 ----------------

    fn seed_work_profile(base: &Path) -> PathBuf {
        let work = base.join("profiles").join("work");
        std::fs::create_dir_all(&work).unwrap();
        let st = crate::store::Store::open(&work.join("lyzbot.db")).unwrap();
        st.add_message("wecom:single:u", "user", "hi work").unwrap();
        {
            let c = rusqlite::Connection::open(work.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','w','local',1,'')", []).unwrap();
            c.execute("INSERT INTO memories(content,ts,store) VALUES('work 旧内容',1,'memory')", []).unwrap();
        }
        work
    }

    #[tokio::test]
    async fn without_all_other_profiles_are_forbidden() {
        let base = mk_base("noall");
        let work = seed_work_profile(&base);
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','hi','local',1,'')", []).unwrap();
        }
        // write=true 但 all=false：跨 profile 读写都应 403
        let addr = start_server(mk_ctx(base.clone(), "tok-n-123456", true, false)).await;
        let tok = "t=tok-n-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        for ep in ["/api/status", "/api/sessions", "/api/cron", "/api/memory", "/api/subagents"] {
            let (c, b) = http_req(addr, "GET", &format!("{ep}?{tok}&profile=work"), "", "").await;
            assert_eq!(c, 403, "{ep} body={b}");
            assert!(b.contains("--all"), "{ep} body={b}");
        }

        let (c, _) = http_req(addr, "POST", &format!("/api/pause?{tok}&profile=work"), csrf, "{}").await;
        assert_eq!(c, 403);
        assert!(!work.join("PAUSED").exists(), "跨 profile 的 pause 不得落盘");

        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/cron/1/toggle?{tok}&profile=work"),
            csrf,
            r#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(c, 403);
        let wc = rusqlite::Connection::open(work.join("lyzbot.db")).unwrap();
        let en: i64 = wc.query_row("SELECT enabled FROM cron WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(en, 1, "跨 profile 的 cron toggle 不得生效");

        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/memory/1?{tok}&profile=work"),
            csrf,
            r#"{"content":"改 work"}"#,
        )
        .await;
        assert_eq!(c, 403);
        let content: String = wc.query_row("SELECT content FROM memories WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(content, "work 旧内容");

        // 非法名仍是 400（区别于 403）
        let (c, _) = http_req(addr, "GET", &format!("/api/sessions?{tok}&profile=../etc"), "", "").await;
        assert_eq!(c, 400);

        // 显式 profile=default 与不带 profile 都 200
        let (c, _) = http_req(addr, "GET", &format!("/api/sessions?{tok}&profile=default"), "", "").await;
        assert_eq!(c, 200);

        // SSE 也吃 --all 门禁
        let txt = raw_req(addr, &format!("GET /api/events?{tok}&profile=work HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(txt.starts_with("HTTP/1.1 403"), "{txt}");

        // /api/profiles 未开 --all 只返回当前 profile
        let (c, b) = http_req(addr, "GET", &format!("/api/profiles?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        let names: Vec<&str> = v["profiles"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["default"]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn with_all_writes_are_isolated_per_profile() {
        let base = mk_base("isolation");
        let work = seed_work_profile(&base);
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','hi','local',1,'')", []).unwrap();
            c.execute("INSERT INTO memories(content,ts,store) VALUES('base 旧内容',1,'memory')", []).unwrap();
        }
        let addr = start_server(mk_ctx(base.clone(), "tok-i-123456", true, true)).await;
        let tok = "t=tok-i-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // pause 写到 work 目录，base 不受影响
        let (c, _) = http_req(addr, "POST", &format!("/api/pause?{tok}&profile=work"), csrf, "{}").await;
        assert_eq!(c, 200);
        assert!(work.join("PAUSED").exists());
        assert!(!base.join("PAUSED").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/resume?{tok}&profile=work"), csrf, "{}").await;
        assert_eq!(c, 200);
        assert!(!work.join("PAUSED").exists());

        // cron toggle 只动 work
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/cron/1/toggle?{tok}&profile=work"),
            csrf,
            r#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(c, 200);
        let wc = rusqlite::Connection::open(work.join("lyzbot.db")).unwrap();
        let bc = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
        assert_eq!(wc.query_row::<i64, _, _>("SELECT enabled FROM cron WHERE id=1", [], |r| r.get(0)).unwrap(), 0);
        assert_eq!(bc.query_row::<i64, _, _>("SELECT enabled FROM cron WHERE id=1", [], |r| r.get(0)).unwrap(), 1);

        // memory edit 只动 work
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/memory/1?{tok}&profile=work"),
            csrf,
            r#"{"content":"改 work"}"#,
        )
        .await;
        assert_eq!(c, 200);
        assert_eq!(wc.query_row::<String, _, _>("SELECT content FROM memories WHERE id=1", [], |r| r.get(0)).unwrap(), "改 work");
        assert_eq!(bc.query_row::<String, _, _>("SELECT content FROM memories WHERE id=1", [], |r| r.get(0)).unwrap(), "base 旧内容");

        // 读回 work cron 是停用状态
        let (_, b) = http_req(addr, "GET", &format!("/api/cron?{tok}&profile=work"), "", "").await;
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["cron"][0]["enabled"], false);

        let _ = std::fs::remove_dir_all(&base);
    }

    async fn raw_req(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut buf)).await;
        String::from_utf8_lossy(&buf).to_string()
    }

    /// 连 SSE，读到首帧 data 事件为止（拿到文本原样返回）
    async fn sse_first_data(addr: std::net::SocketAddr, path: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            match tokio::time::timeout(Duration::from_secs(3), s.read(&mut tmp)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if String::from_utf8_lossy(&buf).contains("data: ") {
                        break;
                    }
                }
                _ => break,
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    #[tokio::test]
    async fn http_protocol_edges_and_cookie() {
        let base = mk_base("edge");
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','hi','local',1,'')", []).unwrap();
            c.execute("INSERT INTO memories(content,ts,store) VALUES('旧',1,'memory')", []).unwrap();
        }
        let addr = start_server(mk_ctx(base.clone(), "tok-e-123456", true, false)).await;
        let tok = "tok-e-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // ?t= 换 cookie
        let txt = raw_req(addr, &format!("GET /?t={tok} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")).await;
        assert!(txt.starts_with("HTTP/1.1 302"), "{txt}");
        let head = txt.split("\r\n\r\n").next().unwrap();
        assert!(head.contains("Location: /\r\n"), "head={head}");
        assert!(
            head.contains(&format!("Set-Cookie: lyzbot_dash={tok}; HttpOnly; SameSite=Strict; Path=/")),
            "head={head}"
        );

        // 只带 cookie → 200；错误 cookie → 401
        let (c, _) = http_req(addr, "GET", "/api/status", &format!("Cookie: a=1; lyzbot_dash={tok}; b=2\r\n"), "").await;
        assert_eq!(c, 200);
        let (c, _) = http_req(addr, "GET", "/api/status", "Cookie: lyzbot_dash=wrong\r\n", "").await;
        assert_eq!(c, 401);
        // Bearer 也可以用
        let (c, _) = http_req(addr, "GET", "/api/status", &format!("Authorization: Bearer {tok}\r\n"), "").await;
        assert_eq!(c, 200);

        // HEAD：有头无 body
        let (c, b) = http_req(addr, "HEAD", &format!("/api/status?t={tok}"), "", "").await;
        assert_eq!(c, 200);
        assert!(b.is_empty(), "HEAD 不应有 body: {b}");

        // 405 / 404
        let (c, _) = http_req(addr, "DELETE", &format!("/api/status?t={tok}"), "", "").await;
        assert_eq!(c, 405);
        let (c, _) = http_req(addr, "GET", &format!("/api/nope?t={t}", t = tok), "", "").await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", &format!("/api/nope?t={tok}"), csrf, "{}").await;
        assert_eq!(c, 404);

        // 无 token 的 POST → 401（先于 write/CSRF 检查）
        let (c, _) = http_req(addr, "POST", "/api/pause", csrf, "{}").await;
        assert_eq!(c, 401);

        // body 超 MAX_BODY → 413（不用真发 64KB，声明 Content-Length 即可）
        let txt = raw_req(
            addr,
            &format!(
                "POST /api/pause?t={tok} HTTP/1.1\r\nHost: x\r\n{csrf}Content-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_BODY + 1
            ),
        )
        .await;
        assert!(txt.starts_with("HTTP/1.1 413"), "{txt}");

        // 各写端点的参数校验
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/abc/toggle?t={tok}"), csrf, r#"{"enabled":true}"#).await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/1/toggle?t={tok}"), csrf, "{bad json").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/cron/1/toggle?t={tok}"), csrf, r#"{"enabled":"yes"}"#).await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/memory/abc?t={tok}"), csrf, r#"{"content":"x"}"#).await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/memory/1?t={tok}"), csrf, r#"{"content":123}"#).await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/memory/1?t={tok}"), csrf, "{bad json").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", &format!("/api/memory/999?t={tok}"), csrf, r#"{"content":"x"}"#).await;
        assert_eq!(c, 404);

        // 多行/中文 content 原样落库
        let (c, _) =
            http_req(addr, "POST", &format!("/api/memory/1?t={tok}"), csrf, r#"{"content":"第一行\n第二行 中文"}"#).await;
        assert_eq!(c, 200);
        let (_, b) = http_req(addr, "GET", &format!("/api/memory?t={tok}"), "", "").await;
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["memories"][0]["content"], "第一行\n第二行 中文");

        // pause 的 body 不是 JSON 也不炸（reason 取默认空串）
        let (c, _) = http_req(addr, "POST", &format!("/api/pause?t={tok}"), csrf, "{oops").await;
        assert_eq!(c, 200);
        assert!(base.join("PAUSED").exists());
        let (c, _) = http_req(addr, "POST", &format!("/api/resume?t={tok}"), csrf, "{}").await;
        assert_eq!(c, 200);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn usage_messages_skills_tools_status_errors_and_sse_http() {
        let base = mk_base("misc");
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO usage(day,session,prompt,completion) VALUES('2026-12-20','qq:c2c:test',100,50)", [])
                .unwrap();
            c.execute("INSERT INTO usage(day,session,prompt,completion) VALUES('2026-12-21','qq:c2c:test',10,5)", [])
                .unwrap();
        }
        // 一个只有目录没有 db/config 的 profile，用来验证 status 的 db_error/config_error
        std::fs::create_dir_all(base.join("profiles").join("empty")).unwrap();

        let addr = start_server(mk_ctx(base.clone(), "tok-m-123456", false, true)).await;
        let tok = "t=tok-m-123456";

        // /api/usage 聚合
        let (c, b) = http_req(addr, "GET", &format!("/api/usage?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["days"].as_array().unwrap().len(), 2);
        assert_eq!(v["days"][0]["day"], "2026-12-20");
        assert_eq!(v["days"][0]["prompt"], 100);
        assert_eq!(v["by_session"][0]["prompt"], 110);
        assert_eq!(v["by_session"][0]["completion"], 55);
        let (_, b) = http_req(addr, "GET", &format!("/api/usage?{tok}&days=1"), "", "").await;
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["days"].as_array().unwrap().len(), 1);

        // messages 分页（倒序取再 reverse）
        let (c, b) = http_req(addr, "GET", &format!("/api/sessions/qq%3Ac2c%3Atest/messages?{tok}&limit=1"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert_eq!(v["messages"][0]["id"], 2);
        assert_eq!(v["messages"][0]["role"], "assistant");
        let (_, b) = http_req(
            addr,
            "GET",
            &format!("/api/sessions/qq%3Ac2c%3Atest/messages?{tok}&limit=1&offset=1"),
            "",
            "",
        )
        .await;
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["messages"][0]["id"], 1);

        // skills / tools（空目录）
        let (c, b) = http_req(addr, "GET", &format!("/api/skills?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert!(v["skills"].is_array());
        let (c, b) = http_req(addr, "GET", &format!("/api/tools?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert!(v["tools"].is_array());

        // logs：非法 unit 400；合法 unit 200（journalctl 缺失也只是文本，不 500）
        let (c, _) = http_req(addr, "GET", &format!("/api/logs?unit=..&{tok}"), "", "").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "GET", &format!("/api/logs?unit=qq&{tok}"), "", "").await;
        assert_eq!(c, 200);

        // 不存在的 db/config：200 + db_error/config_error，不 500
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&profile=empty"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert!(v["db_error"].is_string(), "body={b}");
        assert!(v["config_error"].is_string(), "body={b}");

        // SSE 走真 HTTP：无 token 401
        let txt = raw_req(addr, "GET /api/events HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(txt.starts_with("HTTP/1.1 401"), "{txt}");

        // SSE 带 token：首帧 data 事件包含快照
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET /api/events?{tok} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            match tokio::time::timeout(Duration::from_secs(3), s.read(&mut tmp)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if String::from_utf8_lossy(&buf).contains("data: ") {
                        break;
                    }
                }
                _ => break,
            }
        }
        let txt = String::from_utf8_lossy(&buf).to_string();
        assert!(txt.contains("text/event-stream"), "{txt}");
        let first_data = txt.split("data: ").nth(1).unwrap_or("").lines().next().unwrap_or("");
        let snap: Value = serde_json::from_str(first_data).unwrap();
        assert_eq!(snap["max_message_id"], 2);
        assert_eq!(snap["messages"], 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    // ---------------- 联机只读节点（nodes.toml + ?node= 代理） ----------------

    #[test]
    fn nodes_toml_parsing_and_url() {
        let dir = std::env::temp_dir().join(format!("lyzbot-dash-nodes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tok.txt"), "0123456789abcdef\n").unwrap();
        let text = r#"
[[nodes]]
name = "strix"
url = "http://127.0.0.1:8788/"
token = "abcdef0123456789"

[[nodes]]
name = "spark"
url = "http://127.0.0.1:8789"
token_file = "tok.txt"
"#;
        let cfg = parse_nodes(text, &dir).unwrap();
        let nodes = &cfg.nodes;
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].name, "strix");
        assert_eq!(nodes[0].url, "http://127.0.0.1:8788"); // 去尾 /
        assert_eq!(nodes[0].token, "abcdef0123456789");
        assert_eq!(nodes[1].token, "0123456789abcdef"); // token_file 相对 nodes.toml 目录
        assert!(cfg.cluster_token.is_none());
        // 集群 token（内联 / token_file / 太短）
        let cf = parse_nodes(
            "cluster_token = \"0123456789abcdef\"\n[[nodes]]\nname='a'\nurl='http://x:1'\ntoken='0123456789abcdef'",
            &dir,
        )
        .unwrap();
        assert_eq!(cf.cluster_token.as_deref(), Some("0123456789abcdef"));
        assert!(parse_nodes("cluster_token = \"short\"", &dir).is_err());
        std::fs::write(dir.join("ct.txt"), "clustercluster123456\n").unwrap();
        let c3 = parse_nodes("cluster_token_file = 'ct.txt'", &dir).unwrap();
        assert_eq!(c3.cluster_token.as_deref(), Some("clustercluster123456"));
        assert!(c3.nodes.is_empty());
        // 各种非法配置
        let bad = |t: &str| parse_nodes(t, &dir).is_err();
        assert!(bad("[[nodes]]\nname='local'\nurl='http://x:1'\ntoken='0123456789abcdef'"));
        assert!(bad("[[nodes]]\nname='a b'\nurl='http://x:1'\ntoken='0123456789abcdef'"));
        assert!(bad("[[nodes]]\nname='a'\nurl='https://x:1'\ntoken='0123456789abcdef'"));
        assert!(bad("[[nodes]]\nname='a'\nurl='http://x:1'\ntoken='short'"));
        assert!(bad("[[nodes]]\nname='a'\nurl='http://x:1'\ntoken='0123456789abcdef'\n[[nodes]]\nname='a'\nurl='http://y:1'\ntoken='0123456789abcdef'"));
        assert!(bad("[[nodes]]\nname='a'\nurl='http://x:1'\ntoken_file='nope.txt'"));
        assert!(parse_nodes("", &dir).unwrap().nodes.is_empty());
        // url 解析
        assert_eq!(parse_http_url("http://127.0.0.1:8788").unwrap(), ("127.0.0.1".to_string(), 8788, String::new()));
        assert_eq!(parse_http_url("http://10.0.0.2").unwrap(), ("10.0.0.2".to_string(), 80, String::new()));
        assert_eq!(parse_http_url("http://h:1/pre").unwrap(), ("h".to_string(), 1, "/pre".to_string()));
        assert!(parse_http_url("https://x:1").is_none());
        assert!(parse_http_url("http://:1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nodes_readonly_proxy() {
        // 远端节点：独立 data dir + token；就算远端开了 --allow-write，经中心也只读
        let rbase = mk_base("node-remote");
        {
            let c = rusqlite::Connection::open(rbase.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','远端巡检','local',1,'')", [])
                .unwrap();
            c.execute("INSERT INTO memories(content,ts,store) VALUES('远端记忆',1,'memory')", []).unwrap();
        }
        let raddr = start_server(mk_ctx(rbase.clone(), "tok-remote-123456", true, true)).await;

        let base = mk_base("node-central");
        let mut ctx = mk_ctx(base.clone(), "tok-c-123456", true, true);
        ctx.link_name = "ty".to_string();
        ctx.nodes = vec![Node {
            name: "strix".to_string(),
            url: format!("http://{raddr}"),
            token: "tok-remote-123456".to_string(),
        }];
        let addr = start_server(ctx).await;
        let tok = "t=tok-c-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // /api/nodes：local 在前，远端在后，不泄漏远端 token
        let (c, b) = http_req(addr, "GET", &format!("/api/nodes?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["nodes"][0]["name"], "local");
        assert_eq!(v["nodes"][0]["local"], true);
        assert!(
            v["nodes"][0]["host"].as_str().map(|h| !h.is_empty()).unwrap_or(false),
            "local 应带 host 便于下拉显示: {b}"
        );
        assert_eq!(v["nodes"][0]["alias"], "ty", "local 应带 --link-name 别名: {b}");
        assert_eq!(v["nodes"][1]["name"], "strix");
        assert_eq!(v["nodes"][1]["local"], false);
        assert!(!b.contains("tok-remote"), "不得泄漏远端 token: {b}");

        // 各只读端点经代理打到远端
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 200, "body={b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["model"], "m1");
        assert_eq!(v["messages"], 2);
        assert_eq!(v["cron"], 1);

        let (c, b) = http_req(addr, "GET", &format!("/api/sessions?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["sessions"][0]["session"], "qq:c2c:test");

        let (c, b) = http_req(
            addr,
            "GET",
            &format!("/api/sessions/qq%3Ac2c%3Atest/messages?{tok}&node=strix&limit=1"),
            "",
            "",
        )
        .await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert_eq!(v["messages"][0]["id"], 2);

        let (c, b) = http_req(addr, "GET", &format!("/api/cron?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["cron"][0]["prompt"], "远端巡检");

        let (c, b) = http_req(addr, "GET", &format!("/api/memory?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["memories"][0]["content"], "远端记忆");

        // node=local 等价于本机
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&node=local"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["messages"], 2);

        // 未知节点 404；非白名单端点不代理 400
        let (c, _) = http_req(addr, "GET", &format!("/api/status?{tok}&node=nope"), "", "").await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "GET", &format!("/api/nodes?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "GET", &format!("/?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 400);

        // SSE 不支持远端节点
        let txt = raw_req(addr, &format!("GET /api/events?{tok}&node=strix HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(txt.starts_with("HTTP/1.1 400"), "{txt}");

        // POST 到远端 → 403，且远端未落盘/库未变（即使远端自己开了 --allow-write）
        let (c, b) = http_req(addr, "POST", &format!("/api/pause?{tok}&node=strix"), csrf, "{}").await;
        assert_eq!(c, 403, "body={b}");
        assert!(b.contains("远端"), "body={b}");
        assert!(!rbase.join("PAUSED").exists());
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/cron/1/toggle?{tok}&node=strix"),
            csrf,
            r#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(c, 403);
        let rc = rusqlite::Connection::open(rbase.join("lyzbot.db")).unwrap();
        assert_eq!(rc.query_row::<i64, _, _>("SELECT enabled FROM cron WHERE id=1", [], |r| r.get(0)).unwrap(), 1);
        let (c, _) = http_req(
            addr,
            "POST",
            &format!("/api/memory/1?{tok}&node=strix"),
            csrf,
            r#"{"content":"x"}"#,
        )
        .await;
        assert_eq!(c, 403);
        assert_eq!(
            rc.query_row::<String, _, _>("SELECT content FROM memories WHERE id=1", [], |r| r.get(0)).unwrap(),
            "远端记忆"
        );

        // 远端只读模式（write=false）同样可被代理读
        let rbase2 = mk_base("node-ro");
        let raddr2 = start_server(mk_ctx(rbase2.clone(), "tok-remote2-123456", false, false)).await;
        let base2 = mk_base("node-central2");
        let mut ctx2 = mk_ctx(base2.clone(), "tok-c2-123456", false, false);
        ctx2.nodes = vec![Node {
            name: "ro".to_string(),
            url: format!("http://{raddr2}"),
            token: "tok-remote2-123456".to_string(),
        }];
        let addr2 = start_server(ctx2).await;
        let (c, b) = http_req(addr2, "GET", "/api/status?t=tok-c2-123456&node=ro", "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["messages"], 2);

        // 节点不可达 → 502
        let mut down = mk_ctx(base.clone(), "tok-c-123456", false, false);
        down.nodes = vec![Node {
            name: "dead".to_string(),
            url: "http://127.0.0.1:1".to_string(),
            token: "0123456789abcdef".to_string(),
        }];
        let daddr = start_server(down).await;
        let (c, b) = http_req(daddr, "GET", &format!("/api/status?{tok}&node=dead"), "", "").await;
        assert_eq!(c, 502, "body={b}");

        // 远端 token 错 → 透传 401（中心不乱改状态码）
        let mut wrong = mk_ctx(base.clone(), "tok-c-123456", false, false);
        wrong.nodes = vec![Node {
            name: "strix".to_string(),
            url: format!("http://{raddr}"),
            token: "wrong-token-000000".to_string(),
        }];
        let waddr = start_server(wrong).await;
        let (c, _) = http_req(waddr, "GET", &format!("/api/status?{tok}&node=strix"), "", "").await;
        assert_eq!(c, 401);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
        let _ = std::fs::remove_dir_all(&rbase);
        let _ = std::fs::remove_dir_all(&rbase2);
    }

    // ---------------- P3+: 角色拆分（serve）/ 集群 token / 多跳 / tree 聚合 ----------------

    #[tokio::test]
    async fn cluster_token_is_readonly() {
        let base = mk_base("cluster");
        {
            let c = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
            c.execute("INSERT INTO cron(cron,prompt,target,enabled,script) VALUES('0 9 * * *','hi','local',1,'')", []).unwrap();
        }
        // write=true：本机 token 能写，集群 token 只能读
        let mut ctx = mk_ctx(base.clone(), "tok-own-123456", true, false);
        ctx.cluster_token = Some("cluster-secret-123456".to_string());
        let addr = start_server(ctx).await;
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // 读：集群 token / 本机 token / 错的
        let (c, b) = http_req(addr, "GET", "/api/status", "Authorization: Bearer cluster-secret-123456\r\n", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["messages"], 2);
        let (c, _) = http_req(addr, "GET", "/api/status", "Authorization: Bearer tok-own-123456\r\n", "").await;
        assert_eq!(c, 200);
        let (c, _) = http_req(addr, "GET", "/api/status", "Authorization: Bearer wrong-000000000000\r\n", "").await;
        assert_eq!(c, 401);

        // 写（集群 token + CSRF + write=true）→ 403 且不落盘
        let (c, b) = http_req(addr, "POST", "/api/pause", &format!("Authorization: Bearer cluster-secret-123456\r\n{csrf}"), "{}").await;
        assert_eq!(c, 403, "body={b}");
        assert!(b.contains("集群"), "body={b}");
        assert!(!base.join("PAUSED").exists());
        let (c, _) = http_req(
            addr,
            "POST",
            "/api/cron/1/toggle",
            &format!("Authorization: Bearer cluster-secret-123456\r\n{csrf}"),
            r#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(c, 403);
        let rc = rusqlite::Connection::open(base.join("lyzbot.db")).unwrap();
        assert_eq!(rc.query_row::<i64, _, _>("SELECT enabled FROM cron WHERE id=1", [], |r| r.get(0)).unwrap(), 1);

        // 本机 token 照常能写
        let (c, _) = http_req(addr, "POST", "/api/pause", &format!("Authorization: Bearer tok-own-123456\r\n{csrf}"), "{}").await;
        assert_eq!(c, 200);
        assert!(base.join("PAUSED").exists());

        // 集群 token 走 Cookie 也能读（浏览器场景）
        let (c, _) = http_req(addr, "GET", "/api/status", "Cookie: lyzbot_dash=cluster-secret-123456\r\n", "").await;
        assert_eq!(c, 200);

        // 集群 token 同样受 --all 门禁：未开 --all 时读别的 profile 仍 403
        let (c, _) = http_req(addr, "GET", "/api/status?profile=work", "Authorization: Bearer cluster-secret-123456\r\n", "").await;
        assert_eq!(c, 403);

        // POST /api/nodes 不是写端点 → 404（本机 token + CSRF）
        let (c, _) = http_req(addr, "POST", "/api/nodes", &format!("Authorization: Bearer tok-own-123456\r\n{csrf}"), "{}").await;
        assert_eq!(c, 404);

        // 没配 cluster_token 时，随便一个别串不能被当集群 token 放行
        let base2 = mk_base("cluster2");
        let addr2 = start_server(mk_ctx(base2.clone(), "tok-own2-123456", false, false)).await;
        let (c, _) = http_req(addr2, "GET", "/api/status", "Authorization: Bearer cluster-secret-123456\r\n", "").await;
        assert_eq!(c, 401);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// 三节点链：A(origin) → b(middle) → c(leaf)；多跳 node=b 与 node=b:c 的语义 + tree 聚合
    #[tokio::test]
    async fn multi_hop_chain_and_tree_aggregation() {
        const CL: &str = "cluster-secret-123456";
        // C: 叶子，model=m3
        let cbase = mk_base("hop-c");
        std::fs::write(cbase.join("config.toml"), "[model]\nmodel='m3'\napi_base='https://z/v1'\n\n[qq]\napp_id='a'\n").unwrap();
        let caddr = start_server(mk_ctx_nodes(cbase.clone(), "tok-c-123456", Some(CL), vec![])).await;
        // B: 中间，model=m2，认识 c
        let bbase = mk_base("hop-b");
        std::fs::write(bbase.join("config.toml"), "[model]\nmodel='m2'\napi_base='https://y/v1'\n\n[qq]\napp_id='b'\n").unwrap();
        let baddr = start_server(mk_ctx_nodes(
            bbase.clone(),
            "tok-b-123456",
            Some(CL),
            vec![Node { name: "c".into(), url: format!("http://{caddr}"), token: "tok-c-123456".into() }],
        ))
        .await;
        // A: 原点，认识 b
        let abase = mk_base("hop-a");
        let addr = start_server(mk_ctx_nodes(
            abase.clone(),
            "tok-a-123456",
            Some(CL),
            vec![Node { name: "b".into(), url: format!("http://{baddr}"), token: "tok-b-123456".into() }],
        ))
        .await;
        let tok = "t=tok-a-123456";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";

        // 1 跳：b
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b"), "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["model"], "m2");

        // 2 跳：b:c → 拿到 C 的 m3
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b:c"), "", "").await;
        assert_eq!(c, 200, "body={b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["model"], "m3");
        assert_eq!(v["messages"], 2);

        // 多跳下参数也透传（messages 用 limit/offset；cron 在 C 上）
        let (c, b) = http_req(addr, "GET", &format!("/api/sessions/qq%3Ac2c%3Atest/messages?{tok}&node=b:c&limit=1"), "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["messages"].as_array().unwrap().len(), 1);

        // 非法链：重复名（环）/ 太多跳 / 非法名 / 未知后继
        let (c, _) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b:b"), "", "").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b:c:d:e"), "", "").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b:..%2Fx"), "", "").await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "GET", &format!("/api/status?{tok}&node=b:zzz"), "", "").await;
        assert_eq!(c, 404); // B 说未知节点

        // 多跳 POST 仍 403
        let (c, _) = http_req(addr, "POST", &format!("/api/pause?{tok}&node=b:c"), csrf, "{}").await;
        assert_eq!(c, 403);
        assert!(!cbase.join("PAUSED").exists());

        // /api/nodes：不带 tree 只列直连；tree=1 递归展开（需要 cluster_token）
        let (c, b) = http_req(addr, "GET", &format!("/api/nodes?{tok}"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["nodes"].as_array().unwrap().len(), 2); // local + b
        assert_eq!(v["cluster"], true);

        let (c, b) = http_req(addr, "GET", &format!("/api/nodes?{tok}&tree=1"), "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        let arr = v["nodes"].as_array().unwrap();
        assert_eq!(arr.len(), 3, "body={b}");
        assert_eq!(arr[0]["local"], true);
        assert_eq!(arr[1]["name"], "b");
        assert_eq!(arr[1]["chain"], "b");
        assert_eq!(arr[2]["name"], "c");
        assert_eq!(arr[2]["chain"], "b:c");
        assert_eq!(arr[2]["local"], false);

        // 树展开依赖集群 token：没有 cluster_token 的节点 tree=1 只有直连
        let abase2 = mk_base("hop-a2");
        let addr2 = start_server(mk_ctx_nodes(
            abase2.clone(),
            "tok-a2-123456",
            None,
            vec![Node { name: "b".into(), url: format!("http://{baddr}"), token: "tok-b-123456".into() }],
        ))
        .await;
        let (c, b) = http_req(addr2, "GET", "/api/nodes?t=tok-a2-123456&tree=1", "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["nodes"].as_array().unwrap().len(), 2, "body={b}");
        assert_eq!(v["cluster"], false);

        // 被查看节点的集群 token 若不一致，展开拿不到（B 拒绝 A 的 cluster token → 401 → 跳过）
        let abase3 = mk_base("hop-a3");
        let addr3 = start_server(mk_ctx_nodes(
            abase3.clone(),
            "tok-a3-123456",
            Some("different-secret-000"),
            vec![Node { name: "b".into(), url: format!("http://{baddr}"), token: "tok-b-123456".into() }],
        ))
        .await;
        let (c, b) = http_req(addr3, "GET", "/api/nodes?t=tok-a3-123456&tree=1", "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["nodes"].as_array().unwrap().len(), 2, "body={b}");

        // 邻居不可达（连接被拒）时 tree 仍返回直连列表、只是跳过展开，不报错也不拖太久
        let abase4 = mk_base("hop-a4");
        let addr4 = start_server(mk_ctx_nodes(
            abase4.clone(),
            "tok-a4-123456",
            Some(CL),
            vec![
                Node { name: "b".into(), url: format!("http://{baddr}"), token: "tok-b-123456".into() },
                Node { name: "dead".into(), url: "http://127.0.0.1:1".into(), token: "0123456789abcdef".into() },
            ],
        ))
        .await;
        let t0 = std::time::Instant::now();
        let (c, b) = http_req(addr4, "GET", "/api/nodes?t=tok-a4-123456&tree=1", "", "").await;
        assert_eq!(c, 200, "body={b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let names: Vec<&str> = v["nodes"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"local") && names.contains(&"b") && names.contains(&"dead") && names.contains(&"c"), "body={b}");
        assert!(t0.elapsed().as_secs() < 8, "unreachable peer 不应拖垮 tree 请求: {:?}", t0.elapsed());

        for d in [&abase, &abase2, &abase3, &abase4, &bbase, &cbase] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn serve_role_has_no_ui() {
        let base = mk_base("serve");
        let mut ctx = mk_ctx(base.clone(), "tok-serve-123456", false, false);
        ctx.ui = false;
        let addr = start_server(ctx).await;
        let tok = "t=tok-serve-123456";
        // UI 资源 404
        for p in ["/", "/index.html", "/app.js", "/app.css"] {
            let (c, _) = http_req(addr, "GET", &format!("{p}?{tok}"), "", "").await;
            assert_eq!(c, 404, "{p}");
        }
        // API 正常
        let (c, b) = http_req(addr, "GET", &format!("/api/status?{tok}"), "", "").await;
        assert_eq!(c, 200);
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["messages"], 2);
        let (c, _) = http_req(addr, "GET", &format!("/api/nodes?{tok}"), "", "").await;
        assert_eq!(c, 200);
        // 默认（ui=true）时 UI 资源 200
        let base2 = mk_base("serve-ui");
        let addr2 = start_server(mk_ctx(base2.clone(), "tok-serve2-123456", false, false)).await;
        let (c, _) = http_req(addr2, "GET", "/?t=tok-serve2-123456", "", "").await;
        assert_eq!(c, 302, "页面 ?t= 应 302 去 token");
        let (c2, b2) = http_req(addr2, "GET", "/", "Cookie: lyzbot_dash=tok-serve2-123456\r\n", "").await;
        assert_eq!(c2, 200);
        assert!(b2.contains("lyzbot"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// /api/tools：带 enabled/available/source；/api/tools/toggle 停用/启用（写 tools/.disabled，discover 过滤）
    #[tokio::test]
    async fn api_tools_status_and_toggle() {
        let base = mk_base("tools-toggle");
        let ctx = mk_ctx(base.clone(), "tok-tools-123456", true, false);
        let addr = start_server(ctx).await;
        let auth = "Authorization: Bearer tok-tools-123456\r\n";
        let (c, b) = http_req(addr, "GET", "/api/tools", auth, "").await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let tools = v["tools"].as_array().unwrap();
        let t = tools.iter().find(|t| t["name"] == "read_file").expect("read_file 应在");
        assert_eq!(t["enabled"], true);
        assert_eq!(t["source"], "native");
        assert_eq!(t["available"], true);
        assert!(v["disabled_file"].as_str().unwrap().ends_with(".disabled"));
        // 停用（POST 需 CSRF 头）
        let csrf = "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-tools-123456\r\n";
        let (c, b) = http_req(addr, "POST", "/api/tools/toggle", csrf, r#"{"name":"read_file","enabled":false}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(std::fs::read_to_string(base.join("tools").join(".disabled")).unwrap().contains("read_file"));
        let (_, b) = http_req(addr, "GET", "/api/tools", auth, "").await;
        let v: Value = serde_json::from_str(&b).unwrap();
        let t = v["tools"].as_array().unwrap().iter().find(|t| t["name"] == "read_file").unwrap().clone();
        assert_eq!(t["enabled"], false, "{v}");
        assert_eq!(t["reason"], "已停用");
        // 启用恢复
        let (c, b) = http_req(addr, "POST", "/api/tools/toggle", csrf, r#"{"name":"read_file","enabled":true}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(!std::fs::read_to_string(base.join("tools").join(".disabled")).unwrap().contains("read_file"));
        // 非法名 400、不存在的 404、启用不在名单的 404
        let (c, _) = http_req(addr, "POST", "/api/tools/toggle", csrf, r#"{"name":"../x","enabled":false}"#).await;
        assert_eq!(c, 400);
        let (c, _) = http_req(addr, "POST", "/api/tools/toggle", csrf, r#"{"name":"nosuchtool","enabled":false}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", "/api/tools/toggle", csrf, r#"{"name":"read_file","enabled":true}"#).await;
        assert_eq!(c, 404);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 节点代理超时：/api/env 放宽到 30s（Windows 冷采集 ~6s），其余端点维持 5s
    #[test]
    fn proxy_timeout_per_endpoint() {
        assert_eq!(proxy_timeout_secs("/api/env"), 30);
        assert_eq!(proxy_timeout_secs("/api/env?refresh=1"), 30);
        assert_eq!(proxy_timeout_secs("/api/tools"), 5);
        assert_eq!(proxy_timeout_secs("/api/sessions"), 5);
    }

    /// verify_step 的防重放 LAST_STEP 是进程级全局状态：用到 TOTP 成功校验的测试用这把锁串行
    static TOTP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 虚拟 MFA（TOTP）：开新远程对话要 6 位验证码；错码/缺码 403、重放拒、连错 5 次 429、成功后放行
    #[tokio::test]
    async fn node_chat_requires_totp_mfa() {
        let _g = TOTP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::totp::reset_replay_state();
        let base = mk_base("chat-mfa");
        let secret = crate::totp::init_secret(&base).unwrap();
        let ctx = mk_ctx(base.clone(), "tok-mfa-123456", true, false);
        let links = ctx.links.clone();
        let addr = start_server(ctx).await;
        let csrf = "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-mfa-123456\r\n";
        let (conn, mut rx) = crate::link::test_conn("cccccccc33333333", "mfanode", "9.9.9.9:2", "pc-m");
        links.insert(conn);
        // GET /api/node/chat/mfa → required: true
        let (c, b) = http_req(addr, "GET", "/api/node/chat/mfa?t=tok-mfa-123456", "", "").await;
        assert_eq!(c, 200, "{b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["required"], true);
        // 缺验证码 → 403，不发 chat 帧
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"mfanode"}"#).await;
        assert_eq!(c, 403, "{b}");
        assert!(b.contains("MFA"), "{b}");
        assert!(rx.try_recv().is_err(), "MFA 未过不应发 chat 帧");
        // 本机会话不受 MFA 约束：有 secret 也能直接开（不用验证码）
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"local"}"#).await;
        assert_eq!(c, 200, "本机 open 不应要 MFA: {b}");
        // 错码 → 403
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"mfanode","totp":"000000"}"#).await;
        assert_eq!(c, 403, "{b}");
        crate::totp::mfa_ok();
        // 正确码 → 200 且发 open 帧
        let raw = crate::totp::base32_decode(&secret).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let code = crate::totp::hotp(&raw, now / crate::totp::TOTP_STEP_SECS, 6);
        let (c, b) =
            http_req(addr, "POST", "/api/node/chat/open", csrf, &format!(r#"{{"node":"mfanode","totp":"{code}"}}"#)).await;
        assert_eq!(c, 200, "{b}");
        let frame: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(frame["op"], "open");
        // 同一个验证码再用 → 403（防重放）
        let (c, b) =
            http_req(addr, "POST", "/api/node/chat/open", csrf, &format!(r#"{{"node":"mfanode","totp":"{code}"}}"#)).await;
        assert_eq!(c, 403, "重放应拒: {b}");
        // 连错 5 次 → 429（MFA 枚举限速）
        for _ in 0..5 {
            let _ = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"mfanode","totp":"000000"}"#).await;
        }
        let (c, b) =
            http_req(addr, "POST", "/api/node/chat/open", csrf, &format!(r#"{{"node":"mfanode","totp":"{code}"}}"#)).await;
        assert_eq!(c, 429, "{b}");
        crate::totp::mfa_ok();
        crate::totp::reset_replay_state();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 进入 dashboard 的登录二次验证（虚拟 MFA）：有 TOTP 密钥默认开启——
    /// /?t= → 302 /mfa + 5 分钟 pending cookie（不发正式 cookie）；裸 token cookie 401；
    /// POST /api/login/mfa 缺 CSRF/错码/无 pending 拒，正确码 → 200 + 会话 cookie（token.mfa）+ 清 pending；
    /// 会话 cookie 可进页面和 /api/*；/api/status?t= 不再种 cookie（防绕过）；同码重放拒
    #[tokio::test]
    async fn dashboard_login_requires_totp_mfa() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _g = TOTP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::totp::reset_replay_state();
        let base = mk_base("login-mfa");
        let secret = crate::totp::init_secret(&base).unwrap();
        let tok = "tok-lmfa-123456";
        let ctx = mk_ctx(base.clone(), tok, true, false);
        let addr = start_server(ctx).await;
        async fn raw(addr: std::net::SocketAddr, req: &str) -> String {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), s.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    _ => break,
                }
            }
            String::from_utf8_lossy(&buf).to_string()
        }
        let pending_val = format!("{tok}.pending");
        let pending = format!("Cookie: lyzbot_dash_pending={pending_val}\r\n");
        let session = format!("Cookie: lyzbot_dash={tok}.mfa\r\n");
        // 1) /?t= → 302 /mfa + pending cookie，不发正式会话 cookie
        let r = raw(addr, &format!("GET /?t={tok} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        assert!(r.contains("Location: /mfa\r\n"), "{r}");
        assert!(
            r.contains(&format!("lyzbot_dash_pending={pending_val}; HttpOnly; SameSite=Strict; Path=/; Max-Age=300")),
            "{r}"
        );
        assert!(!r.contains(&format!("lyzbot_dash={tok}.mfa")), "验证前不应发会话 cookie: {r}");
        // 2) pending cookie 能看 /mfa 页面；裸 token cookie 进不了页面/接口
        let r = raw(addr, &format!("GET /mfa HTTP/1.1\r\nHost: x\r\n{pending}Connection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("mfa.js"), "{r}");
        let (c, b) = http_req(addr, "GET", "/app.css", &pending, "").await;
        assert_eq!(c, 200, "pending cookie 应能取 /app.css: {b}");
        let (c, _) = http_req(addr, "GET", "/", &format!("Cookie: lyzbot_dash={tok}\r\n"), "").await;
        assert_eq!(c, 401, "裸 token cookie 不应直接放行");
        let (c, _) = http_req(addr, "GET", "/api/status", &format!("Cookie: lyzbot_dash={tok}\r\n"), "").await;
        assert_eq!(c, 401, "裸 token cookie 不应能调 API");
        // 3) 没有 pending cookie → 401；缺 CSRF → 403
        let api = "/api/login/mfa";
        let post = |hdr: String, body: String| {
            format!(
                "POST {api} HTTP/1.1\r\nHost: x\r\n{hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let j = "Content-Type: application/json\r\n";
        let csrf = "X-Requested-With: lyzbot-dashboard\r\n";
        let r = raw(addr, &post(format!("{j}{csrf}"), r#"{"code":"123456"}"#.to_string())).await;
        assert!(r.starts_with("HTTP/1.1 401"), "无 pending cookie 应 401: {r}");
        let r = raw(addr, &post(format!("{pending}{j}"), r#"{"code":"123456"}"#.to_string())).await;
        assert!(r.starts_with("HTTP/1.1 403"), "缺 CSRF 应 403: {r}");
        // 4) 错码 → 403
        let r = raw(addr, &post(format!("{pending}{j}{csrf}"), r#"{"code":"000000"}"#.to_string())).await;
        assert!(r.starts_with("HTTP/1.1 403"), "错码应 403: {r}");
        crate::totp::mfa_ok();
        // 5) 正确码 → 200 + 会话 cookie（token.mfa）+ 清 pending
        let rawsec = crate::totp::base32_decode(&secret).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let code = crate::totp::hotp(&rawsec, now / 30, 6);
        let body = format!(r#"{{"code":"{code}"}}"#);
        let r = raw(addr, &post(format!("{pending}{j}{csrf}"), body.clone())).await;
        assert!(r.starts_with("HTTP/1.1 200"), "正确码应 200: {r}");
        assert!(r.contains(&format!("lyzbot_dash={tok}.mfa; HttpOnly; SameSite=Strict")), "{r}");
        assert!(r.contains("lyzbot_dash_pending=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"), "{r}");
        // 6) 会话 cookie 放行页面和 API
        let (c, b) = http_req(addr, "GET", "/", &session, "").await;
        assert_eq!(c, 200, "{b}");
        assert!(b.contains("lyzbot"), "{b}");
        let (c, _) = http_req(addr, "GET", "/api/status", &session, "").await;
        assert_eq!(c, 200);
        // 7) /api/status?t= 仍可用（脚本）但不种 cookie（防绕过 MFA 拿会话）
        let r = raw(addr, &format!("GET /api/status?t={tok} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(!r.to_lowercase().contains("set-cookie"), "?t= 不应种 cookie: {r}");
        // 8) 同码重放（再来一次 pending）拒
        let r = raw(addr, &post(format!("{pending}{j}{csrf}"), body)).await;
        assert!(r.starts_with("HTTP/1.1 403"), "同码重放应拒: {r}");
        crate::totp::mfa_ok();
        crate::totp::reset_replay_state();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// MFA 密钥防篡改（fail-closed）：armed 标记记指纹——
    /// 删掉 secret 文件 MFA 不会静默关闭（仍 302 /mfa，验码 403 密钥缺失 + 审计）；
    /// 换成别的 secret → 403 指纹不一致 + 审计 mfa_secret_mismatch；恢复原密钥后正常 200
    #[tokio::test]
    async fn mfa_secret_tamper_fail_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _g = TOTP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::totp::reset_replay_state();
        let base = mk_base("mfa-tamper");
        let secret = crate::totp::init_secret(&base).unwrap();
        assert_eq!(
            crate::totp::armed_fingerprint(&base).as_deref(),
            Some(crate::totp::secret_fingerprint(&secret).as_str()),
            "init 应写 armed 指纹"
        );
        let tok = "tok-tamper-123456";
        let ctx = mk_ctx(base.clone(), tok, true, false);
        let addr = start_server(ctx).await;
        async fn raw(addr: std::net::SocketAddr, req: &str) -> String {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), s.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    _ => break,
                }
            }
            String::from_utf8_lossy(&buf).to_string()
        }
        let pending = format!("Cookie: lyzbot_dash_pending={tok}.pending\r\n");
        let post = |body: String| {
            format!(
                "POST /api/login/mfa HTTP/1.1\r\nHost: x\r\n{pending}Content-Type: application/json\r\nX-Requested-With: lyzbot-dashboard\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let rawsec = crate::totp::base32_decode(&secret).unwrap();
        // 1) 删掉 secret 文件 → MFA 仍生效：/?t= 仍 302 /mfa（不是静默放行 302 /）
        std::fs::remove_file(crate::totp::secret_path(&base)).unwrap();
        let r = raw(addr, &format!("GET /?t={tok} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        assert!(r.contains("Location: /mfa\r\n"), "删密钥不应静默关闭登录 MFA: {r}");
        // 用原密钥算的码 → 403 密钥缺失（fail-closed，不会 200）
        let code = crate::totp::hotp(&rawsec, now / 30, 6);
        let r = raw(addr, &post(format!(r#"{{"code":"{code}"}}"#))).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        assert!(r.contains("缺失"), "{r}");
        // 2) 换成另一个合法 base32 密钥（模拟被重置）→ 403 指纹不一致
        let other = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
        std::fs::write(crate::totp::secret_path(&base), other).unwrap();
        let oraw = crate::totp::base32_decode(other).unwrap();
        let code2 = crate::totp::hotp(&oraw, now / 30, 6);
        let r = raw(addr, &post(format!(r#"{{"code":"{code2}"}}"#))).await;
        assert!(r.starts_with("HTTP/1.1 403"), "换密钥应拒: {r}");
        assert!(r.contains("指纹不一致"), "{r}");
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("mfa_secret_missing"), "{audit}");
        assert!(audit.contains("mfa_secret_mismatch"), "{audit}");
        // 3) 恢复原密钥 → 正常 200 + 会话 cookie
        std::fs::write(crate::totp::secret_path(&base), &secret).unwrap();
        let now2 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let code3 = crate::totp::hotp(&rawsec, now2 / 30, 6);
        let r = raw(addr, &post(format!(r#"{{"code":"{code3}"}}"#))).await;
        assert!(r.starts_with("HTTP/1.1 200"), "恢复原密钥后应能过: {r}");
        assert!(r.contains(&format!("lyzbot_dash={tok}.mfa")), "{r}");
        crate::totp::mfa_ok();
        crate::totp::reset_replay_state();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 老部署懒 armed：只有 secret 文件、没有 armed 标记时，首次校验自动写 armed（审计 mfa_armed）
    #[test]
    fn mfa_lazy_arm_on_first_check() {
        let base = mk_base("mfa-lazy");
        std::fs::write(crate::totp::secret_path(&base), "JBSWY3DPEHPK3PXP").unwrap();
        assert!(crate::totp::armed_fingerprint(&base).is_none());
        assert!(login_mfa_required(&base), "有 secret 应默认要登录 MFA");
        assert!(load_mfa_secret(&base, "/test", "local").is_ok());
        assert!(crate::totp::armed_fingerprint(&base).is_some(), "首次校验应自动 armed");
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("mfa_armed"), "{audit}");
        // 首次校验顺手把明文 secret 迁成加密存储
        let on_disk = std::fs::read_to_string(crate::totp::secret_path(&base)).unwrap();
        assert!(on_disk.starts_with(crate::totp::ENC_PREFIX), "首次校验应自动加密迁移: {on_disk}");
        // 已 armed 但仍是明文（上一版升级上来的）：同样自动迁移
        let base2 = mk_base("mfa-lazy2");
        let plain2 = "JBSWY3DPEHPK3PXP";
        std::fs::write(crate::totp::secret_path(&base2), plain2).unwrap();
        crate::totp::arm_secret(&base2, plain2).unwrap();
        assert!(load_mfa_secret(&base2, "/test", "local").is_ok());
        let on_disk2 = std::fs::read_to_string(crate::totp::secret_path(&base2)).unwrap();
        assert!(on_disk2.starts_with(crate::totp::ENC_PREFIX), "armed+明文 升级路径也应自动加密: {on_disk2}");
        assert_eq!(crate::totp::load_secret(&base2).as_deref(), Some(plain2));
        let _ = std::fs::remove_dir_all(&base2);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 写操作虚拟 MFA（<dir>/dashboard_write_mfa 存在即开）：缺/错 X-TOTP → 403 不执行写；
    /// 正确码放行；同码重放拒；失败记审计（带 IP）
    #[tokio::test]
    async fn write_ops_require_totp_mfa() {
        let _g = TOTP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::totp::reset_replay_state();
        let base = mk_base("write-mfa");
        let secret = crate::totp::init_secret(&base).unwrap();
        std::fs::write(base.join("dashboard_write_mfa"), "on").unwrap();
        let ctx = mk_ctx(base.clone(), "tok-wm-123456", true, false);
        let addr = start_server(ctx).await;
        let csrf = "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-wm-123456\r\nX-Forwarded-For: 198.51.100.66\r\n";
        // 缺 X-TOTP → 403（提示加头），不执行写
        let (c, b) = http_req(addr, "POST", "/api/pause", csrf, r#"{"reason":"t"}"#).await;
        assert_eq!(c, 403, "{b}");
        assert!(b.contains("X-TOTP"), "{b}");
        assert!(!base.join("PAUSED").exists(), "MFA 未过不应写入");
        // 错码 → 403
        let (c, _) = http_req(addr, "POST", "/api/pause", &format!("{csrf}X-TOTP: 000000\r\n"), r#"{"reason":"t"}"#).await;
        assert_eq!(c, 403);
        crate::totp::mfa_ok();
        // 正确码 → 200 且写入 PAUSED
        let raw = crate::totp::base32_decode(&secret).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let code = crate::totp::hotp(&raw, now / crate::totp::TOTP_STEP_SECS, 6);
        let (c, b) =
            http_req(addr, "POST", "/api/pause", &format!("{csrf}X-TOTP: {code}\r\n"), r#"{"reason":"t"}"#).await;
        assert_eq!(c, 200, "{b}");
        assert!(base.join("PAUSED").exists());
        // 同一个码再用（另一写端点）→ 403（防重放）
        let (c, b) = http_req(addr, "POST", "/api/resume", &format!("{csrf}X-TOTP: {code}\r\n"), "{}").await;
        assert_eq!(c, 403, "{b}");
        assert!(base.join("PAUSED").exists(), "重放不应生效");
        // 审计：mfa_fail 带 IP
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("\"mfa_fail\""), "{audit}");
        assert!(audit.contains("198.51.100.66"), "{audit}");
        crate::totp::mfa_ok();
        crate::totp::reset_replay_state();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 节点对话发送限速与单条上限：>32KB → 413；10s 内第 11 条 → 429
    #[tokio::test]
    async fn node_chat_send_size_and_rate_limit() {
        let base = mk_base("chat-send-limit");
        let ctx = mk_ctx(base.clone(), "tok-cs-123456", true, false);
        let links = ctx.links.clone();
        let addr = start_server(ctx).await;
        let csrf = "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-cs-123456\r\n";
        let (conn, _rx) = crate::link::test_conn("dddddddd44444444", "limnode", "9.9.9.9:3", "pc-l");
        links.insert(conn);
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"limnode"}"#).await;
        assert_eq!(c, 200, "{b}");
        let cid = serde_json::from_str::<Value>(&b).unwrap()["cid"].as_str().unwrap().to_string();
        // 单条过大 → 413（body 仍 < MAX_BODY 64KB）
        let big = "a".repeat(CHAT_SEND_MAX_BYTES + 1);
        let (c, b) = http_req(addr, "POST", "/api/node/chat/send", csrf, &format!(r#"{{"cid":"{cid}","text":"{big}"}}"#)).await;
        assert_eq!(c, 413, "{b}");
        // 连续 10 条放行，第 11 条 429
        for i in 0..CHAT_SEND_MAX_PER_WINDOW {
            let (c, b) =
                http_req(addr, "POST", "/api/node/chat/send", csrf, &format!(r#"{{"cid":"{cid}","text":"m{i}"}}"#)).await;
            assert_eq!(c, 200, "第 {} 条应放行: {b}", i + 1);
        }
        let (c, b) =
            http_req(addr, "POST", "/api/node/chat/send", csrf, &format!(r#"{{"cid":"{cid}","text":"over"}}"#)).await;
        assert_eq!(c, 429, "{b}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 本机对话：POST /api/node/chat/open {"node":"local"} → 200 + cid（无需组网链路）；
    /// SSE 收到 opened 事件（session=web:<cid>）；close 200
    #[tokio::test]
    async fn node_chat_local_open_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let base = mk_base("chat-local");
        let ctx = mk_ctx(base.clone(), "tok-lc-123456", true, false);
        let addr = start_server(ctx).await;
        let csrf = "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-lc-123456\r\n";
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"local"}"#).await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let cid = v["cid"].as_str().unwrap().to_string();
        assert_eq!(v["node_id"], "local");
        // SSE 取事件
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/node/chat/stream?cid={cid} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok-lc-123456\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            match tokio::time::timeout_at(deadline, s.read(&mut tmp)).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if String::from_utf8_lossy(&buf).contains("\"ev\":\"opened\"") {
                        break;
                    }
                }
                _ => break,
            }
        }
        let txt = String::from_utf8_lossy(&buf).to_string();
        assert!(txt.starts_with("HTTP/1.1 200"), "{txt}");
        assert!(txt.contains("\"ev\":\"opened\""), "{txt}");
        assert!(txt.contains(&format!("web:{cid}")), "{txt}");
        let (c, b) = http_req(addr, "POST", "/api/node/chat/close", csrf, &format!(r#"{{"cid":"{cid}"}}"#)).await;
        assert_eq!(c, 200, "{b}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// token 轮换：每次生成新 32 位 hex，0600 写文件，load_or_create_token 读到新值
    #[test]
    fn rotate_token_replaces_file() {
        let base = mk_base("rotate-tok");
        let t1 = rotate_token(&base).unwrap();
        assert_eq!(t1.len(), 32);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
        let t2 = rotate_token(&base).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(std::fs::read_to_string(base.join("dashboard_token")).unwrap().trim(), t2);
        assert_eq!(load_or_create_token(&base).unwrap(), t2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(base.join("dashboard_token")).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 安全头：CSP 带 frame-ancestors 'none' + X-Frame-Options: DENY；页面 ?t= 302 带 Location/Set-Cookie
    #[tokio::test]
    async fn dashboard_security_headers_and_login_redirect() {
        let base = mk_base("sec-headers");
        let ctx = mk_ctx(base.clone(), "tok-sec-123456", false, false);
        let addr = start_server(ctx).await;
        // 原始 HTTP 读取（http_req 只回 body，看不到头）
        async fn raw(addr: std::net::SocketAddr, req: &str) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match tokio::time::timeout(Duration::from_secs(3), s.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    _ => break,
                }
            }
            String::from_utf8_lossy(&buf).to_string()
        }
        let r = raw(addr, "GET /api/status?t=tok-sec-123456 HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("X-Frame-Options: DENY"), "{r}");
        assert!(r.contains("frame-ancestors 'none'"), "{r}");
        assert!(r.contains("Referrer-Policy: no-referrer"), "{r}");
        // 页面 ?t= → 302 + Location: / + Set-Cookie，body 不吐页面
        let r = raw(addr, "GET /?t=tok-sec-123456 HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        assert!(r.contains("Location: /\r\n"), "{r}");
        assert!(r.contains("Set-Cookie: lyzbot_dash=tok-sec-123456; HttpOnly; SameSite=Strict"), "{r}");
        assert!(!r.contains("; Secure"), "非 https 不应带 Secure: {r}");
        assert!(!r.contains("<!doctype html>"), "302 不应带页面正文: {r}");
        // 反代 https（X-Forwarded-Proto: https）→ cookie 带 Secure
        let r = raw(addr, "GET /?t=tok-sec-123456 HTTP/1.1\r\nHost: x\r\nX-Forwarded-Proto: https\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        assert!(r.contains("Max-Age=2592000; Secure"), "{r}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 登录失败限速：X-Forwarded-For 标识的 IP 连续 5 次 401 → 第 6 次 429（带 Retry-After）；
    /// 换一个 IP 不受影响；正确 token 清计数。本机回环无 XFF 不限速。
    #[tokio::test]
    async fn dashboard_login_rate_limit() {
        let base = mk_base("login-limit");
        let ctx = mk_ctx(base.clone(), "tok-lim-123456", false, false);
        let addr = start_server(ctx).await;
        let xff = "X-Forwarded-For: 203.0.113.7\r\n";
        for i in 0..5 {
            let (c, _) = http_req(addr, "GET", "/api/status?t=wrong", xff, "").await;
            assert_eq!(c, 401, "第 {} 次错 token 应 401", i + 1);
        }
        // 第 6 次：封禁生效 → 429（即使 token 对了也先被限速挡）
        let (c, b) = http_req(addr, "GET", "/api/status?t=wrong", xff, "").await;
        assert_eq!(c, 429, "{b}");
        let (c2, _) = http_req(addr, "GET", "/api/status?t=tok-lim-123456", xff, "").await;
        assert_eq!(c2, 429, "封禁期间正确 token 也 429");
        // 换个 IP 不受影响；本机回环（不带 XFF）也不受影响
        let (c3, _) =
            http_req(addr, "GET", "/api/status?t=tok-lim-123456", "X-Forwarded-For: 198.51.100.9\r\n", "").await;
        assert_eq!(c3, 200);
        let (c4, _) = http_req(addr, "GET", "/api/status?t=tok-lim-123456", "", "").await;
        assert_eq!(c4, 200, "回环无 XFF 不限速");
        // 重置计数器（测试用独立 IP，避免污染其他测试：用限速表直接清掉 203.0.113.7）
        login_fails().lock().unwrap().remove(&"203.0.113.7".parse().unwrap());
        // 未超阈值前成功一次 → 计数清零
        for _ in 0..4 {
            let (c, _) = http_req(addr, "GET", "/api/status?t=wrong", "X-Forwarded-For: 203.0.113.8\r\n", "").await;
            assert_eq!(c, 401);
        }
        let (c, _) =
            http_req(addr, "GET", "/api/status?t=tok-lim-123456", "X-Forwarded-For: 203.0.113.8\r\n", "").await;
        assert_eq!(c, 200);
        for _ in 0..5 {
            let (c, _) = http_req(addr, "GET", "/api/status?t=wrong", "X-Forwarded-For: 203.0.113.8\r\n", "").await;
            assert_eq!(c, 401, "成功后计数清零，5 次内不应封");
        }
        let (c, _) = http_req(addr, "GET", "/api/status?t=wrong", "X-Forwarded-For: 203.0.113.8\r\n", "").await;
        assert_eq!(c, 429);
        login_fails().lock().unwrap().remove(&"203.0.113.8".parse().unwrap());
        // 审计：登录失败 / 封禁 429 都记 audit.jsonl（带 IP）
        let audit = std::fs::read_to_string(base.join("audit.jsonl")).unwrap_or_default();
        assert!(audit.contains("\"login_fail\""), "{audit}");
        assert!(audit.contains("\"login_blocked\""), "{audit}");
        assert!(audit.contains("203.0.113.7"), "{audit}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 多 profile 鉴权回归（0.7.0/0.7.1 的 401→429 风暴）：MFA 门禁跟 dashboard 本体（ctx.base）而不是被查询的
    /// profile 目录；token.mfa 是更强凭证永远接受；带会话形状 cookie 的 401 不计 login_fail（不会把整机吓封）
    #[tokio::test]
    async fn profile_query_auth_uses_base_mfa_gate() {
        let base = mk_base("prof-mfa-gate");
        let tok = "tok-pmfa-123456";
        // default（基目录）开了 MFA（有 TOTP 密钥）；profiles/wecom 目录没有
        crate::totp::init_secret(&base).unwrap();
        std::fs::create_dir_all(base.join("profiles/wecom")).unwrap();
        std::fs::write(base.join("profiles/wecom/config.toml"), "[model]\nmodel='m'\n").unwrap();
        let ctx = mk_ctx(base.clone(), tok, false, true);
        let addr = start_server(ctx).await;
        let cookie_mfa = format!("Cookie: lyzbot_dash={tok}.mfa\r\n");
        let cookie_bare = format!("Cookie: lyzbot_dash={tok}\r\n");
        // 过了 MFA 的会话 cookie 查别的 profile 应 200（旧版这里 401）
        let (c, b) = http_req(addr, "GET", "/api/status?profile=wecom", &cookie_mfa, "").await;
        assert_eq!(c, 200, "{b}");
        // 开了 MFA 时裸 token cookie 仍拒（不能被绕过）
        let (c2, _) = http_req(addr, "GET", "/api/status?profile=wecom", &cookie_bare, "").await;
        assert_eq!(c2, 401, "开了 MFA 裸 token cookie 应 401");
        // 会话形状 cookie 被拒不累计 login_fail：连打 6 次也只 401，不封
        let xff_bare = format!("{cookie_bare}X-Forwarded-For: 203.0.113.9\r\n");
        for i in 0..6 {
            let (c, b) = http_req(addr, "GET", "/api/status?profile=wecom", &xff_bare, "").await;
            assert_eq!(c, 401, "第 {} 次: {b}", i + 1);
        }
        let (c3, b) = http_req(addr, "GET", "/api/status", &xff_bare, "").await;
        assert_eq!(c3, 401, "会话形状 cookie 被拒不该触发封禁: {b}");
        // 非会话形状的错 token 仍照常限速：5 次后 429
        let xff_wrong = format!("Cookie: lyzbot_dash=wrong-token\r\nX-Forwarded-For: 203.0.113.10\r\n");
        for _ in 0..5 {
            let (c, _) = http_req(addr, "GET", "/api/status", &xff_wrong, "").await;
            assert_eq!(c, 401);
        }
        let (c4, b) = http_req(addr, "GET", "/api/status", "X-Forwarded-For: 203.0.113.10\r\n", "").await;
        assert_eq!(c4, 429, "{b}");
        login_fails().lock().unwrap().remove(&"203.0.113.9".parse().unwrap());
        login_fails().lock().unwrap().remove(&"203.0.113.10".parse().unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 远程对话（hub 端）：open 发 chat 帧并登记订阅；send/approve/close 转发；SSE stream 转发节点 chat_ev
    #[tokio::test]
    async fn node_chat_hub_routes_and_stream() {
        let base = mk_base("node-chat");
        let ctx = mk_ctx(base.clone(), "tok-nc-123456", true, false);
        let links = ctx.links.clone();
        let addr = start_server(ctx).await;
        let tok = "tok-nc-123456";
        let csrf =
            "X-Requested-With: lyzbot-dashboard\r\nContent-Type: application/json\r\nAuthorization: Bearer tok-nc-123456\r\n";
        // 造一个「在线节点」链路连接（收到帧写进 rx）
        let (conn, mut rx) = crate::link::test_conn("bbbbbbbb22222222", "winnode", "9.9.9.9:1", "pc-w");
        links.insert(conn.clone());
        // open
        let (c, b) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"winnode"}"#).await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let cid = v["cid"].as_str().unwrap().to_string();
        assert_eq!(cid.len(), 16);
        let frame: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(frame["t"], "chat");
        assert_eq!(frame["op"], "open");
        assert_eq!(frame["cid"], cid.as_str());
        // send
        let (c, b) = http_req(addr, "POST", "/api/node/chat/send", csrf, &format!(r#"{{"cid":"{cid}","text":"你好"}}"#)).await;
        assert_eq!(c, 200, "{b}");
        let frame: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(frame["op"], "send");
        assert_eq!(frame["text"], "你好");
        // approve：非法 decision 400；合法转发
        let (c, _) = http_req(addr, "POST", "/api/node/chat/approve", csrf, &format!(r#"{{"cid":"{cid}","decision":"yes"}}"#)).await;
        assert_eq!(c, 400);
        let (c, b) = http_req(addr, "POST", "/api/node/chat/approve", csrf, &format!(r#"{{"cid":"{cid}","decision":"allow_once"}}"#)).await;
        assert_eq!(c, 200, "{b}");
        let frame: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(frame["op"], "approve");
        assert_eq!(frame["decision"], "allow_once");
        // 未知 cid / 未知节点 / 非法 cid
        let (c, _) = http_req(addr, "POST", "/api/node/chat/send", csrf, r#"{"cid":"nosuchcid","text":"x"}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", "/api/node/chat/open", csrf, r#"{"node":"ghostnode"}"#).await;
        assert_eq!(c, 404);
        let (c, _) = http_req(addr, "POST", "/api/node/chat/send", csrf, r#"{"cid":"../x","text":"x"}"#).await;
        assert_eq!(c, 400);
        // 节点侧 chat_ev → SSE 转发（先连 SSE，再让节点 dispatcher 推事件）
        let d = crate::remote_chat::hub_dispatcher();
        let sse_cid = cid.clone();
        let ev_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            d(conn.clone(), json!({"t":"chat_ev","cid":sse_cid,"ev":"say","text":"模型在说话"}));
            d(conn, json!({"t":"chat_ev","cid":sse_cid,"ev":"done","text":"完成"}));
        });
        let txt = sse_first_data(addr, &format!("/api/node/chat/stream?cid={cid}&t={tok}")).await;
        assert!(txt.contains("text/event-stream"), "{txt}");
        assert!(txt.contains("模型在说话"), "{txt}");
        ev_task.await.unwrap();
        // close 后 cid 失效
        let (c, b) = http_req(addr, "POST", "/api/node/chat/close", csrf, &format!(r#"{{"cid":"{cid}"}}"#)).await;
        assert_eq!(c, 200, "{b}");
        let frame: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(frame["op"], "close");
        let (c, _) = http_req(addr, "POST", "/api/node/chat/send", csrf, &format!(r#"{{"cid":"{cid}","text":"late"}}"#)).await;
        assert_eq!(c, 404);
        // 写操作门禁：只读模式 403
        let base2 = mk_base("node-chat-ro");
        let addr2 = start_server(mk_ctx(base2.clone(), "tok-nc-ro-1234", false, false)).await;
        let (c, b2) = http_req(addr2, "POST", "/api/node/chat/open?t=tok-nc-ro-1234", "X-Requested-With: lyzbot-dashboard\r\n", r#"{"node":"x"}"#).await;
        assert_eq!(c, 403, "{b2}");
        assert!(b2.contains("--allow-write"), "{b2}");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// /api/env：本机环境快照（需 token；TTL 内带 cached_age_secs，refresh=1 强制重采）
    #[tokio::test]
    async fn api_env_snapshot_and_refresh() {
        let base = mk_base("api-env");
        let ctx = mk_ctx(base.clone(), "tok-env-123456", false, false);
        let addr = start_server(ctx).await;
        let (c, b) = http_req(addr, "GET", "/api/env?t=tok-env-123456", "", "").await;
        assert_eq!(c, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["platform"], std::env::consts::OS);
        assert!(v["collected_at"].as_u64().is_some());
        assert!(!v["host"]["hostname"].as_str().unwrap_or("").is_empty());
        // refresh=1 立即重采（响应不带 cached_age_secs）
        let (c, b3) = http_req(addr, "GET", "/api/env?refresh=1&t=tok-env-123456", "", "").await;
        assert_eq!(c, 200, "{b3}");
        let v3: Value = serde_json::from_str(&b3).unwrap();
        assert!(v3.get("cached_age_secs").is_none());
        assert!(v3["collected_at"].as_u64().unwrap() >= v["collected_at"].as_u64().unwrap());
        // 未授权 401
        let (c, _) = http_req(addr, "GET", "/api/env", "", "").await;
        assert_eq!(c, 401);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 非回环绑定默认拒绝（需 --insecure-plain-http 显式放行）
    #[tokio::test]
    async fn non_loopback_bind_requires_insecure_flag() {
        for b in ["0.0.0.0:8787", "192.168.1.10:8787", "[::]:8787"] {
            let e = run(b, false, false, None, true, false, false, LinkOpts::default()).await.unwrap_err().to_string();
            assert!(e.contains("insecure-plain-http"), "bind={b} err={e}");
        }
        for b in ["127.0.0.1:8787", "localhost:8787", "[::1]:8787"] {
            assert!(is_loopback(b), "{b}");
        }
        assert!(!is_loopback("192.168.1.10:8787"));
        assert!(!is_loopback("0.0.0.0:8787"));
    }

    /// 集群 token 端点分级：默认只覆盖元数据，敏感端点（聊天正文/记忆/日志）403；--cluster-share-content 才开放
    #[tokio::test]
    async fn cluster_token_sensitive_endpoints() {
        let base = mk_base("cluster-sensitive");
        let mut ctx = mk_ctx(base.clone(), "tok-own-123456", false, false);
        ctx.cluster_token = Some("cluster-secret-123456".to_string());
        let addr = start_server(ctx).await;
        let cl = "Authorization: Bearer cluster-secret-123456\r\n";
        for p in ["/api/sessions/qq%3Ac2c%3Atest/messages", "/api/memory", "/api/logs?unit=qq"] {
            let (c, b) = http_req(addr, "GET", p, cl, "").await;
            assert_eq!(c, 403, "{p} body={b}");
            assert!(b.contains("敏感端点"), "{p} body={b}");
        }
        // 元数据端点不受影响
        for p in ["/api/status", "/api/sessions", "/api/usage", "/api/cron", "/api/skills", "/api/tools", "/api/nodes", "/api/env"] {
            let (c, b) = http_req(addr, "GET", p, cl, "").await;
            assert_eq!(c, 200, "{p} body={b}");
        }
        // 本机 token 不受影响
        let (c, _) = http_req(addr, "GET", "/api/sessions/qq%3Ac2c%3Atest/messages", "Authorization: Bearer tok-own-123456\r\n", "").await;
        assert_eq!(c, 200);

        // 对端加 --cluster-share-content 后集群 token 可读敏感端点
        let base2 = mk_base("cluster-share");
        let mut ctx2 = mk_ctx(base2.clone(), "tok-own2-123456", false, false);
        ctx2.cluster_token = Some("cluster-secret-123456".to_string());
        ctx2.cluster_share_content = true;
        let addr2 = start_server(ctx2).await;
        let (c, b) = http_req(addr2, "GET", "/api/sessions/qq%3Ac2c%3Atest/messages", cl, "").await;
        assert_eq!(c, 200, "body={b}");
        let (c, _) = http_req(addr2, "GET", "/api/memory", cl, "").await;
        assert_eq!(c, 200);
        let (c, _) = http_req(addr2, "GET", "/api/logs?unit=qq", cl, "").await;
        assert_eq!(c, 200);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// tree 展开只跟随"本节点已登记节点的 host 集合"，邻居上报的陌生地址不访问、不列入
    #[tokio::test]
    async fn tree_expansion_only_follows_known_hosts() {
        const CL: &str = "cluster-secret-123456";
        let cbase = mk_base("treehost-c");
        let caddr = start_server(mk_ctx_nodes(cbase.clone(), "tok-c-123456", Some(CL), vec![])).await;
        let bbase = mk_base("treehost-b");
        let baddr = start_server(mk_ctx_nodes(
            bbase.clone(),
            "tok-b-123456",
            Some(CL),
            vec![
                Node { name: "c".into(), url: format!("http://{caddr}"), token: "tok-c-123456".into() },
                // 邻居上报的陌生 host：不应被访问/列入（防 SSRF + 防把集群 token 发给陌生地址）
                Node { name: "evil".into(), url: "http://192.0.2.99:9".into(), token: "0123456789abcdef".into() },
            ],
        ))
        .await;
        let abase = mk_base("treehost-a");
        let addr = start_server(mk_ctx_nodes(
            abase.clone(),
            "tok-a-123456",
            Some(CL),
            vec![Node { name: "b".into(), url: format!("http://{baddr}"), token: "tok-b-123456".into() }],
        ))
        .await;
        let t0 = std::time::Instant::now();
        let (c, b) = http_req(addr, "GET", "/api/nodes?t=tok-a-123456&tree=1", "", "").await;
        assert_eq!(c, 200, "body={b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        let names: Vec<String> = v["nodes"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap().to_string()).collect();
        assert!(names.contains(&"b".to_string()) && names.contains(&"c".to_string()), "body={b}");
        assert!(!names.contains(&"evil".to_string()), "陌生 host 不应被列入: {b}");
        // 也没有真的去连陌生地址（立马返回）
        assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());

        for d in [&abase, &bbase, &cbase] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// 代理读远端响应体有 4MB 上限：远端灌大响应会报错而不是撑爆内存
    #[tokio::test]
    async fn node_get_remote_body_is_capped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n").await;
                let chunk = vec![b'x'; 65536];
                for _ in 0..80 {
                    if s.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
            }
        });
        let r = node_get("127.0.0.1", port, "/api/status", "tok-1234567890abcdef", 5).await;
        assert!(r.is_err(), "应报错: {r:?}");
        assert!(r.unwrap_err().contains("上限"), "错误应提到上限");
    }

    /// 组网链路（TLS 长连接）：hub 监听 + 节点 --link-to → hub 经链路代答；
    /// 覆盖：双向复用（节点也能看 hub）、/api/nodes 列链路节点、敏感端点 403、非白名单 400、
    /// 错误 token 不注册、错误指纹连不上
    #[tokio::test]
    async fn link_tls_channel_roundtrip_and_auth() {
        const CL: &str = "cluster-secret-link-123";
        let hub_base = mk_base("link-hub");
        let mut hub_ctx = mk_ctx(hub_base.clone(), "tok-hub-123456", false, false);
        hub_ctx.cluster_token = Some(CL.to_string());
        hub_ctx.node_id = "aaaa1111aaaa1111".to_string();
        let hub_links = hub_ctx.links.clone();
        let hub_ctx = Arc::new(hub_ctx);
        let (cder, kder, fp) = crate::link::load_or_create_identity(&hub_base).unwrap();
        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        {
            let ctx2 = hub_ctx.clone();
            tokio::spawn(async move {
                let _ = crate::link::serve_link_listener(tls_listener, ctx2, cder, kder).await;
            });
        }
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_http = http_listener.local_addr().unwrap();
        {
            let ctx2 = hub_ctx.clone();
            tokio::spawn(async move {
                let _ = serve(http_listener, ctx2).await;
            });
        }

        // 节点（客户端）：model=m9，tokens 齐全
        let node_base = mk_base("link-node");
        std::fs::write(node_base.join("config.toml"), "[model]\nmodel='m9'\napi_base='https://x/v1'\n").unwrap();
        let mut node_ctx = mk_ctx(node_base.clone(), "tok-node-123456", false, false);
        node_ctx.cluster_token = Some(CL.to_string());
        let node_links = node_ctx.links.clone();
        let node_ctx = Arc::new(node_ctx);
        {
            let ctx2 = node_ctx.clone();
            let pf = node_base.join(crate::link::PIN_FILE);
            let opts = crate::link::LinkClientOpts {
                to: tls_addr.to_string(),
                id: "bbbb2222bbbb2222".into(),
                name: "home".into(),
                token: CL.into(),
                pin: Some(fp.clone()),
            };
            tokio::spawn(async move {
                crate::link::run_link_client(opts, ctx2, pf).await;
            });
        }
        let mut up = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if hub_links.get("bbbb2222bbbb2222").is_some() {
                up = true;
                break;
            }
        }
        assert!(up, "hub 没等到节点 id bbbb2222bbbb2222 上线");

        // hub 经链路看节点
        let (c, b) = http_req(hub_http, "GET", "/api/status?t=tok-hub-123456&node=home", "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["model"], "m9");

        // /api/nodes 列出链路节点（link:true）
        let (c, b) = http_req(hub_http, "GET", "/api/nodes?t=tok-hub-123456", "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        let ent = v["nodes"].as_array().unwrap().iter().find(|e| e["name"] == "home").cloned().unwrap_or(Value::Null);
        assert_eq!(ent["link"], true, "nodes={b}");
        // 链路节点：id 唯一（chain 也是 id，路由用）；别名 name=home；带 peer/host
        assert_eq!(ent["id"], "bbbb2222bbbb2222", "id 缺失: {b}");
        assert_eq!(ent["chain"], "bbbb2222bbbb2222", "chain 应为节点 id: {b}");
        assert!(ent["peer"].as_str().unwrap_or("").starts_with("127.0.0.1:"), "peer 缺失: {b}");
        assert!(ent["host"].is_string(), "host 缺失: {b}");
        // 按 id 也能路由
        let (c, b2) = http_req(hub_http, "GET", "/api/status?t=tok-hub-123456&node=bbbb2222bbbb2222", "", "").await;
        assert_eq!(c, 200, "按 id 路由失败: {b2}");

        // 敏感端点默认 403（与集群 token 同规则）
        let (c, b) = http_req(hub_http, "GET", "/api/memory?t=tok-hub-123456&node=home", "", "").await;
        assert_eq!(c, 403, "body={b}");
        assert!(b.contains("敏感端点"), "{b}");
        // 非白名单端点 400
        let (c, _) = http_req(hub_http, "GET", "/api/events?t=tok-hub-123456&node=home", "", "").await;
        assert_eq!(c, 400);

        // 反向：节点本地也把 hub 注册成别名 hub（键=hub 的节点 id），可经同一连接看 hub
        assert!(node_links.get("aaaa1111aaaa1111").is_some(), "节点侧没注册 hub 链路");
        let nl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let node_http = nl.local_addr().unwrap();
        {
            let ctx2 = node_ctx.clone();
            tokio::spawn(async move {
                let _ = serve(nl, ctx2).await;
            });
        }
        let (c, b) = http_req(node_http, "GET", "/api/status?t=tok-node-123456&node=hub", "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["model"], "m1");

        // 错误 token → hello 被拒，不注册
        let bad_base = mk_base("link-bad");
        let bad_ctx = Arc::new({
            let mut c = mk_ctx(bad_base.clone(), "tok-bad-123456", false, false);
            c.cluster_token = Some(CL.to_string());
            c
        });
        {
            let ctx2 = bad_ctx.clone();
            let pf = bad_base.join(crate::link::PIN_FILE);
            let opts = crate::link::LinkClientOpts {
                to: tls_addr.to_string(),
                id: "bad0bad0bad0bad0".into(),
                name: "bad".into(),
                token: "wrong-token-000000".into(),
                pin: Some(fp.clone()),
            };
            tokio::spawn(async move {
                crate::link::run_link_client(opts, ctx2, pf).await;
            });
        }
        // 错误指纹 → TLS 握手失败，不注册
        let pinbad_base = mk_base("link-pinbad");
        let pinbad_ctx = Arc::new({
            let mut c = mk_ctx(pinbad_base.clone(), "tok-pb-123456", false, false);
            c.cluster_token = Some(CL.to_string());
            c
        });
        {
            let ctx2 = pinbad_ctx.clone();
            let pf = pinbad_base.join(crate::link::PIN_FILE);
            let opts = crate::link::LinkClientOpts {
                to: tls_addr.to_string(),
                id: "bad1bad1bad1bad1".into(),
                name: "pinbad".into(),
                token: CL.into(),
                pin: Some("00".repeat(32)),
            };
            tokio::spawn(async move {
                crate::link::run_link_client(opts, ctx2, pf).await;
            });
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(hub_links.get("bad0bad0bad0bad0").is_none(), "错误 token 不应注册");
        assert!(hub_links.get("bad1bad1bad1bad1").is_none(), "错误指纹不应连上");

        for d in [&hub_base, &node_base, &bad_base, &pinbad_base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// TOFU：不给 --link-pin 时首次连接记住 hub 证书指纹并落盘
    #[tokio::test]
    async fn link_tofu_pins_cert_on_first_connect() {
        const CL: &str = "cluster-secret-tofu-123";
        let hub_base = mk_base("tofu-hub");
        let mut hub_ctx = mk_ctx(hub_base.clone(), "tok-th-123456", false, false);
        hub_ctx.cluster_token = Some(CL.to_string());
        hub_ctx.node_id = "eeee4444eeee4444".to_string();
        let hub_links = hub_ctx.links.clone();
        let hub_ctx = Arc::new(hub_ctx);
        let (cder, kder, fp) = crate::link::load_or_create_identity(&hub_base).unwrap();
        let tl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tl.local_addr().unwrap();
        {
            let ctx2 = hub_ctx.clone();
            tokio::spawn(async move {
                let _ = crate::link::serve_link_listener(tl, ctx2, cder, kder).await;
            });
        }
        let node_base = mk_base("tofu-node");
        let node_ctx = Arc::new({
            let mut c = mk_ctx(node_base.clone(), "tok-tn-123456", false, false);
            c.cluster_token = Some(CL.to_string());
            c
        });
        let pin_file = node_base.join(crate::link::PIN_FILE);
        {
            let ctx2 = node_ctx.clone();
            let pf = pin_file.clone();
            let opts = crate::link::LinkClientOpts {
                to: tls_addr.to_string(),
                id: "ffff5555ffff5555".into(),
                name: "tofu".into(),
                token: CL.into(),
                pin: None,
            };
            tokio::spawn(async move {
                crate::link::run_link_client(opts, ctx2, pf).await;
            });
        }
        let mut up = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if hub_links.get("ffff5555ffff5555").is_some() {
                up = true;
                break;
            }
        }
        assert!(up, "TOFU 节点没上线");
        assert_eq!(std::fs::read_to_string(&pin_file).unwrap_or_default().trim(), fp, "TOFU 落盘的指纹应与 hub 证书一致");
        for d in [&hub_base, &node_base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// 别名可重复：两个同名节点同时在线；?node=<别名> 报 400 列 id，?node=<id> 各路由各的
    #[tokio::test]
    async fn link_duplicate_alias_resolved_by_id() {
        const CL: &str = "cluster-secret-dup-1234";
        let hub_base = mk_base("dup-hub");
        let mut hub_ctx = mk_ctx(hub_base.clone(), "tok-dh-123456", false, false);
        hub_ctx.cluster_token = Some(CL.to_string());
        hub_ctx.node_id = "aaaa9999aaaa9999".to_string();
        let hub_links = hub_ctx.links.clone();
        let hub_ctx = Arc::new(hub_ctx);
        let (cder, kder, fp) = crate::link::load_or_create_identity(&hub_base).unwrap();
        let tl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tl.local_addr().unwrap();
        {
            let ctx2 = hub_ctx.clone();
            tokio::spawn(async move {
                let _ = crate::link::serve_link_listener(tl, ctx2, cder, kder).await;
            });
        }
        let hl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_http = hl.local_addr().unwrap();
        {
            let ctx2 = hub_ctx.clone();
            tokio::spawn(async move {
                let _ = serve(hl, ctx2).await;
            });
        }
        // 两个都叫 dup 的节点（不同 id、不同 model）
        let mut bases = Vec::new();
        for (i, (id, model)) in [("dddd0001dddd0001", "m-dup1"), ("dddd0002dddd0002", "m-dup2")].iter().enumerate() {
            let base = mk_base(&format!("dup-node-{i}"));
            std::fs::write(base.join("config.toml"), format!("[model]\nmodel='{model}'\napi_base='https://x/v1'\n")).unwrap();
            let mut nctx = mk_ctx(base.clone(), &format!("tok-dn{i}-123456"), false, false);
            nctx.cluster_token = Some(CL.to_string());
            let nctx = Arc::new(nctx);
            let pf = base.join(crate::link::PIN_FILE);
            let opts = crate::link::LinkClientOpts {
                to: tls_addr.to_string(),
                id: id.to_string(),
                name: "dup".into(),
                token: CL.into(),
                pin: Some(fp.clone()),
            };
            tokio::spawn(async move {
                crate::link::run_link_client(opts, nctx, pf).await;
            });
            bases.push(base);
        }
        let mut up = false;
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if hub_links.get("dddd0001dddd0001").is_some() && hub_links.get("dddd0002dddd0002").is_some() {
                up = true;
                break;
            }
        }
        assert!(up, "两个同名节点应同时在线（不同 id 不互相顶替）");

        // /api/nodes 列出两条同名、id 不同
        let (c, b) = http_req(hub_http, "GET", "/api/nodes?t=tok-dh-123456", "", "").await;
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        let dups: Vec<Value> = v["nodes"].as_array().unwrap().iter().filter(|e| e["name"] == "dup").cloned().collect();
        assert_eq!(dups.len(), 2, "应按 id 并存两条: {b}");

        // 别名撞车 → 400 并列出两个 id
        let (c, b) = http_req(hub_http, "GET", "/api/status?t=tok-dh-123456&node=dup", "", "").await;
        assert_eq!(c, 400, "body={b}");
        assert!(b.contains("别名重复") && b.contains("dddd0001dddd0001") && b.contains("dddd0002dddd0002"), "{b}");

        // 按 id 各路由各的
        let (c, b) = http_req(hub_http, "GET", "/api/status?t=tok-dh-123456&node=dddd0001dddd0001", "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["model"], "m-dup1");
        let (c, b) = http_req(hub_http, "GET", "/api/status?t=tok-dh-123456&node=dddd0002dddd0002", "", "").await;
        assert_eq!(c, 200, "body={b}");
        assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["model"], "m-dup2");

        for d in std::iter::once(&hub_base).chain(bases.iter()) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
