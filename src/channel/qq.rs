use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::Sender;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::QqCfg;

const INTENT_GROUP_AND_C2C: u64 = (1 << 25) | (1 << 26); // C2C_AND_GROUP_AT_MESSAGES | INTERACTION（按钮点击）
const MD5_10M_SIZE: u64 = 10_002_432;

#[derive(Debug, Clone)]
pub enum Target {
    C2c(String),
    Group(String),
}

impl Target {
    pub fn session_key(&self) -> String {
        match self {
            Target::C2c(id) => format!("qq:c2c:{id}"),
            Target::Group(id) => format!("qq:group:{id}"),
        }
    }

    /// 从 "qq:c2c:<openid>" / "qq:group:<gid>" 解析
    pub fn parse(s: &str) -> Option<Target> {
        if let Some(id) = s.strip_prefix("qq:c2c:") {
            Some(Target::C2c(id.to_string()))
        } else if let Some(id) = s.strip_prefix("qq:group:") {
            Some(Target::Group(id.to_string()))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct Inbound {
    pub target: Target,
    pub msg_id: String,
    pub content: String,
    /// 发送者标识（c2c: user_openid；群: author.member_openid），用于主人白名单
    pub sender: String,
    /// Some(...) = 审批/选择题按钮点击（INTERACTION_CREATE）
    pub click: Option<crate::approve::Click>,
}

/// 入站防抖缓冲：发送者 key → (到期时刻, 合并中的 Inbound)
type PendingInbound = HashMap<String, (tokio::time::Instant, Inbound)>;

/// 该消息是否可进防抖缓冲：控制命令（/stop 等）与带附件消息直接放行（学 OpenClaw inbound debounce）
fn inbound_bufferable(content: &str, has_media: bool) -> bool {
    !has_media && !content.starts_with('/')
}

fn queue_inbound(pending: &mut PendingInbound, key: String, inb: Inbound, debounce: Duration) {
    let deadline = tokio::time::Instant::now() + debounce;
    match pending.get_mut(&key) {
        Some((d, prev)) => {
            prev.content.push('\n');
            prev.content.push_str(&inb.content);
            prev.msg_id = inb.msg_id; // 用最新一条的 msg_id 回帖/线程
            prev.sender = inb.sender;
            *d = deadline;
        }
        None => {
            pending.insert(key, (deadline, inb));
        }
    }
}

async fn flush_pending(pending: &mut PendingInbound, key: &str, tx: &Sender<Inbound>) {
    if let Some((_, inb)) = pending.remove(key) {
        let _ = tx.send(inb).await;
    }
}

pub struct QqClient {
    cfg: QqCfg,
    http: reqwest::Client,
    token: StdMutex<(String, i64)>,
    seq: AtomicU64,
    /// 打字提示：C2C openid → 最近一条入站 msg_id（input_notify 是回复型消息，必须带 msg_id）
    typing_msg: StdMutex<HashMap<String, String>>,
    /// 打字提示最近发送时刻（debounce，默认 50s 才重发）
    typing_sent: StdMutex<HashMap<String, std::time::Instant>>,
    /// 正在处理中的 C2C 用户（后台刷新任务每 debounce 秒续发；回复时移出）
    typing_active: StdMutex<HashSet<String>>,
    /// 入站 msg_id 去重（学 OpenClaw inbound dedupe）：QQ 重连后服务端可能重推同一条消息；
    /// 20 分钟窗口、上限 5000 条。命中重推直接忽略，不再起第二回合。
    inbound_seen: StdMutex<(HashSet<String>, std::collections::VecDeque<(String, std::time::Instant)>)>,
}

impl QqClient {
    pub fn new(cfg: QqCfg) -> Self {
        QqClient {
            cfg,
            http: reqwest::Client::new(),
            token: StdMutex::new((String::new(), 0)),
            seq: AtomicU64::new(1),
            typing_msg: StdMutex::new(HashMap::new()),
            typing_sent: StdMutex::new(HashMap::new()),
            typing_active: StdMutex::new(HashSet::new()),
            inbound_seen: StdMutex::new((HashSet::new(), std::collections::VecDeque::new())),
        }
    }

    /// 入站去重：同一 msg_id 20 分钟内只接受一次（空 msg_id 不去重）。
    fn inbound_accept(&self, msg_id: &str) -> bool {
        if msg_id.is_empty() {
            return true;
        }
        const WINDOW: Duration = Duration::from_secs(20 * 60);
        const CAP: usize = 5000;
        let now = std::time::Instant::now();
        let mut g = self.inbound_seen.lock().unwrap();
        while let Some((_, t)) = g.1.front() {
            if now.duration_since(*t) > WINDOW || g.1.len() > CAP {
                if let Some((id, _)) = g.1.pop_front() {
                    g.0.remove(&id);
                }
            } else {
                break;
            }
        }
        if g.0.contains(msg_id) {
            tracing::warn!(msg_id, "QQ 入站消息重推（同 msg_id），忽略");
            return false;
        }
        g.0.insert(msg_id.to_string());
        g.1.push_back((msg_id.to_string(), now));
        true
    }

    async fn access_token(&self) -> Result<String> {
        {
            let t = self.token.lock().unwrap();
            if !t.0.is_empty() && t.1 - 60 > unix() {
                return Ok(t.0.clone());
            }
        }
        let v: Value = self
            .http
            .post(self.cfg.token_url())
            .json(&json!({ "appId": self.cfg.app_id, "clientSecret": self.cfg.client_secret }))
            .send()
            .await?
            .json()
            .await?;
        let tok = v["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("取 token 失败: {v}"))?
            .to_string();
        let exp = v["expires_in"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .or_else(|| v["expires_in"].as_i64())
            .unwrap_or(7200);
        *self.token.lock().unwrap() = (tok.clone(), unix() + exp);
        Ok(tok)
    }

    pub async fn send(&self, target: &Target, msg_id: &str, content: &str) -> Result<()> {
        self.typing_end(target);
        let token = self.access_token().await?;
        let url = match target {
            Target::C2c(openid) => format!("{}/v2/users/{openid}/messages", self.cfg.api_base()),
            Target::Group(gid) => format!("{}/v2/groups/{gid}/messages", self.cfg.api_base()),
        };
        // markdown 感知切块（代码块闭合/重开、表格重复表头、(i/n) 序号，照 Hermes chunk_markdown_message）
        for chunk in chunk_markdown(content, self.cfg.chunk_chars_val()) {
            let mut body = json!({
                "markdown": {"content": chunk},
                "msg_type": 2,
                "msg_seq": self.seq.fetch_add(1, Ordering::SeqCst),
            });
            // msg_id 为空 = 主动消息（cron 推送等），不带 msg_id 字段
            if !msg_id.is_empty() {
                body["msg_id"] = json!(msg_id);
            }
            let resp = self
                .http
                .post(&url)
                .header("Authorization", format!("QQBot {token}"))
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            let txt = resp.text().await?;
            if !status.is_success() {
                // 降级：markdown 被拒 → 同一块按纯文本（msg_type=0, strip_markdown）重发一次
                tracing::warn!("QQ markdown 发送失败 {status}，降级纯文本: {txt}");
                let mut fb = json!({
                    "content": strip_markdown(&chunk),
                    "msg_type": 0,
                    "msg_seq": self.seq.fetch_add(1, Ordering::SeqCst),
                });
                if !msg_id.is_empty() {
                    fb["msg_id"] = json!(msg_id);
                }
                let r2 = self
                    .http
                    .post(&url)
                    .header("Authorization", format!("QQBot {token}"))
                    .json(&fb)
                    .send()
                    .await?;
                let s2 = r2.status();
                if !s2.is_success() {
                    tracing::warn!("QQ 纯文本降级也失败 {s2}: {}", r2.text().await.unwrap_or_default());
                }
            }
            let d = self.cfg.chunk_delay_ms();
            if d > 0 {
                tokio::time::sleep(Duration::from_millis(d)).await;
            }
        }
        Ok(())
    }

    /// 给单聊用户发 QQ「对方正在输入…」提示（msg_type=6 input_notify，仅 C2C，需最近入站 msg_id）。
    /// input_second=60 秒后自动消失，debounce 50s 内不重复发（Hermes qqbot 同款参数）。
    pub async fn send_typing(&self, openid: &str) {
        if !self.cfg.typing_enabled() {
            return;
        }
        let msg_id = match self.typing_msg.lock().unwrap().get(openid).cloned() {
            Some(m) if !m.is_empty() => m,
            _ => return,
        };
        {
            let sent = self.typing_sent.lock().unwrap();
            if let Some(at) = sent.get(openid) {
                if at.elapsed().as_secs_f64() < self.cfg.typing_debounce_seconds() {
                    return;
                }
            }
        }
        let token = match self.access_token().await {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("QQ typing 取 token 失败: {e:#}");
                return;
            }
        };
        let url = format!("{}/v2/users/{openid}/messages", self.cfg.api_base());
        let body = json!({
            "msg_type": 6,
            "msg_id": msg_id,
            "input_notify": { "input_type": 1, "input_second": self.cfg.typing_seconds() },
            "msg_seq": self.seq.fetch_add(1, Ordering::SeqCst),
        });
        match self
            .http
            .post(&url)
            .header("Authorization", format!("QQBot {token}"))
            .json(&body)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                self.typing_sent
                    .lock()
                    .unwrap()
                    .insert(openid.to_string(), std::time::Instant::now());
                tracing::debug!("QQ 已发打字提示: {openid}");
            }
            Ok(r) => {
                let st = r.status();
                let txt = r.text().await.unwrap_or_default();
                tracing::debug!("QQ 打字提示失败 {st}: {}", txt.chars().take(200).collect::<String>());
            }
            Err(e) => tracing::debug!("QQ 打字提示请求失败: {e:#}"),
        }
    }

    /// 某 C2C 用户开始处理：记住入站 msg_id、加入刷新集合、立刻发一次打字提示
    fn typing_begin(self: &std::sync::Arc<Self>, openid: &str, msg_id: &str) {
        if !self.cfg.typing_enabled() {
            return;
        }
        {
            let mut m = self.typing_msg.lock().unwrap();
            if m.len() > 256 {
                m.clear();
            }
            m.insert(openid.to_string(), msg_id.to_string());
        }
        self.typing_active.lock().unwrap().insert(openid.to_string());
        let this = self.clone();
        let u = openid.to_string();
        tokio::spawn(async move { this.send_typing(&u).await; });
    }

    /// 开始正式回复：移出刷新集合（打字提示会随消息到达自然消失）
    fn typing_end(&self, target: &Target) {
        if let Target::C2c(openid) = target {
            self.typing_active.lock().unwrap().remove(openid);
        }
    }

    /// 上传并发送富媒体（图片/视频/语音/文件）：≤5MB 直传 base64；>5MB 走分片上传
    /// （upload_prepare → PUT 分片到预签名 URL → upload_part_finish → files{upload_id} 合并）
    /// 拿到 file_info 后 msg_type=7 发送。分片流程照 Hermes qqbot/chunked_upload.py 移植。
    pub async fn send_media(&self, target: &Target, msg_id: &str, path: &str) -> Result<()> {
        self.typing_end(target);
        use base64::Engine as _;
        let data = std::fs::read(path).with_context(|| format!("读附件 {path}"))?;
        if data.is_empty() {
            return Err(anyhow!("附件为空: {path}"));
        }
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let file_type = match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" => 1, // 图片
            "mp4" => 2,                                   // 视频
            "silk" | "amr" => 3,                          // 语音
            _ => 4,                                       // 文件
        };
        let token = self.access_token().await?;
        let base = match target {
            Target::C2c(openid) => format!("{}/v2/users/{openid}", self.cfg.api_base()),
            Target::Group(gid) => format!("{}/v2/groups/{gid}", self.cfg.api_base()),
        };
        // 二进制直传必须带 file_name，否则 QQ 端显示的文件名是随机/未命名
        let file_name = path.rsplit('/').next().unwrap_or("file").to_string();
        let file_info = if data.len() > self.cfg.chunked_upload_threshold_bytes() {
            self.chunked_upload(&base, path, file_type, &file_name).await?
        } else {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
            let up: Value = self
                .http
                .post(format!("{base}/files"))
                .header("Authorization", format!("QQBot {token}"))
                .json(&json!({ "file_type": file_type, "file_name": file_name, "file_data": b64, "srv_send_msg": false }))
                .send()
                .await?
                .json()
                .await?;
            let fi = up.get("file_info").cloned().unwrap_or(Value::Null);
            if fi.is_null() {
                return Err(anyhow!("QQ 富媒体上传失败: {up}"));
            }
            fi
        };
        let send_url = format!("{base}/messages");
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let mut body = json!({
            "msg_type": 7,
            "media": { "file_info": file_info },
            "msg_seq": seq,
        });
        if !msg_id.is_empty() {
            body["msg_id"] = json!(msg_id);
        }
        let resp = self
            .http
            .post(&send_url)
            .header("Authorization", format!("QQBot {token}"))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("QQ 富媒体发送失败 {status}: {txt}"));
        }
        tracing::info!("QQ 已发送附件: {path}");
        Ok(())
    }

    /// 发送带内联按钮键盘的消息：markdown 正文 + msg_type=2 + keyboard（按钮最多 6 个，每行 3 个）
    /// buttons: (label, data, style 0灰/1蓝)
    pub async fn send_keyboard_buttons(
        &self,
        target: &Target,
        msg_id: &str,
        content: &str,
        buttons: &[(&str, &str, i32)],
    ) -> Result<()> {
        let token = self.access_token().await?;
        let url = match target {
            Target::C2c(openid) => format!("{}/v2/users/{openid}/messages", self.cfg.api_base()),
            Target::Group(gid) => format!("{}/v2/groups/{gid}/messages", self.cfg.api_base()),
        };
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let mut rows: Vec<Value> = Vec::new();
        for (ri, chunk) in buttons.chunks(3).enumerate() {
            let mut row_btns: Vec<Value> = Vec::new();
            for (bi, (label, data, style)) in chunk.iter().enumerate() {
                let label: String = label.chars().take(12).collect();
                row_btns.push(json!({
                    "id": format!("b{}_{}", ri, bi),
                    "render_data": {"label": label, "visited_label": format!("已选"), "style": style},
                    "action": {"type": 1, "data": data, "permission": {"type": 2}, "click_limit": 1},
                    "group_id": "grp"
                }));
            }
            rows.push(json!({ "buttons": row_btns }));
        }
        let keyboard = json!({ "content": { "rows": rows } });
        let mut body = json!({
            "markdown": {"content": content},
            "msg_type": 2,
            "msg_seq": seq,
            "keyboard": keyboard,
        });
        if !msg_id.is_empty() {
            body["msg_id"] = json!(msg_id);
        }
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("QQBot {token}"))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            tracing::warn!("QQ 按钮消息发送失败 {status}: {txt}");
        }
        Ok(())
    }

    /// 审批卡：允许一次 / 始终允许 / 拒绝 三个按钮
    pub async fn send_keyboard(&self, target: &Target, msg_id: &str, content: &str) -> Result<()> {
        self.send_keyboard_buttons(
            target,
            msg_id,
            content,
            &[
                ("✅ 允许一次", "approve:allow-once", 1),
                ("⭐ 始终允许", "approve:allow-always", 1),
                ("❌ 拒绝", "approve:deny", 0),
            ],
        )
        .await
    }

    /// ask_user 选择题：正文编号列全选项 + 编号按钮（2-6 个）。
    /// 按钮 label 只放数字（QQ 内联按钮宽度很窄，放完整选项会被截断成「先只加一个每…」）；
    /// 点击仍回 ask:{i}，完整选项文本在正文里可读。
    pub async fn send_ask(
        &self,
        target: &Target,
        msg_id: &str,
        question: &str,
        options: &[String],
    ) -> Result<()> {
        let content = ask_content(question, options);
        let shown: Vec<&String> = options.iter().take(6).collect();
        let data: Vec<(String, String, i32)> = shown
            .iter()
            .enumerate()
            .map(|(i, _)| (format!("{}", i + 1), format!("ask:{i}"), 1))
            .collect();
        let refs: Vec<(&str, &str, i32)> = data
            .iter()
            .map(|(l, d, s)| (l.as_str(), d.as_str(), *s))
            .collect();
        self.send_keyboard_buttons(target, msg_id, &content, &refs).await
    }

    /// 大文件分片上传：upload_prepare → 逐片 PUT 预签名 URL + upload_part_finish → files 合并
    /// 返回 file_info。错误码：40093002 = upload_prepare 日额度；40093001 = part_finish 可重试。
    async fn chunked_upload(&self, base: &str, path: &str, file_type: i64, file_name: &str) -> Result<Value> {
        use md5::{Digest, Md5};
        use sha1::Sha1;
        // 一趟读盘算 md5 + sha1 + md5_10m（前 10002432 字节的 md5；≤10MB 时即全文件 md5）
        let (size, md5_hex, sha1_hex, md5_10m) = {
            let p = path.to_string();
            tokio::task::spawn_blocking(move || -> Result<(u64, String, String, String)> {
                let mut f = std::fs::File::open(&p).with_context(|| format!("读附件 {p}"))?;
                let mut m5 = Md5::new();
                let mut s1 = Sha1::new();
                let mut m10 = Md5::new();
                let mut buf = vec![0u8; 65536];
                let mut total: u64 = 0;
                loop {
                    let n = std::io::Read::read(&mut f, &mut buf)?;
                    if n == 0 {
                        break;
                    }
                    m5.update(&buf[..n]);
                    s1.update(&buf[..n]);
                    if total < MD5_10M_SIZE {
                        let take = ((MD5_10M_SIZE - total) as usize).min(n);
                        m10.update(&buf[..take]);
                    }
                    total += n as u64;
                }
                let full = format!("{:x}", m5.finalize());
                let m10h = if total > MD5_10M_SIZE { format!("{:x}", m10.finalize()) } else { full.clone() };
                Ok((total, full, format!("{:x}", s1.finalize()), m10h))
            })
            .await??
        };
        let token = self.access_token().await?;
        let auth = format!("QQBot {token}");
        // 1. upload_prepare
        let prep: Value = self
            .http
            .post(format!("{base}/upload_prepare"))
            .header("Authorization", &auth)
            .json(&json!({
                "file_type": file_type, "file_name": file_name, "file_size": size,
                "md5": md5_hex, "sha1": sha1_hex, "md5_10m": md5_10m
            }))
            .send()
            .await?
            .json()
            .await?;
        let src = if prep.get("data").map(|d| d.is_object()).unwrap_or(false) { prep["data"].clone() } else { prep.clone() };
        // QQ 接口的数字字段有时是字符串（"10485760"），统一容错解析
        fn jnum(v: &Value) -> u64 {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                .unwrap_or(0)
        }
        let upload_id = match &src["upload_id"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if upload_id.is_empty() {
            let s = src.to_string();
            if s.contains("40093002") {
                return Err(anyhow!("QQ 分片上传日额度已用完（upload_prepare 40093002）: {s}"));
            }
            return Err(anyhow!("upload_prepare 失败: {s}"));
        }
        let block_size = jnum(&src["block_size"]) as usize;
        let parts = src["parts"].as_array().cloned().unwrap_or_default();
        if block_size == 0 || parts.is_empty() {
            return Err(anyhow!("upload_prepare 响应缺 block_size/parts: {src}"));
        }
        let retry_timeout = src["retry_timeout"]
            .as_f64()
            .or_else(|| src["retry_timeout"].as_str().and_then(|s| s.parse::<f64>().ok()))
            .unwrap_or(self.cfg.part_retry_timeout_seconds() as f64)
            .min(600.0);
        tracing::info!(
            "QQ 分片上传开始: {file_name} {} 字节, block={} 片数={}",
            size, block_size, parts.len()
        );
        // 2. 逐片上传
        for (i, part) in parts.iter().enumerate() {
            let idx = {
                let a = jnum(&part["part_index"]);
                let b = jnum(&part["index"]);
                if a > 0 { a } else if b > 0 { b } else { (i + 1) as u64 }
            } as usize;
            let url = part["presigned_url"].as_str().or(part["url"].as_str()).unwrap_or("").to_string();
            if url.is_empty() || idx == 0 {
                return Err(anyhow!("分片信息缺 url/index: {part}"));
            }
            let pblock = {
                let b = jnum(&part["block_size"]) as usize;
                if b > 0 { b } else { block_size }
            };
            let offset = (idx - 1) * block_size;
            let length = pblock.min((size as usize).saturating_sub(offset));
            let chunk = {
                let p = path.to_string();
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let mut f = std::fs::File::open(&p)?;
                    use std::io::{Read, Seek, SeekFrom};
                    f.seek(SeekFrom::Start(offset as u64))?;
                    let mut b = vec![0u8; length];
                    f.read_exact(&mut b).context("读分片字节")?;
                    Ok(b)
                })
                .await??
            };
            let part_md5 = format!("{:x}", Md5::digest(&chunk));
            // 2a. PUT 到预签名 URL（2 次重试，间隔 1s/2s）
            let mut last_err = String::new();
            let mut put_ok = false;
            for attempt in 0..3u64 {
                match self.http.put(&url).header("Content-Length", chunk.len().to_string()).body(chunk.clone()).send().await {
                    Ok(r) if r.status().is_success() => {
                        put_ok = true;
                        break;
                    }
                    Ok(r) => last_err = format!("HTTP {}", r.status()),
                    Err(e) => last_err = e.to_string(),
                }
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
            }
            if !put_ok {
                return Err(anyhow!("分片 {idx}/{} PUT 失败: {last_err}", parts.len()));
            }
            // 2b. upload_part_finish（40093001 可重试，1s 间隔，直到 retry_timeout）
            let started = std::time::Instant::now();
            loop {
                let r = self
                    .http
                    .post(format!("{base}/upload_part_finish"))
                    .header("Authorization", &auth)
                    .json(&json!({ "upload_id": upload_id, "part_index": idx, "block_size": length, "md5": part_md5 }))
                    .send()
                    .await?
                    .text()
                    .await
                    .unwrap_or_default();
                let ok = serde_json::from_str::<Value>(&r)
                    .ok()
                    .and_then(|v| v.get("errcode").and_then(|e| e.as_i64()).map(|e| e == 0))
                    .unwrap_or(!r.contains("40093001") && !r.contains("\"code\""));
                // 简化判断：响应里含 40093001 → 可重试；否则有 errcode 非 0 / code 存在 → 失败；否则视为成功
                if ok {
                    break;
                }
                if r.contains("40093001") && started.elapsed().as_secs_f64() < retry_timeout {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                return Err(anyhow!("upload_part_finish {idx} 失败: {}", r.chars().take(200).collect::<String>()));
            }
            tracing::info!("QQ 分片 {idx}/{} 完成 ({} 字节)", parts.len(), length);
        }
        // 3. files{upload_id} 合并（2 次重试，间隔 2s/4s）
        let mut last_err = String::new();
        for attempt in 0..3u64 {
            let resp = self
                .http
                .post(format!("{base}/files"))
                .header("Authorization", &auth)
                .json(&json!({ "upload_id": upload_id }))
                .send()
                .await;
            match resp {
                Ok(r) => {
                    let status = r.status();
                    let txt = r.text().await.unwrap_or_default();
                    if status.is_success() {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            let d = if v.get("data").map(|x| x.is_object()).unwrap_or(false) { &v["data"] } else { &v };
                            let fi = d.get("file_info").cloned().unwrap_or(v.get("file_info").cloned().unwrap_or(Value::Null));
                            if !fi.is_null() {
                                tracing::info!("QQ 分片上传合并完成: {file_name}");
                                return Ok(fi);
                            }
                        }
                        last_err = format!("响应缺 file_info: {}", txt.chars().take(200).collect::<String>());
                    } else {
                        last_err = format!("{status}: {}", txt.chars().take(200).collect::<String>());
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
            }
        }
        Err(anyhow!("分片合并(complete)失败: {last_err}"))
    }

    /// 下载消息里的附件（图片/文件/语音等），落盘并返回给模型的提示文本
    async fn collect_attachments(&self, attachments: &Value, msg_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(arr) = attachments.as_array() else {
            return out;
        };
        for (i, a) in arr.iter().enumerate() {
            let url = a["url"].as_str().unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let ctype = a["content_type"].as_str().unwrap_or("");
            let fname = a["filename"].as_str().unwrap_or("");
            let label = if ctype.starts_with("image/") || fname.ends_with(".jpg") || fname.ends_with(".png") {
                "图片"
            } else if ctype.starts_with("audio/") || ctype == "voice" {
                "语音"
            } else if ctype.starts_with("video/") {
                "视频"
            } else {
                "文件"
            };
            match self.fetch_attachment(url, ctype, fname, msg_id, i).await {
                Ok(p) => {
                    tracing::info!("QQ {label} 已保存: {}（{}）", p.display(), fname);
                    out.push(format!("[用户发送了{label}（{fname}），已保存到: {}]", p.display()));
                }
                Err(e) => {
                    tracing::warn!("QQ 附件下载失败: {e}");
                    out.push(format!("[用户发送了{label}（{fname}），但下载失败: {e}]"));
                }
            }
        }
        out
    }

    async fn fetch_attachment(
        &self,
        url: &str,
        ctype: &str,
        fname: &str,
        msg_id: &str,
        idx: usize,
    ) -> Result<std::path::PathBuf> {
        let raw = self
            .http
            .get(url)
            .send()
            .await
            .context("下载附件")?
            .error_for_status()?
            .bytes()
            .await
            .context("读取附件")?;
        let ext = ext_for(ctype, fname, &raw);
        let dir = crate::config::data_dir().join("media").join("qq");
        std::fs::create_dir_all(&dir)?;
        let mut safe: String = msg_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        safe.push_str(&format!("_{idx}"));
        let path = dir.join(format!("{safe}.{ext}"));
        std::fs::write(&path, &raw)?;
        Ok(path)
    }

    pub async fn run(self: std::sync::Arc<Self>, tx: Sender<Inbound>) -> Result<()> {
        // 打字提示续期：QQ input_notify 60s 自动消失，每 debounce（默认 50s）给仍在处理的用户重发
        {
            let this = self.clone();
            tokio::spawn(async move {
                loop {
                    let wait = this.cfg.typing_debounce_seconds().max(1.0);
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    let users: Vec<String> =
                        this.typing_active.lock().unwrap().iter().cloned().collect();
                    for u in users {
                        if !this.typing_active.lock().unwrap().contains(&u) {
                            continue; // 期间已回复完毕
                        }
                        this.send_typing(&u).await;
                    }
                }
            });
        }
        loop {
            if let Err(e) = self.run_once(tx.clone()).await {
                tracing::error!("QQ ws 断开: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(self.cfg.reconnect_backoff_seconds())).await;
        }
    }

    async fn run_once(self: &std::sync::Arc<Self>, tx: Sender<Inbound>) -> Result<()> {
        let token = self.access_token().await?;
        let url = match self.cfg.gateway_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => u.to_string(),
            None => {
                let gw: Value = self
                    .http
                    .get(format!("{}/gateway", self.cfg.api_base()))
                    .header("Authorization", format!("QQBot {token}"))
                    .send()
                    .await?
                    .json()
                    .await?;
                gw["url"]
                    .as_str()
                    .unwrap_or("wss://api.sgroup.qq.com/websocket")
                    .to_string()
            }
        };
        tracing::info!("连接 QQ 网关 {url}");
        let (ws, _) = connect_async(&url).await.context("ws connect")?;
        let (mut write, mut read) = ws.split();
        let mut seq: Option<u64> = None;
        let mut hb: Option<tokio::time::Interval> = None;
        // 入站防抖（学 OpenClaw inbound debounce）：同一发送者窗口内连发的纯文本合并成一回合
        let debounce = Duration::from_millis(self.cfg.debounce_ms());
        let mut pending: PendingInbound = HashMap::new();

        loop {
            let tick = async {
                match hb.as_mut() {
                    Some(iv) => {
                        iv.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let next_deadline = pending.values().map(|(d, _)| *d).min();
            let debounce_tick = async move {
                match next_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = tick => {
                    let payload = json!({"op": 1, "d": seq});
                    write.send(WsMessage::Text(payload.to_string().into())).await?;
                }
                _ = debounce_tick => {
                    // 到期：把静默窗口已到的待合并消息吐出去
                    let now = tokio::time::Instant::now();
                    let due: Vec<String> = pending
                        .iter()
                        .filter(|(_, (d, _))| *d <= now)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in due {
                        flush_pending(&mut pending, &k, &tx).await;
                    }
                }
                msg = read.next() => {
                    let Some(msg) = msg else { break; };
                    let msg = msg?;
                    let txt = match msg {
                        WsMessage::Text(t) => t.to_string(),
                        WsMessage::Close(_) => break,
                        _ => continue,
                    };
                    let v: Value = match serde_json::from_str(&txt) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    match v["op"].as_u64() {
                        Some(10) => {
                            let interval = v["d"]["heartbeat_interval"].as_u64().unwrap_or(41250);
                            let mut iv = tokio::time::interval(Duration::from_millis(interval));
                            iv.tick().await; // 跳过立即 tick
                            hb = Some(iv);
                            let identify = json!({
                                "op": 2,
                                "d": {
                                    "token": format!("QQBot {token}"),
                                    "intents": INTENT_GROUP_AND_C2C,
                                    "shard": [0, 1],
                                    "properties": {"$os": "linux", "$browser": "lyzbot", "$device": "lyzbot"}
                                }
                            });
                            write.send(WsMessage::Text(identify.to_string().into())).await?;
                        }
                        Some(0) => {
                            if let Some(s) = v["s"].as_u64() {
                                seq = Some(s);
                            }
                            let t = v["t"].as_str().unwrap_or("");
                            match t {
                                "C2C_MESSAGE_CREATE" => {
                                    let openid = v["d"]["author"]["user_openid"].as_str().unwrap_or("").to_string();
                                    let msg_id = v["d"]["id"].as_str().unwrap_or("").to_string();
                                    if !self.inbound_accept(&msg_id) {
                                        continue; // 重推的同 msg_id 消息，忽略
                                    }
                                    let mut content = clean_content(v["d"]["content"].as_str().unwrap_or(""));
                                    let media = self.collect_attachments(&v["d"]["attachments"], &msg_id).await;
                                    if !media.is_empty() {
                                        if !content.is_empty() {
                                            content.push('\n');
                                        }
                                        content.push_str(&media.join("\n"));
                                    }
                                    if !openid.is_empty() && !content.is_empty() {
                                        self.typing_begin(&openid, &msg_id);
                                        let key = format!("c2c:{openid}");
                                        let buf = !debounce.is_zero() && inbound_bufferable(&content, !media.is_empty());
                                        let inb = Inbound { target: Target::C2c(openid.clone()), msg_id, content, sender: openid, click: None };
                                        if buf {
                                            queue_inbound(&mut pending, key, inb, debounce);
                                        } else {
                                            // 立即消息先把这个发送者待合并的吐掉，保持顺序
                                            flush_pending(&mut pending, &key, &tx).await;
                                            let _ = tx.send(inb).await;
                                        }
                                    }
                                }
                                "GROUP_AT_MESSAGE_CREATE" => {
                                    let gid = v["d"]["group_openid"].as_str().unwrap_or("").to_string();
                                    let member = v["d"]["author"]["member_openid"].as_str().unwrap_or("").to_string();
                                    let msg_id = v["d"]["id"].as_str().unwrap_or("").to_string();
                                    if !self.inbound_accept(&msg_id) {
                                        continue;
                                    }
                                    let mut content = clean_content(v["d"]["content"].as_str().unwrap_or(""));
                                    let media = self.collect_attachments(&v["d"]["attachments"], &msg_id).await;
                                    if !media.is_empty() {
                                        if !content.is_empty() {
                                            content.push('\n');
                                        }
                                        content.push_str(&media.join("\n"));
                                    }
                                    if !gid.is_empty() && !content.is_empty() {
                                        let key = format!("g:{gid}:{member}");
                                        let buf = !debounce.is_zero() && inbound_bufferable(&content, !media.is_empty());
                                        let inb = Inbound { target: Target::Group(gid), msg_id, content, sender: member, click: None };
                                        if buf {
                                            queue_inbound(&mut pending, key, inb, debounce);
                                        } else {
                                            flush_pending(&mut pending, &key, &tx).await;
                                            let _ = tx.send(inb).await;
                                        }
                                    }
                                }
                                "INTERACTION_CREATE" => {
                                    // 审批按钮点击：先快速 ACK（PUT /interactions/{id} {"code":0}），
                                    // 否则 QQ 客户端会提示「请求第三方失败」
                                    let d = &v["d"];
                                    let iid = d["id"].as_str().unwrap_or("").to_string();
                                    if !iid.is_empty() {
                                        let tk = self.access_token().await.unwrap_or_default();
                                        match self
                                            .http
                                            .put(format!("{}/interactions/{iid}", self.cfg.api_base()))
                                            .header("Authorization", format!("QQBot {tk}"))
                                            .json(&json!({"code": 0}))
                                            .send()
                                            .await
                                        {
                                            Ok(r) if !r.status().is_success() => {
                                                tracing::warn!("interaction ACK 失败: {}", r.status())
                                            }
                                            Err(e) => tracing::warn!("interaction ACK 失败: {e}"),
                                            _ => {}
                                        }
                                    }
                                    let button_data = d["data"]["resolved"]["button_data"].as_str().unwrap_or("");
                                    let chat_type = d["chat_type"].as_i64().unwrap_or(0);
                                    let click = crate::approve::parse_button_data(button_data);
                                    let target = if chat_type == 1 {
                                        let gid = d["group_openid"].as_str().unwrap_or("");
                                        if gid.is_empty() { None } else { Some(Target::Group(gid.to_string())) }
                                    } else {
                                        let openid = d["user_openid"].as_str().unwrap_or("");
                                        if openid.is_empty() { None } else { Some(Target::C2c(openid.to_string())) }
                                    };
                                    tracing::info!("按钮点击: button_data={button_data} chat_type={chat_type} -> {click:?}");
                                    if let (Some(c), Some(t)) = (click, target) {
                                        let sender = d["user_openid"]
                                            .as_str()
                                            .or_else(|| d["group_member_openid"].as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let _ = tx.send(Inbound { target: t, msg_id: String::new(), content: String::new(), sender, click: Some(c) }).await;
                                    }
                                }
                                "READY" => tracing::info!("QQ 网关就绪"),
                                _ => {}
                            }
                        }
                        Some(7) | Some(9) => break, // 重连 / 会话失效
                        _ => {}
                    }
                }
            }
        }
        // 断线重连前把还没到期的防抖缓冲吐出去，避免消息丢失
        let keys: Vec<String> = pending.keys().cloned().collect();
        for k in keys {
            flush_pending(&mut pending, &k, &tx).await;
        }
        Ok(())
    }
}

/// ask_user 正文：❓问题 + 编号列出完整选项（按钮只显示数字，正文承载全文防窄按钮截断）
fn ask_content(question: &str, options: &[String]) -> String {
    let q: String = question.chars().take(300).collect();
    let mut content = format!("❓ {q}");
    for (i, o) in options.iter().take(6).enumerate() {
        let o: String = o.chars().take(80).collect();
        content.push_str(&format!("\n{}. {o}", i + 1));
    }
    content
}

fn clean_content(s: &str) -> String {
    s.trim().trim_start_matches(|c: char| c == ' ' || c == '\u{a0}').to_string()
}

/// 决定附件扩展名：优先 content_type，其次 filename 后缀，最后按文件头嗅探
fn ext_for(ctype: &str, fname: &str, data: &[u8]) -> &'static str {
    match ctype.to_ascii_lowercase().as_str() {
        "image/png" | "image/x-png" => return "png",
        "image/jpeg" | "image/jpg" => return "jpg",
        "image/gif" => return "gif",
        "image/webp" => return "webp",
        "audio/amr" => return "amr",
        "audio/mpeg" | "audio/mp3" => return "mp3",
        "audio/wav" | "audio/x-wav" => return "wav",
        "video/mp4" => return "mp4",
        "application/pdf" => return "pdf",
        "text/plain" => return "txt",
        _ => {}
    }
    let lower = fname.to_ascii_lowercase();
    if let Some(dot) = lower.rfind('.') {
        let ext = &lower[dot + 1..];
        match ext {
            "png" => return "png",
            "jpg" | "jpeg" => return "jpg",
            "gif" => return "gif",
            "webp" => return "webp",
            "pdf" => return "pdf",
            "mp4" => return "mp4",
            "mp3" => return "mp3",
            "amr" => return "amr",
            "wav" => return "wav",
            "txt" | "csv" | "md" | "json" | "tsv" | "zip" | "gz" | "tar" => {
                return match ext {
                    "csv" => "csv",
                    "md" => "md",
                    "json" => "json",
                    "tsv" => "tsv",
                    "zip" => "zip",
                    "gz" => "gz",
                    "tar" => "tar",
                    _ => "txt",
                }
            }
            _ => {}
        }
    }
    sniff_ext(data)
}

fn sniff_ext(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if data.starts_with(b"GIF8") {
        "gif"
    } else if data.starts_with(b"%PDF") {
        "pdf"
    } else if data.len() > 12 && &data[4..8] == b"ftyp" {
        "mp4"
    } else if data.starts_with(b"#!AMR") {
        "amr"
    } else if data.starts_with(b"PK\x03\x04") {
        "zip"
    } else {
        "bin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_inb(content: &str, id: &str) -> Inbound {
        Inbound {
            target: Target::C2c("u1".into()),
            msg_id: id.into(),
            content: content.into(),
            sender: "u1".into(),
            click: None,
        }
    }

    #[test]
    fn inbound_dedupe_ignores_redelivered_msg_id() {
        let cfg: QqCfg = serde_json::from_value(json!({"app_id": "a", "client_secret": "s"})).unwrap();
        let c = QqClient::new(cfg);
        assert!(c.inbound_accept("m1"));
        assert!(!c.inbound_accept("m1"), "同 msg_id 重推应被忽略");
        assert!(c.inbound_accept("m2"));
        assert!(c.inbound_accept(""), "空 msg_id 不去重");
        assert!(c.inbound_accept(""), "空 msg_id 不去重（重复也不拦）");
    }

    #[test]
    fn debounce_merges_and_keeps_latest_msg_id() {
        let mut p = PendingInbound::new();
        queue_inbound(&mut p, "c2c:u1".into(), mk_inb("第一句", "id1"), Duration::from_millis(1200));
        assert!(p.contains_key("c2c:u1"));
        queue_inbound(&mut p, "c2c:u1".into(), mk_inb("第二句", "id2"), Duration::from_millis(1200));
        let (_, merged) = p.get("c2c:u1").unwrap();
        assert_eq!(merged.content, "第一句\n第二句");
        assert_eq!(merged.msg_id, "id2");
        // 不同发送者分开缓冲
        let mut i2 = mk_inb("别人", "id3");
        i2.sender = "u2".into();
        queue_inbound(&mut p, "c2c:u2".into(), i2, Duration::from_millis(1200));
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn bufferable_rules_commands_and_media_pass_through() {
        assert!(inbound_bufferable("你好", false));
        assert!(!inbound_bufferable("/stop", false));
        assert!(!inbound_bufferable("看图", true));
    }

    #[test]
    fn ext_for_prefers_content_type_then_filename_then_magic() {
        assert_eq!(ext_for("image/png", "a.bin", b""), "png");
        assert_eq!(ext_for("", "报告.PDF", b""), "pdf");
        assert_eq!(ext_for("application/octet-stream", "noext", b"\x89PNG\r\n\x1a\n.."), "png");
        assert_eq!(ext_for("", "", b"zzz"), "bin");
    }

    #[test]
    fn cleans_content() {
        assert_eq!(clean_content("  hi \u{a0}"), "hi");
    }

    #[test]
    fn ask_content_lists_full_options_by_number() {
        let opts = vec![
            "先只加一个每日任务跑着看，后面再补".to_string(),
            "不动 binlog，用 comet 日志做".to_string(),
        ];
        let c = ask_content("每日任务怎么做？", &opts);
        assert!(c.starts_with("❓ 每日任务怎么做？"));
        assert!(c.contains("\n1. 先只加一个每日任务跑着看，后面再补"), "{c}");
        assert!(c.contains("\n2. 不动 binlog，用 comet 日志做"), "{c}");
        // 选项超 6 个只列前 6
        let many: Vec<String> = (1..=8).map(|i| format!("选项{i}")).collect();
        let c2 = ask_content("q", &many);
        assert!(c2.contains("6. 选项6") && !c2.contains("7. 选项7"), "{c2}");
        // 超长选项被截到 80 字
        let long = vec!["啊".repeat(200)];
        let c3 = ask_content("q", &long);
        assert!(c3.contains(&"啊".repeat(80)) && !c3.contains(&"啊".repeat(81)));
    }

    #[test]
    fn chunk_markdown_short_passthrough() {
        assert_eq!(chunk_markdown("hi", 100), vec!["hi".to_string()]);
    }

    #[test]
    fn chunk_markdown_splits_and_numbers() {
        let s: String = (1..=40).map(|i| format!("行{i} 内容一些文字\n")).collect();
        let chunks = chunk_markdown(&s, 200);
        let n = chunks.len();
        assert!(n > 1, "{n}");
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.ends_with(&format!(" ({}/{})", i + 1, n)), "{c}");
            assert!(c.chars().count() <= 200, "超限: {}", c.chars().count());
        }
        // 每行完整未被拦腰截断
        for c in &chunks {
            for l in c.lines() {
                assert!(!l.is_empty() || c.lines().count() == 1);
            }
        }
    }

    #[test]
    fn chunk_markdown_closes_and_reopens_code_fence() {
        let code: String = (1..=60).map(|i| format!("let x{i} = {i};\n")).collect();
        let s = format!("前文\n```rust\n{code}```\n后文\n");
        let chunks = chunk_markdown(&s, 200);
        assert!(chunks.len() > 1);
        for c in &chunks {
            let fences = c.lines().filter(|l| l.trim_start().starts_with("```")).count();
            assert!(fences % 2 == 0, "fence 不成对: {c}");
        }
        assert!(chunks[1].starts_with("```rust"), "{}", chunks[1]);
    }

    #[test]
    fn chunk_markdown_repeats_table_header() {
        let mut rows = String::new();
        for i in 1..=40 {
            rows.push_str(&format!("| row{i} | val{i} |\n"));
        }
        let s = format!("| name | value |\n|---|---|\n{rows}");
        let chunks = chunk_markdown(&s, 150);
        assert!(chunks.len() > 1);
        assert!(chunks[1].starts_with("| name | value |"), "{}", chunks[1]);
        assert!(chunks[1].contains("|---|---|"), "{}", chunks[1]);
    }

    #[test]
    fn strip_markdown_removes_marks() {
        let s = "**粗** 和 `code` 和 [链接](https://a.b)\n# 标题\n```\nx\n```";
        assert_eq!(strip_markdown(s), "粗 和 code 和 链接\n标题\nx");
    }
}

/// markdown 感知切块（移植自 Hermes gateway/platforms/base_chunking.py 的思路）：
/// - 优先在换行处切，保证不把一行拆散（单行超长时才按字符硬切）
/// - 代码块（```）跨块时旧块自动补 ``` 闭合，下一块以原开 fence 行（含语言标记）重开
/// - 管道表格跨块时下一块重复表头 + 分隔行
/// - 多块时每块末尾加 " (i/n)" 序号
fn chunk_markdown(s: &str, limit: usize) -> Vec<String> {
    if s.chars().count() <= limit {
        return vec![s.to_string()];
    }
    const INDICATOR_RESERVE: usize = 10; // " (12/12)"
    let body_limit = limit.saturating_sub(INDICATOR_RESERVE).max(64);
    let lines: Vec<&str> = s.split_inclusive('\n').collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut in_fence = false;
    let mut fence_open = String::new(); // 开 fence 那一整行（含语言标记与换行）
    let mut table_hdr: Option<(String, String)> = None; // (表头行, 分隔行)
    let mut in_table = false;

    for i in 0..lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // 表头对检测（代码块外）
        if !in_fence && is_table_row(line) && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            table_hdr = Some((line.to_string(), lines[i + 1].to_string()));
            in_table = true;
        }
        if !in_fence && !is_table_row(line) {
            in_table = false; // 空行/普通行/标题都结束表格
        }

        let need = line.chars().count();

        // 放不下 → 收尾当前块，续块加前缀（重开代码块 / 重复表头）
        if !cur.is_empty() && cur_len + need > body_limit {
            if in_fence && !cur.ends_with('\n') {
                cur.push('\n');
            }
            if in_fence {
                cur.push_str("```");
            }
            chunks.push(std::mem::take(&mut cur));
            cur_len = 0;
            if in_fence && !fence_open.is_empty() {
                cur.push_str(&fence_open);
                cur_len += fence_open.chars().count();
            }
            if in_table {
                if let Some((h, sep)) = &table_hdr {
                    cur.push_str(h);
                    cur.push_str(sep);
                    cur_len += h.chars().count() + sep.chars().count();
                }
            }
        }

        if need > body_limit {
            // 单行本身超长：按字符硬切
            for c in line.chars() {
                if cur_len >= body_limit {
                    if in_fence && !cur.ends_with('\n') {
                        cur.push('\n');
                    }
                    if in_fence {
                        cur.push_str("```");
                    }
                    chunks.push(std::mem::take(&mut cur));
                    cur_len = 0;
                    if in_fence && !fence_open.is_empty() {
                        cur.push_str(&fence_open);
                        cur_len += fence_open.chars().count();
                    }
                }
                cur.push(c);
                cur_len += 1;
            }
        } else {
            cur.push_str(line);
            cur_len += need;
        }

        // fence 状态切换（``` 行本身已计入内容）
        if trimmed.starts_with("```") {
            if in_fence {
                in_fence = false;
                fence_open.clear();
            } else {
                in_fence = true;
                let mut fl = line.trim_end().to_string();
                fl.push('\n');
                fence_open = fl;
            }
        }
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    if chunks.len() > 1 {
        let n = chunks.len();
        chunks = chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| format!("{c} ({}/{})", i + 1, n))
            .collect();
    }
    chunks
}

fn is_table_row(l: &str) -> bool {
    l.trim_start().starts_with('|')
}

/// 表格分隔行：| --- | :---: |
fn is_table_sep(l: &str) -> bool {
    let t = l.trim();
    t.starts_with('|')
        && t.contains('-')
        && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t' | '\r'))
}

/// 极简 markdown 剥离：markdown 发送被拒时降级纯文本用（对照 Hermes helpers.strip_markdown）
/// 去 **加粗**、`行内代码`、``` 行、# 标题前缀、[label](url)→label；压连续空行
fn strip_markdown(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            continue; // 去 fence 行，保留块内内容
        }
        let mut l = strip_inline(line);
        let tl = l.trim_start().to_string();
        if tl.starts_with('#') {
            let hashes = tl.len() - tl.trim_start_matches('#').len();
            if (1..=6).contains(&hashes) && tl[hashes..].starts_with(' ') {
                l = tl[hashes..].trim_start().to_string();
            }
        }
        out.push(l);
    }
    let joined = out.join("\n");
    let mut squeezed = String::new();
    let mut nl_run = 0usize;
    for c in joined.chars() {
        if c == '\n' {
            nl_run += 1;
            if nl_run <= 2 {
                squeezed.push(c);
            }
        } else {
            nl_run = 0;
            squeezed.push(c);
        }
    }
    squeezed.trim().to_string()
}

fn strip_inline(s: &str) -> String {
    // 链接 [label](url) → label（不保留 URL，纯文本通道）
    let mut l = s.to_string();
    loop {
        let Some(b) = l.find('[') else { break };
        let Some(mb) = l[b..].find("](") else { break };
        let label_end = b + mb;
        let Some(pc) = l[label_end..].find(')') else { break };
        let label = l[b + 1..label_end].to_string();
        let end = label_end + pc;
        l = format!("{}{}{}", &l[..b], label, &l[end + 1..]);
    }
    l.replace("**", "").replace('`', "")
}

fn unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
