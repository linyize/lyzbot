//! 个人微信 ClawBot 官方通道（腾讯 iLink Bot API）
//!
//! 协议（基于腾讯官方插件 @tencent-weixin/openclaw-weixin 源码整理）：
//! - 基地址默认 https://ilinkai.weixin.qq.com，端点前缀 /ilink/bot/
//! - 扫码登录：POST get_bot_qrcode?bot_type=3 → {qrcode, qrcode_img_content(手机打开的链接)}
//!   → GET get_qrcode_status?qrcode=… 长轮询(35s) → confirmed 拿 {bot_token, ilink_bot_id, ilink_user_id, baseurl}
//! - 收消息：POST getupdates{get_updates_buf} 长轮询(35s)；get_updates_buf 是同步游标，要回传并持久化
//! - 发消息：POST sendmessage{msg:{from_user_id:"",to_user_id,client_id,message_type:2,message_state:2,context_token,item_list}}
//! - 媒体：POST getuploadurl → AES-128-ECB(PKCS7) 加密上传 CDN → sendmessage 带 image_item/file_item/video_item；
//!   入站媒体从 CDN 下载（full_url 优先，否则 {cdn}/download?encrypted_query_param=…）再 AES-128-ECB 解密
//! - 公共头：iLink-App-Id: bot、iLink-App-ClientVersion: uint32(0x00MMNNPP)
//!   POST 另加：AuthorizationType: ilink_bot_token、Authorization: Bearer <token>、X-WECHAT-UIN: base64(u32十进制串)
//! - errcode=-14 = 会话超时，暂停 1 小时

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use crate::channel::chunk_markdown;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::mpsc::Sender;

use crate::config::WeixinCfg;

/// 登录/轮询固定基地址（官方插件同款）
const LOGIN_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
/// 默认 CDN 基地址
const DEFAULT_CDN_BASE: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
/// iLink-App-Id 固定值（官方插件 package.json 的 ilink_appid）
const ILINK_APP_ID: &str = "bot";
/// iLink-App-ClientVersion：0x00MMNNPP，这里对齐 plugin 语义自报 1.0.0
const ILINK_APP_CLIENT_VERSION: u32 = (1 << 16) | 0;
/// 本实现自报版本（base_info.channel_version / bot_agent）
const CHANNEL_VERSION: &str = "lyzbot-0.1.0";
const BOT_AGENT: &str = "lyzbot/0.1.0";

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}


#[derive(Debug, Clone)]
pub enum Target {
    Single(String),
}

impl Target {
    pub fn session_key(&self) -> String {
        match self {
            Target::Single(u) => format!("weixin:{u}"),
        }
    }

    pub fn user(&self) -> &str {
        match self {
            Target::Single(u) => u,
        }
    }

    /// 从 "weixin:<userid>" 解析
    pub fn parse(s: &str) -> Option<Target> {
        s.strip_prefix("weixin:")
            .filter(|id| !id.is_empty())
            .map(|id| Target::Single(id.to_string()))
    }
}

#[derive(Debug, Clone)]
pub struct Inbound {
    pub target: Target,
    pub msg_id: String,
    /// 收到的 context_token，回复时回传（关联会话窗口）
    pub context_token: String,
    pub content: String,
    /// 发送者 from_user_id（形如 xxx@im.wechat），用于主人白名单
    pub sender: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub bot_id: String,
    pub bot_token: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub user_id: String,
}

impl Session {
    pub fn api_base(&self) -> String {
        if self.base_url.trim().is_empty() {
            LOGIN_BASE_URL.to_string()
        } else {
            self.base_url.trim_end_matches('/').to_string()
        }
    }
}

pub struct WeixinClient {
    http: reqwest::Client,
    cfg: WeixinCfg,
    /// 数据目录（默认 config::data_dir()；测试可注入）
    dir: PathBuf,
    session: StdMutex<Option<Session>>,
    cursor: StdMutex<String>,
    context_tokens: StdMutex<HashMap<String, String>>,
    /// 打字票据缓存：user → (typing_ticket, 取得时刻)；TTL 600s
    typing_cache: StdMutex<HashMap<String, (String, std::time::Instant)>>,
    /// 正在「输入中」的用户（后台任务定时刷新；回复时移出并停掉）
    typing_users: StdMutex<std::collections::HashSet<String>>,
    seq: AtomicU64,
    /// 测试用：覆盖 API/CDN 基地址（mock server）
    override_base: Option<String>,
    override_cdn: Option<String>,
}

impl WeixinClient {
    pub fn new(cfg: WeixinCfg) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let dir = crate::config::data_dir();
        let session = std::fs::read_to_string(dir.join("weixin_session.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Session>(&s).ok());
        let cursor = std::fs::read_to_string(dir.join("weixin_cursor.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["get_updates_buf"].as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let context_tokens = std::fs::read_to_string(dir.join("weixin_context.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok())
            .unwrap_or_default();
        WeixinClient {
            http,
            cfg,
            dir,
            session: StdMutex::new(session),
            cursor: StdMutex::new(cursor),
            context_tokens: StdMutex::new(context_tokens),
            typing_cache: StdMutex::new(HashMap::new()),
            typing_users: StdMutex::new(std::collections::HashSet::new()),
            seq: AtomicU64::new(1),
            override_base: None,
            override_cdn: None,
        }
    }

    /// 测试用：指定 API/CDN 基地址与数据目录（mock）
    #[cfg(test)]
    pub fn with_bases(cfg: WeixinCfg, base: &str, cdn: &str, dir: PathBuf) -> Self {
        let mut c = Self::new(cfg);
        c.override_base = Some(base.trim_end_matches('/').to_string());
        c.override_cdn = Some(cdn.trim_end_matches('/').to_string());
        c.dir = dir;
        c
    }

    #[cfg(test)]
    pub fn set_session_for_test(&self, s: Session) {
        *self.session.lock().unwrap() = Some(s);
    }

    pub fn has_session(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    fn cdn_base(&self) -> String {
        if let Some(c) = &self.override_cdn {
            return c.clone();
        }
        self.cfg
            .cdn_base_url
            .clone()
            .unwrap_or_else(|| DEFAULT_CDN_BASE.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    fn api_base(&self) -> String {
        if let Some(b) = &self.override_base {
            return b.clone();
        }
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            let b = s.api_base();
            if !b.is_empty() {
                return b;
            }
        }
        self.cfg
            .base_url
            .clone()
            .unwrap_or_else(|| LOGIN_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    fn token(&self) -> Option<String> {
        self.session.lock().unwrap().as_ref().map(|s| s.bot_token.clone())
    }

    fn base_info(&self) -> Value {
        json!({ "channel_version": CHANNEL_VERSION, "bot_agent": BOT_AGENT })
    }

    /// client_id 是微信服务端的去重键：必须跨进程重启也唯一（时间戳+pid+序号），
    /// 否则重启后序号从头开始、与重启前已发消息撞 id，服务端会 200 但静默丢弃！
    fn next_client_id(&self) -> String {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!(
            "lyzbot-{}-{}-{}",
            ms,
            std::process::id(),
            self.seq.fetch_add(1, Ordering::SeqCst)
        )
    }

    // ------------------------------------------------------------------
    // HTTP 基础
    // ------------------------------------------------------------------

    fn uin_header() -> String {
        let v: u32 = rand::random();
        B64.encode(v.to_string().as_bytes())
    }

    fn get_req(&self, url: &str, timeout: Duration) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .timeout(timeout)
            .header("iLink-App-Id", ILINK_APP_ID)
            .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION.to_string())
    }

    fn post_req(&self, url: &str, token: Option<&str>, timeout: Duration) -> reqwest::RequestBuilder {
        let mut r = self
            .http
            .post(url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("iLink-App-Id", ILINK_APP_ID)
            .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION.to_string())
            .header("X-WECHAT-UIN", Self::uin_header());
        if let Some(t) = token {
            r = r
                .header("AuthorizationType", "ilink_bot_token")
                .header("Authorization", format!("Bearer {}", t.trim()));
        }
        r
    }

    /// POST JSON 到 api_base + endpoint（auth=true 时带当前 bot_token）；返回解析后的 JSON（空体=Null）
    async fn post_api(&self, endpoint: &str, body: &Value, auth: bool, timeout: Duration) -> Result<Value> {
        let token = if auth {
            Some(self.token().ok_or_else(|| anyhow!("尚未登录微信（先 lyzbot weixin login）"))?)
        } else {
            None
        };
        let base = self.api_base();
        let url = format!("{base}/{endpoint}");
        let text = self
            .post_req(&url, token.as_deref(), timeout)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {endpoint}"))?
            .text()
            .await
            .with_context(|| format!("读 {endpoint} 响应"))?;
        parse_json_or_null(&text).with_context(|| format!("解析 {endpoint} 响应"))
    }

    async fn get_api(&self, base: &str, endpoint: &str, timeout: Duration) -> Result<Value> {
        let url = format!("{}/{}", base.trim_end_matches('/'), endpoint);
        let text = self
            .get_req(&url, timeout)
            .send()
            .await
            .with_context(|| format!("GET {endpoint}"))?
            .error_for_status()
            .with_context(|| format!("GET {endpoint}"))?
            .text()
            .await?;
        parse_json_or_null(&text).with_context(|| format!("解析 {endpoint} 响应"))
    }

    // ------------------------------------------------------------------
    // 扫码登录
    // ------------------------------------------------------------------

    /// 扫码登录：申请二维码链接 → 长轮询状态 → 成功后保存 session。返回 Session。
    pub async fn login(&self) -> Result<Session> {
        let mut cur_base = self
            .override_base
            .clone()
            .or_else(|| self.cfg.base_url.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| LOGIN_BASE_URL.to_string());
        let mut refresh = 0u32;
        loop {
            // 1) 申请二维码
            let qr = self
                .post_api(
                    "ilink/bot/get_bot_qrcode?bot_type=3",
                    &json!({ "local_token_list": [] }),
                    false,
                    self.cfg.api_timeout(),
                )
                .await
                .context("申请登录二维码")?;
            let qrcode = qr["qrcode"]
                .as_str()
                .ok_or_else(|| anyhow!("get_bot_qrcode 缺 qrcode 字段: {qr}"))?
                .to_string();
            let qr_url = qr["qrcode_img_content"].as_str().unwrap_or("").to_string();
            let _ = std::fs::write(self.dir.join("weixin_login_url.txt"), &qr_url);
            println!();
            println!("请用手机微信打开以下链接（或复制到微信里打开）完成绑定：");
            println!("  {qr_url}");
            println!("（链接约 5 分钟有效；文件也在 weixin_login_url.txt）");
            println!();

            // 2) 轮询状态
            let mut verify_code: Option<String> = None;
            let mut scanned_printed = false;
            loop {
                let mut ep = format!(
                    "ilink/bot/get_qrcode_status?qrcode={}",
                    urlenc(&qrcode)
                );
                if let Some(c) = &verify_code {
                    ep.push_str(&format!("&verify_code={}", urlenc(c)));
                }
                let st = match self.get_api(&cur_base, &ep, self.cfg.qr_poll_timeout()).await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!("poll qrcode status 失败（重试）: {e:#}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                let status = st["status"].as_str().unwrap_or("");
                if status.contains("need_verifycode") {
                    println!("请输入手机微信显示的数字（回车确认）：");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    verify_code = Some(line.trim().to_string());
                    continue;
                }
                match status {
                    "wait" => {}
                    "scaned" => {
                        verify_code = None;
                        if !scanned_printed {
                            println!("已扫码，请在手机上确认…");
                            scanned_printed = true;
                        }
                    }
                    "expired" => {
                        refresh += 1;
                        if refresh > self.cfg.max_qr_refresh_val() {
                            bail!("二维码多次过期，请稍后重新运行 lyzbot weixin login");
                        }
                        println!("⏳ 二维码已过期，刷新中…");
                        break; // 重新申请
                    }
                    "scaned_but_redirect" => {
                        if let Some(h) = st["redirect_host"].as_str() {
                            if !h.is_empty() {
                                tracing::info!("IDC 重定向 → {h}");
                                cur_base = format!("https://{h}");
                            }
                        }
                    }
                    "binded_redirect" => {
                        bail!("该微信已绑定过（binded_redirect），无需重新连接（若本地凭据丢失，请先在微信取消旧绑定再登录）");
                    }
                    "confirmed" | "binded" => {
                        let bot_id = st["ilink_bot_id"]
                            .as_str()
                            .or_else(|| st["bot_id"].as_str())
                            .unwrap_or("")
                            .to_string();
                        if bot_id.is_empty() {
                            bail!("登录确认但未返回 ilink_bot_id: {st}");
                        }
                        let token = st["bot_token"].as_str().unwrap_or("").to_string();
                        let baseurl = st["baseurl"].as_str().unwrap_or("").to_string();
                        let user_id = st["ilink_user_id"].as_str().unwrap_or("").to_string();
                        let sess = Session {
                            bot_id,
                            bot_token: token,
                            base_url: if baseurl.is_empty() { cur_base.clone() } else { baseurl },
                            user_id,
                        };
                        let dir = &self.dir;
                        std::fs::create_dir_all(dir)?;
                        std::fs::write(self.dir.join("weixin_session.json"), serde_json::to_string_pretty(&sess)?)?;
                        *self.session.lock().unwrap() = Some(sess.clone());
                        println!("✅ 微信绑定成功：bot={} user={}", sess.bot_id, sess.user_id);
                        return Ok(sess);
                    }
                    "verify_code_blocked" => {
                        println!("⛔ 验证码多次输入错误");
                        refresh += 1;
                        if refresh > self.cfg.max_qr_refresh_val() {
                            bail!("验证码多次错误，登录流程停止");
                        }
                        break;
                    }
                    other => tracing::debug!("未知 qrcode 状态: {other}"),
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    // ------------------------------------------------------------------
    // 收消息（长轮询）
    // ------------------------------------------------------------------

    pub async fn run(self: Arc<Self>, tx: Sender<Inbound>) -> Result<()> {
        // 打字状态刷新：微信打字状态约 5 秒过期，定时重发（官方 weixin 插件 2s 一次）
        {
            let this = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(this.cfg.typing_refresh_ms())).await;
                    let users: Vec<String> =
                        this.typing_users.lock().unwrap().iter().cloned().collect();
                    for u in users {
                        if !this.typing_users.lock().unwrap().contains(&u) {
                            continue; // 期间已回复完毕
                        }
                        this.set_typing(&u, true).await;
                    }
                }
            });
        }
        let mut fails = 0u32;
        loop {
            if !self.has_session() {
                tracing::error!("尚未登录微信：先运行 `lyzbot weixin login` 扫码绑定");
                return Err(anyhow!("尚未登录微信"));
            }
            match self.poll_once(&tx).await {
                Ok(_) => fails = 0,
                Err(e) => {
                    fails += 1;
                    let wait = if fails < 3 { 2 } else { 30 };
                    tracing::error!("微信 getupdates 失败(第 {fails} 次，{wait}s 后重试): {e:#}");
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
            }
        }
    }

    async fn poll_once(self: &Arc<Self>, tx: &Sender<Inbound>) -> Result<()> {
        let buf = self.cursor.lock().unwrap().clone();
        let body = json!({
            "get_updates_buf": buf,
            "base_info": self.base_info(),
        });
        let resp = match self
            .post_api("ilink/bot/getupdates", &body, true, self.cfg.long_poll_timeout())
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // 长轮询超时（服务端 35s 挂起 + 客户端 40s 超时）视为正常
                if e.to_string().contains("timed out") || e.to_string().contains("timeout") {
                    return Ok(());
                }
                return Err(e);
            }
        };
        let errcode = resp["errcode"].as_i64().unwrap_or(0);
        if errcode == -14 {
            tracing::warn!("微信会话超时（errcode=-14），暂停 1 小时后恢复");
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return Ok(());
        }
        if let Some(ret) = resp["ret"].as_i64() {
            if ret != 0 {
                bail!("getupdates ret={ret} errmsg={}", resp["errmsg"]);
            }
        }
        if let Some(b) = resp["get_updates_buf"].as_str() {
            if !b.is_empty() && b != buf {
                *self.cursor.lock().unwrap() = b.to_string();
                let _ = std::fs::write(
                    self.dir.join("weixin_cursor.json"),
                    json!({ "get_updates_buf": b }).to_string(),
                );
            }
        }
        let msgs = resp["msgs"].as_array().cloned().unwrap_or_default();
        for m in &msgs {
            self.handle_msg(m, tx).await;
        }
        Ok(())
    }

    async fn handle_msg(self: &Arc<Self>, m: &Value, tx: &Sender<Inbound>) {
        // 只处理用户发的消息（message_type: 1=USER, 2=BOT）
        if m["message_type"].as_i64().unwrap_or(0) != 1 {
            return;
        }
        let from = m["from_user_id"].as_str().unwrap_or("").to_string();
        if from.is_empty() {
            return;
        }
        let ctx = m["context_token"].as_str().unwrap_or("").to_string();
        if !ctx.is_empty() {
            let mut map = self.context_tokens.lock().unwrap();
            if map.get(&from) != Some(&ctx) {
                map.insert(from.clone(), ctx.clone());
                let _ = std::fs::write(
                    self.dir.join("weixin_context.json"),
                    serde_json::to_string(&*map).unwrap_or_default(),
                );
            }
        }
        let msg_id = val_to_string(&m["message_id"]);
        let msg_id = if msg_id.is_empty() {
            val_to_string(&m["client_id"])
        } else {
            msg_id
        };
        let mut parts: Vec<String> = Vec::new();
        let items = m["item_list"].as_array().cloned().unwrap_or_default();
        for it in &items {
            match it["type"].as_i64().unwrap_or(0) {
                1 => {
                    // 文本
                    if let Some(t) = it["text_item"]["text"].as_str() {
                        if !t.trim().is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                }
                2 => {
                    // 图片：aeskey(hex) 优先，其次 media.aes_key
                    let img = &it["image_item"];
                    let media = &img["media"];
                    let key = img["aeskey"]
                        .as_str()
                        .and_then(hex16)
                        .or_else(|| media["aes_key"].as_str().and_then(parse_aes_key));
                    parts.push(match self.fetch_media(media, key, &msg_id, "img", None).await {
                        Ok(p) => format!("[用户发送了图片，已保存到: {}]", p.display()),
                        Err(e) => format!("[用户发送了图片，但下载失败: {e}]"),
                    });
                }
                3 => {
                    // 语音：优先用微信服务端转写 text；否则下载 silk
                    let v = &it["voice_item"];
                    let t = v["text"].as_str().unwrap_or("").trim().to_string();
                    if !t.is_empty() {
                        parts.push(format!("[用户语音转写] {t}"));
                    } else {
                        let media = &v["media"];
                        let key = media["aes_key"].as_str().and_then(parse_aes_key);
                        parts.push(match self.fetch_media(media, key, &msg_id, "voice", None).await {
                            Ok(p) => format!("[用户发送了语音，已保存到: {}]", p.display()),
                            Err(e) => format!("[用户发送了语音，但下载失败: {e}]"),
                        });
                    }
                }
                4 => {
                    let f = &it["file_item"];
                    let media = &f["media"];
                    let name = f["file_name"].as_str().map(|s| s.to_string());
                    let key = media["aes_key"].as_str().and_then(parse_aes_key);
                    parts.push(
                        match self
                            .fetch_media(media, key, &msg_id, "file", name.as_deref())
                            .await
                        {
                            Ok(p) => format!("[用户发送了文件，已保存到: {}]", p.display()),
                            Err(e) => format!("[用户发送了文件，但下载失败: {e}]"),
                        },
                    );
                }
                5 => {
                    let v = &it["video_item"];
                    let media = &v["media"];
                    let key = media["aes_key"].as_str().and_then(parse_aes_key);
                    parts.push(match self.fetch_media(media, key, &msg_id, "video", None).await {
                        Ok(p) => format!("[用户发送了视频，已保存到: {}]", p.display()),
                        Err(e) => format!("[用户发送了视频，但下载失败: {e}]"),
                    });
                }
                other => tracing::debug!("微信未知 item type: {other}，忽略"),
            }
        }
        let content = parts.join("\n").trim().to_string();
        if content.is_empty() {
            return;
        }
        self.typing_begin(&from);
        let _ = tx
            .send(Inbound {
                target: Target::Single(from.clone()),
                msg_id,
                context_token: ctx,
                content,
                sender: from,
            })
            .await;
    }

    /// 下载并解密一个 CDNMedia 引用，落盘返回路径
    async fn fetch_media(
        &self,
        media: &Value,
        key: Option<[u8; 16]>,
        msg_id: &str,
        kind: &str,
        file_name: Option<&str>,
    ) -> Result<PathBuf> {
        let full = media["full_url"].as_str().unwrap_or("");
        let qp = media["encrypt_query_param"].as_str().unwrap_or("");
        let url = if !full.trim().is_empty() {
            full.trim().to_string()
        } else if !qp.is_empty() {
            format!("{}/download?encrypted_query_param={}", self.cdn_base(), urlenc(qp))
        } else {
            bail!("无下载地址（full_url/encrypt_query_param 均空）");
        };
        let raw = self
            .http
            .get(&url)
            .timeout(self.cfg.media_timeout())
            .send()
            .await
            .context("下载媒体")?
            .error_for_status()?
            .bytes()
            .await
            .context("读取媒体")?;
        let plain = match key {
            Some(k) => aes_ecb_decrypt(&k, &raw)?,
            None => raw.to_vec(),
        };
        let dir = self.dir.join("media").join("weixin");
        std::fs::create_dir_all(&dir)?;
        let safe: String = msg_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let safe = if safe.is_empty() { "media".to_string() } else { safe };
        let ext = file_name
            .and_then(|n| n.rsplit('.').next())
            .filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_else(|| default_ext(&plain, kind).to_string());
        let path = dir.join(format!("{safe}.{ext}"));
        std::fs::write(&path, &plain)?;
        tracing::info!("微信 {kind} 已保存: {} ({} 字节)", path.display(), plain.len());
        Ok(path)
    }

    // ------------------------------------------------------------------
    // 发消息
    // ------------------------------------------------------------------

    fn context_for(&self, user: &str) -> String {
        self.context_tokens
            .lock()
            .unwrap()
            .get(user)
            .cloned()
            .unwrap_or_default()
    }

    /// 取/刷新 typing_ticket（ilink/bot/getconfig，TTL 600s；官方 weixin 插件同款）
    async fn typing_ticket(&self, user: &str) -> Option<String> {
        {
            let m = self.typing_cache.lock().unwrap();
            if let Some((t, at)) = m.get(user) {
                if at.elapsed().as_secs() < 600 {
                    return Some(t.clone());
                }
            }
        }
        let mut body = json!({ "ilink_user_id": user });
        let ctx = self.context_for(user);
        if !ctx.is_empty() {
            body["context_token"] = json!(ctx);
        }
        let r = self
            .post_api("ilink/bot/getconfig", &body, true, self.cfg.api_timeout())
            .await
            .ok()?;
        let t = r["typing_ticket"].as_str().unwrap_or("").trim().to_string();
        if t.is_empty() {
            return None;
        }
        let mut m = self.typing_cache.lock().unwrap();
        if m.len() > 256 {
            m.clear();
        }
        m.insert(user.to_string(), (t.clone(), std::time::Instant::now()));
        Some(t)
    }

    /// 发/停「对方正在输入…」（ilink/bot/sendtyping：status 1=开始 2=停止；失败只记 debug）
    pub async fn set_typing(&self, user: &str, on: bool) {
        if !self.cfg.typing_enabled() {
            return;
        }
        let Some(ticket) = self.typing_ticket(user).await else {
            return;
        };
        let payload = json!({
            "ilink_user_id": user,
            "typing_ticket": ticket,
            "status": if on { 1 } else { 2 }
        });
        if let Err(e) = self
            .post_api("ilink/bot/sendtyping", &payload, true, self.cfg.api_timeout())
            .await
        {
            tracing::debug!("微信 typing {} 失败: {e:#}", if on { "start" } else { "stop" });
        }
    }

    /// 某用户开始处理：显示打字状态并加入刷新集合
    fn typing_begin(self: &Arc<Self>, user: &str) {
        if !self.cfg.typing_enabled() {
            return;
        }
        self.typing_users.lock().unwrap().insert(user.to_string());
        let this = self.clone();
        let u = user.to_string();
        tokio::spawn(async move { this.set_typing(&u, true).await; });
    }

    /// 某用户开始正式回复：移出刷新集合并立即停掉打字状态
    async fn typing_end(&self, user: &str) {
        let was = self.typing_users.lock().unwrap().remove(user);
        if was {
            self.set_typing(user, false).await;
        }
    }

    /// 回复文本（按 1800 字切片；context_token 为空时回退到最近缓存的 token）
    pub async fn respond(&self, target: &Target, context_token: &str, content: &str) -> Result<()> {
        let to = target.user();
        self.typing_end(to).await;
        let Some(content) = crate::channel::shape_outbound(content) else {
            return Ok(());
        };
        for chunk in chunk_markdown(&content, self.cfg.chunk_chars_val()) {
            let ctx = if !context_token.is_empty() {
                context_token.to_string()
            } else {
                self.context_for(to)
            };
            let mut msg = json!({
                "from_user_id": "",
                "to_user_id": to,
                "client_id": self.next_client_id(),
                "message_type": 2,
                "message_state": 2,
                "item_list": [{ "type": 1, "text_item": { "text": chunk } }],
            });
            if !ctx.is_empty() {
                msg["context_token"] = json!(ctx);
            }
            let resp = self
                .post_api("ilink/bot/sendmessage", &json!({ "msg": msg }), true, self.cfg.api_timeout())
                .await?;
            tracing::info!("sendmessage 应答: {}", resp.to_string().chars().take(300).collect::<String>());
            if let Some(ret) = resp.get("ret").and_then(|v| v.as_i64()) {
                if ret != 0 {
                    bail!("sendmessage ret={ret} errmsg={}", resp["errmsg"]);
                }
            }
            let d = self.cfg.chunk_delay_ms();
            if d > 0 {
                tokio::time::sleep(Duration::from_millis(d)).await;
            }
        }
        Ok(())
    }

    /// 主动推送（cron / 后台任务 / 重启确认用；无 context_token 时用缓存的）
    ///
    /// 微信「会话窗口」外的主动推送会被服务端拒（实测 ret=-2 prepare failed，缓存 token
    /// 约 1 天未刷新即失效，且不带 context_token 也救不回来）→ 落盘到离线待补发队列，
    /// 等用户下次在微信发言（带上新鲜 context_token）时由 flush_pending 补发。
    pub async fn send_proactive(&self, target: &Target, content: &str) -> Result<()> {
        match self.respond(target, "", content).await {
            Ok(()) => Ok(()),
            Err(e) => {
                self.enqueue_pending(target.user(), content);
                tracing::warn!("微信主动推送未送达，已存入离线待补发队列（用户下次发言时补发）: {e:#}");
                Err(e)
            }
        }
    }

    fn pending_path(&self) -> PathBuf {
        self.dir.join("weixin_pending.json")
    }

    /// 入队一条离线通知（同用户同文本去重——重启确认这类循环重试会多次调用；上限 50 条）
    pub fn enqueue_pending(&self, to: &str, text: &str) {
        let mut v: Vec<Value> = std::fs::read_to_string(self.pending_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if v.iter().any(|x| x["to"] == to && x["text"] == text) {
            return;
        }
        v.push(json!({"to": to, "ts": unix_now(), "text": text}));
        if v.len() > 50 {
            let cut = v.len() - 50;
            v.drain(0..cut);
        }
        if let Err(e) = self.save_pending(&v) {
            tracing::warn!("写离线待补发队列失败: {e}");
        }
    }

    fn save_pending(&self, v: &[Value]) -> std::io::Result<()> {
        let p = self.pending_path();
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(v).unwrap_or_default())?;
        std::fs::rename(&tmp, &p)
    }

    /// 用户刚发来消息（有新鲜 context_token）→ 补发离线队列里给该用户的通知。
    /// 返回成功补发条数；中途某条失败即停（剩余留待下次）。
    pub async fn flush_pending(&self, target: &Target, context_token: &str) -> usize {
        if context_token.is_empty() {
            return 0;
        }
        let to = target.user();
        let items: Vec<Value> = std::fs::read_to_string(self.pending_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if items.is_empty() {
            return 0;
        }
        let mut sent = 0usize;
        let mut remaining: Vec<Value> = Vec::new();
        let mut failed = false;
        for item in items {
            if failed || item["to"] != to {
                remaining.push(item);
                continue;
            }
            let text = item["text"].as_str().unwrap_or("").to_string();
            let mins = unix_now().saturating_sub(item["ts"].as_u64().unwrap_or(0)) / 60;
            let when = if mins < 1 {
                "刚才".to_string()
            } else if mins < 120 {
                format!("{mins} 分钟前")
            } else if mins < 2880 {
                format!("{} 小时前", mins / 60)
            } else {
                format!("{} 天前", mins / 1440)
            };
            let msg = format!("📮 {when}有一条通知没能及时送达（微信不在会话窗口），现在补发：\n{text}");
            match self.respond(target, context_token, &msg).await {
                Ok(()) => sent += 1,
                Err(e) => {
                    tracing::warn!("离线通知补发失败（保留待下次）: {e:#}");
                    failed = true;
                    remaining.push(item);
                }
            }
        }
        if let Err(e) = self.save_pending(&remaining) {
            tracing::warn!("写离线待补发队列失败: {e}");
        }
        if sent > 0 {
            tracing::info!("✅ 微信离线通知补发 {sent} 条");
        }
        sent
    }

    /// 发送本地附件（图片/视频/文件）：AES-128-ECB 加密上传 CDN 后在 sendmessage 中引用
    pub async fn send_media(&self, target: &Target, context_token: &str, path: &str) -> Result<()> {
        let to = target.user();
        self.typing_end(to).await;
        let data = std::fs::read(path).with_context(|| format!("读附件 {path}"))?;
        if data.is_empty() {
            bail!("附件为空: {path}");
        }
        let name = path.rsplit(['/', '\\']).next().unwrap_or("file").to_string();
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let (media_type, kind) = match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => (1u32, "image"),
            "mp4" | "mov" | "m4v" | "avi" | "mkv" => (2u32, "video"),
            _ => (3u32, "file"),
        };

        // 1) 准备密钥/哈希/尺寸
        let rawsize = data.len() as u64;
        let rawfilemd5 = format!("{:x}", Md5::digest(&data));
        let filesize = aes_ecb_padded_size(data.len()) as u64;
        let filekey: Vec<u8> = (0..16).map(|_| rand::random::<u8>()).collect();
        let filekey_hex: String = filekey.iter().map(|b| format!("{b:02x}")).collect();
        let aeskey: [u8; 16] = rand::random();
        let aeskey_hex: String = aeskey.iter().map(|b| format!("{b:02x}")).collect();

        // 2) 申请上传地址
        let r = self
            .post_api(
                "ilink/bot/getuploadurl",
                &json!({
                    "filekey": filekey_hex,
                    "media_type": media_type,
                    "to_user_id": to,
                    "rawsize": rawsize,
                    "rawfilemd5": rawfilemd5,
                    "filesize": filesize,
                    "no_need_thumb": true,
                    "aeskey": aeskey_hex,
                    "base_info": self.base_info(),
                }),
                true,
                self.cfg.api_timeout(),
            )
            .await
            .context("getuploadurl")?;
        let upload_full = r["upload_full_url"].as_str().unwrap_or("").trim().to_string();
        let upload_param = r["upload_param"].as_str().unwrap_or("").to_string();
        let upload_url = if !upload_full.is_empty() {
            upload_full
        } else if !upload_param.is_empty() {
            format!(
                "{}/upload?encrypted_query_param={}&filekey={}",
                self.cdn_base(),
                urlenc(&upload_param),
                urlenc(&filekey_hex)
            )
        } else {
            bail!("getuploadurl 未返回上传地址: {r}");
        };

        // 3) AES-128-ECB(PKCS7) 加密并上传（5xx 重试最多 3 次，4xx 立即失败）
        let cipher = aes_ecb_encrypt(&aeskey, &data)?;
        let mut download_param = String::new();
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=3 {
            let resp = self
                .http
                .post(&upload_url)
                .timeout(self.cfg.media_timeout())
                .header("Content-Type", "application/octet-stream")
                .body(cipher.clone())
                .send()
                .await;
            match resp {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_client_error() {
                        let msg = resp
                            .headers()
                            .get("x-error-message")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        bail!("CDN 上传被拒 HTTP {}: {msg}", status.as_u16());
                    }
                    if status.as_u16() != 200 {
                        let msg = resp
                            .headers()
                            .get("x-error-message")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        last_err = Some(anyhow!("CDN 上传服务端错误 HTTP {}: {msg}", status.as_u16()));
                    } else {
                        let p = resp
                            .headers()
                            .get("x-encrypted-param")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        if p.is_empty() {
                            last_err = Some(anyhow!("CDN 响应缺 x-encrypted-param"));
                        } else {
                            download_param = p;
                            break;
                        }
                    }
                }
                Err(e) => last_err = Some(anyhow!("CDN 上传失败: {e}")),
            }
            if attempt < 3 {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
            }
        }
        if download_param.is_empty() {
            return Err(last_err.unwrap_or_else(|| anyhow!("CDN 上传 3 次均失败")));
        }

        // 4) sendmessage 引用已上传文件
        let aes_b64 = B64.encode(aeskey);
        let media_ref = json!({
            "encrypt_query_param": download_param,
            "aes_key": aes_b64,
            "encrypt_type": 1,
        });
        let item = match kind {
            "image" => json!({
                "type": 2,
                "image_item": { "media": media_ref, "mid_size": filesize }
            }),
            "video" => json!({
                "type": 5,
                "video_item": { "media": media_ref, "video_size": filesize }
            }),
            _ => json!({
                "type": 4,
                "file_item": { "media": media_ref, "file_name": name, "len": rawsize.to_string() }
            }),
        };
        let ctx = if !context_token.is_empty() {
            context_token.to_string()
        } else {
            self.context_for(to)
        };
        let mut msg = json!({
            "from_user_id": "",
            "to_user_id": to,
            "client_id": self.next_client_id(),
            "message_type": 2,
            "message_state": 2,
            "item_list": [item],
        });
        if !ctx.is_empty() {
            msg["context_token"] = json!(ctx);
        }
        let resp = self
            .post_api("ilink/bot/sendmessage", &json!({ "msg": msg }), true, self.cfg.api_timeout())
            .await?;
        if let Some(ret) = resp.get("ret").and_then(|v| v.as_i64()) {
            if ret != 0 {
                bail!("sendmessage(附件 {kind}) ret={ret} errmsg={}", resp["errmsg"]);
            }
        }
        tracing::info!("微信已发送附件({kind}): {path} ({} 字节)", data.len());
        Ok(())
    }
}

// ----------------------------------------------------------------------
// 工具函数
// ----------------------------------------------------------------------

/// 解析 JSON；空体返回 Null（sendmessage 成功时可能无响应体）
fn parse_json_or_null(text: &str) -> Result<Value> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(t)?)
}

fn val_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// RFC3986 百分号编码（保留 A-Za-z0-9-_.~）
fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 32 字符 hex → 16 字节
fn hex16(s: &str) -> Option<[u8; 16]> {
    let t = s.trim();
    if t.len() != 32 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 兼容两种编码的 aes_key：base64(16 字节) 或 base64(32 字符 hex)
fn parse_aes_key(aes_key_base64: &str) -> Option<[u8; 16]> {
    let t = aes_key_base64.trim();
    if t.is_empty() {
        return None;
    }
    let padded = if t.len() % 4 == 0 {
        t.to_string()
    } else {
        format!("{t}{}", "=".repeat(4 - t.len() % 4))
    };
    let raw = B64
        .decode(padded.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(t.as_bytes()))
        .ok()?;
    if raw.len() == 16 {
        let mut out = [0u8; 16];
        out.copy_from_slice(&raw);
        return Some(out);
    }
    if raw.len() == 32 {
        if let Ok(s) = std::str::from_utf8(&raw) {
            return hex16(s);
        }
    }
    None
}

/// AES-128-ECB + PKCS#7 填充后的密文长度
fn aes_ecb_padded_size(n: usize) -> usize {
    (n / 16 + 1) * 16
}

fn aes_ecb_encrypt(key: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyInit};
    type Enc = aes::Aes128;
    let mut buf = vec![0u8; data.len() + 16];
    buf[..data.len()].copy_from_slice(data);
    let ct = Enc::new(key.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
        .map_err(|e| anyhow!("AES-ECB 加密失败: {e}"))?;
    Ok(ct.to_vec())
}

fn aes_ecb_decrypt(key: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyInit};
    type Dec = aes::Aes128;
    if data.is_empty() || data.len() % 16 != 0 {
        bail!("密文长度非法: {}", data.len());
    }
    let mut buf = data.to_vec();
    let pt = Dec::new(key.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|e| anyhow!("AES-ECB 解密失败: {e}"))?;
    Ok(pt.to_vec())
}

/// file 未带扩展名时按文件头/类型猜
fn default_ext(data: &[u8], kind: &str) -> &'static str {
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
    } else if data.starts_with(b"\x02#!SILK") {
        "silk"
    } else if data.starts_with(b"PK\x03\x04") {
        "zip"
    } else {
        match kind {
            "image" | "img" => "jpg",
            "video" => "mp4",
            "voice" => "silk",
            _ => "bin",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_roundtrip() {
        let t = Target::Single("abc@im.wechat".into());
        assert_eq!(t.session_key(), "weixin:abc@im.wechat");
        let p = Target::parse("weixin:abc@im.wechat").unwrap();
        assert_eq!(p.user(), "abc@im.wechat");
        assert!(Target::parse("weixin:").is_none());
        assert!(Target::parse("qq:c2c:x").is_none());
    }

    #[test]
    fn aes_ecb_roundtrip_and_sizes() {
        let key = [7u8; 16];
        for n in [0usize, 1, 15, 16, 17, 1000] {
            let plain: Vec<u8> = (0..n).map(|i| i as u8).collect();
            let ct = aes_ecb_encrypt(&key, &plain).unwrap();
            assert_eq!(ct.len(), aes_ecb_padded_size(n));
            assert_eq!(ct.len() % 16, 0);
            let pt = aes_ecb_decrypt(&key, &ct).unwrap();
            assert_eq!(pt, plain);
        }
    }

    #[test]
    fn parses_both_aes_key_encodings() {
        let key = [0xABu8; 16];
        let b64_raw = B64.encode(key);
        assert_eq!(parse_aes_key(&b64_raw), Some(key));
        let hexs: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let b64_hex = B64.encode(hexs.as_bytes());
        assert_eq!(parse_aes_key(&b64_hex), Some(key));
        assert!(parse_aes_key("").is_none());
        assert!(parse_aes_key("abc").is_none());
        // 缺 padding 也能解
        let nopad = b64_raw.trim_end_matches('=');
        assert_eq!(parse_aes_key(nopad), Some(key));
        assert_eq!(hex16(&"ab".repeat(16)), Some([0xab; 16]));
        assert!(hex16("zz").is_none());
    }

    #[test]
    fn urlenc_basics() {
        assert_eq!(urlenc("a b&c/d=e"), "a%20b%26c%2Fd%3De");
        assert_eq!(urlenc("AZaz09-_.~"), "AZaz09-_.~");
    }

    #[test]
    fn chunks_long_text() {
        let s: String = "字".repeat(4000);
        let parts = chunk_markdown(&s, 1800);
        assert!(parts.len() >= 3, "{}", parts.len());
        assert!(parts.iter().all(|p| p.chars().count() <= 1800));
        // 去掉 (i/n) 序号后拼回应等于原文
        let n = parts.len();
        let re: String = parts
            .iter()
            .enumerate()
            .map(|(i, p)| p.strip_suffix(&format!(" ({}/{})", i + 1, n)).unwrap().to_string())
            .collect();
        assert_eq!(re, s);
    }

    #[test]
    fn default_ext_sniff() {
        assert_eq!(default_ext(b"\x89PNG\r\n\x1a\n....", "img"), "png");
        assert_eq!(default_ext(b"\xff\xd8\xff\xe0....", "img"), "jpg");
        assert_eq!(default_ext(b"%PDF-1.7 ...", "file"), "pdf");
        assert_eq!(default_ext(b"random", "file"), "bin");
        assert_eq!(default_ext(b"random", "voice"), "silk");
    }

    // ------------------------------------------------------------------
    // 离线 mock server e2e：登录 / 收消息（含加密图片）/ 发文本 / 发图片
    // ------------------------------------------------------------------

    use std::sync::Mutex as StdMutex;

    type ReqRec = (String, String, Vec<(String, String)>, Vec<u8>);

    struct Mock {
        base: String,
        cdn: String,
        reqs: Arc<StdMutex<Vec<ReqRec>>>,
    }

    impl Mock {
        fn find(&self, needle: &str) -> Vec<ReqRec> {
            self.reqs
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.1.contains(needle))
                .cloned()
                .collect()
        }
    }

    fn read_http(stream: &mut std::net::TcpStream) -> (String, String, Vec<(String, String)>, Vec<u8>) {
        use std::io::Read;
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                header_end = None;
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                break;
            }
        }
        let Some(he) = header_end else {
            return (String::new(), String::new(), vec![], vec![]);
        };
        let head = String::from_utf8_lossy(&buf[..he]).to_string();
        let mut lines = head.split("\r\n");
        let first = lines.next().unwrap_or("");
        let mut fp = first.split_whitespace();
        let method = fp.next().unwrap_or("").to_string();
        let path = fp.next().unwrap_or("").to_string();
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut content_len = 0usize;
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                if k == "content-length" {
                    content_len = v.parse().unwrap_or(0);
                }
                headers.push((k, v));
            }
        }
        let mut body = buf[he..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        (method, path, headers, body)
    }

    fn spawn_mock<F>(handler: F) -> Mock
    where
        F: Fn(&str, &str, &[u8]) -> (Vec<(String, String)>, Vec<u8>) + Send + 'static,
    {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let reqs: Arc<StdMutex<Vec<ReqRec>>> = Arc::new(StdMutex::new(Vec::new()));
        let reqs2 = reqs.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (method, path, headers, body) = read_http(&mut stream);
                reqs2
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), headers.clone(), body.clone()));
                let (extra, resp_body) = handler(&method, &path, &body);
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in &extra {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.write_all(&resp_body);
                let _ = stream.flush();
            }
        });
        Mock {
            base: format!("http://{addr}"),
            cdn: format!("http://{addr}/c2c"),
            reqs,
        }
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot_weixin_test_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn frames_parse_json_or_null() {
        assert_eq!(parse_json_or_null("").unwrap(), Value::Null);
        assert_eq!(parse_json_or_null("  ").unwrap(), Value::Null);
        assert_eq!(parse_json_or_null("{\"ret\":0}").unwrap()["ret"], 0);
        assert!(parse_json_or_null("not json").is_err());
        assert_eq!(val_to_string(&json!(12345678901234u64)), "12345678901234");
        assert_eq!(val_to_string(&json!("abc")), "abc");
    }

    #[tokio::test]
    async fn login_then_reply_and_media_e2e() {
        use std::sync::atomic::AtomicU32;
        static QPOLL: AtomicU32 = AtomicU32::new(0);
        let png_plain: &[u8] = b"\x89PNG\r\n\x1a\nHELLO-WEIXIN-IMAGE";
        let png_key = [3u8; 16];
        let png_cipher = aes_ecb_encrypt(&png_key, png_plain).unwrap();
        let png_key_hex: String = png_key.iter().map(|b| format!("{b:02x}")).collect();
        let upload_aes: Arc<StdMutex<Option<[u8; 16]>>> = Arc::new(StdMutex::new(None));
        let upload_aes2 = upload_aes.clone();
        let png_cipher2 = png_cipher.clone();
        let mock = spawn_mock(move |method, path, body| {
            let json_hdr = vec![("Content-Type".to_string(), "application/json".to_string())];
            let j = |v: Value| (json_hdr.clone(), v.to_string().into_bytes());
            // CDN 下载（加密图片）/ 上传（返回 x-encrypted-param 头）
            if path.contains("/c2c/download") {
                return (vec![], png_cipher2.clone());
            }
            if path.contains("/c2c/upload") {
                return (
                    vec![("x-encrypted-param".to_string(), "dl-param-1".to_string())],
                    vec![],
                );
            }
            if path.contains("get_bot_qrcode") {
                return j(json!({"qrcode":"q1","qrcode_img_content":"https://mocked/login/qr"}));
            }
            if path.contains("get_qrcode_status") {
                let n = QPOLL.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    return j(json!({"status":"scaned"}));
                }
                return j(json!({
                    "status":"confirmed",
                    "ilink_bot_id":"bot123@im.bot",
                    "bot_token":"tok-abc",
                    "baseurl":"",
                    "ilink_user_id":"owner@im.wechat"
                }));
            }
            if path.contains("getupdates") {
                return j(json!({
                    "ret":0,
                    "get_updates_buf":"cursor-2",
                    "msgs":[
                        {"message_id": 90071992547409931u64, "message_type": 2, "from_user_id":"bot123@im.bot","item_list":[{"type":1,"text_item":{"text":"bot echo"}}]},
                        {"message_id": 101, "message_type": 1, "from_user_id":"u1@im.wechat", "context_token":"ctx-1",
                         "item_list":[
                            {"type":1,"text_item":{"text":"你好"}},
                            {"type":2,"image_item":{"aeskey": png_key_hex, "media":{"encrypt_query_param":"ep1"}}}
                         ]}
                    ]
                }));
            }
            if path.contains("sendmessage") {
                return j(json!({"ret":0,"message_id":"m1"}));
            }
            if path.contains("getuploadurl") {
                let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if let Some(hex) = req["aeskey"].as_str() {
                    *upload_aes2.lock().unwrap() = hex16(hex);
                }
                // 只给 upload_param，客户端用 cdn_base 拼上传地址（走同一 mock）
                return j(json!({"upload_param":"up-1"}));
            }
            let _ = method;
            j(json!({}))
        });

        let dir = tmp_dir("e2e");
        let cdn_base = format!("{}/c2c", mock.base);
        let client = WeixinClient::with_bases(WeixinCfg::default(), &mock.base, &cdn_base, dir.clone());

        // 1) 登录
        let sess = client.login().await.unwrap();
        assert_eq!(sess.bot_id, "bot123@im.bot");
        assert_eq!(sess.bot_token, "tok-abc");
        assert!(dir.join("weixin_session.json").exists());
        // 登录请求不带 Authorization，但带公共头
        let qr_reqs = mock.find("get_bot_qrcode");
        assert_eq!(qr_reqs.len(), 1);
        let h = &qr_reqs[0].2;
        assert!(h.iter().any(|(k, v)| k == "ilink-app-id" && v == "bot"));
        assert!(h.iter().any(|(k, _)| k == "ilink-app-clientversion"));
        assert!(!h.iter().any(|(k, _)| k == "authorization"));
        assert!(qr_reqs[0].1.contains("bot_type=3"));

        // 2) 长轮询收消息（用户消息 + 机器人回声应被过滤）
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let client = Arc::new(client);
        client.poll_once(&tx).await.unwrap();
        let inb = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inb.sender, "u1@im.wechat");
        assert_eq!(inb.target.session_key(), "weixin:u1@im.wechat");
        assert_eq!(inb.context_token, "ctx-1");
        assert!(inb.content.contains("你好"), "content={}", inb.content);
        assert!(inb.content.contains("图片"), "content={}", inb.content);
        let saved = dir.join("media/weixin/101.png");
        assert_eq!(std::fs::read(&saved).unwrap(), png_plain.to_vec());
        // 机器人回声被过滤（只收到一条）
        assert!(rx.try_recv().is_err());
        // 游标已持久化
        assert!(std::fs::read_to_string(dir.join("weixin_cursor.json")).unwrap().contains("cursor-2"));
        // getupdates 请求带 Bearer token（且游标随请求回传）
        let gu = mock.find("getupdates");
        assert!(gu[0].2.iter().any(|(k, v)| k == "authorization" && v == "Bearer tok-abc"));

        // 3) 发文本：校验 msg 字段
        client.respond(&inb.target, "ctx-1", "收到啦").await.unwrap();
        let sm = mock.find("sendmessage");
        assert_eq!(sm.len(), 1);
        let body: Value = serde_json::from_slice(&sm[0].3).unwrap();
        assert_eq!(body["msg"]["to_user_id"], "u1@im.wechat");
        assert_eq!(body["msg"]["message_type"], 2);
        assert_eq!(body["msg"]["message_state"], 2);
        assert_eq!(body["msg"]["context_token"], "ctx-1");
        assert_eq!(body["msg"]["item_list"][0]["type"], 1);
        assert_eq!(body["msg"]["item_list"][0]["text_item"]["text"], "收到啦");
        assert!(body["msg"]["client_id"].as_str().unwrap().starts_with("lyzbot-"));
        assert!(sm[0].2.iter().any(|(k, v)| k == "authorization" && v == "Bearer tok-abc"));
        assert!(sm[0].2.iter().any(|(k, v)| k == "authorizationtype" && v == "ilink_bot_token"));
        assert!(sm[0].2.iter().any(|(k, _)| k == "x-wechat-uin"));
        // 无 context_token 时（cron 主动推送）回退到缓存 token
        client.send_proactive(&inb.target, "主动推送").await.unwrap();
        let sm2 = mock.find("sendmessage");
        let body2: Value = serde_json::from_slice(&sm2[1].3).unwrap();
        assert_eq!(body2["msg"]["context_token"], "ctx-1");

        // 4) 发图片：上传往返 + sendmessage image_item
        let png_path = dir.join("out.png");
        std::fs::write(&png_path, png_plain).unwrap();
        client
            .send_media(&inb.target, "ctx-1", png_path.to_str().unwrap())
            .await
            .unwrap();
        let gu2 = mock.find("getuploadurl");
        assert_eq!(gu2.len(), 1);
        let up_req: Value = serde_json::from_slice(&gu2[0].3).unwrap();
        assert_eq!(up_req["media_type"], 1);
        assert_eq!(up_req["to_user_id"], "u1@im.wechat");
        assert_eq!(up_req["no_need_thumb"], true);
        assert_eq!(up_req["rawsize"], png_plain.len() as u64);
        assert_eq!(up_req["filesize"], aes_ecb_padded_size(png_plain.len()) as u64);
        let key = upload_aes.lock().unwrap().expect("aeskey 应被记录");
        assert_eq!(hex16(up_req["aeskey"].as_str().unwrap()).unwrap(), key);
        // 上传到 CDN 的密文解密后 = 原图
        let up = mock.find("/c2c/upload");
        assert_eq!(up.len(), 1);
        assert!(up[0].1.contains("filekey="));
        assert_eq!(aes_ecb_decrypt(&key, &up[0].3).unwrap(), png_plain.to_vec());
        // sendmessage 带 image_item 引用 download param 与 base64 aes_key
        let sm3 = mock.find("sendmessage");
        let body3: Value = serde_json::from_slice(&sm3[2].3).unwrap();
        let item = &body3["msg"]["item_list"][0];
        assert_eq!(item["type"], 2);
        assert_eq!(item["image_item"]["media"]["encrypt_query_param"], "dl-param-1");
        assert_eq!(item["image_item"]["media"]["aes_key"], B64.encode(key));
        assert_eq!(item["image_item"]["media"]["encrypt_type"], 1);
        assert_eq!(item["image_item"]["mid_size"], aes_ecb_padded_size(png_plain.len()) as u64);

        // 5) 文件类型附件
        let fpath = dir.join("report.pdf");
        std::fs::write(&fpath, b"%PDF-1.7 test file").unwrap();
        client
            .send_media(&inb.target, "ctx-1", fpath.to_str().unwrap())
            .await
            .unwrap();
        let gu3 = mock.find("getuploadurl");
        let up_req3: Value = serde_json::from_slice(&gu3[1].3).unwrap();
        assert_eq!(up_req3["media_type"], 3);
        let sm4 = mock.find("sendmessage");
        let body4: Value = serde_json::from_slice(&sm4[3].3).unwrap();
        let item4 = &body4["msg"]["item_list"][0];
        assert_eq!(item4["type"], 4);
        assert_eq!(item4["file_item"]["file_name"], "report.pdf");
        assert_eq!(item4["file_item"]["len"], "18");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn proactive_ret2_queued_then_flushed_on_next_message() {
        // 1) 会话窗口外主动推送被服务端拒（ret=-2 prepare failed）→ 入离线待补发队列（同文去重）
        // 2) 用户发言后 flush_pending 用新鲜 token 补发成功并清空队列
        let fail = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let fail2 = fail.clone();
        let mock = spawn_mock(move |_m, path, _body| {
            let json_hdr = vec![("Content-Type".to_string(), "application/json".to_string())];
            let j = |v: Value| (json_hdr.clone(), v.to_string().into_bytes());
            if path.contains("sendmessage") {
                let n = fail2.load(std::sync::atomic::Ordering::SeqCst);
                if n > 0 {
                    fail2.store(n - 1, std::sync::atomic::Ordering::SeqCst);
                    return j(json!({"ret": -2, "errmsg": "prepare failed"}));
                }
                return j(json!({"ret": 0, "message_id": "m-out"}));
            }
            j(json!({}))
        });
        let dir = tmp_dir("pending");
        let cdn_base = format!("{}/c2c", mock.base);
        let client =
            WeixinClient::with_bases(WeixinCfg::default(), &mock.base, &cdn_base, dir.clone());
        client.set_session_for_test(Session {
            bot_id: "b@im.bot".into(),
            bot_token: "tok".into(),
            base_url: String::new(),
            user_id: "u@im.wechat".into(),
        });
        let target = Target::Single("u@im.wechat".into());

        // 主动推送被拒 → Err + 入队；同文重复调用只留一条
        assert!(client.send_proactive(&target, "后台任务完成").await.is_err());
        assert!(client.send_proactive(&target, "后台任务完成").await.is_err());
        let pend: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("weixin_pending.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(pend.as_array().unwrap().len(), 1);
        assert_eq!(pend[0]["text"], "后台任务完成");

        // 用户发言后补发：📮 前缀 + 新 context_token + 队列清空
        let n = client.flush_pending(&target, "ctx-new").await;
        assert_eq!(n, 1);
        let sm = mock.find("sendmessage");
        let last: Value = serde_json::from_slice(&sm.last().unwrap().3).unwrap();
        assert_eq!(last["msg"]["context_token"], "ctx-new");
        let txt = last["msg"]["item_list"][0]["text_item"]["text"]
            .as_str()
            .unwrap();
        assert!(txt.contains("📮") && txt.contains("后台任务完成"), "{txt}");
        let pend2: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("weixin_pending.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(pend2.as_array().unwrap().len(), 0);

        // 空 context_token 不补发；别人的消息不消费我的队列
        client.enqueue_pending("u@im.wechat", "另一条");
        assert_eq!(client.flush_pending(&target, "").await, 0);
        assert_eq!(
            client
                .flush_pending(&Target::Single("other@im.wechat".into()), "ctx-x")
                .await,
            0
        );
        // 正常用户发言 → 这条能被补发
        assert_eq!(client.flush_pending(&target, "ctx-new2").await, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
