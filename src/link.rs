//! 组网链路（cluster link）：lyzbot 自带的加密长连接，不依赖 ssh / 第三方隧道
//!
//! - 传输：TCP + TLS 1.3（rustls + ring，自签证书），客户端**固定 SHA-256 证书指纹**（`--link-pin`；
//!   不给则 TOFU 首次记住并落盘 `<data_dir>/link_pin.txt`，之后必须一致）
//! - 鉴权：TLS 建连后第一帧 `hello` 带 `cluster_token`（常数时间比较），对端必须持有同一集群 token
//! - 方向：**由内网节点（客户端）主动出站连 hub**，NAT 后可用；连接建立后双向复用：
//!   hub 可发只读 `/api/*` 请求到节点（`?node=<name>`），节点也能用同一条链路看 hub（本地节点名 `hub`）
//! - 协议：换行分隔 JSON 帧：`hello`/`welcome`/`req`/`res`/`ping`/`pong`；单帧上限 8MB
//! - 只读：请求只允许只读 GET 白名单端点；敏感端点（messages/memory/logs）受 `--cluster-share-content` 控制
//! - 保活：每 20s ping，65s 无任何入站帧判死，客户端 1s 起指数退避重连（封顶 30s）

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// 单帧（一行 JSON）上限
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
/// hello 握手超时
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// 链路心跳：ping 间隔 / 判死阈值
pub const PING_EVERY: Duration = Duration::from_secs(20);
pub const DEAD_AFTER: Duration = Duration::from_secs(65);

pub const CERT_FILE: &str = "link_cert.pem";
pub const KEY_FILE: &str = "link_key.pem";
pub const PIN_FILE: &str = "link_pin.txt";
/// 客户端本地把 hub 注册成的节点名
pub const HUB_NODE_NAME: &str = "hub";

/// 一次请求的响应（与 dashboard::Resp 解耦）
#[derive(Clone, Debug)]
pub struct FrameResp {
    pub code: u16,
    pub ctype: String,
    pub body: String,
}

impl FrameResp {
    pub fn json(code: u16, v: &Value) -> FrameResp {
        FrameResp { code, ctype: "application/json; charset=utf-8".into(), body: v.to_string() }
    }
    pub fn err(code: u16, msg: &str) -> FrameResp {
        FrameResp::json(code, &json!({"error": msg}))
    }
}

// ---------------- 证书 / 指纹 ----------------

/// 证书 DER 的 SHA-256 指纹（小写 hex）
pub fn cert_fingerprint(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref().iter().map(|b| format!("{:02x}", b)).collect()
}

fn pem_encode(label: &str, der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn pem_decode(text: &str, label: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let s = text.find(&begin)? + begin.len();
    let e = text.find(&end)?;
    if e < s {
        return None;
    }
    let body: String = text[s..e].chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// 读取或生成 hub 端自签证书（0600 持久化在 <data_dir>）；返回 (cert_der, key_der_pkcs8, sha256 指纹)
pub fn load_or_create_identity(dir: &Path) -> Result<(Vec<u8>, Vec<u8>, String)> {
    let cp = dir.join(CERT_FILE);
    let kp = dir.join(KEY_FILE);
    if let (Ok(c), Ok(k)) = (std::fs::read_to_string(&cp), std::fs::read_to_string(&kp)) {
        if let (Some(cder), Some(kder)) = (pem_decode(&c, "CERTIFICATE"), pem_decode(&k, "PRIVATE KEY")) {
            if !cder.is_empty() && !kder.is_empty() {
                let fp = cert_fingerprint(&cder);
                return Ok((cder, kder, fp));
            }
        }
    }
    let ck = rcgen::generate_simple_self_signed(vec!["lyzbot-link".to_string()])?;
    let cder = ck.cert.der().to_vec();
    let kder = ck.signing_key.serialize_der();
    std::fs::create_dir_all(dir).ok();
    std::fs::write(&cp, pem_encode("CERTIFICATE", &cder))?;
    std::fs::write(&kp, pem_encode("PRIVATE KEY", &kder))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cp, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::set_permissions(&kp, std::fs::Permissions::from_mode(0o600));
    }
    let fp = cert_fingerprint(&cder);
    Ok((cder, kder, fp))
}

// ---------------- 连接对象 / 注册表 ----------------

/// 已建立的链路（一条 TLS 连接）：可并发发起请求
pub struct LinkConn {
    /// 对端节点唯一 id（[0-9a-f]{8,32}，节点自报、<data_dir>/link_node_id 持久化）
    pub id: String,
    /// 对端别名（可重复，仅展示/寻址兜底）
    pub name: String,
    /// 对端地址（hub 侧：客户端 x.x.x.x:port；客户端侧：hub 的 host:port）
    pub peer: String,
    /// 对端主机名（客户端 hello 里带上的 hostname；用来分辨同名节点）
    pub host: String,
    /// 序列化好的帧（带换行）送写任务
    tx: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    next_id: AtomicU64,
    /// 最后一次收到任何入站帧的时间（unix 秒），心跳判活用
    last_rx: AtomicU64,
}

impl LinkConn {
    /// 发一帧任意 JSON（chat 帧 / chat_ev 事件等）
    pub fn send_value(&self, v: &Value) {
        let _ = self.tx.send(format!("{}\n", v));
    }

    /// 向对端发只读请求；超时/断开都返回 Err
    pub async fn request(&self, target: &str, timeout: Duration) -> Result<FrameResp, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst).max(1);
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, otx);
        let line = format!("{}\n", json!({"t": "req", "id": id, "path": target}));
        if self.tx.send(line).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("链路已断".into());
        }
        match tokio::time::timeout(timeout, orx).await {
            Ok(Ok(v)) => Ok(FrameResp {
                code: v["status"].as_u64().unwrap_or(500) as u16,
                ctype: v["ctype"].as_str().unwrap_or("application/json; charset=utf-8").to_string(),
                body: v["body"].as_str().unwrap_or("").to_string(),
            }),
            Ok(Err(_)) => Err("链路断开（请求未完成）".into()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("超时（{}s）", timeout.as_secs()))
            }
        }
    }
    pub fn ping(&self) -> bool {
        self.tx.send(format!("{}\n", json!({"t": "ping"}))).is_ok()
    }
    /// 写任务是否还活着（断开后为 true）
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
    pub fn last_rx_secs(&self) -> u64 {
        self.last_rx.load(Ordering::Relaxed)
    }
}

/// 节点名 → 链路（hub：入站客户端；客户端：`hub`）
#[derive(Default)]
pub struct LinkRegistry {
    inner: Mutex<HashMap<String, Arc<LinkConn>>>,
}

/// 链路查找结果：按 id 精确命中，或按别名唯一命中
#[derive(Clone)]
pub enum Resolved {
    Found(Arc<LinkConn>),
    /// 别名撞车：多个在线节点同别名，需改用节点 id
    Ambiguous(Vec<Arc<LinkConn>>),
    None,
}

impl LinkRegistry {
    /// 按节点 id 精确查
    pub fn get(&self, id: &str) -> Option<Arc<LinkConn>> {
        self.inner.lock().unwrap().get(id).cloned()
    }
    /// 先按 id，再按别名（唯一才命中，撞车返回 Ambiguous）
    pub fn resolve(&self, key: &str) -> Resolved {
        let m = self.inner.lock().unwrap();
        if let Some(c) = m.get(key) {
            return Resolved::Found(c.clone());
        }
        let hits: Vec<Arc<LinkConn>> = m.values().filter(|c| c.name == key).cloned().collect();
        match hits.len() {
            0 => Resolved::None,
            1 => Resolved::Found(hits[0].clone()),
            _ => Resolved::Ambiguous(hits),
        }
    }
    /// 以连接自带的 id 为键登记（同 id 重连替换旧的）
    pub fn insert(&self, c: Arc<LinkConn>) {
        self.inner.lock().unwrap().insert(c.id.clone(), c);
    }
    /// 只在当前登记的就是这条连接时才移除（重连替换时不会误删新连接）
    pub fn remove_if_same(&self, id: &str, c: &Arc<LinkConn>) {
        let mut m = self.inner.lock().unwrap();
        if let Some(cur) = m.get(id) {
            if Arc::ptr_eq(cur, c) {
                m.remove(id);
            }
        }
    }
    /// 全部在线链路（按 别名, id 排序）
    pub fn all(&self) -> Vec<Arc<LinkConn>> {
        let mut v: Vec<Arc<LinkConn>> = self.inner.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| (a.name.clone(), a.id.clone()).cmp(&(b.name.clone(), b.id.clone())));
        v
    }
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().is_empty()
    }
}

/// 节点 id 文件名（持久化在 <data_dir>）
pub const NODE_ID_FILE: &str = "link_node_id";

/// 节点 id 合法性：[0-9a-f]{8,32}
pub fn valid_node_id(s: &str) -> bool {
    (8..=32).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// 读取或生成节点唯一 id（16 hex，0600 落盘 <data_dir>/link_node_id）
pub fn load_or_create_node_id(dir: &Path) -> Result<String> {
    let p = dir.join(NODE_ID_FILE);
    if let Ok(s) = std::fs::read_to_string(&p) {
        let s = s.trim().to_string();
        if valid_node_id(&s) {
            return Ok(s);
        }
    }
    use rand::RngCore;
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    let id: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    std::fs::create_dir_all(dir).ok();
    std::fs::write(&p, &id)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(id)
}

// ---------------- 帧循环 ----------------

/// 测试用：造一条不连网的 LinkConn（返回的 rx 收它发出的帧）
#[cfg(test)]
pub fn test_conn(id: &str, name: &str, peer: &str, host: &str) -> (Arc<LinkConn>, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let conn = Arc::new(LinkConn {
        id: id.to_string(),
        name: name.to_string(),
        peer: peer.to_string(),
        host: host.to_string(),
        tx,
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        last_rx: AtomicU64::new(now_secs()),
    });
    (conn, rx)
}

/// 处理一帧入站请求的异步 handler（由 dashboard 提供：只读分派）
pub type Handler = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = FrameResp> + Send>> + Send + Sync>;

/// 远程对话帧回调（`t: "chat"` / `"chat_ev"`，由 src/remote_chat.rs 提供）：
/// hub 侧收 chat_ev 分发到订阅者；节点侧收 chat 命令（open/send/approve/…）跑远程对话
pub type ChatHandler = Arc<dyn Fn(Arc<LinkConn>, Value) + Send + Sync>;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    if x.len() != y.len() {
        return false;
    }
    let mut d = 0u8;
    for i in 0..x.len() {
        d |= x[i] ^ y[i];
    }
    d == 0
}

fn handle_frame(conn: &Arc<LinkConn>, v: &Value, handler: &Handler, chat: &Option<ChatHandler>) {
    match v["t"].as_str().unwrap_or("") {
        "chat" | "chat_ev" => {
            if let Some(ch) = chat {
                ch(conn.clone(), v.clone());
            }
        }
        "req" => {
            let id = v["id"].as_u64().unwrap_or(0);
            let path = v["path"].as_str().unwrap_or("").to_string();
            let handler = handler.clone();
            let conn = conn.clone();
            tokio::spawn(async move {
                let r = handler(path).await;
                let r = if r.body.len() > MAX_FRAME - 4096 {
                    FrameResp::err(500, "响应过大（超过链路单帧上限 8MB）")
                } else {
                    r
                };
                let line = format!(
                    "{}\n",
                    json!({"t": "res", "id": id, "status": r.code, "ctype": r.ctype, "body": r.body})
                );
                let _ = conn.tx.send(line);
            });
        }
        "res" => {
            let id = v["id"].as_u64().unwrap_or(0);
            if let Some(otx) = conn.pending.lock().unwrap().remove(&id) {
                let _ = otx.send(v.clone());
            }
        }
        "ping" => {
            let _ = conn.tx.send(format!("{}\n", json!({"t": "pong"})));
        }
        "pong" => {}
        _ => {}
    }
}

/// 在一条已握手的流上跑帧循环。返回 (LinkConn, 读任务句柄)；读任务结束 = 连接结束
pub fn spawn_peer<S>(stream: S, id: &str, name: &str, peer: &str, host: &str, handler: Handler, chat: Option<ChatHandler>) -> (Arc<LinkConn>, tokio::task::JoinHandle<()>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let conn = Arc::new(LinkConn {
        id: id.to_string(),
        name: name.to_string(),
        peer: peer.to_string(),
        host: host.to_string(),
        tx,
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        last_rx: AtomicU64::new(now_secs()),
    });
    let conn2 = conn.clone();
    let reader = tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        'outer: loop {
            loop {
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line[..line.len() - 1]).to_string();
                    conn2.last_rx.store(now_secs(), Ordering::Relaxed);
                    if let Ok(v) = serde_json::from_str::<Value>(&s) {
                        handle_frame(&conn2, &v, &handler, &chat);
                    }
                    continue;
                }
                break;
            }
            if buf.len() > MAX_FRAME {
                break 'outer;
            }
            match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => break 'outer,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        writer.abort();
        conn2.pending.lock().unwrap().clear();
    });
    (conn, reader)
}

/// 心跳 + 等连接结束：ping 保活，`DEAD_AFTER` 没收到任何帧就强杀读任务
async fn wait_with_heartbeat(conn: &Arc<LinkConn>, mut reader: tokio::task::JoinHandle<()>) {
    let c = conn.clone();
    tokio::select! {
        _ = &mut reader => {}
        _ = async move {
            loop {
                tokio::time::sleep(PING_EVERY).await;
                if c.is_closed() {
                    break;
                }
                if now_secs().saturating_sub(c.last_rx_secs()) > DEAD_AFTER.as_secs() {
                    break;
                }
                c.ping();
            }
        } => {
            reader.abort();
        }
    }
}

/// 从流里读一行（最多 max 字节）；带超时
async fn read_line<S: AsyncRead + Unpin>(s: &mut S, max: usize, wait: Duration) -> Result<String, String> {
    let fut = async {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = s.read(&mut chunk).await.map_err(|e| format!("读失败: {e}"))?;
            if n == 0 {
                return Err("连接被关闭".to_string());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                return Ok(String::from_utf8_lossy(&buf[..pos]).to_string());
            }
            if buf.len() > max {
                return Err("帧过大".to_string());
            }
        }
    };
    match tokio::time::timeout(wait, fut).await {
        Ok(r) => r,
        Err(_) => Err(format!("超时（{}s）", wait.as_secs())),
    }
}

// ---------------- hub 侧：监听 ----------------

#[allow(deprecated)] // ring default_provider 弃用提示只针对后量子算法，选 ring 是为了不引 aws-lc 的 C 依赖
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// hub 侧：监听 TLS 链路。hello 帧带 cluster_token（= ctx.cluster_token）验证通过后，
/// 按客户端自报名字挂进 `ctx.links`；同名重连会替换旧连接
pub async fn serve_link_listener(
    listener: tokio::net::TcpListener,
    ctx: Arc<crate::dashboard::Ctx>,
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
) -> Result<()> {
    let token = ctx
        .cluster_token
        .clone()
        .ok_or_else(|| anyhow!("link 监听需要 cluster_token"))?;
    let certs = vec![rustls::pki_types::CertificateDer::from(cert_der)];
    let key = rustls::pki_types::PrivateKeyDer::try_from(key_der).map_err(|e| anyhow!("link 私钥非法: {e}"))?;
    let cfg = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    loop {
        let (sock, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("link accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let ctx = ctx.clone();
        let token = token.clone();
        tokio::spawn(async move {
            let mut stream = match tokio::time::timeout(HELLO_TIMEOUT, acceptor.accept(sock)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::warn!("link {peer}: TLS 握手失败: {e}");
                    return;
                }
                Err(_) => {
                    tracing::warn!("link {peer}: TLS 握手超时");
                    return;
                }
            };
            // 只提前读 hello 一帧（客户端在 welcome 之前不会发别的），读完的字节不吞后续帧
            let hub_id = ctx.node_id.clone();
            let (id, name, host) = match link_hello_server(&mut stream, &token, &hub_id).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!("link {peer}: hello 被拒: {e}");
                    return;
                }
            };
            let peer_s = peer.to_string();
            let handler = crate::dashboard::make_link_handler(ctx.clone());
            let chat = Some(crate::remote_chat::hub_dispatcher());
            let (conn, reader) = spawn_peer(stream, &id, &name, &peer_s, &host, handler, chat);
            if let Some(old) = ctx.links.get(&id) {
                tracing::warn!(
                    "link 同 id 节点重连替换: id={id} 别名={name} 旧 {}（别名 {} host={}）→ 新 {peer_s}（host={host}）",
                    old.peer, old.name, old.host
                );
            }
            ctx.links.insert(conn.clone());
            tracing::info!("link 节点已连接: id={id} 别名={name}（{peer_s}，host={host}）");
            wait_with_heartbeat(&conn, reader).await;
            ctx.links.remove_if_same(&id, &conn);
            tracing::info!("link 节点已断开: id={id} 别名={name}（{peer_s}，host={host}）");
        });
    }
}

async fn link_hello_server<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    token: &str,
    hub_id: &str,
) -> Result<(String, String, String), String> {
    let line = read_line(s, 64 * 1024, HELLO_TIMEOUT).await?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "hello 不是 JSON".to_string())?;
    if v["t"].as_str() != Some("hello") {
        return Err("第一帧必须是 hello".into());
    }
    let name = v["name"].as_str().unwrap_or("").to_string();
    if !crate::dashboard::valid_node_name(&name) || name == HUB_NODE_NAME {
        return Err(format!("节点别名非法: {name:?}（[A-Za-z0-9_-]{{1,32}}，不能叫 local/hub；别名可重复，唯一身份用 id）"));
    }
    let id = v["id"].as_str().unwrap_or("").to_string();
    if !valid_node_id(&id) {
        return Err(format!("节点 id 非法: {id:?}（[0-9a-f]{{8,32}}）"));
    }
    let got = v["token"].as_str().unwrap_or("");
    if !ct_eq(got, token) {
        let _ = s.write_all(format!("{}\n", json!({"t": "err", "msg": "token 不匹配"})).as_bytes()).await;
        return Err("token 不匹配".into());
    }
    let welcome = json!({"t": "welcome", "ok": true, "id": hub_id, "host": local_hostname()});
    s.write_all(format!("{}\n", welcome).as_bytes())
        .await
        .map_err(|e| format!("发 welcome 失败: {e}"))?;
    let host = sanitize_host(v["host"].as_str().unwrap_or(""));
    Ok((id, name, host))
}

/// hello 里附带的 hostname：去掉控制字符/限制长度（纯展示用途，不参与鉴权）
fn sanitize_host(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(48).collect()
}

/// 本机主机名（Linux /proc，Windows COMPUTERNAME）
pub fn local_hostname() -> String {
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

// ---------------- 客户端侧 ----------------

pub struct LinkClientOpts {
    /// hub 的 host:port
    pub to: String,
    /// 本节点的唯一 id（[0-9a-f]{8,32}，load_or_create_node_id 生成，持久化）
    pub id: String,
    /// 本节点别名（可重复，仅展示用）
    pub name: String,
    /// 集群 token
    pub token: String,
    /// 固定 hub 证书 SHA-256 指纹（hex）；None = TOFU（首次连接后记住到 pin_file）
    pub pin: Option<String>,
}

fn load_pin(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn save_pin(p: &Path, fp: &str) -> std::io::Result<()> {
    if let Some(par) = p.parent() {
        let _ = std::fs::create_dir_all(par);
    }
    std::fs::write(p, fp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 只校验指纹的 rustls 证书校验器（不看 CA/名字：链路自签 + 指纹固定）
struct PinVerifier {
    expected: Arc<Mutex<Option<String>>>,
    learned: Arc<Mutex<Option<String>>>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for PinVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PinVerifier")
    }
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let fp = cert_fingerprint(end_entity.as_ref());
        let exp = self.expected.lock().unwrap().clone();
        match exp {
            Some(e) if ct_eq(&fp, &e) => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            Some(_) => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            )),
            None => {
                // TOFU：首次连接先记住（握手成功后才落盘）
                *self.learned.lock().unwrap() = Some(fp);
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn split_host_port(to: &str) -> Result<(String, u16)> {
    let (h, p) = to
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("--link-to 应为 host:port: {to}"))?;
    let port: u16 = p.parse().map_err(|_| anyhow!("--link-to 端口非法: {to}"))?;
    if h.is_empty() {
        return Err(anyhow!("--link-to 主机为空: {to}"));
    }
    Ok((h.trim_matches(['[', ']']).to_string(), port))
}

/// 客户端主循环：连 hub → 握手 → 服务 hub 的只读请求（同时把 hub 注册成本地节点 `hub`）→ 断了退避重连
pub async fn run_link_client(opts: LinkClientOpts, ctx: Arc<crate::dashboard::Ctx>, pin_file: PathBuf) {
    let mut backoff = 1u64;
    loop {
        let started = std::time::Instant::now();
        match link_client_once(&opts, &ctx, &pin_file).await {
            Ok(()) => {}
            Err(e) => tracing::warn!("link 连接 {} 失败: {e}", opts.to),
        }
        if started.elapsed() > Duration::from_secs(10) {
            backoff = 1; // 连上过一段时间再断的，从 1s 重试
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn link_client_once(opts: &LinkClientOpts, ctx: &Arc<crate::dashboard::Ctx>, pin_file: &Path) -> Result<()> {
    let (host, port) = split_host_port(&opts.to)?;
    // 固定指纹：--link-pin 优先；否则用之前 TOFU 记住的
    let pinned = opts.pin.clone().or_else(|| load_pin(pin_file));
    let expected = Arc::new(Mutex::new(pinned.clone()));
    let learned = Arc::new(Mutex::new(None::<String>));
    let provider = ring_provider();
    let verifier = Arc::new(PinVerifier {
        expected: expected.clone(),
        learned: learned.clone(),
        algs: provider.signature_verification_algorithms,
    });
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let tcp = tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| anyhow!("连接 {host}:{port} 超时"))?
        .map_err(|e| anyhow!("连接 {host}:{port} 失败: {e}"))?;
    let sn = rustls::pki_types::ServerName::try_from("lyzbot-link".to_string())?;
    let mut stream = tokio::time::timeout(Duration::from_secs(10), connector.connect(sn, tcp))
        .await
        .map_err(|_| anyhow!("TLS 握手超时"))?
        .map_err(|e| anyhow!("TLS 握手失败（证书指纹不匹配？）: {e}"))?;
    // TOFU：握手成功且之前没有 pin → 落盘
    if pinned.is_none() {
        if let Some(fp) = learned.lock().unwrap().take() {
            save_pin(pin_file, &fp).map_err(|e| anyhow!("写 {} 失败: {e}", pin_file.display()))?;
            tracing::info!("link: 首次连接 hub，已记住证书指纹 {fp}（已存 {}）", pin_file.display());
        }
    }
    // hello
    let hello = format!(
        "{}\n",
        json!({"t": "hello", "id": opts.id, "name": opts.name, "token": opts.token, "host": local_hostname()})
    );
    stream.write_all(hello.as_bytes()).await.map_err(|e| anyhow!("发 hello 失败: {e}"))?;
    let line = read_line(&mut stream, 64 * 1024, HELLO_TIMEOUT).await.map_err(|e| anyhow!(e))?;
    let v: Value = serde_json::from_str(&line).map_err(|_| anyhow!("welcome 不是 JSON"))?;
    if v["t"].as_str() != Some("welcome") || v["ok"].as_bool() != Some(true) {
        return Err(anyhow!("hub 拒绝: {}", v["msg"].as_str().unwrap_or("（未知原因）")));
    }
    // welcome 里带 hub 自己的节点 id/host；旧 hub 没带 id 时退回用别名 "hub" 当键
    let hub_id = v["id"].as_str().filter(|s| valid_node_id(s)).unwrap_or(HUB_NODE_NAME).to_string();
    let hub_host = sanitize_host(v["host"].as_str().unwrap_or(""));
    tracing::info!("link 已连上 hub {}（本节点 id={} 别名={}）", opts.to, opts.id, opts.name);
    let handler = crate::dashboard::make_link_handler(ctx.clone());
    let chat = Some(crate::remote_chat::node_dispatcher());
    let (conn, reader) = spawn_peer(stream, &hub_id, HUB_NODE_NAME, &opts.to, &hub_host, handler, chat);
    // 本地 dashboard 也能经这条链路看 hub（别名 hub，键是 hub 的 id）
    ctx.links.insert(conn.clone());
    wait_with_heartbeat(&conn, reader).await;
    ctx.links.remove_if_same(&hub_id, &conn);
    Err(anyhow!("链路断开"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_roundtrip_and_fingerprint() {
        let der = vec![1u8, 2, 3, 250, 251, 252];
        let p = pem_encode("CERTIFICATE", &der);
        assert_eq!(pem_decode(&p, "CERTIFICATE").unwrap(), der);
        assert!(pem_decode(&p, "PRIVATE KEY").is_none());
        let fp = cert_fingerprint(&der);
        assert_eq!(fp.len(), 64);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(fp, cert_fingerprint(&der));
        assert_ne!(fp, cert_fingerprint(&[9u8]));
    }

    #[test]
    fn identity_generated_and_persisted() {
        let dir = std::env::temp_dir().join(format!("lyzbot-link-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (c1, k1, fp1) = load_or_create_identity(&dir).unwrap();
        let (c2, k2, fp2) = load_or_create_identity(&dir).unwrap();
        assert_eq!(c1, c2);
        assert_eq!(k1, k2);
        assert_eq!(fp1, fp2);
        assert_eq!(fp1, cert_fingerprint(&c1));
        assert!(dir.join(CERT_FILE).exists() && dir.join(KEY_FILE).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join(KEY_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_conn(id: &str, name: &str, peer: &str, host: &str) -> Arc<LinkConn> {
        let (tx, _rx) = mpsc::unbounded_channel();
        Arc::new(LinkConn {
            id: id.into(),
            name: name.into(),
            peer: peer.into(),
            host: host.into(),
            tx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            last_rx: AtomicU64::new(now_secs()),
        })
    }

    #[test]
    fn registry_id_keyed_alias_resolve_and_remove_guard() {
        let reg = LinkRegistry::default();
        let a1 = fake_conn("aaaaaaaa11111111", "home", "1.1.1.1:1", "pc-a");
        let b1 = fake_conn("bbbbbbbb22222222", "home", "2.2.2.2:2", "pc-b");
        let c1 = fake_conn("cccccccc33333333", "lab", "3.3.3.3:3", "pc-c");
        reg.insert(a1.clone());
        reg.insert(b1.clone());
        reg.insert(c1.clone());
        // 同名别名共存，不互相顶替
        assert_eq!(reg.all().len(), 3);
        assert!(matches!(reg.resolve("home"), Resolved::Ambiguous(v) if v.len() == 2));
        assert!(matches!(reg.resolve("lab"), Resolved::Found(_)));
        assert!(matches!(reg.get("aaaaaaaa11111111"), Some(_)));
        assert!(matches!(reg.resolve("aaaaaaaa11111111"), Resolved::Found(_)));
        assert!(matches!(reg.resolve("nope"), Resolved::None));
        // 同 id 重连 → 替换；旧连接断开不能误删新连接
        let a2 = fake_conn("aaaaaaaa11111111", "home", "1.1.1.1:9", "pc-a");
        reg.insert(a2.clone());
        assert_eq!(reg.all().len(), 3);
        reg.remove_if_same("aaaaaaaa11111111", &a1);
        assert_eq!(reg.get("aaaaaaaa11111111").unwrap().peer, "1.1.1.1:9");
        reg.remove_if_same("aaaaaaaa11111111", &a2);
        assert!(reg.get("aaaaaaaa11111111").is_none());
        // 剩 1 个 home 后别名又能唯一命中
        assert!(matches!(reg.resolve("home"), Resolved::Found(_)));
    }

    #[test]
    fn node_id_generated_and_persisted() {
        let dir = std::env::temp_dir().join(format!("lyzbot-nodeid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id1 = load_or_create_node_id(&dir).unwrap();
        let id2 = load_or_create_node_id(&dir).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 16);
        assert!(valid_node_id(&id1));
        assert!(!valid_node_id("xyz"));
        assert!(!valid_node_id("abc"));
        assert!(valid_node_id("01234567"));
        assert!(valid_node_id("deadbeefdeadbeef"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join(NODE_ID_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_helpers() {
        assert_eq!(sanitize_host("pc\u{1}\n-a\t"  ), "pc-a".to_string());
        assert_eq!(sanitize_host(&"x".repeat(100)).len(), 48);
        assert!(!local_hostname().contains('\n'));
    }

    #[test]
    fn host_port_parse() {
        assert_eq!(split_host_port("a.com:8788").unwrap(), ("a.com".to_string(), 8788));
        assert_eq!(split_host_port("[::1]:8788").unwrap(), ("::1".to_string(), 8788));
        assert!(split_host_port("a.com").is_err());
        assert!(split_host_port("a.com:abc").is_err());
        assert!(split_host_port(":8788").is_err());
    }
}
