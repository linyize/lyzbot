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

/// 生效模型名：~/.lyzbot/model_override.txt（/model 命令写入）非空则用它，否则用 config 的
pub fn effective_model(cfg: &ModelCfg) -> String {
    if let Ok(s) = std::fs::read_to_string(crate::config::data_dir().join("model_override.txt")) {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    cfg.model.clone()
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

/// 发送 /chat/completions，对 429 / 5xx / 网络错误做退避重试（共 3 次）
async fn post_with_retry(cfg: &ModelCfg, body: &Value) -> Result<reqwest::Response> {
    let client = reqwest::Client::new();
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
        match res {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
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
            let d = delays[attempt];
            tracing::warn!("模型请求失败，{d}s 后重试（第 {} 次）: {last_err}", attempt + 1);
            tokio::time::sleep(std::time::Duration::from_secs(d)).await;
        }
    }
    bail!("{last_err}（已重试 {} 次）", delays.len())
}

pub async fn chat(cfg: &ModelCfg, messages: &[Message], tools: Vec<Value>) -> Result<Reply> {
    // 主模型失败（重试耗尽）后依次尝试 cfg.fallback 里的兜底模型
    let mut last: Option<anyhow::Error> = None;
    for (i, c) in std::iter::once(cfg).chain(cfg.fallback.iter()).enumerate() {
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
    allow_override: bool,
) -> Result<Reply> {
    let model = if allow_override {
        effective_model(cfg)
    } else {
        cfg.model.clone()
    };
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
    // 主模型失败（重试耗尽）后依次尝试 cfg.fallback 里的兜底模型
    let mut last: Option<anyhow::Error> = None;
    for (i, c) in std::iter::once(cfg).chain(cfg.fallback.iter()).enumerate() {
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
    allow_override: bool,
) -> Result<Reply> {
    let model = if allow_override {
        effective_model(cfg)
    } else {
        cfg.model.clone()
    };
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
}
