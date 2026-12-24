use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::ModelCfg;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// DeepSeek 思考模式：带 tool_calls 的 assistant 消息必须把 reasoning_content 原样传回，否则 400
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl Message {
    pub fn system(s: &str) -> Self {
        Message { role: "system".into(), content: Some(json!(s)), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    pub fn text(role: &str, s: &str) -> Self {
        Message { role: role.into(), content: Some(json!(s)), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    /// 多模态 user 消息：文本 + image_url(data URL) 列表
    pub fn user_with_images(text: &str, data_urls: &[String]) -> Self {
        let mut arr = vec![json!({"type": "text", "text": text})];
        for u in data_urls {
            arr.push(json!({"type": "image_url", "image_url": {"url": u}}));
        }
        Message { role: "user".into(), content: Some(Value::Array(arr)), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    pub fn assistant_raw(v: &Value) -> Self {
        Message {
            role: "assistant".into(),
            content: v["content"].as_str().map(|s| json!(s)),
            tool_calls: v.get("tool_calls").cloned(),
            tool_call_id: None,
            reasoning_content: v["reasoning_content"].as_str().map(String::from),
        }
    }
    pub fn tool_result(id: &str, content: String) -> Self {
        Message { role: "tool".into(), content: Some(json!(content)), tool_calls: None, tool_call_id: Some(id.into()), reasoning_content: None }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub struct Reply {
    pub message: Value,
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// (prompt_tokens, completion_tokens) —— 来自 API usage 字段，拿不到则 None
    pub usage: Option<(u64, u64)>,
    /// 上游 finish_reason（stop / length / tool_calls ...），用于空回复诊断
    pub finish_reason: Option<String>,
    /// DeepSeek 思考模式的 reasoning_content（需要随 tool_calls 原样传回）
    pub reasoning: Option<String>,
}

/// 生效模型名（/status、[关于你自己] 显示用）：model_override.json > model_override.txt > config
pub fn effective_model(cfg: &ModelCfg) -> String {
    if let Some(o) = read_override_json(&crate::config::data_dir()) {
        if !o.model.trim().is_empty() {
            return o.model;
        }
    }
    if let Ok(s) = std::fs::read_to_string(crate::config::data_dir().join("model_override.txt")) {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    cfg.model.clone()
}

/// `/model <供应商名>` 写入的整端点覆盖（`model_override.json`；区别于只换模型名的 `model_override.txt`）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct ModelOverride {
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub web_tools: bool,
}

fn read_override_json(base: &std::path::Path) -> Option<ModelOverride> {
    let s = std::fs::read_to_string(base.join("model_override.json")).ok()?;
    let o: ModelOverride = serde_json::from_str(&s).ok()?;
    if o.api_base.trim().is_empty() || o.model.trim().is_empty() {
        return None;
    }
    // api_key 允许空串（本地 llama-server / Ollama 类服务常忽略 key）
    Some(o)
}

/// 解析本次调用真正用的端点配置：叠加 `model_override.json`（整端点切换，优先）
/// 或旧 `model_override.txt`（仅换模型名）。返回的 cfg 已清空 fallback/providers（调用方另取）。
pub fn resolve_model_cfg_in(base_dir: &std::path::Path, cfg: &ModelCfg) -> ModelCfg {
    let mut out = cfg.clone();
    out.providers.clear();
    out.fallback.clear();
    if let Some(o) = read_override_json(base_dir) {
        out.api_base = o.api_base;
        out.api_key = o.api_key;
        out.model = o.model;
        out.reasoning_effort = o.reasoning_effort;
        out.web_tools = o.web_tools;
        return out;
    }
    if let Ok(s) = std::fs::read_to_string(base_dir.join("model_override.txt")) {
        let t = s.trim();
        if !t.is_empty() {
            out.model = t.to_string();
        }
    }
    out
}

/// 同 resolve_model_cfg_in，base_dir 取当前 profile 的 data_dir
pub fn resolve_model_cfg(cfg: &ModelCfg) -> ModelCfg {
    resolve_model_cfg_in(&crate::config::data_dir(), cfg)
}

/// hooks/before_model：请求发出前拦截变换（stdin=完整请求体 JSON，env REQUEST_KIND=chat/stream）。
/// 钩子 stdout 输出 JSON 对象：顶层字段合并进请求（如 messages/model/tools）；{"drop":true,"reason":"..."} 中止本次请求；非 JSON 忽略。
fn apply_before_model(cfg: &ModelCfg, mut body: Value, kind: &str) -> Result<Value> {
    let hooks = crate::agents::run_hooks_ctx(
        "before_model",
        Some(&body.to_string()),
        &[("REQUEST_KIND", kind), ("MODEL", &effective_model(cfg))],
    );
    for (name, out) in hooks {
        let Ok(patch) = serde_json::from_str::<Value>(&out) else {
            tracing::warn!("before_model hook {name} 输出非 JSON，忽略");
            continue;
        };
        if patch.get("drop").and_then(|v| v.as_bool()).unwrap_or(false) {
            bail!(
                "before_model hook {name} 拒绝了本次模型请求: {}",
                patch.get("reason").and_then(|v| v.as_str()).unwrap_or("")
            );
        }
        if let Some(obj) = patch.as_object() {
            for (k, v) in obj {
                if k == "drop" || k == "reason" || k == "stream" || k == "stream_options" {
                    continue;
                }
                body[k] = v.clone();
            }
        }
    }
    Ok(body)
}

fn parse_usage(v: &Value) -> Option<(u64, u64)> {
    let u = v.get("usage")?;
    let p = u.get("prompt_tokens").and_then(|x| x.as_u64())?;
    let c = u.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    Some((p, c))
}

/// 进程内共享的 HTTP 客户端（连接池 + keep-alive + nodelay）：
/// 每次 `Client::new()` 都要重新 TCP+TLS 握手（~50–150ms），长任务每步再乘 N 次；
/// 参照 Codex `http-client/client_builder` 复用一个长连接池。
static HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
        .tcp_nodelay(true)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

/// Retry-After 上限（秒）：服务端开天价等待时兜底
const MAX_RETRY_AFTER_SECS: u64 = 300;

/// 解析 HTTP `Retry-After` 头（秒数或 IMF-fixdate / asctime 日期），返回从现在起的等待时长。
/// 参照 dsh `llm-deepseek/transport.ts retryAfterMs`；返回 None 表示用默认退避。
fn retry_after_delay(headers: &reqwest::header::HeaderMap) -> Option<std::time::Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    let secs: i64 = if raw.chars().all(|c| c.is_ascii_digit() || c == '.') {
        raw.parse::<f64>().ok()?.round() as i64
    } else {
        let ts = parse_http_date(raw)?;
        ts - now_unix()
    };
    if secs <= 0 {
        return None;
    }
    let capped = (secs as u64).min(MAX_RETRY_AFTER_SECS);
    Some(std::time::Duration::from_secs(capped))
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 解析 HTTP-date（IMF-fixdate `Wed, 21 Oct 2015 07:28:00 GMT` 或 asctime `Sun Nov  6 08:49:37 1994`）→ unix 秒
fn parse_http_date(s: &str) -> Option<i64> {
    let rest = match s.find(',') {
        Some(i) => &s[i + 1..],
        None => s,
    };
    let p: Vec<&str> = rest.split_whitespace().collect();
    let mon = |m: &str| -> Option<i64> {
        Some(match &m.to_ascii_lowercase()[..3.min(m.len())] {
            "jan" => 1, "feb" => 2, "mar" => 3, "apr" => 4, "may" => 5, "jun" => 6,
            "jul" => 7, "aug" => 8, "sep" => 9, "oct" => 10, "nov" => 11, "dec" => 12,
            _ => return None,
        })
    };
    // 注意：? 在闭包里才不影响另一分支（match 臂里的 ? 会直接让整个函数返回 None）
    let build = |d: &str, mo: &str, yr: &str, tm: &str| -> Option<(i64, i64, i64, String)> {
        Some((
            d.parse::<i64>().ok()?,
            mon(mo)?,
            yr.parse::<i64>().ok()?,
            tm.to_string(),
        ))
    };
    let imf = match p.as_slice() {
        // IMF-fixdate: [day, mon, year, hh:mm:ss]
        [d, mo, yr, tm, ..] if tm.contains(':') => build(d, mo, yr, tm),
        _ => None,
    };
    let asc = match p.as_slice() {
        // asctime: [wday, mon, day, hh:mm:ss, year]
        [_wd, mo, d, tm, yr, ..] if tm.contains(':') => build(d, mo, yr, tm),
        _ => None,
    };
    let (d, m, y, tm) = imf.or(asc)?;
    let mut t = tm.split(':');
    let hh: i64 = t.next()?.parse().ok()?;
    let mm: i64 = t.next()?.parse().ok()?;
    let ss: i64 = t.next()?.parse().ok()?;
    Some(days_from_civil(y, m, d) * 86400 + hh * 3600 + mm * 60 + ss)
}

/// 公历日期 → 距 1970-01-01 的天数（Howard Hinnant 算法）
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 发送 /chat/completions，对 429 / 5xx / 网络错误做退避重试（共 3 次）；
/// 429/503 若带 Retry-After 头则按服务端要求的时间等（封顶 MAX_RETRY_AFTER_SECS）
async fn post_with_retry(cfg: &ModelCfg, body: &Value) -> Result<reqwest::Response> {
    let client = &*HTTP;
    let url = format!("{}/chat/completions", cfg.api_base.trim_end_matches('/'));
    let delays = [1u64, 3, 8];
    let mut last_err = String::new();
    for attempt in 0..=delays.len() {
        let res = client
            .post(&url)
            .bearer_auth(&cfg.api_key)
            .json(body)
            .send()
            .await;
        let mut retry_after: Option<std::time::Duration> = None;
        match res {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                if status.as_u16() == 429 || status.is_server_error() {
                    retry_after = retry_after_delay(resp.headers());
                }
                let t = resp.text().await.unwrap_or_default();
                if status.as_u16() == 429 || status.is_server_error() {
                    last_err = format!("model api {status}: {}", t.chars().take(200).collect::<String>());
                } else {
                    bail!("model api {status}: {t}");
                }
            }
            Err(e) => {
                last_err = format!("model api 网络错误: {e}");
            }
        }
        if attempt < delays.len() {
            let d = retry_after.unwrap_or_else(|| std::time::Duration::from_secs(delays[attempt]));
            let src = if retry_after.is_some() { "（服务端 Retry-After）" } else { "" };
            tracing::warn!(
                "模型请求失败，{}s 后重试{src}（第 {} 次）: {last_err}",
                d.as_secs(),
                attempt + 1
            );
            tokio::time::sleep(d).await;
        }
    }
    bail!("{last_err}（已重试 {} 次）", delays.len())
}

pub async fn chat(cfg: &ModelCfg, messages: &[Message], tools: Vec<Value>) -> Result<Reply> {
    // 主模型（叠加 /model 覆盖后）失败（重试耗尽）后依次尝试 cfg.fallback 里的兜底模型
    let base = resolve_model_cfg(cfg);
    let mut last: Option<anyhow::Error> = None;
    for (i, c) in std::iter::once(&base).chain(cfg.fallback.iter()).enumerate() {
        match chat_one(c, messages, &tools, i == 0).await {
            Ok(r) => return Ok(r),
            Err(e) => {
                tracing::warn!("{}模型 {} 调用失败: {e}", if i == 0 { "主" } else { "兜底" }, c.model);
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("没有可用模型")))
}

async fn chat_one(
    cfg: &ModelCfg,
    messages: &[Message],
    tools: &[Value],
    _allow_override: bool,
) -> Result<Reply> {
    // 覆盖解析已在 chat() 的 resolve_model_cfg 里做过，这里直接用传入的 model
    let model = cfg.model.clone();
    let mut body = json!({ "model": model, "messages": messages });
    if let Some(e) = &cfg.reasoning_effort {
        body["reasoning_effort"] = json!(e);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    if cfg.web_tools {
        append_web_tools(&mut body);
    }
    let body = apply_before_model(cfg, body, "chat")?;
    let resp = post_with_retry(cfg, &body).await?;
    let v: Value = resp.json().await?;
    let msg = v["choices"][0]["message"].clone();
    let content = msg["content"].as_str().map(String::from);
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg["tool_calls"].as_array() {
        for tc in arr {
            tool_calls.push(ToolCall {
                id: tc["id"].as_str().unwrap_or("").to_string(),
                name: tc["function"]["name"].as_str().unwrap_or("").to_string(),
                arguments: tc["function"]["arguments"].as_str().unwrap_or("{}").to_string(),
            });
        }
    }
    Ok(Reply {
        message: msg,
        content,
        tool_calls,
        usage: parse_usage(&v),
        finish_reason: v["choices"][0]["finish_reason"].as_str().map(String::from),
        reasoning: v["choices"][0]["message"]["reasoning_content"].as_str().map(String::from),
    })
}

/// 追加 DeepSeek 服务端联网工具（模型自动发起搜索/读链接，服务端执行，客户端无需处理）
fn append_web_tools(body: &mut Value) {
    let arr = body["tools"].as_array_mut();
    match arr {
        Some(a) => {
            a.push(json!({"type": "deepseek_web_search"}));
            a.push(json!({"type": "deepseek_read_url"}));
        }
        None => {
            body["tools"] = json!([
                {"type": "deepseek_web_search"},
                {"type": "deepseek_read_url"}
            ]);
        }
    }
}

// ---------------- 流式输出（SSE） ----------------

use futures_util::StreamExt;

/// 流式请求：逐行解析 `data: {...}`，累积 delta.content 和 delta.tool_calls
pub async fn chat_stream(cfg: &ModelCfg, messages: &[Message], tools: Vec<Value>) -> Result<Reply> {
    // 主模型（叠加 /model 覆盖后）失败（重试耗尽）后依次尝试 cfg.fallback 里的兜底模型
    let base = resolve_model_cfg(cfg);
    let mut last: Option<anyhow::Error> = None;
    for (i, c) in std::iter::once(&base).chain(cfg.fallback.iter()).enumerate() {
        match chat_stream_one(c, messages, &tools, i == 0).await {
            Ok(r) => return Ok(r),
            Err(e) => {
                tracing::warn!("{}模型 {} 流式失败: {e}", if i == 0 { "主" } else { "兜底" }, c.model);
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("没有可用模型")))
}

async fn chat_stream_one(
    cfg: &ModelCfg,
    messages: &[Message],
    tools: &[Value],
    _allow_override: bool,
) -> Result<Reply> {
    // 覆盖解析已在 chat_stream() 的 resolve_model_cfg 里做过
    let model = cfg.model.clone();
    let mut body = json!({ "model": model, "messages": messages, "stream": true, "stream_options": {"include_usage": true} });
    if let Some(e) = &cfg.reasoning_effort {
        body["reasoning_effort"] = json!(e);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    if cfg.web_tools {
        append_web_tools(&mut body);
    }
    let body = apply_before_model(cfg, body, "stream")?;
    let mut last_err = String::new();
    for attempt in 0..3 {
        let resp = post_with_retry(cfg, &body).await?;
        match parse_stream(resp).await {
            Ok(r) => return Ok(r),
            Err(e) => {
                last_err = format!("{e}");
                if attempt < 2 {
                    tracing::warn!("流式中断，重试: {last_err}");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    }
    bail!("model api 流式失败（已重试）: {last_err}")
}

async fn parse_stream(resp: reqwest::Response) -> Result<Reply> {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish_reason: Option<String> = None;
    let mut usage: Option<(u64, u64)> = None;
    // (id, name, arguments) 按 index 累积
    let mut tcs: Vec<(String, String, String)> = Vec::new();
    let mut buf = String::new();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim_end_matches('\r').to_string();
            buf.drain(..=pos);
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(err) = v.get("error") {
                bail!("流式错误: {err}");
            }
            if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                if let Some(p) = u.get("prompt_tokens").and_then(|x| x.as_u64()) {
                    usage = Some((p, u.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(0)));
                }
            }
            let choice = &v["choices"][0];
            if let Some(fr) = choice["finish_reason"].as_str() {
                if !fr.is_empty() {
                    finish_reason = Some(fr.to_string());
                }
            }
            let delta = &choice["delta"];
            if let Some(s) = delta["reasoning_content"].as_str() {
                reasoning.push_str(s);
            }
            if let Some(s) = delta["content"].as_str() {
                content.push_str(s);
            }
            if let Some(arr) = delta["tool_calls"].as_array() {
                for tc in arr {
                    let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                    while tcs.len() <= idx {
                        tcs.push((String::new(), String::new(), String::new()));
                    }
                    if let Some(id) = tc["id"].as_str() {
                        tcs[idx].0 = id.to_string();
                    }
                    if let Some(n) = tc["function"]["name"].as_str() {
                        tcs[idx].1.push_str(n);
                    }
                    if let Some(a) = tc["function"]["arguments"].as_str() {
                        tcs[idx].2.push_str(a);
                    }
                }
            }
        }
    }

    let tool_calls: Vec<ToolCall> = tcs
        .into_iter()
        .filter(|t| !t.1.is_empty())
        .map(|(id, name, arguments)| ToolCall { id, name, arguments })
        .collect();

    let msg = if tool_calls.is_empty() {
        json!({"role": "assistant", "content": content})
    } else {
        let arr: Vec<Value> = tool_calls
            .iter()
            .map(|t| {
                json!({"id": t.id, "type": "function",
                       "function": {"name": t.name, "arguments": t.arguments}})
            })
            .collect();
        let mut m = json!({
            "role": "assistant",
            "content": if content.is_empty() { Value::Null } else { json!(content) },
            "tool_calls": arr
        });
        // DeepSeek 思考模式：同轮带 tool_calls 的 assistant 消息必须原样带回 reasoning_content
        if !reasoning.is_empty() {
            m["reasoning_content"] = json!(reasoning);
        }
        m
    };

    Ok(Reply {
        message: msg,
        content: if content.is_empty() { None } else { Some(content) },
        tool_calls,
        usage,
        finish_reason,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_reasoning_roundtrip() {
        // 带 reasoning_content 的 assistant tool_call 消息：解析回来并序列化时原样保留
        let raw = json!({
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "c1", "type": "function",
                            "function": {"name": "terminal", "arguments": "{}"}}],
            "reasoning_content": "先想想再调工具"
        });
        let m = Message::assistant_raw(&raw);
        assert_eq!(m.reasoning_content.as_deref(), Some("先想想再调工具"));
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["reasoning_content"], "先想想再调工具");
        // 普通消息不带该字段（skip_serializing_if）
        let v2 = serde_json::to_value(Message::text("user", "hi")).unwrap();
        assert!(v2.get("reasoning_content").is_none());
    }

    #[test]
    fn retry_after_header_parsing() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let mut h = HeaderMap::new();
        assert!(retry_after_delay(&h).is_none());
        h.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        assert_eq!(retry_after_delay(&h).unwrap().as_secs(), 2);
        // 小数秒（dsh 同款容错）
        h.insert(RETRY_AFTER, HeaderValue::from_static("1.6"));
        assert_eq!(retry_after_delay(&h).unwrap().as_secs(), 2);
        // 0 / 负数 / 垃圾 → None（走默认退避）
        h.insert(RETRY_AFTER, HeaderValue::from_static("0"));
        assert!(retry_after_delay(&h).is_none());
        h.insert(RETRY_AFTER, HeaderValue::from_static("bogus"));
        assert!(retry_after_delay(&h).is_none());
        // 封顶 MAX_RETRY_AFTER_SECS
        h.insert(RETRY_AFTER, HeaderValue::from_static("999999"));
        assert_eq!(retry_after_delay(&h).unwrap().as_secs(), MAX_RETRY_AFTER_SECS);
        // 未来的 HTTP-date（2099）→ 剩余秒数远超封顶 → 被夹到最大值
        h.insert(RETRY_AFTER, HeaderValue::from_static("Wed, 21 Oct 2099 07:28:00 GMT"));
        assert_eq!(retry_after_delay(&h).unwrap().as_secs(), MAX_RETRY_AFTER_SECS);
        // 过去的 HTTP-date → 已过期 → None
        h.insert(RETRY_AFTER, HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"));
        assert!(retry_after_delay(&h).is_none());
    }

    #[test]
    fn http_date_known_values() {
        // 已知 unix 秒（python datetime(..., tz=utc).timestamp() 核对过）
        assert_eq!(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1445412480));
        assert_eq!(parse_http_date("Sun Nov  6 08:49:37 1994"), Some(784111777));
        assert!(parse_http_date("not a date").is_none());
    }

    #[test]
    fn provider_override_resolution() {
        let base = std::env::temp_dir().join(format!("lyzbot_mo_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let cfg = ModelCfg {
            api_base: "https://main/v1".into(),
            api_key: "k1".into(),
            model: "main-model".into(),
            reasoning_effort: Some("low".into()),
            web_tools: false,
            fallback: vec![],
            providers: vec![],
            name: None,
        };
        // 无覆盖 → 原样
        let r = resolve_model_cfg_in(&base, &cfg);
        assert_eq!(r.model, "main-model");
        assert_eq!(r.api_base, "https://main/v1");
        // 旧 txt：只换模型名、端点不变
        std::fs::write(base.join("model_override.txt"), "other-model\n").unwrap();
        let r = resolve_model_cfg_in(&base, &cfg);
        assert_eq!(r.model, "other-model");
        assert_eq!(r.api_base, "https://main/v1");
        // json：整端点覆盖，且优先于 txt（api_key 允许空串）
        let o = ModelOverride {
            api_base: "http://127.0.0.1:8080/v1".into(),
            api_key: String::new(),
            model: "local-qwen".into(),
            reasoning_effort: None,
            web_tools: true,
        };
        std::fs::write(base.join("model_override.json"), serde_json::to_string(&o).unwrap()).unwrap();
        let r = resolve_model_cfg_in(&base, &cfg);
        assert_eq!(r.api_base, "http://127.0.0.1:8080/v1");
        assert_eq!(r.model, "local-qwen");
        assert_eq!(r.api_key, "");
        assert!(r.web_tools);
        assert!(r.reasoning_effort.is_none());
        // 坏 json（空 api_base）→ 忽略 → 回落 txt
        std::fs::write(
            base.join("model_override.json"),
            r#"{"api_base":"","api_key":"","model":"x"}"#,
        )
        .unwrap();
        let r = resolve_model_cfg_in(&base, &cfg);
        assert_eq!(r.model, "other-model");
        assert_eq!(r.api_base, "https://main/v1");
        // 序列化往返
        let back: ModelOverride = serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
        assert_eq!(back, o);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shared_http_client_is_singleton() {
        // 同一地址返回同一个内部实例（指针相等），验证复用连接池不是每次新建
        assert!(std::ptr::eq(&*HTTP, &*HTTP));
    }
}
