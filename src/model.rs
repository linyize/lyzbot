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

/// 从 `content` 正文里「抢救」出模型写成文本的工具调用标记，并从正文剥掉。
///
/// 背景：deepseek-flash 等新模型在部分回合会把工具调用按 DSML 标记写进 assistant
/// 正文（而不是标准 `tool_calls` 字段），原样发给用户就是一段没法执行的标记文本
/// （2026-12-31 QQ 线上实测）。格式：
/// ```text
/// <｜｜DSML｜｜ calls>
/// <｜｜DSML｜｜ invoke name="terminal">
/// <｜｜DSML｜｜ parameter name="command" string="true">ls</｜｜DSML｜｜ parameter>
/// </｜｜DSML｜｜ invoke>
/// </｜｜DSML｜｜ calls>
/// ```
/// 行为：
/// - 找到成对 calls 块且其中有 invoke → 返回 (剥掉标记后的正文, 各调用)；参数拼成 JSON 对象，
///   `string="false"` 的参数尝试按 JSON 原样解析，其余按字符串。
/// - calls 块开了头但没闭合（如回复被 length 截断）→ 剥掉残块、返回 0 个调用（保证标记
///   不外泄；调用不完整也没法执行）。
/// - 没有 DSML 标记 → 原样返回（不动正文）。
pub fn extract_dsml_tool_calls(content: &str) -> (String, Vec<ToolCall>) {
    const CALLS_OPEN: &str = "<｜｜DSML｜｜ calls>";
    const CALLS_CLOSE: &str = "</｜｜DSML｜｜ calls>";
    const INVOKE_OPEN: &str = "<｜｜DSML｜｜ invoke name=\"";
    const INVOKE_CLOSE: &str = "</｜｜DSML｜｜ invoke>";
    const PARAM_OPEN: &str = "<｜｜DSML｜｜ parameter name=\"";
    const PARAM_CLOSE: &str = "</｜｜DSML｜｜ parameter>";
    if !content.contains(CALLS_OPEN) {
        return (content.to_string(), Vec::new());
    }
    let mut out = String::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut rest = content;
    while let Some(s) = rest.find(CALLS_OPEN) {
        out.push_str(&rest[..s]);
        let after = &rest[s + CALLS_OPEN.len()..];
        let Some(e) = after.find(CALLS_CLOSE) else {
            // 不闭合（截断）：残块丢弃，不再外泄
            rest = "";
            break;
        };
        let block = &after[..e];
        let mut brest = block;
        while let Some(i) = brest.find(INVOKE_OPEN) {
            let nrest = &brest[i + INVOKE_OPEN.len()..];
            let Some(q) = nrest.find('"') else { break };
            let name = &nrest[..q];
            let Some(gt) = nrest[q..].find('>') else { break };
            let inner_rest = &nrest[q + gt + 1..];
            let body_end = inner_rest.find(INVOKE_CLOSE).unwrap_or(inner_rest.len());
            let inner = &inner_rest[..body_end];
            let mut obj = serde_json::Map::new();
            let mut prest = inner;
            while let Some(p) = prest.find(PARAM_OPEN) {
                let pn = &prest[p + PARAM_OPEN.len()..];
                let Some(q2) = pn.find('"') else { break };
                let pname = &pn[..q2];
                let Some(gt2) = pn[q2..].find('>') else { break };
                let attrs = &pn[q2..q2 + gt2];
                let as_str = !attrs.contains("string=\"false\"");
                let vrest = &pn[q2 + gt2 + 1..];
                let v_end = vrest.find(PARAM_CLOSE).unwrap_or(vrest.len());
                let val = &vrest[..v_end];
                let jv = if as_str {
                    json!(val)
                } else {
                    serde_json::from_str::<Value>(val.trim()).unwrap_or_else(|_| json!(val))
                };
                obj.insert(pname.to_string(), jv);
                if v_end + PARAM_CLOSE.len() <= vrest.len() {
                    prest = &vrest[v_end + PARAM_CLOSE.len()..];
                } else {
                    break;
                }
            }
            if !name.trim().is_empty() {
                calls.push(ToolCall {
                    id: format!("call_dsml_{}", calls.len()),
                    name: name.trim().to_string(),
                    arguments: Value::Object(obj).to_string(),
                });
            }
            if body_end + INVOKE_CLOSE.len() <= inner_rest.len() {
                brest = &inner_rest[body_end + INVOKE_CLOSE.len()..];
            } else {
                break;
            }
        }
        rest = &after[e + CALLS_CLOSE.len()..];
    }
    out.push_str(rest);
    (out.trim().to_string(), calls)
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
    /// 档位（供应商自带 tier 时随切换一起记；缺省不覆盖 config 的 tier）
    #[serde(default)]
    pub tier: Option<String>,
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
        if o.tier.is_some() {
            out.tier = o.tier;
        }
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

/// ===== 端点能力探测（自动适配不同参数的模型）=====
///
/// OpenAI 兼容 API 没有标准的上下文/能力字段，只能吃各家事实标准：
/// - llama-server: `GET {base}/props` → `default_generation_settings.n_ctx`
/// - vLLM: `GET {base}/models` → `data[].max_model_len`
/// - OpenRouter: `GET {base}/models` → `data[].context_length` + `supported_parameters`(tools)
/// - Ollama: `POST {root}/api/show` → `model_info.*.context_length` + `capabilities`(tools)
/// 探测结果按 `api_base|model` 缓存到 `<data_dir>/model_probe.json`（没有探测结果也缓存
/// source="none"，避免每条消息重复探测）；只读、单个请求超时 3–5s、失败静默。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ProbeInfo {
    pub context_window: Option<usize>,
    pub supports_tools: Option<bool>,
    /// "props" | "models" | "ollama" | "none"
    pub source: String,
}

pub fn probe_key(api_base: &str, model: &str) -> String {
    format!("{}|{}", api_base.trim_end_matches('/'), model)
}

/// 本机端点（自动判 weak 档的触发条件之一）
pub fn is_local_base(api_base: &str) -> bool {
    let b = api_base.to_ascii_lowercase();
    b.contains("127.0.0.1") || b.contains("localhost") || b.contains("[::1]") || b.contains("0.0.0.0")
}

async fn probe_get_json(url: &str, api_key: &str, secs: u64) -> Option<Value> {
    let mut rb = HTTP.get(url).timeout(std::time::Duration::from_secs(secs));
    if !api_key.is_empty() {
        rb = rb.header("Authorization", format!("Bearer {api_key}"));
    }
    let resp = rb.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// 探测一个 OpenAI 兼容端点的能力；探测不到返回 source="none" 的空结果（调用方据此缓存）
pub async fn probe_endpoint(api_base: &str, api_key: &str, model: &str) -> ProbeInfo {
    let base = api_base.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let none = || ProbeInfo { source: "none".into(), ..Default::default() };
    // 1) llama-server 系：GET {root}/props（/props 在根路径，不在 /v1 下）
    if let Some(v) = probe_get_json(&format!("{root}/props"), api_key, 3).await {
        if let Some(n) = v["default_generation_settings"]["n_ctx"].as_u64() {
            if n > 0 {
                return ProbeInfo {
                    context_window: Some(n as usize),
                    supports_tools: None, // 取决于启动参数（--jinja 等），/props 不可靠
                    source: "props".into(),
                };
            }
        }
    }
    // 2) GET /models：vLLM(max_model_len) / OpenRouter(context_length + supported_parameters)
    if let Some(v) = probe_get_json(&format!("{base}/models"), api_key, 5).await {
        if let Some(arr) = v["data"].as_array() {
            let pick = arr
                .iter()
                .find(|m| m["id"].as_str() == Some(model))
                .or_else(|| arr.first());
            if let Some(m) = pick {
                let cw = m["max_model_len"]
                    .as_u64()
                    .or_else(|| m["context_length"].as_u64())
                    .or_else(|| m["context_window"].as_u64());
                let tools = m["supported_parameters"]
                    .as_array()
                    .map(|sp| sp.iter().any(|p| p.as_str() == Some("tools")));
                if cw.is_some() || tools.is_some() {
                    return ProbeInfo {
                        context_window: cw.map(|x| x as usize),
                        supports_tools: tools,
                        source: "models".into(),
                    };
                }
            }
        }
    }
    // 3) Ollama：POST {root}/api/show
    let mut rb = HTTP
        .post(format!("{root}/api/show"))
        .timeout(std::time::Duration::from_secs(3))
        .json(&json!({"name": model}));
    if !api_key.is_empty() {
        rb = rb.header("Authorization", format!("Bearer {api_key}"));
    }
    if let Ok(resp) = rb.send().await {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                let cw = v["model_info"].as_object().and_then(|o| {
                    o.iter()
                        .find(|(k, _)| k.ends_with(".context_length"))
                        .and_then(|(_, x)| x.as_u64())
                });
                let caps = v["capabilities"]
                    .as_array()
                    .map(|a| a.iter().any(|c| c.as_str() == Some("tools")));
                if cw.is_some() || caps.is_some() {
                    return ProbeInfo {
                        context_window: cw.map(|x| x as usize),
                        supports_tools: caps,
                        source: "ollama".into(),
                    };
                }
            }
        }
    }
    none()
}

/// 带缓存探测（注入缓存目录，测试用）
pub async fn probe_cached_in(dir: &std::path::Path, cfg: &ModelCfg) -> ProbeInfo {
    let path = dir.join("model_probe.json");
    let key = probe_key(&cfg.api_base, &cfg.model);
    if let Ok(s) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(e) = v.get(&key) {
                if let Ok(info) = serde_json::from_value::<ProbeInfo>(e.clone()) {
                    return info;
                }
            }
        }
    }
    let info = probe_endpoint(&cfg.api_base, &cfg.api_key, &cfg.model).await;
    let mut map: serde_json::Map<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.insert(key, serde_json::to_value(&info).unwrap_or(Value::Null));
    let _ = std::fs::create_dir_all(dir);
    if let Ok(js) = serde_json::to_string_pretty(&Value::Object(map)) {
        let _ = std::fs::write(&path, js);
    }
    info
}

/// 同 probe_cached_in，缓存目录取 data_dir()
pub async fn probe_cached(cfg: &ModelCfg) -> ProbeInfo {
    probe_cached_in(&crate::config::data_dir(), cfg).await
}

/// 只读探测缓存（不联网）：拿已缓存的 context_window（用于复盘 token 上限推导等）
pub fn cached_window_in(dir: &std::path::Path, cfg: &ModelCfg) -> Option<usize> {
    let path = dir.join("model_probe.json");
    let key = probe_key(&cfg.api_base, &cfg.model);
    let s = std::fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&s).ok()?;
    let info: ProbeInfo = serde_json::from_value(v.get(&key)?.clone()).ok()?;
    info.context_window
}

/// 同 cached_window_in，缓存目录取 data_dir()
pub fn cached_window(cfg: &ModelCfg) -> Option<usize> {
    cached_window_in(&crate::config::data_dir(), cfg)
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

/// 退避抖动（学 dsh llm-retry）：基础秒数 + [0, base/2) 的随机抖动，
/// 避免多个进程/通道同时重试时又在同一时刻砸同一个端点。r 取 [0,1)（测试可注入）。
fn backoff_jittered(base_secs: u64, r: f64) -> std::time::Duration {
    let r = r.clamp(0.0, 1.0);
    let secs = base_secs as f64 + r * (base_secs as f64) * 0.5;
    std::time::Duration::from_secs_f64(secs)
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
            let d = retry_after.unwrap_or_else(|| backoff_jittered(delays[attempt], rand::random()));
            let src = if retry_after.is_some() { "（服务端 Retry-After）" } else { "" };
            tracing::warn!(
                "模型请求失败，{:.1}s 后重试{src}（第 {} 次）: {last_err}",
                d.as_secs_f64(),
                attempt + 1
            );
            tokio::time::sleep(d).await;
        }
    }
    crate::incidents::record(&crate::config::home_dir_default(), "model-error", "model", &last_err);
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
    let e = last.unwrap_or_else(|| anyhow::anyhow!("没有可用模型"));
    crate::incidents::record(
        &crate::config::home_dir_default(),
        "model-all-failed",
        "model",
        &format!("chat 主+兜底全部失败: {e}"),
    );
    Err(e)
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
    let mut msg = v["choices"][0]["message"].clone();
    let mut content = msg["content"].as_str().map(String::from);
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
    // 模型把工具调用写成 DSML 文本塞进 content（而非 tool_calls 字段）→ 抢救成真正的调用
    if tool_calls.is_empty() {
        if let Some(c) = content.as_deref() {
            let (stripped, extra) = extract_dsml_tool_calls(c);
            if stripped != c || !extra.is_empty() {
                content = if stripped.is_empty() { None } else { Some(stripped) };
                if !extra.is_empty() {
                    tracing::warn!("模型把工具调用写进正文（DSML 标记），已解析为 {} 个 tool_call", extra.len());
                    crate::incidents::record(
                        &crate::config::home_dir_default(),
                        "model-dsml",
                        "model",
                        "模型把工具调用写进正文（DSML 标记），已抢救解析",
                    );
                    tool_calls = extra;
                    let arr: Vec<Value> = tool_calls
                        .iter()
                        .map(|t| {
                            json!({"id": t.id, "type": "function",
                                   "function": {"name": t.name, "arguments": t.arguments}})
                        })
                        .collect();
                    let mut m = json!({
                        "role": "assistant",
                        "content": content.clone().map(Value::String).unwrap_or(Value::Null),
                        "tool_calls": arr
                    });
                    if let Some(r) = msg["reasoning_content"].as_str() {
                        m["reasoning_content"] = json!(r);
                    }
                    msg = m;
                } else {
                    // 截断残块（没有可执行调用）：只清洗正文，标记不外泄
                    msg["content"] = content.clone().map(Value::String).unwrap_or(Value::Null);
                }
            }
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
    let e = last.unwrap_or_else(|| anyhow::anyhow!("没有可用模型"));
    crate::incidents::record(
        &crate::config::home_dir_default(),
        "model-all-failed",
        "model",
        &format!("chat_stream 主+兜底全部失败: {e}"),
    );
    Err(e)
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
    crate::incidents::record(&crate::config::home_dir_default(), "stream-interrupted", "model", &last_err);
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

    let mut tool_calls: Vec<ToolCall> = tcs
        .into_iter()
        .filter(|t| !t.1.is_empty())
        .map(|(id, name, arguments)| ToolCall { id, name, arguments })
        .collect();

    // 模型把工具调用写成 DSML 文本塞进 content（而非 tool_calls 字段）→ 抢救成真正的调用
    if tool_calls.is_empty() {
        let (stripped, extra) = extract_dsml_tool_calls(&content);
        if stripped != content {
            // 也包括截断残块（0 个可执行调用）：标记同样不再外泄
            content = stripped;
        }
        if !extra.is_empty() {
            tracing::warn!("模型把工具调用写进正文（DSML 标记），已解析为 {} 个 tool_call", extra.len());
            crate::incidents::record(
                &crate::config::home_dir_default(),
                "model-dsml",
                "model",
                "模型把工具调用写进正文（DSML 标记），已抢救解析（流式）",
            );
            tool_calls = extra;
        }
    }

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
    fn dsml_tool_calls_extracted_from_content() {
        // 2026-12-31 QQ 线上原样样本：deepseek-flash 把 terminal 调用写进正文
        let c = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"terminal\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">tail -20 /tmp/hprc_chrY/pipeline.log; ls -la /tmp/hprc_chrY/chrY.grch38.full.og</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
        let (stripped, calls) = extract_dsml_tool_calls(c);
        assert_eq!(stripped, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "terminal");
        assert_eq!(calls[0].id, "call_dsml_0");
        let args: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(args["command"], "tail -20 /tmp/hprc_chrY/pipeline.log; ls -la /tmp/hprc_chrY/chrY.grch38.full.og");
    }

    #[test]
    fn dsml_multi_invoke_and_param_types() {
        let c = "先说明一句\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"read_file\">\n<｜｜DSML｜｜ parameter name=\"path\" string=\"true\">a.txt</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"limit\" string=\"false\">20</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n<｜｜DSML｜｜ invoke name=\"terminal\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">echo hi</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
        let (stripped, calls) = extract_dsml_tool_calls(c);
        assert_eq!(stripped, "先说明一句");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "read_file");
        let a0: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(a0["path"], "a.txt");
        assert_eq!(a0["limit"], 20); // string="false" → 按 JSON 数字
        assert_eq!(calls[1].name, "terminal");
        assert_eq!(calls[1].id, "call_dsml_1");
        let a1: Value = serde_json::from_str(&calls[1].arguments).unwrap();
        assert_eq!(a1["command"], "echo hi");
    }

    #[test]
    fn dsml_unclosed_markup_stripped_no_calls() {
        // 回复被 length 截断 → 残块剥掉、0 个可执行调用、标记不外泄
        let c = "正文\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"terminal\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">ls";
        let (stripped, calls) = extract_dsml_tool_calls(c);
        assert_eq!(stripped, "正文");
        assert!(calls.is_empty());
    }

    #[test]
    fn dsml_plain_text_untouched() {
        let c = "这是普通回复，提到 DSML 和 <｜符号｜> 但没标记。";
        let (stripped, calls) = extract_dsml_tool_calls(c);
        assert_eq!(stripped, c);
        assert!(calls.is_empty());
        // 完整的非 calls 标签不影响
        let c2 = "<｜｜DSML｜｜ invoke name=\"x\">（没有 calls 包裹）";
        assert_eq!(extract_dsml_tool_calls(c2).0, c2);
        assert!(extract_dsml_tool_calls(c2).1.is_empty());
    }

    #[test]
    fn backoff_jitter_bounds() {
        // r=0 → 基础秒；r=1 → 上限 1.5 倍；中间值落在区间内
        assert_eq!(backoff_jittered(1, 0.0).as_secs_f64(), 1.0);
        assert_eq!(backoff_jittered(1, 1.0).as_secs_f64(), 1.5);
        assert_eq!(backoff_jittered(8, 1.0).as_secs_f64(), 12.0);
        let mid = backoff_jittered(4, 0.5).as_secs_f64();
        assert!(mid > 4.0 && mid < 6.0, "mid={mid}");
        // 越界 r 被 clamp
        assert_eq!(backoff_jittered(2, 9.0), backoff_jittered(2, 1.0));
        assert_eq!(backoff_jittered(2, -1.0), backoff_jittered(2, 0.0));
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
            tier: None,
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
            tier: None,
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

    /// 迷你 HTTP mock：线程内 accept，按 (path → (status, body)) 应答后退出
    fn spawn_http_mock(
        routes: Vec<(&'static str, u16, &'static str)>,
        n_req: usize,
    ) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            for _ in 0..n_req {
                let Ok((mut s, _)) = l.accept() else { break };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path)
                    .map(|(_, c, b)| (*c, *b))
                    .unwrap_or((404, "{}"));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (port, h)
    }

    #[tokio::test]
    async fn probe_endpoint_variants_and_cache() {
        // 1) llama-server /props
        let (p, h) = spawn_http_mock(
            vec![("/props", 200, r#"{"default_generation_settings":{"n_ctx":131072}}"#)],
            1,
        );
        let i = probe_endpoint(&format!("http://127.0.0.1:{p}/v1"), "", "m").await;
        assert_eq!(i.context_window, Some(131072));
        assert_eq!(i.source, "props");
        h.join().unwrap();
        // 2) vLLM /models max_model_len
        let (p, h) = spawn_http_mock(
            vec![(
                "/v1/models",
                200,
                r#"{"data":[{"id":"other","context_length":4096},{"id":"m","max_model_len":32768}]}"#,
            )],
            2,
        );
        let i = probe_endpoint(&format!("http://127.0.0.1:{p}/v1"), "", "m").await;
        assert_eq!(i.context_window, Some(32768));
        assert_eq!(i.source, "models");
        h.join().unwrap();
        // 3) OpenRouter 风格：context_length + supported_parameters(tools)
        let (p, h) = spawn_http_mock(
            vec![(
                "/v1/models",
                200,
                r#"{"data":[{"id":"m","context_length":200000,"supported_parameters":["temperature","tools"]}]}"#,
            )],
            2,
        );
        let i = probe_endpoint(&format!("http://127.0.0.1:{p}/v1"), "", "m").await;
        assert_eq!(i.context_window, Some(200000));
        assert_eq!(i.supports_tools, Some(true));
        h.join().unwrap();
        // 4) Ollama /api/show（/props 404、/models 无字段 → 落到 /api/show）
        let (p, h) = spawn_http_mock(
            vec![
                ("/v1/models", 200, r#"{"data":[{"id":"m"}]}"#),
                (
                    "/api/show",
                    200,
                    r#"{"model_info":{"llama.context_length":8192,"general.architecture":"llama"},"capabilities":["completion","tools"]}"#,
                ),
            ],
            3,
        );
        let i = probe_endpoint(&format!("http://127.0.0.1:{p}/v1"), "", "m").await;
        assert_eq!(i.context_window, Some(8192));
        assert_eq!(i.supports_tools, Some(true));
        assert_eq!(i.source, "ollama");
        h.join().unwrap();
        // 5) 全都探测不到 → source="none"；且缓存避免重复探测
        let (p, h) = spawn_http_mock(vec![("/v1/models", 200, r#"{"data":[]}"#)], 2);
        let base = std::env::temp_dir().join(format!("lyzbot_probe_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mcfg = ModelCfg {
            api_base: format!("http://127.0.0.1:{p}/v1"),
            api_key: String::new(),
            model: "m".into(),
            reasoning_effort: None,
            web_tools: false,
            fallback: vec![],
            providers: vec![],
            name: None,
            tier: None,
        };
        let i = probe_cached_in(&base, &mcfg).await;
        assert_eq!(i.source, "none");
        // 第二次走缓存（不发请求）：mock 只接了 1 个请求后已退出，会话仍返回缓存结果
        let i2 = probe_cached_in(&base, &mcfg).await;
        assert_eq!(i2, i);
        let cache = std::fs::read_to_string(base.join("model_probe.json")).unwrap();
        assert!(cache.contains("none"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = h; // mock 线程自然退出（可能还有 1 个未 accept 的请求槽）
        // is_local_base
        assert!(is_local_base("http://127.0.0.1:8083/v1"));
        assert!(is_local_base("http://localhost:11434/v1"));
        assert!(!is_local_base("https://api.deepseek.com/v1"));
        assert_eq!(probe_key("http://x/v1/", "m"), "http://x/v1|m");
    }
}
