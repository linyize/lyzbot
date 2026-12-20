//! QQ 扫码绑定（官方 openclaw/connect 协议）
//!
//! 1. GET https://q.qq.com/ 取反爬 cookie
//! 2. POST https://q.qq.com/lite/create_bind_task {key: b64(AES-256 随机密钥)} → task_id
//! 3. 用户用手机 QQ 打开 https://q.qq.com/qqbot/openclaw/connect.html?task_id=...&_wv=2 授权
//! 4. 轮询 POST https://q.qq.com/lite/poll_bind_result {task_id}
//!    status 0/1=等待 3=过期 其他=完成 → bot_appid / user_openid / bot_encrypt_secret
//! 5. bot_encrypt_secret = b64(iv[12] || ct || tag[16])，AES-256-GCM 用本地 key 解开 = AppSecret
//! 6. 写回 ~/.lyzbot/config.toml [qq]

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::Value;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const HOME: &str = "https://q.qq.com/";
const CREATE: &str = "https://q.qq.com/lite/create_bind_task";
const POLL: &str = "https://q.qq.com/lite/poll_bind_result";

fn dec_secret(key: &[u8], enc_b64: &str) -> Result<String> {
    let payload = B64.decode(enc_b64).map_err(|e| anyhow!("base64: {e}"))?;
    if payload.len() < 12 + 16 {
        return Err(anyhow!("密文太短 ({})", payload.len()));
    }
    let (iv, rest) = payload.split_at(12);
    let (ct, tag) = rest.split_at(rest.len() - 16);
    let mut body = Vec::with_capacity(ct.len() + 16);
    body.extend_from_slice(ct);
    body.extend_from_slice(tag); // aes-gcm 0.10 的密文带 tag 尾巴
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let pt = cipher
        .decrypt(Nonce::from_slice(iv), body.as_slice())
        .map_err(|_| anyhow!("AES-GCM 解密失败（tag 校验不过）"))?;
    String::from_utf8(pt).map_err(|e| anyhow!("utf8: {e}"))
}

fn save_creds(app_id: &str, secret: &str, openid: &str) -> Result<()> {
    let path = crate::config::Config::path();
    let txt = std::fs::read_to_string(&path)
        .with_context(|| format!("读不到 {}", path.display()))?;
    let mut out: Vec<String> = Vec::new();
    let mut in_qq = false;
    let mut saw_app = false;
    let mut saw_sec = false;
    let mut saw_open = false;
    for line in txt.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            if in_qq && !saw_open {
                out.push(format!("user_openid = \"{openid}\""));
            }
            in_qq = t.starts_with("[qq]");
        }
        if in_qq {
            let cut = t.split('=').next().unwrap_or("").trim();
            if t.starts_with('#') || t.is_empty() {
                out.push(line.to_string());
                continue;
            }
            match cut {
                "app_id" => {
                    out.push(format!("app_id = \"{app_id}\""));
                    saw_app = true;
                    continue;
                }
                "client_secret" => {
                    out.push(format!("client_secret = \"{secret}\""));
                    saw_sec = true;
                    continue;
                }
                "user_openid" => {
                    out.push(format!("user_openid = \"{openid}\""));
                    saw_open = true;
                    continue;
                }
                _ => {}
            }
        }
        out.push(line.to_string());
    }
    if !out.iter().any(|l| l.starts_with("[qq]")) {
        out.push(String::new());
        out.push("[qq]".into());
        out.push(format!("app_id = \"{app_id}\""));
        out.push(format!("client_secret = \"{secret}\""));
        out.push(format!("user_openid = \"{openid}\""));
    } else {
        if !saw_app {
            out.push(format!("app_id = \"{app_id}\""));
        }
        if !saw_sec {
            out.push(format!("client_secret = \"{secret}\""));
        }
        if !saw_open {
            out.push(format!("user_openid = \"{openid}\""));
        }
    }
    let mut s = out.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    std::fs::write(&path, s).with_context(|| format!("写 {} 失败", path.display()))?;
    Ok(())
}

pub async fn bind() -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(30))
        .build()?;

    // 1. 预取 cookie（过反爬）
    let mut cookie = String::new();
    if let Ok(resp) = client.get(HOME).send().await {
        let mut parts: Vec<String> = Vec::new();
        for v in resp.headers().get_all("set-cookie") {
            if let Ok(s) = v.to_str() {
                if let Some(kv) = s.split(';').next() {
                    parts.push(kv.trim().to_string());
                }
            }
        }
        cookie = parts.join("; ");
    }

    // 2. 生成 AES-256 密钥并建绑定任务
    let key: [u8; 32] = rand::random();
    let key_b64 = B64.encode(key);
    let mut req = client
        .post(CREATE)
        .header("Accept", "application/json")
        .header("Referer", HOME)
        .json(&serde_json::json!({ "key": key_b64 }));
    if !cookie.is_empty() {
        req = req.header("Cookie", &cookie);
    }
    let v: Value = req.send().await?.json().await.context("create_bind_task 非 JSON")?;
    let retcode = v.get("retcode").and_then(|x| x.as_i64()).unwrap_or(-1);
    if retcode != 0 {
        return Err(anyhow!("创建绑定任务失败: {v}"));
    }
    let task_id = v["data"]["task_id"]
        .as_str()
        .ok_or_else(|| anyhow!("响应缺 task_id: {v}"))?
        .to_string();
    let url = format!(
        "https://q.qq.com/qqbot/openclaw/connect.html?task_id={}&_wv=2",
        task_id
    );
    println!("用手机 QQ 打开下面链接，授权绑定机器人（5 分钟内有效）：\n\n  {url}\n");
    println!("等待授权…");

    // 3. 轮询
    let start = Instant::now();
    loop {
        if start.elapsed() > Duration::from_secs(300) {
            return Err(anyhow!("授权超时（5 分钟），重新运行 lyzbot qq bind"));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut req = client
            .post(POLL)
            .header("Accept", "application/json")
            .header("Referer", HOME)
            .json(&serde_json::json!({ "task_id": task_id }));
        if !cookie.is_empty() {
            req = req.header("Cookie", &cookie);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("poll 网络错误（继续）: {e}");
                continue;
            }
        };
        let v: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("poll 非 JSON（继续）: {e}");
                continue;
            }
        };
        if v.get("retcode").and_then(|x| x.as_i64()).unwrap_or(-1) != 0 {
            tracing::debug!("poll retcode!=0（继续）: {v}");
            continue;
        }
        let d = &v["data"];
        let status = d.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
        if status == 0 || status == 1 {
            continue;
        }
        if status == 3 {
            return Err(anyhow!("二维码已过期，重新运行 lyzbot qq bind"));
        }
        let app_id = d.get("bot_appid").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let openid = d.get("user_openid").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let enc = d.get("bot_encrypt_secret").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if app_id.is_empty() || openid.is_empty() || enc.is_empty() {
            return Err(anyhow!("绑定结果缺字段: {d}"));
        }
        let secret = dec_secret(&key, &enc)?;
        save_creds(&app_id, &secret, &openid)?;
        println!(
            "绑定成功 ✅ app_id={app_id} secret={}***(len={}) openid={openid}",
            &secret[..secret.len().min(4)],
            secret.len()
        );
        println!("已写入 ~/.lyzbot/config.toml [qq]；若服务在跑: systemctl --user restart lyzbot");
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_aes_gcm_vector_from_python_cryptography() {
        // key = 0x11 ×32, iv = 00..0b, plaintext = "testsecret123"
        let key = [0x11u8; 32];
        let enc = "AAECAwQFBgcICQoLZ4bFZwjGVoZxzOKt96aVwl2p4+1RMdnPgfsb/bk=";
        assert_eq!(dec_secret(&key, enc).unwrap(), "testsecret123");
        // 错误密钥必须被 tag 拒绝
        assert!(dec_secret(&[0x22u8; 32], enc).is_err());
    }
}
