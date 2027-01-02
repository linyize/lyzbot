use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 自愈模式（cron --selfheal）允许的动作白名单。
/// `cron` = 允许 cron_manage（增删/启停/触发任务——用它挂"验证任务"）；
/// `restart_unit` = 允许 terminal 单条 `systemctl --user restart <unit.service>`。
/// allow 为空/未配置 → 默认 ["cron", "restart_unit"]。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SelfhealCfg {
    #[serde(default)]
    pub allow: Vec<String>,
}

/// 组网远程对话权限（`[link] allow_chat = true`）：允许 hub 经 TLS 链路向本节点
/// 发 chat 帧、在本节点跑一个对话（agent 全套工具，审批回传 hub 网页确认并记审计）。
/// 默认 false：未开启时节点收到 chat 帧直接回「节点未开启远程对话」。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct LinkCfg {
    #[serde(default)]
    pub allow_chat: bool,
    /// hub 侧：开「节点对话」新会话前必须过虚拟 MFA（TOTP 6 位验证码）。
    /// 不设也在 `lyzbot totp init` 生成密钥文件后自动生效
    #[serde(default)]
    pub chat_require_mfa: bool,
    /// hub 侧：dashboard 写操作（pause/resume/cron/记忆/审批放行等）也要求虚拟 MFA（请求头 X-TOTP）。
    /// 也可用文件标记 <data_dir>/dashboard_write_mfa（存在即开）
    #[serde(default)]
    pub write_require_mfa: bool,
}

/// dashboard 安全相关配置（`[dashboard]`）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct DashboardCfg {
    /// 登录 cookie 有效期（天）；默认 30
    #[serde(default)]
    pub cookie_max_age_days: Option<u64>,
    /// 登录（进入 dashboard 页面）是否必须过虚拟 MFA（TOTP）。
    /// 不设：节点有 TOTP 密钥（`lyzbot totp init` 生成 <dir>/dashboard_totp.secret）就默认开启；
    /// true 强制开（没密钥时提示先 init）；false 强制关
    #[serde(default)]
    pub login_mfa: Option<bool>,
}

impl SelfhealCfg {
    pub fn effective_allow(&self) -> Vec<String> {
        if self.allow.is_empty() {
            vec!["cron".to_string(), "restart_unit".to_string()]
        } else {
            self.allow.clone()
        }
    }
}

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
    /// 多角色监督器（`lyzbot supervise`）：roles 每条是 lyzbot 子命令（可带参数）；
    /// 不设则按已配置的通道推导（qq/wecom/weixin）
    #[serde(default)]
    pub supervise: Option<SuperviseCfg>,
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
    /// 模型的上下文窗口大小（token）；未设 context_tokens 时，预算 = 窗口/2（见 src/ctxplan.rs）
    #[serde(default)]
    pub context_window: Option<usize>,
    /// 窗口推导预算时的 token 封顶（默认 96000；auto 上调最多到 1.5 倍）
    #[serde(default)]
    pub context_cap_tokens: Option<usize>,
    /// 运行时预算自适应（默认 true）：重复读取/压缩过多→×1.5，连续 5 轮无信号→×0.85；状态在 <data_dir>/ctx_auto.json
    #[serde(default)]
    pub context_auto: Option<bool>,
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
    /// /goal 自动续跑轮数上限（默认 24，学 dsh maxGoalRounds）
    #[serde(default)]
    pub goal_max_rounds: Option<usize>,
    /// 单轮墙钟预算（秒）：一轮工具循环累计运行超过它 → 注入"预算用尽"提示，
    /// 模型仍要调工具就不再执行、强制无工具总结收尾；0 = 关（默认 900 = 15 分钟）
    #[serde(default)]
    pub turn_max_seconds: Option<u64>,
    /// 收尾前校验门（hooks/pre_verify，学 Hermes pre_verify）：一轮内连续打回上限（默认 3，0 = 关）
    #[serde(default)]
    pub max_verify_nudges: Option<u32>,
    /// 技能生命周期维护（curator）
    #[serde(default)]
    pub curator: Option<CuratorCfg>,
    /// 版本自检 / 自升级（见 src/update.rs）
    #[serde(default)]
    pub update: Option<UpdateCfg>,
    /// 沙箱语义档（学 Codex SandboxPolicy）：read-only / workspace-write（默认）/ danger-full-access
    #[serde(default)]
    pub sandbox: Option<String>,
    /// 自愈模式（cron --selfheal）动作白名单；未配置时默认 allow=["cron","restart_unit"]
    #[serde(default)]
    pub selfheal: Option<SelfhealCfg>,
    /// 组网远程对话权限（`[link] allow_chat = true`，默认关）；见 src/remote_chat.rs
    #[serde(default)]
    pub link: Option<LinkCfg>,
    /// dashboard 安全配置（`[dashboard] cookie_max_age_days = 30`）
    #[serde(default)]
    pub dashboard: Option<DashboardCfg>,
    /// 审批模式："smart" = 被规则/钩子标记的命令先交给辅助 LLM 复核（APPROVE 放行 / DENY 拒绝 /
    /// ESCALATE 或调用失败仍问用户，学 Hermes approvals.mode=smart）；缺省 / "strict" = 当前行为（命中即问人）
    #[serde(default)]
    pub approvals_mode: Option<String>,
    /// 用户拒绝规则（floors，学 Hermes approvals.deny）：命令文本按通配符 * ? 匹配（大小写敏感），
    /// 命中一律拒绝——「始终允许」白名单/规则白名单/沙箱档都不能放行（floors 在审批链最前）
    #[serde(default)]
    pub approve_deny: Option<Vec<String>>,
    /// 智能复核连拒熔断阈值（学 Hermes denial breaker）：同一会话连续这么多次 smart 复核 DENY 后，
    /// 拒绝消息追加「停止重试」熔断提示；默认 3，0 关闭
    #[serde(default)]
    pub denial_breaker_threshold: Option<u32>,
    /// 审批白名单 TTL（天，学 Hermes allowlist TTL）：「始终允许」的工具/规则白名单超时后失效、重新要审批；
    /// 缺省 / 0 = 永不过期
    #[serde(default)]
    pub approve_ttl_days: Option<u64>,
    /// 长任务上下文保护：较早的工具输出压缩时保留最近多少个原文（默认 3）
    #[serde(default)]
    pub retain_tool_outputs: Option<usize>,
    /// 时间驱动旧工具结果清理（学 Claude Code microCompact）：会话空闲超过该分钟数后，
    /// 下一轮前把较早的 tool 结果清成占位符（保留最近 5 条）；0 = 关（默认 60）
    #[serde(default)]
    pub idle_tool_clear_minutes: Option<u64>,
    /// 回归小结（学 Claude Code awaySummary）：用户隔了该小时数以上再回来，
    /// 自动生成「上次进行到哪」小结注入上下文；0 = 关（默认 8）
    #[serde(default)]
    pub away_summary_hours: Option<u64>,
    /// 回合结束抽记忆（学 Claude Code extractMemories）：通道会话里发生过工具调用的轮次结束后，
    /// 后台由独立小调用抽取值得长期记住的事实写入记忆库（默认 true）
    #[serde(default)]
    pub extract_memories: Option<bool>,
    /// 后台记忆整理 autoDream（学 Claude Code autoDream）：通道会话里每 N 小时且记忆≥6 条时，
    /// 后台合并去重一次（整理前写备份到 memory_backups/；默认 true）
    #[serde(default)]
    pub auto_dream: Option<bool>,
    /// autoDream 间隔小时数（默认 24）
    #[serde(default)]
    pub auto_dream_hours: Option<u64>,
    /// 技能后台复盘（学 Hermes background_review）：通道会话回合结束后按工具迭代节流（默认每 10 次），
    /// 后台 fork 一个带 skill_manage 的小循环，由模型自行创建/更新技能（默认 true）
    #[serde(default)]
    pub skill_review: Option<bool>,
    /// 技能复盘的工具迭代阈值（默认 10；0 = 不触发）
    #[serde(default)]
    pub skill_review_iters: Option<u64>,
    /// 记忆写入审批（学 Hermes memory.write_approval；默认 false）：开启后 remember/patch_memory/forget_memory
    /// 及后台抽记忆/整理都先暂存，用户 /memory approve 后才落盘；/memory approval on|off 写 <data_dir>/approval_gates.json 覆盖
    #[serde(default)]
    pub memory_write_approval: Option<bool>,
    /// 技能写入审批（学 Hermes skills.write_approval；默认 false）：skill_manage 写操作先暂存，/skills approve 后落盘
    #[serde(default)]
    pub skills_write_approval: Option<bool>,
    /// 技能复盘单次输入 token 上限（学 Hermes background_review.max_input_tokens）：0 = 不限；
    /// 未设 = min(探测窗口×75%, 600000)，探测不到回退 120000
    #[serde(default)]
    pub review_max_input_tokens: Option<usize>,
    /// 技能复盘 defer（学 Hermes background_review.defer）：auto（默认）= 本地端点（127.0.0.1 等）等空闲 settle 秒再跑、
    /// 新消息打断就排队合并（最新快照覆盖旧的）；never = 总是回合结束立即跑
    #[serde(default)]
    pub review_defer: Option<String>,
    /// defer 的空闲等待秒数（默认 20）
    #[serde(default)]
    pub review_defer_settle_secs: Option<u64>,
    /// defer 的最长等待秒数（默认 1800）：等太久即使不空闲也跑
    #[serde(default)]
    pub review_defer_max_age_secs: Option<u64>,
}

/// 多角色监督器配置（`lyzbot supervise`）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SuperviseCfg {
    /// 角色列表：每条是 lyzbot 子命令（可带参数），如 ["serve --bind 127.0.0.1:8820", "wecom"]
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

/// 技能 curator 配置（都可省；默认 enabled=true, auto=true, stale=30d, archive=90d, interval=168h）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CuratorCfg {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 进程启动时按间隔自动巡检（false = 只能手动 `lyzbot curator run`）
    #[serde(default)]
    pub auto: Option<bool>,
    #[serde(default)]
    pub stale_after_days: Option<u64>,
    #[serde(default)]
    pub archive_after_days: Option<u64>,
    #[serde(default)]
    pub interval_hours: Option<u64>,
}

/// 版本自检/自升级配置（都可省；默认：间隔 24h、自动安装关、镜像=内置公共 gh 代理）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct UpdateCfg {
    /// 自动检查间隔小时数（默认 24；0 = 关自动检查，仅手动 `lyzbot update`）
    #[serde(default)]
    pub check_interval_hours: Option<u64>,
    /// 检查到新版后是否自动安装并重启（默认 false：只通知，等用户 /update）
    #[serde(default)]
    pub auto_apply: Option<bool>,
    /// 下载镜像模板列表（`{url}` 或 `{filename}` 占位）；空/不设 = 内置默认
    #[serde(default)]
    pub mirrors: Option<Vec<String>>,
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
    /// 命名供应商档案：[[model.providers]] name/api_base/api_key/model（/model <name> 整端点热切换）
    #[serde(default)]
    pub providers: Vec<ModelCfg>,
    /// 供应商名字（仅 providers 条目用；对 [model]/fallback 无意义）
    #[serde(default)]
    pub name: Option<String>,
    /// 模型档位："weak" | "standard"。缺省自动判：本机端点（127.0.0.1/localhost）或
    /// 探测到上下文 <32k → weak。weak 档自动收紧默认值：max_steps 16（原 40）、
    /// 注入历史 20 条、证据打回 1 次（原 2）
    #[serde(default)]
    pub tier: Option<String>,
}

/// QQ 开放平台机器人通道配置。app_id/client_secret 必填，其余可选（不写 = 官方/Hermes qqbot 插件同款值）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqCfg {
    pub app_id: String,
    pub client_secret: String,
    /// API 基地址（默认 https://api.sgroup.qq.com）
    #[serde(default)]
    pub api_base: Option<String>,
    /// 取 access_token 地址（默认 https://bots.qq.com/app/getAppAccessToken）
    #[serde(default)]
    pub token_url: Option<String>,
    /// 直连网关地址（默认走 GET {api_base}/gateway 拿；设了就跳过该请求）
    #[serde(default)]
    pub gateway_url: Option<String>,
    /// 单条文本分片字数（默认 1500）
    #[serde(default)]
    pub chunk_chars: Option<usize>,
    /// 分片发送间隔毫秒（默认 300；0 = 不等待）
    #[serde(default)]
    pub chunk_delay_ms: Option<u64>,
    /// 超过多少 MB 走分片上传（默认 5；Hermes qqbot 同款）
    #[serde(default)]
    pub chunked_upload_threshold_mb: Option<f64>,
    /// 分片 upload_part_finish 重试窗口秒（默认 120；Hermes FILE_UPLOAD_TIMEOUT 同款）
    #[serde(default)]
    pub upload_part_retry_timeout_seconds: Option<u64>,
    /// WS 断线重连等待秒（默认 3；Hermes RECONNECT_BACKOFF 起步 2s）
    #[serde(default)]
    pub reconnect_backoff_seconds: Option<u64>,
    /// 处理耗时消息时给单聊用户显示「对方正在输入…」（QQ input_notify，仅 C2C；默认 true）
    #[serde(default)]
    pub typing_enabled: Option<bool>,
    /// 打字提示显示时长秒（input_second，默认 60；到点自动消失）
    #[serde(default)]
    pub typing_seconds: Option<u64>,
    /// 打字提示重发间隔秒（默认 50；在 60s 过期前续上，Hermes 同款 debounce 50s）
    #[serde(default)]
    pub typing_debounce_seconds: Option<u64>,
    /// 入站防抖毫秒（学 OpenClaw inbound debounce，默认 1200）：同一发送者窗口内连发的纯文本
    /// 合并成一回合；0 = 关。控制命令(/开头)与带附件消息不走缓冲、直接放行
    #[serde(default)]
    pub debounce_ms: Option<u64>,
}

pub const QQ_DEFAULT_API_BASE: &str = "https://api.sgroup.qq.com";
pub const QQ_DEFAULT_TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";

impl QqCfg {
    pub fn api_base(&self) -> &str {
        self.api_base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(QQ_DEFAULT_API_BASE)
    }
    pub fn token_url(&self) -> &str {
        self.token_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(QQ_DEFAULT_TOKEN_URL)
    }
    pub fn chunk_chars_val(&self) -> usize {
        self.chunk_chars.unwrap_or(1500).max(100)
    }
    pub fn chunk_delay_ms(&self) -> u64 {
        self.chunk_delay_ms.unwrap_or(300)
    }
    pub fn chunked_upload_threshold_bytes(&self) -> usize {
        let mb = self.chunked_upload_threshold_mb.unwrap_or(5.0).max(0.1);
        (mb * 1024.0 * 1024.0) as usize
    }
    pub fn part_retry_timeout_seconds(&self) -> u64 {
        self.upload_part_retry_timeout_seconds.unwrap_or(120).max(1)
    }
    pub fn reconnect_backoff_seconds(&self) -> u64 {
        self.reconnect_backoff_seconds.unwrap_or(3)
    }
    pub fn typing_enabled(&self) -> bool {
        self.typing_enabled.unwrap_or(true)
    }
    pub fn typing_seconds(&self) -> u64 {
        self.typing_seconds.unwrap_or(60).clamp(5, 600)
    }
    pub fn typing_debounce_seconds(&self) -> f64 {
        self.typing_debounce_seconds.unwrap_or(50).clamp(5, 600) as f64
    }
    pub fn debounce_ms(&self) -> u64 {
        self.debounce_ms.unwrap_or(1200).min(10_000)
    }
}

/// 企业微信「智能机器人」长连接通道配置。只有 bot_id/secret 必填，其余可选（默认 = 官方/Hermes 插件同款值）。
/// 参考官方 AI Bot 与 Hermes wecom 插件（hermes-labs-plugins/wecom）的可配置项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WecomCfg {
    pub bot_id: String,
    pub secret: String,
    /// 自定义 WebSocket 网关（默认 wss://openws.work.weixin.qq.com）
    #[serde(default)]
    pub websocket_url: Option<String>,
    /// ping 心跳间隔秒（默认 30；官方要求定期心跳否则服务端断连）
    #[serde(default)]
    pub heartbeat_seconds: Option<u64>,
    /// 单条回复分片字数（默认 3500；企微客户端按约 4000 字拆消息）
    #[serde(default)]
    pub chunk_chars: Option<usize>,
    /// 每会话发送速率上限（条/分钟，默认 30 = 官方限制；0 = 不限速）
    #[serde(default)]
    pub send_rate_per_min: Option<u32>,
    /// 每会话发送上限（条/小时，默认 1000 = 官方限制；0 = 不限速）
    #[serde(default)]
    pub send_rate_per_hour: Option<u32>,
    /// 素材上传频率上限（次/分钟，默认 30 = 官方限制；0 = 不限）
    #[serde(default)]
    pub upload_rate_per_min: Option<u32>,
    /// 素材上传频率上限（次/小时，默认 1000 = 官方限制；0 = 不限）
    #[serde(default)]
    pub upload_rate_per_hour: Option<u32>,
    /// 入站 msgid 去重缓存条数（默认 2000）
    #[serde(default)]
    pub dedupe_cache: Option<usize>,
    /// 客户端拆分的连发文本合并窗口秒（默认 0.6；0 = 不合并，逐条当独立消息）
    #[serde(default)]
    pub text_batch_delay_seconds: Option<f64>,
    /// 疑似被拆分的超长文本（≥split_threshold_chars）继续等待窗口秒（默认 2.0）
    #[serde(default)]
    pub text_split_delay_seconds: Option<f64>,
    /// 判定「疑似被拆分」的字符数阈值（默认 3900，贴近企微客户端 4000 字拆分点）
    #[serde(default)]
    pub text_split_threshold_chars: Option<usize>,
    /// 出站媒体大小上限 MB（官方限制：图片 10 / 视频 10 / 语音 2 / 文件 20）
    #[serde(default)]
    pub media_max_mb: Option<WecomMediaLimits>,
    /// 耗时回复时先发「正在处理…」流式占位（默认 true；false = 旧行为，模型想完才一次性回）
    #[serde(default)]
    pub progress_enabled: Option<bool>,
    /// 超过多少秒还没回复才发占位（默认 1.5；0 = 收到消息立刻发）
    #[serde(default)]
    pub progress_delay_seconds: Option<f64>,
    /// 占位刷新间隔秒（默认 15；每次刷新同时是官方流式保活）
    #[serde(default)]
    pub progress_interval_seconds: Option<f64>,
    /// 占位最长持续秒（默认 540；官方流式消息 10 分钟内必须 finish=true，到点先收尾，最终回复另发一条）
    #[serde(default)]
    pub progress_max_seconds: Option<f64>,
    /// 占位文案（默认 "⏳ 正在处理，请稍候…"；等待超过 5 秒会在后面追加「（已等待 N 秒）」）
    #[serde(default)]
    pub progress_text: Option<String>,
}

/// 企微出站媒体大小上限（MB，可选字段默认官方值）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WecomMediaLimits {
    #[serde(default)]
    pub image: Option<f64>,
    #[serde(default)]
    pub video: Option<f64>,
    #[serde(default)]
    pub voice: Option<f64>,
    #[serde(default)]
    pub file: Option<f64>,
}

pub const WECOM_DEFAULT_WS_URL: &str = "wss://openws.work.weixin.qq.com";

impl WecomCfg {
    pub fn ws_url(&self) -> &str {
        self.websocket_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(WECOM_DEFAULT_WS_URL)
    }
    pub fn heartbeat_seconds(&self) -> u64 {
        self.heartbeat_seconds.unwrap_or(30).max(1)
    }
    pub fn chunk_chars_val(&self) -> usize {
        self.chunk_chars.unwrap_or(3500).max(100)
    }
    pub fn send_rate_per_min(&self) -> u32 {
        self.send_rate_per_min.unwrap_or(30)
    }
    pub fn send_rate_per_hour(&self) -> u32 {
        self.send_rate_per_hour.unwrap_or(1000)
    }
    pub fn upload_rate_per_min(&self) -> u32 {
        self.upload_rate_per_min.unwrap_or(30)
    }
    pub fn upload_rate_per_hour(&self) -> u32 {
        self.upload_rate_per_hour.unwrap_or(1000)
    }
    pub fn dedupe_cache(&self) -> usize {
        self.dedupe_cache.unwrap_or(2000).max(10)
    }
    /// 连发文本合并窗口（毫秒；0 = 不合并）
    pub fn batch_delay_ms(&self) -> u64 {
        (self.text_batch_delay_seconds.unwrap_or(0.6).max(0.0) * 1000.0) as u64
    }
    pub fn split_delay_ms(&self) -> u64 {
        (self.text_split_delay_seconds.unwrap_or(2.0).max(0.0) * 1000.0) as u64
    }
    pub fn split_threshold_chars(&self) -> usize {
        self.text_split_threshold_chars.unwrap_or(3900).max(1)
    }
    /// 某类出站媒体的上限（字节）
    pub fn media_limit_bytes(&self, kind: &str) -> usize {
        let mb = match kind {
            "image" => self.media_max_mb.as_ref().and_then(|m| m.image).unwrap_or(10.0),
            "video" => self.media_max_mb.as_ref().and_then(|m| m.video).unwrap_or(10.0),
            "voice" => self.media_max_mb.as_ref().and_then(|m| m.voice).unwrap_or(2.0),
            _ => self.media_max_mb.as_ref().and_then(|m| m.file).unwrap_or(20.0),
        };
        (mb.max(0.001) * 1024.0 * 1024.0) as usize
    }
    /// 耗时回复占位开关（默认开）
    pub fn progress_enabled(&self) -> bool {
        self.progress_enabled.unwrap_or(true)
    }
    pub fn progress_delay_ms(&self) -> u64 {
        (self.progress_delay_seconds.unwrap_or(1.5).max(0.0) * 1000.0) as u64
    }
    pub fn progress_interval_ms(&self) -> u64 {
        ((self.progress_interval_seconds.unwrap_or(15.0).max(1.0)) * 1000.0) as u64
    }
    pub fn progress_max_ms(&self) -> u64 {
        // 官方流式消息 10 分钟内必须 finish=true；这里封顶 9 分钟留余量
        ((self.progress_max_seconds.unwrap_or(540.0).max(10.0).min(540.0)) * 1000.0) as u64
    }
    pub fn progress_text_val(&self) -> &str {
        self.progress_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("⏳ 正在处理，请稍候…")
    }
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
    /// getupdates 长轮询超时秒（默认 40）
    #[serde(default)]
    pub long_poll_timeout_seconds: Option<u64>,
    /// 普通 API 请求超时秒（默认 15）
    #[serde(default)]
    pub api_timeout_seconds: Option<u64>,
    /// 登录二维码状态轮询超时秒（默认 40）
    #[serde(default)]
    pub qr_poll_timeout_seconds: Option<u64>,
    /// 二维码最多刷新次数（默认 3）
    #[serde(default)]
    pub max_qr_refresh: Option<u32>,
    /// 单条文本分片字数（默认 1800）
    #[serde(default)]
    pub chunk_chars: Option<usize>,
    /// 分片发送间隔毫秒（默认 150；0 = 不等待）
    #[serde(default)]
    pub chunk_delay_ms: Option<u64>,
    /// 媒体上传/下载超时秒（默认 120）
    #[serde(default)]
    pub media_timeout_seconds: Option<u64>,
    /// 处理耗时消息时给用户显示「对方正在输入…」（默认 true；false = 关闭）
    #[serde(default)]
    pub typing_enabled: Option<bool>,
    /// 打字状态刷新间隔秒（默认 3；微信打字状态约 5 秒过期，Hermes weixin 为 2 秒）
    #[serde(default)]
    pub typing_refresh_seconds: Option<f64>,
}

impl WeixinCfg {
    pub fn long_poll_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.long_poll_timeout_seconds.unwrap_or(40).max(1))
    }
    pub fn api_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.api_timeout_seconds.unwrap_or(15).max(1))
    }
    pub fn qr_poll_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.qr_poll_timeout_seconds.unwrap_or(40).max(1))
    }
    pub fn max_qr_refresh_val(&self) -> u32 {
        self.max_qr_refresh.unwrap_or(3)
    }
    pub fn chunk_chars_val(&self) -> usize {
        self.chunk_chars.unwrap_or(1800).max(100)
    }
    pub fn chunk_delay_ms(&self) -> u64 {
        self.chunk_delay_ms.unwrap_or(150)
    }
    pub fn media_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.media_timeout_seconds.unwrap_or(120).max(1))
    }
    pub fn typing_enabled(&self) -> bool {
        self.typing_enabled.unwrap_or(true)
    }
    pub fn typing_refresh_ms(&self) -> u64 {
        (self.typing_refresh_seconds.unwrap_or(3.0).clamp(1.0, 60.0) * 1000.0) as u64
    }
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
pub fn valid_profile_name(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.len() > 64 || t == "default" {
        return None;
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    Some(t.to_string())
}

/// 粘性默认 profile 文件（<base>/active_profile，`lyzbot profile use <name>` 写）
pub const ACTIVE_PROFILE_FILE: &str = "active_profile";

/// 给定基础目录下某 profile 的数据目录：default = <base>；其余 = <base>/profiles/<name>
pub fn data_dir_in(base: &std::path::Path, profile: &str) -> PathBuf {
    match valid_profile_name(profile) {
        Some(p) => base.join("profiles").join(p),
        None => base.to_path_buf(),
    }
}

/// 读粘性默认（<base>/active_profile）：合法名且该 profile 有 config.toml 才算数；
/// 指向已删除/无配置的目录 → 视为未设（caller 回退 default）
pub fn sticky_profile(base: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(base.join(ACTIVE_PROFILE_FILE)).ok()?;
    let name = valid_profile_name(&s)?;
    if data_dir_in(base, &name).join("config.toml").is_file() {
        Some(name)
    } else {
        None
    }
}

/// 写粘性默认（`lyzbot profile use <name>`）
pub fn set_sticky_profile(base: &std::path::Path, name: &str) -> Result<()> {
    std::fs::write(base.join(ACTIVE_PROFILE_FILE), format!("{name}\n"))?;
    Ok(())
}

/// 清除粘性默认（`lyzbot profile use default`）
pub fn clear_sticky_profile(base: &std::path::Path) -> Result<()> {
    let p = base.join(ACTIVE_PROFILE_FILE);
    if p.exists() {
        std::fs::remove_file(&p)?;
    }
    Ok(())
}

/// 设置当前 profile（来自 --profile 或 LYZBOT_PROFILE；非法名/空 = default）
pub fn set_profile(name: &str) {
    let _ = PROFILE.set(valid_profile_name(name).unwrap_or_default());
}

/// profile 解析优先级（纯函数，便于测试）：
/// CLI `--profile`/`-p`（set_profile 钉死，含显式 default）> `LYZBOT_PROFILE`/`LYZBOT_PROFILE_NAME` 环境变量
/// > 从 `LYZBOT_HOME` 路径反推（指向 `<root>/profiles/<name>` 时，学 Hermes 的 HERMES_HOME 推断）
/// > 粘性默认（active_profile）> default("")
pub fn resolve_profile(cli: Option<&str>, env: Option<&str>, inferred: Option<&str>, sticky: Option<&str>) -> String {
    if let Some(c) = cli {
        return valid_profile_name(c).unwrap_or_default();
    }
    if let Some(e) = env {
        if let Some(p) = valid_profile_name(e) {
            return p;
        }
    }
    if let Some(i) = inferred {
        if let Some(p) = valid_profile_name(i) {
            return p;
        }
    }
    if let Some(s) = sticky {
        if let Some(p) = valid_profile_name(s) {
            return p;
        }
    }
    String::new()
}

/// 从 `LYZBOT_HOME` 反推 profile 名：路径形状 `<root>/profiles/<name>` 且该目录有 config.toml 才算
/// （学 Hermes：HERMES_HOME 指向某个 profile 目录即身份就是它）
pub fn profile_name_from_home_env() -> Option<String> {
    let v = std::env::var("LYZBOT_HOME").ok()?;
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    let p = std::path::Path::new(v);
    let name = valid_profile_name(p.file_name()?.to_str()?)?;
    if p.parent()?.file_name()?.to_str()? != "profiles" {
        return None;
    }
    if p.join("config.toml").is_file() {
        Some(name)
    } else {
        None
    }
}

/// 当前 profile（OnceLock 未设时回退：LYZBOT_PROFILE / LYZBOT_PROFILE_NAME → 从 LYZBOT_HOME 反推
/// → 粘性默认 <base>/active_profile → default）
pub fn profile() -> String {
    if let Some(p) = PROFILE.get() {
        return p.clone();
    }
    let env = std::env::var("LYZBOT_PROFILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("LYZBOT_PROFILE_NAME").ok().filter(|s| !s.trim().is_empty()));
    let inferred = profile_name_from_home_env();
    let sticky = sticky_profile(&home_dir_default());
    resolve_profile(None, env.as_deref(), inferred.as_deref(), sticky.as_deref())
}

/// 基础数据目录：$LYZBOT_HOME（非空）优先，否则 ~/.lyzbot。
/// 若 $LYZBOT_HOME 形如 `<root>/profiles/<name>`（且该 profile 存在），根取 `<root>`
/// ——与 profile 推断配套：data_dir() 仍回到同一目录（学 Hermes profile_layout_root）
pub fn home_dir_default() -> PathBuf {
    match std::env::var("LYZBOT_HOME") {
        Ok(v) if !v.trim().is_empty() => {
            if profile_name_from_home_env().is_some() {
                let p = PathBuf::from(v.trim());
                if let Some(root) = p.parent().and_then(|x| x.parent()) {
                    return root.to_path_buf();
                }
            }
            PathBuf::from(v.trim())
        }
        _ => home().join(".lyzbot"),
    }
}

/// 给定 profile 的数据目录：default = <base>；其余 = <base>/profiles/<name>
fn data_dir_for(profile: &str) -> PathBuf {
    if profile.is_empty() {
        home_dir_default()
    } else {
        home_dir_default().join("profiles").join(profile)
    }
}

pub fn data_dir() -> PathBuf {
    data_dir_for(&profile())
}

/// 暂停标记文件：<data_dir>/PAUSED（存在 = 已暂停：新消息轮次与 cron dispatch 都不执行）
pub fn pause_path() -> PathBuf {
    data_dir().join("PAUSED")
}

pub fn is_paused() -> bool {
    pause_path().exists()
}

/// 写入暂停标记（返回标记文件路径）
pub fn pause(reason: &str) -> Result<PathBuf> {
    let p = pause_path();
    if let Some(par) = p.parent() {
        std::fs::create_dir_all(par)?;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(&p, format!("paused_at_unix={secs}\nreason={reason}\n"))?;
    Ok(p)
}

/// 删除暂停标记；返回「之前是否处于暂停」
pub fn resume() -> Result<bool> {
    let p = pause_path();
    if p.exists() {
        std::fs::remove_file(&p)?;
        Ok(true)
    } else {
        Ok(false)
    }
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

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn profile_inferred_from_home_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("lyzbot-infer-{}", std::process::id()));
        let pdir = base.join("profiles").join("work2");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("config.toml"), "[model]\n").unwrap();
        std::env::set_var("LYZBOT_HOME", &pdir);
        assert_eq!(profile_name_from_home_env().as_deref(), Some("work2"));
        // 根退到 <root>，data_dir 仍回到同一目录
        assert_eq!(home_dir_default(), base);
        assert_eq!(data_dir_for("work2"), pdir);
        // 没有 config.toml 不算
        std::fs::remove_file(pdir.join("config.toml")).unwrap();
        assert_eq!(profile_name_from_home_env(), None);
        assert_eq!(home_dir_default(), pdir);
        // 不是 profiles/<name> 形状也不算
        std::env::set_var("LYZBOT_HOME", "/tmp/custom-lyzbot-home");
        assert_eq!(profile_name_from_home_env(), None);
        std::env::remove_var("LYZBOT_HOME");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn data_dir_per_profile() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        // LYZBOT_HOME 覆盖基础目录（profile 仍按子目录拼）
        std::env::set_var("LYZBOT_HOME", "/tmp/custom-lyzbot-home");
        assert_eq!(data_dir_for(""), std::path::PathBuf::from("/tmp/custom-lyzbot-home"));
        assert_eq!(data_dir_for("work"), std::path::PathBuf::from("/tmp/custom-lyzbot-home/profiles/work"));
        std::env::remove_var("LYZBOT_HOME");
        assert_eq!(data_dir_for(""), base);
    }

    #[test]
    fn wecom_cfg_defaults_and_overrides() {
        use crate::config::WecomCfg;
        // 只有必填两项 → 其余全走官方默认
        let c: WecomCfg = toml::from_str("bot_id = \"b\"\nsecret = \"s\"").unwrap();
        assert_eq!(c.ws_url(), "wss://openws.work.weixin.qq.com");
        assert_eq!(c.heartbeat_seconds(), 30);
        assert_eq!(c.chunk_chars_val(), 3500);
        assert_eq!(c.send_rate_per_min(), 30);
        assert_eq!(c.send_rate_per_hour(), 1000);
        assert_eq!(c.upload_rate_per_min(), 30);
        assert_eq!(c.upload_rate_per_hour(), 1000);
        assert_eq!(c.dedupe_cache(), 2000);
        assert_eq!(c.batch_delay_ms(), 600);
        assert_eq!(c.split_delay_ms(), 2000);
        assert_eq!(c.split_threshold_chars(), 3900);
        assert_eq!(c.media_limit_bytes("image"), 10 * 1024 * 1024);
        assert_eq!(c.media_limit_bytes("voice"), 2 * 1024 * 1024);
        assert_eq!(c.media_limit_bytes("file"), 20 * 1024 * 1024);
        // 「正在处理」占位默认值
        assert!(c.progress_enabled());
        assert_eq!(c.progress_delay_ms(), 1500);
        assert_eq!(c.progress_interval_ms(), 15000);
        assert_eq!(c.progress_max_ms(), 540_000);
        assert_eq!(c.progress_text_val(), "⏳ 正在处理，请稍候…");
        // 全部可改
        let c2: WecomCfg = toml::from_str(
            r#"
bot_id = "b"
secret = "s"
websocket_url = "wss://example.invalid/ws"
heartbeat_seconds = 15
chunk_chars = 1000
send_rate_per_min = 0
dedupe_cache = 500
text_batch_delay_seconds = 0.0
text_split_delay_seconds = 3.5
text_split_threshold_chars = 1000
[media_max_mb]
image = 5
voice = 1.5
"#,
        )
        .unwrap();
        assert_eq!(c2.ws_url(), "wss://example.invalid/ws");
        assert_eq!(c2.heartbeat_seconds(), 15);
        assert_eq!(c2.chunk_chars_val(), 1000);
        assert_eq!(c2.send_rate_per_min(), 0); // 0 = 不限速
        assert_eq!(c2.dedupe_cache(), 500);
        assert_eq!(c2.batch_delay_ms(), 0); // 0 = 关闭合并
        assert_eq!(c2.split_delay_ms(), 3500);
        assert_eq!(c2.split_threshold_chars(), 1000);
        assert_eq!(c2.media_limit_bytes("image"), 5 * 1024 * 1024);
        assert_eq!(c2.media_limit_bytes("voice"), (1.5 * 1024.0 * 1024.0) as usize);
        assert_eq!(c2.media_limit_bytes("file"), 20 * 1024 * 1024); // 未写的保持官方默认
        // 占位可关可调；progress_max 封顶 540s（官方流式 10 分钟上限内）
        let c3: WecomCfg = toml::from_str(
            r#"
bot_id = "b"
secret = "s"
progress_enabled = false
progress_delay_seconds = 0.0
progress_interval_seconds = 5
progress_max_seconds = 9999
progress_text = "处理中…"
"#,
        )
        .unwrap();
        assert!(!c3.progress_enabled());
        assert_eq!(c3.progress_delay_ms(), 0);
        assert_eq!(c3.progress_interval_ms(), 5000);
        assert_eq!(c3.progress_max_ms(), 540_000);
        assert_eq!(c3.progress_text_val(), "处理中…");
    }

    #[test]
    fn qq_cfg_defaults_and_overrides() {
        use crate::config::QqCfg;
        let c: QqCfg = toml::from_str("app_id = \"a\"\nclient_secret = \"s\"").unwrap();
        assert_eq!(c.api_base(), "https://api.sgroup.qq.com");
        assert_eq!(c.token_url(), "https://bots.qq.com/app/getAppAccessToken");
        assert_eq!(c.chunk_chars_val(), 1500);
        assert_eq!(c.chunk_delay_ms(), 300);
        assert_eq!(c.chunked_upload_threshold_bytes(), 5 * 1024 * 1024);
        assert_eq!(c.part_retry_timeout_seconds(), 120);
        assert_eq!(c.reconnect_backoff_seconds(), 3);
        assert!(c.typing_enabled());
        assert_eq!(c.typing_seconds(), 60);
        assert_eq!(c.typing_debounce_seconds(), 50.0);
        assert!(c.gateway_url.is_none());
        let c2: QqCfg = toml::from_str(
            r#"
app_id = "a"
client_secret = "s"
api_base = "https://sandbox.api.sgroup.qq.com"
token_url = "https://sandbox/token"
gateway_url = "wss://sandbox/ws"
chunk_chars = 800
chunk_delay_ms = 0
chunked_upload_threshold_mb = 2.5
upload_part_retry_timeout_seconds = 60
reconnect_backoff_seconds = 0
"#,
        )
        .unwrap();
        assert_eq!(c2.api_base(), "https://sandbox.api.sgroup.qq.com");
        assert_eq!(c2.token_url(), "https://sandbox/token");
        assert_eq!(c2.gateway_url.as_deref(), Some("wss://sandbox/ws"));
        assert_eq!(c2.chunk_chars_val(), 800);
        assert_eq!(c2.chunk_delay_ms(), 0);
        assert_eq!(c2.chunked_upload_threshold_bytes(), (2.5 * 1024.0 * 1024.0) as usize);
        assert_eq!(c2.part_retry_timeout_seconds(), 60);
        assert_eq!(c2.reconnect_backoff_seconds(), 0);
        let c3: QqCfg = toml::from_str(
            "app_id = \"a\"\nclient_secret = \"s\"\ntyping_enabled = false\ntyping_seconds = 30\ntyping_debounce_seconds = 20\n",
        )
        .unwrap();
        assert!(!c3.typing_enabled());
        assert_eq!(c3.typing_seconds(), 30);
        assert_eq!(c3.typing_debounce_seconds(), 20.0);
        assert_eq!(c3.typing_seconds(), 30);
    }

    #[test]
    fn weixin_cfg_defaults_and_overrides() {
        use crate::config::WeixinCfg;
        let c: WeixinCfg = toml::from_str("").unwrap();
        assert_eq!(c.long_poll_timeout().as_secs(), 40);
        assert_eq!(c.api_timeout().as_secs(), 15);
        assert_eq!(c.qr_poll_timeout().as_secs(), 40);
        assert_eq!(c.max_qr_refresh_val(), 3);
        assert_eq!(c.chunk_chars_val(), 1800);
        assert_eq!(c.chunk_delay_ms(), 150);
        assert_eq!(c.media_timeout().as_secs(), 120);
        assert!(c.typing_enabled());
        assert_eq!(c.typing_refresh_ms(), 3000);
        assert!(c.base_url.is_none() && c.cdn_base_url.is_none());
        let c2: WeixinCfg = toml::from_str(
            r#"
base_url = "https://mock.local"
long_poll_timeout_seconds = 5
api_timeout_seconds = 3
qr_poll_timeout_seconds = 10
max_qr_refresh = 5
chunk_chars = 500
chunk_delay_ms = 0
media_timeout_seconds = 30
"#,
        )
        .unwrap();
        assert_eq!(c2.base_url.as_deref(), Some("https://mock.local"));
        assert_eq!(c2.long_poll_timeout().as_secs(), 5);
        assert_eq!(c2.api_timeout().as_secs(), 3);
        assert_eq!(c2.qr_poll_timeout().as_secs(), 10);
        assert_eq!(c2.max_qr_refresh_val(), 5);
        assert_eq!(c2.chunk_chars_val(), 500);
        assert_eq!(c2.chunk_delay_ms(), 0);
        assert_eq!(c2.media_timeout().as_secs(), 30);
        let c3: WeixinCfg = toml::from_str("typing_enabled = false\ntyping_refresh_seconds = 2\n").unwrap();
        assert!(!c3.typing_enabled());
        assert_eq!(c3.typing_refresh_ms(), 2000);
    }

    #[test]
    fn resolve_profile_precedence() {
        // CLI 最高（显式 default 也钉死 ""，屏蔽 env/推断/粘性）
        assert_eq!(resolve_profile(Some("work"), Some("other"), Some("inf"), Some("sticky")), "work");
        assert_eq!(resolve_profile(Some("default"), Some("other"), Some("inf"), Some("sticky")), "");
        // env 次之；非法/空 env 落到推断
        assert_eq!(resolve_profile(None, Some("other"), Some("inf"), Some("sticky")), "other");
        assert_eq!(resolve_profile(None, Some("bad name"), Some("inf"), Some("sticky")), "inf");
        assert_eq!(resolve_profile(None, Some(""), Some("inf"), Some("sticky")), "inf");
        // 从 HOME 推断次之（学 Hermes）
        assert_eq!(resolve_profile(None, None, Some("inf"), Some("sticky")), "inf");
        assert_eq!(resolve_profile(None, None, Some("bad name"), Some("sticky")), "sticky");
        // 粘性再次之
        assert_eq!(resolve_profile(None, None, None, Some("sticky")), "sticky");
        // 都没有 → default
        assert_eq!(resolve_profile(None, None, None, None), "");
        assert_eq!(resolve_profile(None, Some("default"), None, Some("sticky")), "sticky");
    }

    #[test]
    fn sticky_profile_requires_existing_config() {
        let base = std::env::temp_dir().join(format!("lyzbot-sticky-{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(&base).unwrap();
        // 指向不存在的 profile → None
        set_sticky_profile(&base, "ghost").unwrap();
        assert_eq!(sticky_profile(&base), None);
        // 有 config.toml 才生效
        std::fs::create_dir_all(base.join("profiles/real")).unwrap();
        std::fs::write(base.join("profiles/real/config.toml"), "").unwrap();
        set_sticky_profile(&base, "real").unwrap();
        assert_eq!(sticky_profile(&base).as_deref(), Some("real"));
        // 清除
        clear_sticky_profile(&base).unwrap();
        assert_eq!(sticky_profile(&base), None);
        assert!(!base.join(ACTIVE_PROFILE_FILE).exists());
        std::fs::remove_dir_all(&base).ok();
    }
}
