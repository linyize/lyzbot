//! 企业微信「智能机器人」长连接通道（API 模式 / WebSocket）
//!
//! 协议（developer.work.weixin.qq.com/document/path/101463）：
//! - 连 wss://openws.work.weixin.qq.com，先发 aibot_subscribe{bot_id, secret}（有频率保护，别反复发）
//! - 入站 aibot_msg_callback：headers.req_id（回复必须透传）+ body{msgid,chattype,chatid,from.userid,msgtype,text.content}
//! - 出站 aibot_respond_msg：body{msgtype:"stream",stream:{id,finish,content}}，同一 req_id；10 分钟内 finish=true
//! - 心跳 30s 发 {"cmd":"ping"}；每机器人同时只允许 1 条长连接（新连接踢旧连接）

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use crate::channel::chunk_markdown;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc::Sender, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::config::WecomCfg;

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, WsMessage>;

/// 待合并的连发文本（企微客户端把 >4000 字的长消息拆成多条回调；
/// 也把用户快速连发的几条短文本在窗口内合并成一轮，同 Hermes/官方 800ms 行为）
struct PendingBatch {
    /// chattype|chatid|userid：只有同一会话同一人的连发才合并
    key: String,
    target: Target,
    sender: String,
    req_id: String,
    msg_id: String,
    text: String,
    deadline: std::time::Instant,
}

/// 有 deadline 就睡到它，没有就永远 pending（用于 select! 的可选定时分支）
async fn sleep_until_opt(t: Option<std::time::Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending::<()>().await,
    }
}

/// 令牌桶纯函数（可单测）：容量 cap（条/分钟）、已过 elapsed 秒。
/// 返回 (是否可发, 新 tokens, 需等待毫秒)
fn bucket_take(tokens: f64, cap: f64, elapsed: f64) -> (bool, f64, u64) {
    if cap <= 0.0 {
        return (true, tokens, 0);
    }
    let refilled = (tokens + elapsed.max(0.0) * (cap / 60.0)).min(cap);
    if refilled >= 1.0 {
        (true, refilled - 1.0, 0)
    } else {
        let need_s = (1.0 - refilled) / (cap / 60.0);
        (false, refilled, (need_s * 1000.0).ceil() as u64)
    }
}

/// 滑动窗口限速（可单测）：times = 窗口内已打点时刻（秒，升序，调用方先剔除过期项）。
/// 返回 Some(需等待毫秒) 表示已达上限 cap 条；None = 可放行。cap = 0 不限。
fn window_wait(times: &[f64], now: f64, window_s: f64, cap: usize) -> Option<u64> {
    if cap == 0 || times.len() < cap {
        return None;
    }
    let oldest = times[times.len() - cap];
    let wait_s = (oldest + window_s - now).max(0.0);
    Some((wait_s * 1000.0).ceil() as u64)
}

#[derive(Debug, Clone)]
pub enum Target {
    Single(String),
    Group(String),
}

impl Target {
    pub fn session_key(&self) -> String {
        match self {
            Target::Single(u) => format!("wecom:single:{u}"),
            Target::Group(c) => format!("wecom:group:{c}"),
        }
    }

    /// 从 "wecom:single:<userid>" / "wecom:group:<chatid>" 解析
    pub fn parse(s: &str) -> Option<Target> {
        if let Some(id) = s.strip_prefix("wecom:single:") {
            Some(Target::Single(id.to_string()))
        } else if let Some(id) = s.strip_prefix("wecom:group:") {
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
    /// 回调里的 req_id，回复要原样带回
    pub req_id: String,
    pub content: String,
    /// 发送者 userid（企微 from.userid），用于主人白名单
    pub sender: String,
    /// Some(...) = 审批/选择题模板卡片按钮点击
    pub click: Option<crate::approve::Click>,
}

pub struct WecomClient {
    cfg: WecomCfg,
    http: reqwest::Client,
    sink: Mutex<Option<WsSink>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    req_seq: AtomicU64,
    stream_seq: AtomicU64,
    /// 每会话令牌桶：（剩余令牌, 上次补充时刻）
    rate: Mutex<HashMap<String, (f64, std::time::Instant)>>,
    /// 每会话每小时发送打点（秒，自 t0）
    hour: Mutex<HashMap<String, Vec<f64>>>,
    /// 素材上传：分钟桶（剩余令牌, 上次时刻）+ 小时打点
    upload_min: Mutex<(f64, std::time::Instant)>,
    upload_hour: Mutex<Vec<f64>>,
    t0: std::time::Instant,
    /// 已开始正式回复的 req_id（停掉「正在处理」占位刷新）
    replied: Mutex<HashSet<String>>,
    /// req_id → 占位气泡的 stream id（最终回复首片复用该 id，finish=true 覆盖占位内容）
    placeholder: Mutex<HashMap<String, String>>,
    /// req_id → 会话 key（回复限速按会话算）
    req_chat: Mutex<HashMap<String, String>>,
    /// req_id → 目标会话（被动回复名额被卡片/占位/失败占用时改走主动消息 aibot_send_msg）
    req_target: Mutex<HashMap<String, Target>>,
}

impl WecomClient {
    pub fn new(cfg: WecomCfg) -> Self {
        let up_cap = cfg.upload_rate_per_min() as f64;
        WecomClient {
            cfg,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
            sink: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            req_seq: AtomicU64::new(1),
            stream_seq: AtomicU64::new(1),
            rate: Mutex::new(HashMap::new()),
            hour: Mutex::new(HashMap::new()),
            upload_min: Mutex::new((up_cap, std::time::Instant::now())),
            upload_hour: Mutex::new(Vec::new()),
            t0: std::time::Instant::now(),
            replied: Mutex::new(HashSet::new()),
            placeholder: Mutex::new(HashMap::new()),
            req_chat: Mutex::new(HashMap::new()),
            req_target: Mutex::new(HashMap::new()),
        }
    }

    /// 按会话令牌桶限速：30 条/分 + 1000 条/小时（官方限制，均可配；0 = 不限）
    async fn rate_gate(&self, chat_key: &str) {
        let cap_min = self.cfg.send_rate_per_min() as f64;
        let cap_hour = self.cfg.send_rate_per_hour() as usize;
        if cap_min <= 0.0 && cap_hour == 0 {
            return;
        }
        const HOUR_S: f64 = 3600.0;
        loop {
            let wait_ms = {
                let now = std::time::Instant::now();
                let now_s = self.t0.elapsed().as_secs_f64();
                let mut m = self.rate.lock().await;
                // 防止条目无限增长
                if m.len() > 512 {
                    m.clear();
                }
                let mut h = self.hour.lock().await;
                if h.len() > 512 {
                    h.clear();
                }
                let hv = h.entry(chat_key.to_string()).or_default();
                hv.retain(|t| now_s - *t < HOUR_S);
                if let Some(w) = window_wait(hv, now_s, HOUR_S, cap_hour) {
                    w
                } else {
                    let e = m.entry(chat_key.to_string()).or_insert((cap_min, now));
                    let elapsed = now.duration_since(e.1).as_secs_f64();
                    let (ok, newtok, wait) = bucket_take(e.0, cap_min, elapsed);
                    e.0 = newtok;
                    e.1 = now;
                    if ok {
                        hv.push(now_s);
                        0
                    } else {
                        wait
                    }
                }
            };
            if wait_ms == 0 {
                return;
            }
            tracing::info!(
                "企微发送限速：等待 {}ms（会话 {chat_key}，上限 {}/分 {}条/时）",
                wait_ms.min(60_000),
                self.cfg.send_rate_per_min(),
                self.cfg.send_rate_per_hour()
            );
            tokio::time::sleep(Duration::from_millis(wait_ms.min(60_000))).await;
        }
    }

    /// 素材上传限速：30 次/分 + 1000 次/小时（官方限制，均可配；0 = 不限）
    async fn upload_gate(&self) {
        let cap_min = self.cfg.upload_rate_per_min() as f64;
        let cap_hour = self.cfg.upload_rate_per_hour() as usize;
        if cap_min <= 0.0 && cap_hour == 0 {
            return;
        }
        const HOUR_S: f64 = 3600.0;
        loop {
            let wait_ms = {
                let now = std::time::Instant::now();
                let now_s = self.t0.elapsed().as_secs_f64();
                let mut mins = self.upload_min.lock().await;
                let mut hr = self.upload_hour.lock().await;
                hr.retain(|t| now_s - *t < HOUR_S);
                if let Some(w) = window_wait(&hr, now_s, HOUR_S, cap_hour) {
                    w
                } else {
                    let elapsed = now.duration_since(mins.1).as_secs_f64();
                    let (ok, newtok, wait) = bucket_take(mins.0, cap_min, elapsed);
                    mins.0 = newtok;
                    mins.1 = now;
                    if ok {
                        hr.push(now_s);
                        0
                    } else {
                        wait
                    }
                }
            };
            if wait_ms == 0 {
                return;
            }
            tracing::info!(
                "企微上传限速：等待 {}ms（上限 {}/分 {}次/时）",
                wait_ms.min(60_000),
                self.cfg.upload_rate_per_min(),
                self.cfg.upload_rate_per_hour()
            );
            tokio::time::sleep(Duration::from_millis(wait_ms.min(60_000))).await;
        }
    }

    /// 记下 req_id 对应的目标会话（收到回调时调用）：被动回复不可用时据此改走主动消息
    pub async fn bind_req_target(&self, req_id: &str, target: &Target) {
        let mut m = self.req_target.lock().await;
        if m.len() > 500 {
            m.clear();
        }
        m.insert(req_id.to_string(), target.clone());
    }

    async fn target_for_req(&self, req_id: &str) -> Option<Target> {
        self.req_target.lock().await.get(req_id).cloned()
    }

    /// 记下 req_id 对应的会话 key（收到回调时调用），回复限速据此按会话计
    async fn bind_req_chat(&self, req_id: &str, chat_key: &str) {
        let mut m = self.req_chat.lock().await;
        if m.len() > 500 {
            m.clear();
        }
        m.insert(req_id.to_string(), chat_key.to_string());
    }

    /// respond 用的限速 key：优先查 req_id→会话，查不到退化为 req_id 本身
    async fn chat_key_for_req(&self, req_id: &str) -> String {
        self.req_chat
            .lock()
            .await
            .get(req_id)
            .cloned()
            .unwrap_or_else(|| req_id.to_string())
    }

    /// 发送一个请求帧并等待同 req_id 的应答（30s 超时），用于上传素材等请求/响应式命令
    async fn call(&self, cmd: &str, body: Value) -> Result<Value> {
        let req_id = self.next_req_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id.clone(), tx);
        let frame = json!({
            "cmd": cmd,
            "headers": { "req_id": req_id },
            "body": body
        });
        if let Err(e) = self.send_frame(&frame).await {
            self.pending.lock().await.remove(&req_id);
            return Err(e);
        }
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(_)) => Err(anyhow!("{cmd} 应答通道关闭")),
            Err(_) => {
                self.pending.lock().await.remove(&req_id);
                Err(anyhow!("{cmd} 等待应答超时"))
            }
        }
    }

    /// 上传本地文件为临时素材，返回 media_id（分片：原始 512KB/片，≤100 片）
    pub async fn upload_media(&self, path: &str) -> Result<(String, String)> {
        self.upload_gate().await;
        let mut data = std::fs::read(path).with_context(|| format!("读附件 {path}"))?;
        if data.is_empty() {
            return Err(anyhow!("附件为空: {path}"));
        }
        // 企微 upload_media 要求 bodytotal_size ≥ 5，过小文件补位（文本补换行，二进制补 0）
        const MIN_SIZE: usize = 5;
        if data.len() < MIN_SIZE {
            let pad = if data.iter().all(|b| *b == b'\n' || *b == b'\r' || (0x20..0x7f).contains(b)) {
                b'\n'
            } else {
                0u8
            };
            data.resize(MIN_SIZE, pad);
        }
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let kind = match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" => "image",
            "mp4" => "video",
            "amr" | "silk" => "voice",
            _ => "file",
        };
        // 大小上限可配（[wecom.media_max_mb]，默认官方限制：图片10/视频10/语音2/文件20 MB）
        let limit = self.cfg.media_limit_bytes(kind);
        if data.len() > limit {
            return Err(anyhow!(
                "企微 {kind} 大小限制 {:.1}MB（可配 [wecom.media_max_mb]），附件 {} 字节",
                limit as f64 / 1024.0 / 1024.0,
                data.len()
            ));
        }
        const CHUNK: usize = 512 * 1024;
        let total_chunks = data.len().div_ceil(CHUNK);
        if total_chunks > 100 {
            return Err(anyhow!("企微分片上限 100，需 {total_chunks} 片"));
        }
        let filename = path.rsplit(['/', '\\']).next().unwrap_or("file").to_string();
        let init = self
            .call(
                "aibot_upload_media_init",
                json!({
                    "type": kind,
                    "filename": filename,
                    "total_size": data.len(),
                    "total_chunks": total_chunks
                }),
            )
            .await?;
        if init.get("errcode").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
            return Err(anyhow!("上传初始化失败: {init}"));
        }
        let upload_id = init["body"]["upload_id"]
            .as_str()
            .ok_or_else(|| anyhow!("缺 upload_id: {init}"))?
            .to_string();
        for i in 0..total_chunks {
            let start = i * CHUNK;
            let end = (start + CHUNK).min(data.len());
            let b64 = B64.encode(&data[start..end]);
            let r = self
                .call(
                    "aibot_upload_media_chunk",
                    json!({
                        "upload_id": upload_id,
                        "chunk_index": i,
                        "base64_data": b64
                    }),
                )
                .await?;
            if r.get("errcode").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
                return Err(anyhow!("上传分片 {i} 失败: {r}"));
            }
        }
        let fin = self
            .call("aibot_upload_media_finish", json!({ "upload_id": upload_id }))
            .await?;
        if fin.get("errcode").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
            return Err(anyhow!("上传完成失败: {fin}"));
        }
        let media_id = fin["body"]["media_id"]
            .as_str()
            .ok_or_else(|| anyhow!("缺 media_id: {fin}"))?
            .to_string();
        Ok((kind.to_string(), media_id))
    }

    /// 回复一条富媒体消息（image/file/voice/video），透传 req_id
    pub async fn send_media(&self, req_id: &str, path: &str) -> Result<()> {
        self.mark_replied(req_id).await;
        self.rate_gate(&self.chat_key_for_req(req_id).await).await;
        let (kind, media_id) = self.upload_media(path).await?;
        let mut body = serde_json::Map::new();
        body.insert("msgtype".into(), json!(kind));
        body.insert(kind.clone(), json!({ "media_id": media_id }));
        let frame = json!({
            "cmd": "aibot_respond_msg",
            "headers": { "req_id": req_id },
            "body": Value::Object(body)
        });
        self.send_frame(&frame).await?;
        tracing::info!("企微已发送附件({kind}): {path}");
        Ok(())
    }

    /// 下载并解密企微多媒体（image/file/video 的 url + aeskey），落盘返回路径
    async fn fetch_media(&self, kind: &str, url: &str, aeskey: &str, msgid: &str) -> Result<PathBuf> {
        let key = decode_aeskey(aeskey)
            .ok_or_else(|| anyhow!("aeskey 解码失败（长度 {}）", aeskey.len()))?;
        let raw = self
            .http
            .get(url)
            .send()
            .await
            .context("下载媒体")?
            .error_for_status()?
            .bytes()
            .await
            .context("读取媒体")?;
        let plain = decrypt_media(&key, &raw)?;
        let ext = sniff_ext(&plain);
        let dir = crate::config::data_dir().join("media").join("wecom");
        std::fs::create_dir_all(&dir)?;
        let safe: String = msgid
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let path = dir.join(format!("{safe}.{ext}"));
        std::fs::write(&path, &plain)?;
        tracing::info!("企微 {kind} 已保存: {} ({} 字节)", path.display(), plain.len());
        Ok(path)
    }

    fn next_req_id(&self) -> String {
        format!("lyzbot-{}", self.req_seq.fetch_add(1, Ordering::SeqCst))
    }

    async fn send_frame(&self, frame: &Value) -> Result<()> {
        let mut guard = self.sink.lock().await;
        let sink = guard.as_mut().context("wecom ws 未连接")?;
        sink.send(WsMessage::Text(frame.to_string().into())).await?;
        Ok(())
    }

    /// 记下该 req_id 已开始正式回复（占位刷新任务据此收尾）
    async fn mark_replied(&self, req_id: &str) {
        let mut r = self.replied.lock().await;
        if r.len() > 512 {
            r.clear();
        }
        r.insert(req_id.to_string());
    }

    async fn is_replied(&self, req_id: &str) -> bool {
        self.replied.lock().await.contains(req_id)
    }

    /// 收到待处理消息后调用：延迟后若模型还没回复，就发一条「正在处理」流式占位（finish=false，
    /// 客户端显示打字动画），此后每 interval 秒刷新一次（同时是官方要求的流式保活），
    /// 超过 progress_max（默认 540s，官方流式 10 分钟上限内）先 finish 收尾，最终结果另发一条。
    fn spawn_progress(self: &Arc<Self>, req_id: String, chat_key: String) {
        if !self.cfg.progress_enabled() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(e) = this.progress_loop(req_id, chat_key).await {
                tracing::debug!("企微「正在处理」占位任务结束: {e:#}");
            }
        });
    }

    async fn progress_loop(&self, req_id: String, chat_key: String) -> Result<()> {
        let delay = std::time::Duration::from_millis(self.cfg.progress_delay_ms());
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self.is_replied(&req_id).await {
            return Ok(());
        }
        let sid = format!("s-{}", self.stream_seq.fetch_add(1, Ordering::SeqCst));
        {
            let mut p = self.placeholder.lock().await;
            if p.len() > 256 {
                p.clear();
            }
            p.insert(req_id.clone(), sid.clone());
        }
        let text = self.cfg.progress_text_val().to_string();
        let interval = std::time::Duration::from_millis(self.cfg.progress_interval_ms());
        let max_ms = self.cfg.progress_max_ms();
        let start = std::time::Instant::now();
        loop {
            if self.is_replied(&req_id).await {
                // 正式回复会复用该 stream id 并 finish=true 覆盖占位内容；这里不清 placeholder 映射
                return Ok(());
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let timeout = elapsed_ms >= max_ms;
            let secs = elapsed_ms / 1000;
            let content = if timeout {
                format!("{text}（已等待 {secs} 秒，仍在处理，结果稍后单独发送）")
            } else if secs >= 5 {
                format!("{text}（已等待 {secs} 秒）")
            } else {
                text.clone()
            };
            self.rate_gate(&chat_key).await;
            let frame = json!({
                "cmd": "aibot_respond_msg",
                "headers": { "req_id": req_id },
                "body": {
                    "msgtype": "stream",
                    "stream": { "id": sid, "finish": timeout, "content": content }
                }
            });
            if let Err(e) = self.send_frame(&frame).await {
                tracing::warn!("企微「正在处理」占位发送失败: {e:#}");
                return Ok(());
            }
            if timeout {
                // 占位到上限先收尾；最终回复随后另起一条消息
                self.placeholder.lock().await.remove(&req_id);
                return Ok(());
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// 回复一条消息（用 stream finish=true 一次性吐完整内容；超长拆多条）。
    /// 企微被动回复名额（req_id）是一次性的：若本 req_id 已被别的出站占用（审批卡/选择题卡/附件），
    /// 或被动回复发送失败，改走主动消息 aibot_send_msg（chatid 已知），否则最终回复会被企微静默丢弃。
    pub async fn respond(&self, req_id: &str, content: &str) -> Result<()> {
        let already = self.is_replied(req_id).await;
        let target = self.target_for_req(req_id).await;
        if respond_route(already, target.is_some()) == RespondRoute::Proactive {
            let t = target.clone().expect("respond_route 已保证有 target");
            self.finish_placeholder(req_id).await;
            match self.send_proactive(&t, content).await {
                Ok(()) => {
                    self.mark_replied(req_id).await;
                    return Ok(());
                }
                Err(e) => tracing::warn!("企微主动兜底失败（改试被动回复）: {e}"),
            }
        }
        match self.respond_passive(req_id, content).await {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(t) = &target {
                    tracing::warn!("企微被动回复失败（{e}），改走主动消息");
                    return self.send_proactive(t, content).await;
                }
                Err(e)
            }
        }
    }

    /// 主动消息兜底时收尾「正在处理」占位气泡（否则客户端上一直挂着占位）
    async fn finish_placeholder(&self, req_id: &str) {
        let sid = self.placeholder.lock().await.remove(req_id);
        let Some(sid) = sid else {
            return;
        };
        let frame = json!({
            "cmd": "aibot_respond_msg",
            "headers": { "req_id": req_id },
            "body": {
                "msgtype": "stream",
                "stream": { "id": sid, "finish": true, "content": "（已回复，见下方消息）" }
            }
        });
        if let Err(e) = self.send_frame(&frame).await {
            tracing::debug!("企微占位收尾失败: {e}");
        }
    }

    async fn respond_passive(&self, req_id: &str, content: &str) -> Result<()> {
        self.mark_replied(req_id).await;
        let Some(content) = crate::channel::shape_outbound(content) else {
            return Ok(());
        };
        let chat_key = self.chat_key_for_req(req_id).await;
        // 若发过「正在处理」占位，首片复用其 stream id（finish=true 直接把占位气泡替换成正文）
        let ph = self.placeholder.lock().await.remove(req_id);
        for (i, chunk) in chunk_markdown(&content, self.cfg.chunk_chars_val()).into_iter().enumerate() {
            self.rate_gate(&chat_key).await;
            let sid = ph
                .clone()
                .filter(|_| i == 0)
                .unwrap_or_else(|| format!("s-{}", self.stream_seq.fetch_add(1, Ordering::SeqCst)));
            let frame = json!({
                "cmd": "aibot_respond_msg",
                "headers": { "req_id": req_id },
                "body": {
                    "msgtype": "stream",
                    "stream": { "id": sid, "finish": true, "content": chunk }
                }
            });
            self.send_frame(&frame).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }

    /// 发送按钮交互模板卡片（通用）：buttons = (text, key, style)
    pub async fn send_card_buttons(
        &self,
        req_id: &str,
        title: &str,
        desc: &str,
        task_id: &str,
        buttons: &[(&str, &str, i32)],
    ) -> Result<()> {
        self.send_card_rich(req_id, title, desc, None, &[], task_id, buttons)
            .await
    }

    /// 富按钮交互模板卡片：除 main_title{title,desc} + button_list 外，
    /// 还带 sub_title_text（二级文本，官方建议 ≤112 字）与 horizontal_content_list
    /// （二级标题+文本行，最多 6 行，keyname 建议 ≤5 字、value 建议 ≤26 字）。
    /// 企微卡片 main_title.desc 在客户端只显示约一行、超出即 "…"，长选项会被截掉，
    /// 所以结构化内容走 sub_title_text + horizontal_content_list。
    pub async fn send_card_rich(
        &self,
        req_id: &str,
        title: &str,
        desc: &str,
        subtitle: Option<&str>,
        rows: &[(String, String)],
        task_id: &str,
        buttons: &[(&str, &str, i32)],
    ) -> Result<()> {
        self.mark_replied(req_id).await;
        let card = build_button_card(title, desc, subtitle, rows, task_id, buttons);
        let frame = json!({
            "cmd": "aibot_respond_msg",
            "headers": { "req_id": req_id },
            "body": {
                "msgtype": "template_card",
                "template_card": card
            }
        });
        self.send_frame(&frame).await
    }

    /// 审批卡：允许 / 总是允许 / 拒绝
    /// 企微客户端限制：main_title.desc 只显示约 20 字（超出 "…"），三个 4 字按钮也会被挤成图标+"…"。
    /// 所以摘要（工具名+参数）走 sub_title_text（≤112 字，可多行），按钮用 2 字短文案。
    pub async fn send_approval_card(&self, req_id: &str, text: &str, task_id: &str) -> Result<()> {
        let (desc, sub) = approval_card_bits(text);
        self.send_card_rich(
            req_id,
            "⚠️ 工具执行审批",
            &desc,
            Some(&sub),
            &[],
            task_id,
            &[
                ("允许", "approve:allow", 1),
                ("总是", "approve:allow-always", 1),
                ("拒绝", "approve:deny", 2),
            ],
        )
        .await
    }

    /// 审批卡（旧式，仅 desc 一行）：保留兼容，主流程用 send_approval_card
    pub async fn send_card(&self, req_id: &str, title: &str, desc: &str, task_id: &str) -> Result<()> {
        self.send_card_buttons(
            req_id,
            title,
            desc,
            task_id,
            &[
                ("允许", "approve:allow", 1),
                ("总是", "approve:allow-always", 1),
                ("拒绝", "approve:deny", 2),
            ],
        )
        .await
    }

    /// ask_user 选择题卡：一级标题"请选择" + sub_title_text 放问题（≤112字）
    /// + horizontal_content_list 逐行列「编号→选项文本」+ 编号按钮。
    /// 旧版把选项拼进 main_title.desc，企微客户端 desc 只显示一行就 "…" 截断，
    /// 用户只看到 1/2/3 按钮却看不到每个编号是什么选项。
    pub async fn send_ask_card(
        &self,
        req_id: &str,
        question: &str,
        options: &[String],
        task_id: &str,
    ) -> Result<()> {
        let (q, rows) = ask_bits(question, options);
        let buttons: Vec<(String, String, i32)> = options
            .iter()
            .take(6)
            .enumerate()
            .map(|(i, _)| (format!("{}", i + 1), format!("ask:{i}"), 1))
            .collect();
        let refs: Vec<(&str, &str, i32)> = buttons
            .iter()
            .map(|(l, d, s)| (l.as_str(), d.as_str(), *s))
            .collect();
        self.send_card_rich(req_id, "请选择", "", Some(&q), &rows, task_id, &refs)
            .await
    }

    /// 主动推送（无回调触发，cron 用）：aibot_send_msg，前提是用户先跟机器人说过话
    pub async fn send_proactive(&self, target: &Target, content: &str) -> Result<()> {
        let Some(content) = crate::channel::shape_outbound(content) else {
            return Ok(());
        };
        let (chatid, chat_type) = match target {
            Target::Single(u) => (u.clone(), 1),
            Target::Group(c) => (c.clone(), 2),
        };
        for chunk in chunk_markdown(&content, self.cfg.chunk_chars_val()) {
            self.rate_gate(&chatid).await;
            let r = self
                .call(
                    "aibot_send_msg",
                    json!({
                        "chatid": chatid,
                        "chat_type": chat_type,
                        "msgtype": "markdown",
                        "markdown": { "content": chunk }
                    }),
                )
                .await?;
            let errcode = r["errcode"].as_i64().unwrap_or(0);
            if errcode != 0 {
                return Err(anyhow!("aibot_send_msg 失败 errcode={errcode}: {r}"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }

    /// 主动推送附件（cron 用）：上传 media → aibot_send_msg（chatid/chat_type + msgtype + media_id）
    pub async fn send_media_proactive(&self, target: &Target, path: &str) -> Result<()> {
        let (chatid, chat_type) = match target {
            Target::Single(u) => (u.clone(), 1),
            Target::Group(c) => (c.clone(), 2),
        };
        let (kind, media_id) = self.upload_media(path).await?;
        self.rate_gate(&chatid).await;
        let mut body = serde_json::Map::new();
        body.insert("chatid".into(), json!(chatid));
        body.insert("chat_type".into(), json!(chat_type));
        body.insert("msgtype".into(), json!(kind));
        body.insert(kind.clone(), json!({ "media_id": media_id }));
        let r = self.call("aibot_send_msg", Value::Object(body)).await?;
        let errcode = r["errcode"].as_i64().unwrap_or(0);
        if errcode != 0 {
            return Err(anyhow!("aibot_send_msg(附件 {kind}) 失败 errcode={errcode}: {r}"));
        }
        tracing::info!("企微已主动发送附件({kind}): {path}");
        Ok(())
    }

    pub async fn run(self: Arc<Self>, tx: Sender<Inbound>) -> Result<()> {
        loop {
            if let Err(e) = self.run_once(tx.clone()).await {
                tracing::error!("企微 ws 断开: {e:#}");
            }
            *self.sink.lock().await = None;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    async fn run_once(self: &Arc<Self>, tx: Sender<Inbound>) -> Result<()> {
        let ws_url = self.cfg.ws_url().to_string();
        tracing::info!("连接企业微信长连接 {ws_url}");
        let (ws, _) = connect_async(&ws_url).await.context("wecom ws connect")?;
        let (mut write, mut read) = ws.split();

        // 订阅
        let sub_req = self.next_req_id();
        let sub = json!({
            "cmd": "aibot_subscribe",
            "headers": { "req_id": sub_req },
            "body": { "bot_id": self.cfg.bot_id, "secret": self.cfg.secret }
        });
        write.send(WsMessage::Text(sub.to_string().into())).await?;

        // 把写半端存下来，供 respond() 复用
        {
            let mut guard = self.sink.lock().await;
            *guard = Some(write);
        }

        let mut hb = tokio::time::interval(Duration::from_secs(self.cfg.heartbeat_seconds()));
        hb.tick().await; // 跳过立即 tick
        let mut seen: HashSet<String> = HashSet::new();
        let mut subscribed = false;
        // 连发文本合并缓冲（[wecom].text_batch_delay_seconds=0 时完全不启用）
        let mut batch: Option<PendingBatch> = None;
        let batch_ms = self.cfg.batch_delay_ms();

        loop {
            let next_flush = batch.as_ref().map(|b| b.deadline);
            tokio::select! {
                _ = sleep_until_opt(next_flush) => {
                    if let Some(b) = batch.take() {
                        tracing::info!(
                            "企微连发文本合并 → 送模型（{} 段，{} 字）",
                            b.text.matches('\n').count() + 1,
                            b.text.chars().count()
                        );
                        self.bind_req_chat(&b.req_id, &b.key).await;
                        self.bind_req_target(&b.req_id, &b.target).await;
                        self.spawn_progress(b.req_id.clone(), b.key.clone());
                        let _ = tx.send(Inbound { target: b.target, msg_id: b.msg_id, req_id: b.req_id, content: b.text, sender: b.sender, click: None }).await;
                    }
                }
                _ = hb.tick() => {
                    let ping = json!({
                        "cmd": "ping",
                        "headers": { "req_id": self.next_req_id() }
                    });
                    self.send_frame(&ping).await?;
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
                    let req_id = v["headers"]["req_id"].as_str().unwrap_or("").to_string();
                    let cmd = v["cmd"].as_str().unwrap_or("");
                    if cmd.is_empty() {
                        // 无 cmd：订阅/心跳/请求的应答帧
                        let code = v["errcode"].as_i64().unwrap_or(-1);
                        if req_id == sub_req {
                            if code == 0 {
                                subscribed = true;
                                tracing::info!("企微长连接订阅成功 ✅");
                            } else {
                                tracing::error!("企微订阅失败: {v}");
                                break;
                            }
                        } else if let Some(waiter) = self.pending.lock().await.remove(&req_id) {
                            let _ = waiter.send(v);
                        } else if code != 0 {
                            tracing::debug!("企微应答 errcode={code}: {v}");
                        }
                        continue;
                    }
                    match cmd {
                        "aibot_msg_callback" => {
                            let body = &v["body"];
                            let msgid = body["msgid"].as_str().unwrap_or("").to_string();
                            tracing::debug!("企微回调 msgtype={} chattype={} msgid={msgid}", body["msgtype"].as_str().unwrap_or(""), body["chattype"].as_str().unwrap_or(""));
                            if !msgid.is_empty() && !seen.insert(msgid.clone()) {
                                continue; // 重复回调
                            }
                            if seen.len() > self.cfg.dedupe_cache() {
                                seen.clear();
                            }
                            let chattype = body["chattype"].as_str().unwrap_or("single");
                            let userid = body["from"]["userid"].as_str().unwrap_or("").to_string();
                            let chatid = body["chatid"].as_str().unwrap_or("").to_string();
                            let msgtype = body["msgtype"].as_str().unwrap_or("");
                            let content = match msgtype {
                                "text" => strip_mention(body["text"]["content"].as_str().unwrap_or("")),
                                "mixed" => {
                                    // 图文混排：拼接所有 text 子项 + 下载 image 子项
                                    let mut parts: Vec<String> = Vec::new();
                                    if let Some(items) = body["mixed"]["msg_item"].as_array() {
                                        for it in items {
                                            match it["msgtype"].as_str().unwrap_or("") {
                                                "text" => {
                                                    if let Some(s) = it["text"]["content"].as_str() {
                                                        parts.push(strip_mention(s));
                                                    }
                                                }
                                                "image" => {
                                                    let url = it["image"]["url"].as_str().unwrap_or("");
                                                    let ak = it["image"]["aeskey"].as_str().unwrap_or("");
                                                    if !url.is_empty() {
                                                        match self.fetch_media("image", url, ak, &msgid).await {
                                                            Ok(p) => parts.push(format!("[图片已保存: {}]", p.display())),
                                                            Err(e) => parts.push(format!("[图片下载失败: {e}]")),
                                                        }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    parts.join("\n")
                                }
                                "voice" => body["voice"]["content"].as_str().unwrap_or("").to_string(),
                                "image" | "file" | "video" => {
                                    let url = body[msgtype]["url"].as_str().unwrap_or("");
                                    let ak = body[msgtype]["aeskey"].as_str().unwrap_or("");
                                    if url.is_empty() {
                                        String::new()
                                    } else {
                                        match self.fetch_media(msgtype, url, ak, &msgid).await {
                                            Ok(p) => format!("[用户发送了{label}，已保存到: {}]", p.display(), label = media_label(msgtype)),
                                            Err(e) => format!("[用户发送了{label}，但下载失败: {e}]", label = media_label(msgtype)),
                                        }
                                    }
                                }
                                other => {
                                    tracing::info!("企微消息类型 {other} 暂未处理，忽略");
                                    String::new()
                                }
                            };
                            let content = content.trim().to_string();
                            if content.is_empty() {
                                continue;
                            }
                            let target = if chattype == "group" {
                                Target::Group(chatid.clone())
                            } else {
                                Target::Single(userid.clone())
                            };
                            // 限速/合并用的会话 key（与 send_proactive 的 chatid 口径一致：群=chatid，单聊=userid）
                            let chat_key = if chattype == "group" { chatid.clone() } else { userid.clone() };
                            if batch_ms > 0 && msgtype == "text" {
                                // 连发/被客户端拆分的文本：窗口内同会话同人合并成一轮再送模型
                                let delay_ms = if content.chars().count() >= self.cfg.split_threshold_chars() {
                                    self.cfg.split_delay_ms()
                                } else {
                                    batch_ms
                                };
                                let deadline = std::time::Instant::now() + Duration::from_millis(delay_ms.max(1));
                                let merged = match &mut batch {
                                    Some(b) if b.key == chat_key => {
                                        b.text.push('\n');
                                        b.text.push_str(&content);
                                        b.req_id = req_id.clone();
                                        b.msg_id = msgid.clone();
                                        b.deadline = deadline;
                                        true
                                    }
                                    _ => false,
                                };
                                if !merged {
                                    if let Some(b) = batch.take() {
                                        self.bind_req_chat(&b.req_id, &b.key).await;
                        self.bind_req_target(&b.req_id, &b.target).await;
                                        let _ = tx.send(Inbound { target: b.target, msg_id: b.msg_id, req_id: b.req_id, content: b.text, sender: b.sender, click: None }).await;
                                    }
                                    batch = Some(PendingBatch {
                                        key: chat_key,
                                        target,
                                        sender: userid,
                                        req_id,
                                        msg_id: msgid,
                                        text: content,
                                        deadline,
                                    });
                                }
                                continue;
                            }
                            // 非文本消息 / 关闭合并：先冲刷待合并文本，再立即送
                            if let Some(b) = batch.take() {
                                self.bind_req_chat(&b.req_id, &b.key).await;
                        self.bind_req_target(&b.req_id, &b.target).await;
                                self.spawn_progress(b.req_id.clone(), b.key.clone());
                                let _ = tx.send(Inbound { target: b.target, msg_id: b.msg_id, req_id: b.req_id, content: b.text, sender: b.sender, click: None }).await;
                            }
                            self.bind_req_chat(&req_id, &chat_key).await;
                            self.bind_req_target(&req_id, &target).await;
                            self.spawn_progress(req_id.clone(), chat_key.clone());
                            let _ = tx.send(Inbound { target, msg_id: msgid, req_id, content, sender: userid.clone(), click: None }).await;
                        }
                        "aibot_event_callback" => {
                            let body = &v["body"];
                            let ev = body["event"]["eventtype"].as_str().unwrap_or("");
                            tracing::info!("企微事件回调: {ev}");
                            // 模板卡片按钮点击（审批卡）：5 秒内更新卡片（aibot_respond_update_msg）
                            if ev == "template_card_event" {
                                let tce = &body["event"]["template_card_event"];
                                let event_key = tce["event_key"].as_str().unwrap_or("");
                                let task_id = tce["task_id"].as_str().unwrap_or("").to_string();
                                let chattype = body["chattype"].as_str().unwrap_or("single");
                                let userid = body["from"]["userid"].as_str().unwrap_or("").to_string();
                                let chatid = body["chatid"].as_str().unwrap_or("").to_string();
                                tracing::info!("企微卡片按钮点击: event_key={event_key} task_id={task_id} chattype={chattype}");
                                if let Some(click) = crate::approve::parse_button_data(event_key) {
                                    use crate::approve::{Click as C, Decision as D};
                                    let (desc, text, key): (String, String, String) = match &click {
                                        C::Decision(D::AllowOnce) => ("已允许执行".into(), "已允许".into(), "approve:allowed".into()),
                                        C::Decision(D::AllowAlways) => ("已始终允许（写入白名单）".into(), "已始终允许".into(), "approve:allowed-always".into()),
                                        C::Decision(D::Deny) => ("已拒绝执行".into(), "已拒绝".into(), "approve:denied".into()),
                                        C::Choice(i) => (format!("已选择第 {} 项", i + 1), "已选择".into(), "ask:answered".into()),
                                    };
                                    let frame = json!({
                                        "cmd": "aibot_respond_update_msg",
                                        "headers": { "req_id": req_id },
                                        "body": {
                                            "response_type": "update_template_card",
                                            "template_card": {
                                                "card_type": "button_interaction",
                                                "main_title": {
                                                    "title": "工具执行审批",
                                                    "desc": desc
                                                },
                                                "button_list": [
                                                    {"text": text, "style": 2, "key": key}
                                                ],
                                                "task_id": task_id
                                            }
                                        }
                                    });
                                    if let Err(e) = self.send_frame(&frame).await {
                                        tracing::warn!("企微更新卡片失败: {e}");
                                    }
                                    let target = if chattype == "group" {
                                        Target::Group(chatid)
                                    } else {
                                        Target::Single(userid.clone())
                                    };
                                    let _ = tx.send(Inbound { target, msg_id: String::new(), req_id: String::new(), content: String::new(), sender: userid, click: Some(click) }).await;
                                }
                            }
                        }
                        other => {
                            tracing::debug!("企微未知 cmd: {other} raw={txt}");
                        }
                    }
                }
            }
        }
        if subscribed {
            tracing::warn!("企微长连接已断开，将重连");
            crate::incidents::record(
                &crate::config::home_dir_default(),
                "channel-reconnect",
                "wecom",
                "企微长连接断开，将重连",
            );
        }
        Ok(())
    }
}

/// 去掉群聊消息里的「@机器人」前缀（企微给的 text 形如 "@RobotA hello"）
fn strip_mention(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix('@') {
        // 去掉 @xxx 到第一个空白
        let idx = rest.find(|c: char| c.is_whitespace());
        return match idx {
            Some(i) => rest[i..].trim().to_string(),
            None => String::new(),
        };
    }
    t.to_string()
}

fn media_label(kind: &str) -> &'static str {
    match kind {
        "image" => "图片",
        "file" => "文件",
        "video" => "视频",
        _ => "媒体",
    }
}

/// 企微 aeskey：44/43 位 base64 的 32 字节 AES-256 密钥（padding 可省）
fn decode_aeskey(s: &str) -> Option<[u8; 32]> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let padded = if t.len() % 4 == 0 {
        t.to_string()
    } else {
        format!("{}=", t)
    };
    let bytes = B64
        .decode(padded.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(t.as_bytes()))
        .ok()?;
    if bytes.len() == 32 {
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        Some(out)
    } else {
        None
    }
}

/// AES-256-CBC 解密：IV = key 前 16 字节；PKCS#7 填充到 32 字节倍数
fn decrypt_media(key: &[u8; 32], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(anyhow!("密文长度非法: {}", data.len()));
    }
    type Dec = cbc::Decryptor<aes::Aes256>;
    let mut buf = data.to_vec();
    let mut dec = Dec::new(key.into(), (&key[..16]).into());
    let pt = dec
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .map_err(|e| anyhow!("AES-CBC 解密失败: {e}"))?;
    // 去 PKCS#7 填充（块长 32）
    let n = *pt.last().unwrap_or(&0) as usize;
    if n >= 1 && n <= 32 && n <= pt.len() && pt[pt.len() - n..].iter().all(|&b| b as usize == n) {
        Ok(pt[..pt.len() - n].to_vec())
    } else {
        Ok(pt.to_vec())
    }
}

/// 通过文件头嗅探扩展名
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

/// 截断到 n 字符，超长时末位换 "…"
fn ellipsis_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// ask_user 卡片素材：(sub_title_text 问题 ≤112 字, horizontal_content_list 行)
/// 每行 keyname = 编号、value = 选项文本（截到 26 字，官方建议值）
fn ask_bits(question: &str, options: &[String]) -> (String, Vec<(String, String)>) {
    let q: String = question.chars().take(112).collect();
    let rows: Vec<(String, String)> = options
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, o)| (format!("{}", i + 1), ellipsis_chars(o, 26)))
        .collect();
    (q, rows)
}

/// 回复走哪条路：被动回复名额已被占用且知道目标会话 → 主动消息；否则被动回复
#[derive(Debug, PartialEq, Eq)]
enum RespondRoute {
    Passive,
    Proactive,
}

fn respond_route(already_replied: bool, has_target: bool) -> RespondRoute {
    if already_replied && has_target {
        RespondRoute::Proactive
    } else {
        RespondRoute::Passive
    }
}

/// 审批 prompt 文本 → 卡片用 (desc, sub_title_text)。
/// 输入形如："⚠️ 工具 X 需要你确认后才会执行：\n<参数/规则/重放提示>\n点击下方按钮，或回复…"
/// - 去掉 "点击下方按钮…" 操作提示行（按钮本身已表达）
/// - 首行去掉 ⚠️ 前缀与尾部冒号，作为二级标题首行；余下几行接在后面
/// - 截到 112 字（官方 sub_title_text 建议上限）
fn approval_card_bits(text: &str) -> (String, String) {
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.contains("点击下方按钮"))
        .collect();
    if lines.is_empty() {
        return (String::new(), String::new());
    }
    let head = lines
        .remove(0)
        .trim_start_matches("⚠️")
        .trim()
        .trim_end_matches('：')
        .trim_end_matches(':')
        .to_string();
    let mut sub = head;
    for l in lines {
        if !sub.is_empty() {
            sub.push('\n');
        }
        sub.push_str(&l);
    }
    let sub: String = sub.chars().take(112).collect();
    (String::new(), sub)
}

/// 纯函数：构造 button_interaction 模板卡片 JSON（便于单测）
fn build_button_card(
    title: &str,
    desc: &str,
    subtitle: Option<&str>,
    rows: &[(String, String)],
    task_id: &str,
    buttons: &[(&str, &str, i32)],
) -> Value {
    let t: String = title.chars().take(60).collect();
    let d: String = desc.chars().take(500).collect();
    let bl: Vec<Value> = buttons
        .iter()
        .take(6)
        .map(|(text, key, style)| {
            let text: String = text.chars().take(12).collect();
            json!({"text": text, "key": key, "style": style})
        })
        .collect();
    let mut card = serde_json::Map::new();
    card.insert("card_type".into(), json!("button_interaction"));
    let mut mt = serde_json::Map::new();
    mt.insert("title".into(), json!(t));
    if !d.is_empty() {
        mt.insert("desc".into(), json!(d));
    }
    card.insert("main_title".into(), Value::Object(mt));
    if let Some(s) = subtitle {
        let s: String = s.chars().take(112).collect();
        if !s.is_empty() {
            card.insert("sub_title_text".into(), json!(s));
        }
    }
    if !rows.is_empty() {
        let hl: Vec<Value> = rows
            .iter()
            .take(6)
            .map(|(k, v)| json!({"keyname": k, "value": v}))
            .collect();
        card.insert("horizontal_content_list".into(), json!(hl));
    }
    card.insert("button_list".into(), json!(bl));
    card.insert("task_id".into(), json!(task_id));
    Value::Object(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_wait_enforces_hourly_cap() {
        // 1000 条/小时：未满放行
        let times: Vec<f64> = (0..999).map(|i| i as f64).collect();
        assert_eq!(window_wait(&times, 999.0, 3600.0, 1000), None);
        // 满 1000：第 1001 条须等最早一条滑出窗口（t=0 → 3600）
        let times: Vec<f64> = (0..1000).map(|i| i as f64).collect();
        assert_eq!(window_wait(&times, 1000.0, 3600.0, 1000), Some(2_600_000));
        assert_eq!(window_wait(&times, 1000.0, 3600.0, 1000).unwrap(), 2600 * 1000);
        // 窗口滑过后（最早 1000 条全部过期，仅剩窗口内 1000 条时）视 now 而定
        let times2: Vec<f64> = (0..1000).map(|i| i as f64).collect();
        // now=3000 时 t=0 已过期（应被调用方 retain 掉），窗口内 1000 条满 → 等 t=0 滑出已不可能，
        // 实际调用方先 retain(t > now-3600)，此时旧值都已删；这里直接验证 cap=0 不限
        assert_eq!(window_wait(&times2, 3000.0, 3600.0, 0), None);
    }

    #[test]
    fn bucket_take_respects_rate_and_refills() {
        // 30 条/分：满桶可连发 30 条，第 31 条要等约 2s
        let mut tokens = 30.0f64;
        for _ in 0..30 {
            let (ok, t, _) = bucket_take(tokens, 30.0, 0.0);
            assert!(ok);
            tokens = t;
        }
        let (ok, t, wait) = bucket_take(tokens, 30.0, 0.0);
        assert!(!ok, "用完应等待");
        assert!((1990..=2010).contains(&wait), "30/分 → 约 2s，实际 {wait}");
        // 过 2s 补回 1 条
        let (ok, _, _) = bucket_take(t, 30.0, 2.0);
        assert!(ok);
        // 上限封顶（长时间不发言也最多 30 条）
        let (_, capped, _) = bucket_take(30.0, 30.0, 9999.0);
        assert!(capped <= 30.0);
        // cap=0 = 不限速
        let (ok, _, wait) = bucket_take(0.0, 0.0, 0.0);
        assert!(ok && wait == 0);
    }

    #[test]
    fn ask_card_lists_options_as_rows() {
        let opts = vec![
            "先只加一个每日任务跑着看，后面再补".to_string(),
            "不动 binlog，用 comet 日志做".to_string(),
        ];
        let (q, rows) = ask_bits("每日任务怎么做？", &opts);
        assert_eq!(q, "每日任务怎么做？");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "1");
        assert_eq!(rows[1].1, "不动 binlog，用 comet 日志做");
        let many: Vec<String> = (1..=8).map(|i| format!("选项{i}")).collect();
        let (_, rows2) = ask_bits("q", &many);
        assert_eq!(rows2.len(), 6, "最多 6 个选项");
        // 长问题截到 112 字；长选项截到 26 字带 …
        let long_q: String = "问".repeat(200);
        let long_o = vec!["选".repeat(60)];
        let (q3, rows3) = ask_bits(&long_q, &long_o);
        assert_eq!(q3.chars().count(), 112);
        let v = &rows3[0].1;
        assert_eq!(v.chars().count(), 26);
        assert!(v.ends_with('…'));
    }

    #[test]
    fn button_card_has_subtitle_and_rows() {
        let opts = vec!["甲方案".to_string(), "乙方案".to_string()];
        let (q, rows) = ask_bits("怎么选？", &opts);
        let card = build_button_card(
            "请选择",
            "",
            Some(&q),
            &rows,
            "ask-1-1",
            &[("1", "ask:0", 1), ("2", "ask:1", 1)],
        );
        assert_eq!(card["card_type"], "button_interaction");
        assert_eq!(card["main_title"]["title"], "请选择");
        assert!(card["main_title"].get("desc").is_none(), "空 desc 不写字段");
        assert_eq!(card["sub_title_text"], "怎么选？");
        assert_eq!(card["horizontal_content_list"][0]["keyname"], "1");
        assert_eq!(card["horizontal_content_list"][0]["value"], "甲方案");
        assert_eq!(card["horizontal_content_list"][1]["value"], "乙方案");
        assert_eq!(card["button_list"][0]["key"], "ask:0");
        assert_eq!(card["task_id"], "ask-1-1");
        // 无 subtitle/rows 的旧式卡片（审批卡用）不带这两个字段
        let plain = build_button_card("t", "d", None, &[], "t1", &[("1", "k", 1)]);
        assert!(plain.get("sub_title_text").is_none());
        assert!(plain.get("horizontal_content_list").is_none());
        assert_eq!(plain["main_title"]["desc"], "d");
    }

    #[test]
    fn approval_card_bits_uses_sub_title() {
        // 企微卡片 desc 只显示 ~20 字：审批摘要必须走 sub_title_text（≤112 字）
        let text = "⚠️ 工具 approve_echo 需要你确认后才会执行：\n参数：{\"x\":\"审批窗口测试：这是一段较长的中文参数\"}\n点击下方按钮，或回复「是」执行 /「始终」永久允许 /「否」拒绝（300 秒内有效，超时自动拒绝）";
        let (desc, sub) = approval_card_bits(text);
        assert!(desc.is_empty());
        assert!(sub.starts_with("工具 approve_echo 需要你确认后才会执行"), "{sub}");
        assert!(sub.contains("审批窗口测试"), "{sub}");
        assert!(!sub.contains("点击下方按钮"), "{sub}");
        assert!(sub.chars().count() <= 112);
        let long = format!("⚠️ 工具 terminal 需要你确认后才会执行：\n{}", "很长的参数".repeat(50));
        let (_, sub2) = approval_card_bits(&long);
        assert_eq!(sub2.chars().count(), 112);
        // 卡片构造：title 固定、sub_title_text 有值、按钮为短文案
        let card = build_button_card(
            "⚠️ 工具执行审批",
            "",
            Some(&sub),
            &[],
            "t1",
            &[("允许", "approve:allow", 1), ("总是", "approve:allow-always", 1), ("拒绝", "approve:deny", 2)],
        );
        assert_eq!(card["sub_title_text"], sub.as_str());
        assert!(card["main_title"].get("desc").is_none());
        assert_eq!(card["button_list"][0]["text"], "允许");
    }

    #[test]
    fn respond_route_falls_back_to_proactive_when_req_id_used() {
        // 名额未被占用 → 被动回复（可复用「正在处理」占位气泡）
        assert_eq!(respond_route(false, true), RespondRoute::Passive);
        assert_eq!(respond_route(false, false), RespondRoute::Passive);
        // 已被占用（审批卡/选择题卡/附件已用掉 req_id）且知道目标 → 主动消息
        assert_eq!(respond_route(true, true), RespondRoute::Proactive);
        // 被占用但不知道目标（如重启后状态丢失）→ 仍试被动
        assert_eq!(respond_route(true, false), RespondRoute::Passive);
    }

    #[test]
    fn strips_group_mention() {
        assert_eq!(strip_mention("@RobotA hello robot"), "hello robot");
        assert_eq!(strip_mention("  hello  "), "hello");
        assert_eq!(strip_mention("@RobotA"), "");
    }

    #[test]
    fn decrypts_wecom_media_vector_from_python() {
        // key=0..31, iv=key[..16], plaintext="hello-企微-media" PKCS#7 补到 32 字节
        let key = decode_aeskey("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8").unwrap();
        let ct = B64.decode("x1buAqCYRp8ohk3iAGQvWf1DwdpS66RnSGM5u3G/ReA=").unwrap();
        assert_eq!(decrypt_media(&key, &ct).unwrap(), "hello-企微-media".as_bytes());
        assert!(decode_aeskey("abc").is_none());
    }

    #[test]
    fn sniffs_common_exts() {
        assert_eq!(sniff_ext(b"\x89PNG\r\n\x1a\n...."), "png");
        assert_eq!(sniff_ext(b"\xff\xd8\xff\xe0...."), "jpg");
        assert_eq!(sniff_ext(b"%PDF-1.7 ...."), "pdf");
        assert_eq!(sniff_ext(b"....ftypisom...."), "mp4");
        assert_eq!(sniff_ext(b"random"), "bin");
    }
}
