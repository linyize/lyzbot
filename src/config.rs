use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub model: ModelCfg,
    #[serde(default)]
    pub qq: Option<QqCfg>,
    #[serde(default)]
    pub wecom: Option<WecomCfg>,
    /// 个人微信 ClawBot 官方通道（腾讯 iLink Bot API）；登录凭据存 <data_dir>/weixin_session.json
    #[serde(default)]
    pub weixin: Option<WeixinCfg>,
    #[serde(default)]
    pub db_path: Option<String>,
    #[serde(default)]
    pub tools_dir: Option<String>,
    #[serde(default)]
    pub skills_dir: Option<String>,
    /// 历史字符预算（≈token）；超过则触发压缩（未设 context_tokens/context_window 时生效）
    #[serde(default)]
    pub context_budget: Option<usize>,
    /// 上下文 token 预算（精确口径：字符估算 与 上一次 API 的 prompt_tokens 取大者）；设了则优先于 context_budget
    #[serde(default)]
    pub context_tokens: Option<usize>,
    /// 模型的上下文窗口大小（token）；未设 context_tokens 时，压缩阈值 = context_window 的 60%
    #[serde(default)]
    pub context_window: Option<usize>,
    /// 压缩时保留最近多少条不压
    #[serde(default)]
    pub keep_recent: Option<usize>,
    /// 记忆库(memory=助手笔记)注入预算（字符数，默认 2000）：超出时从最旧条目开始丢；remember 超预算报错
    #[serde(default)]
    pub memory_budget: Option<usize>,
    /// 用户画像库(user)预算（字符数，默认 1500）
    #[serde(default)]
    pub user_budget: Option<usize>,
    /// MCP servers（stdio）：工具注册为 mcp__<server>__<tool>
    #[serde(default)]
    pub mcp_servers: Vec<McpServerCfg>,
    /// 主人白名单（QQ user_openid / group member_openid、企微 userid）。
    /// 非空时只有名单内发送者可用机器人；空/不设 = 不限制（默认单人使用）。
    #[serde(default)]
    pub owners: Vec<String>,
    /// agent 工具循环最大步数（默认 40）；到上限会请求模型做一次总结收尾（学 Hermes）
    #[serde(default)]
    pub max_steps: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpServerCfg {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCfg {
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    /// 思考模式强度：none/low/high/max（DeepSeek Chat API 的 reasoning_effort；不设则用服务端默认）
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 开启 DeepSeek 服务端联网工具（deepseek_web_search + deepseek_read_url，模型自动搜索/读链接，服务端执行不计费）
    #[serde(default)]
    pub web_tools: bool,
    /// 兜底模型列表：主模型失败（重试耗尽）后按顺序尝试；每项同 [model] 结构（api_base/api_key/model 必填）
    #[serde(default)]
    pub fallback: Vec<ModelCfg>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqCfg {
    pub app_id: String,
    pub client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WecomCfg {
    pub bot_id: String,
    pub secret: String,
}

/// 微信 ClawBot 官方通道配置（全部可省；登录凭据由 `lyzbot weixin login` 写入 weixin_session.json）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WeixinCfg {
    /// iLink API 基地址，默认 https://ilinkai.weixin.qq.com（登录后以服务端返回的 baseurl 为准）
    #[serde(default)]
    pub base_url: Option<String>,
    /// CDN 基地址，默认 https://novac2c.cdn.weixin.qq.com/c2c
    #[serde(default)]
    pub cdn_base_url: Option<String>,
}

pub fn home() -> PathBuf {
    // Linux/macOS: HOME; Windows: USERPROFILE
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| ".".into())
}

static PROFILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// profile 名合法性：仅 [A-Za-z0-9_-]{1,64}；"default" 等同不设
fn valid_profile_name(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.len() > 64 || t == "default" {
        return None;
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    Some(t.to_string())
}

/// 设置当前 profile（来自 --profile 或 LYZBOT_PROFILE；非法名/空 = default）
pub fn set_profile(name: &str) {
    let _ = PROFILE.set(valid_profile_name(name).unwrap_or_default());
}

/// 当前 profile（OnceLock 未设时回退读环境变量 LYZBOT_PROFILE）
pub fn profile() -> String {
    if let Some(p) = PROFILE.get() {
        return p.clone();
    }
    valid_profile_name(&std::env::var("LYZBOT_PROFILE").unwrap_or_default()).unwrap_or_default()
}

/// 给定 profile 的数据目录：default = ~/.lyzbot；其余 = ~/.lyzbot/profiles/<name>
fn data_dir_for(profile: &str) -> PathBuf {
    if profile.is_empty() {
        home().join(".lyzbot")
    } else {
        home().join(".lyzbot").join("profiles").join(profile)
    }
}

pub fn data_dir() -> PathBuf {
    data_dir_for(&profile())
}

impl Config {
    pub fn path() -> PathBuf {
        data_dir().join("config.toml")
    }

    pub fn load() -> Result<Config> {
        let p = Self::path();
        let txt = std::fs::read_to_string(&p)
            .with_context(|| format!("读不到配置 {}，先跑 `lyzbot init`", p.display()))?;
        let cfg: Config = toml::from_str(&txt).context("config.toml 解析失败")?;
        Ok(cfg)
    }

    pub fn db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("lyzbot.db"))
    }

    pub fn tools_dir(&self) -> PathBuf {
        self.tools_dir
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("tools"))
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.skills_dir
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("skills"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_name_validation() {
        assert_eq!(valid_profile_name("work"), Some("work".into()));
        assert_eq!(valid_profile_name(" w_1 "), Some("w_1".into()));
        assert_eq!(valid_profile_name("default"), None); // default 等同不设
        assert_eq!(valid_profile_name(""), None);
        assert_eq!(valid_profile_name("../etc"), None);
        assert_eq!(valid_profile_name("a/b"), None);
        assert_eq!(valid_profile_name("a\\b"), None);
        assert_eq!(valid_profile_name(&"x".repeat(65)), None);
    }

    #[test]
    fn data_dir_per_profile() {
        let base = home().join(".lyzbot");
        assert_eq!(data_dir_for(""), base);
        assert_eq!(data_dir_for("work"), base.join("profiles").join("work"));
        // 未设 profile 时（测试进程未调用 set_profile 且无 env）应回 default
        std::env::remove_var("LYZBOT_PROFILE");
        assert_eq!(data_dir(), base);
        // 环境变量生效
        std::env::set_var("LYZBOT_PROFILE", "work");
        assert_eq!(data_dir(), base.join("profiles").join("work"));
        std::env::remove_var("LYZBOT_PROFILE");
    }
}
