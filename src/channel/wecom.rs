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

const WS_URL: &str = "wss://openws.work.weixin.qq.com";

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, WsMessage>;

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
}

impl WecomClient {
    pub fn new(cfg: WecomCfg) -> Self {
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
        }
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
        let limit: usize = match kind {
            "image" => 10 * 1024 * 1024,
            "video" => 10 * 1024 * 1024,
            "voice" => 2 * 1024 * 1024,
            _ => 20 * 1024 * 1024,
        };
        if data.len() > limit {
            return Err(anyhow!("企微 {kind} 大小限制 {}MB，附件 {} 字节", limit / 1024 / 1024, data.len()));
        }
        const CHUNK: usize = 512 * 1024;
        let total_chunks = data.len().div_ceil(CHUNK);
        if total_chunks > 100 {
            return Err(anyhow!("企微分片上限 100，需 {total_chunks} 片"));
        }
        let filename = path.rsplit('/').next().unwrap_or("file").to_string();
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

    /// 回复一条消息（用 stream finish=true 一次性吐完整内容；超长拆多条）
    pub async fn respond(&self, req_id: &str, content: &str) -> Result<()> {
        for chunk in chunk_str(content, 3500) {
            let sid = format!("s-{}", self.stream_seq.fetch_add(1, Ordering::SeqCst));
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
        let t = title.chars().take(60).collect::<String>();
        let d = desc.chars().take(500).collect::<String>();
        let bl: Vec<Value> = buttons
            .iter()
            .take(6)
            .map(|(text, key, style)| {
                let text: String = text.chars().take(12).collect();
                json!({"text": text, "key": key, "style": style})
            })
            .collect();
        let frame = json!({
            "cmd": "aibot_respond_msg",
            "headers": { "req_id": req_id },
            "body": {
                "msgtype": "template_card",
                "template_card": {
                    "card_type": "button_interaction",
                    "main_title": { "title": t, "desc": d },
                    "button_list": bl,
                    "task_id": task_id
                }
            }
        });
        self.send_frame(&frame).await
    }

    /// 审批卡：允许一次 / 始终允许 / 拒绝
    pub async fn send_card(&self, req_id: &str, title: &str, desc: &str, task_id: &str) -> Result<()> {
        self.send_card_buttons(
            req_id,
            title,
            desc,
            task_id,
            &[
                ("✅ 允许一次", "approve:allow", 1),
                ("⭐ 始终允许", "approve:allow-always", 1),
                ("❌ 拒绝", "approve:deny", 2),
            ],
        )
        .await
    }

    /// ask_user 选择题卡：主标题问题 + 描述里按编号列全选项 + 编号按钮（最多 6 个）。
    /// 按钮 text 只放数字（企微卡片按钮同样限宽，放长选项会被截断），完整选项在 desc 里可读。
    pub async fn send_ask_card(
        &self,
        req_id: &str,
        question: &str,
        options: &[String],
        task_id: &str,
    ) -> Result<()> {
        let q: String = question.chars().take(150).collect();
        let desc = ask_desc(&q, options);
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
        self.send_card_buttons(req_id, "请选择", &desc, task_id, &refs).await
    }

    /// 主动推送（无回调触发，cron 用）：aibot_send_msg，前提是用户先跟机器人说过话
    pub async fn send_proactive(&self, target: &Target, content: &str) -> Result<()> {
        let (chatid, chat_type) = match target {
            Target::Single(u) => (u.clone(), 1),
            Target::Group(c) => (c.clone(), 2),
        };
        for chunk in chunk_str(content, 3500) {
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

    async fn run_once(&self, tx: Sender<Inbound>) -> Result<()> {
        tracing::info!("连接企业微信长连接 {WS_URL}");
        let (ws, _) = connect_async(WS_URL).await.context("wecom ws connect")?;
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

        let mut hb = tokio::time::interval(Duration::from_secs(30));
        hb.tick().await; // 跳过立即 tick
        let mut seen: HashSet<String> = HashSet::new();
        let mut subscribed = false;

        loop {
            tokio::select! {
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
                            if seen.len() > 2000 {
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

fn chunk_str(s: &str, n: usize) -> Vec<String> {
    if s.chars().count() <= n {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if cur.chars().count() >= n {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// ask_user 卡片描述：问题 + 编号列出完整选项（按钮只显示数字，防卡片按钮限宽截断）
fn ask_desc(question: &str, options: &[String]) -> String {
    let mut desc = question.to_string();
    for (i, o) in options.iter().take(6).enumerate() {
        let o: String = o.chars().take(60).collect();
        desc.push_str(&format!("\n{}. {o}", i + 1));
    }
    desc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_desc_lists_options_by_number() {
        let opts = vec![
            "先只加一个每日任务跑着看，后面再补".to_string(),
            "不动 binlog，用 comet 日志做".to_string(),
        ];
        let d = ask_desc("每日任务怎么做？", &opts);
        assert!(d.starts_with("每日任务怎么做？"));
        assert!(d.contains("\n1. 先只加一个每日任务跑着看，后面再补"), "{d}");
        assert!(d.contains("\n2. 不动 binlog，用 comet 日志做"), "{d}");
        let many: Vec<String> = (1..=8).map(|i| format!("选项{i}")).collect();
        let d2 = ask_desc("q", &many);
        assert!(d2.contains("6. 选项6") && !d2.contains("7. 选项7"), "{d2}");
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
