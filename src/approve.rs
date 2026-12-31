// 危险工具审批 + 按钮提问（对标 Hermes 的 approval keyboard / clarify）
// - needs_approval 工具执行前经 Approver 发确认卡：允许一次 / 始终允许（记入 allowlist）/ 拒绝，默认 300s 超时默认拒绝（LYZBOT_APPROVAL_TIMEOUT_SECS 可调）
// - ask_user 内建工具：带最多 6 个选项按钮的选择题，用户点击 / 回复序号或文字作答
// - 无审批通道（本地 chat / cron）时：危险工具直接拒，ask_user 直接回 ERROR
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Deny,
}

/// 通道 rx 循环给 pending 的答复
#[derive(Debug, Clone)]
pub enum Answer {
    Decision(Decision),
    /// ask_user 选项下标（0 起）
    Choice(usize),
    /// 文字作答（多选提问 / 自由文本）
    Text(String),
}

/// Approver → 通道通知任务要发的提示
#[derive(Debug, Clone)]
pub enum Prompt {
    Approval { text: String },
    Ask { question: String, options: Vec<String> },
    /// 多选题：纯文本列出编号，等用户下一条文字回复（按钮不支持多选）
    AskMulti { question: String, options: Vec<String> },
}

/// 审批结果（区分 通过/拒绝/超时/无通道，便于给用户和日志准确的原因）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskOutcome {
    AllowOnce,
    AllowAlways,
    /// 用户明确拒绝（点了拒绝按钮 / 回复否）
    Denied,
    /// 超时内没有答复（默认 300s）
    Timeout,
    /// 通知发不出去（没有审批通道 / 通道断了）
    NoChannel,
}

impl AskOutcome {
    pub fn allowed(&self) -> bool {
        matches!(self, AskOutcome::AllowOnce | AskOutcome::AllowAlways)
    }
    /// 给工具结果/日志用的原因说明
    pub fn reason_cn(&self) -> String {
        match self {
            AskOutcome::AllowOnce | AskOutcome::AllowAlways => "已通过".to_string(),
            AskOutcome::Denied => "用户点了拒绝".to_string(),
            AskOutcome::Timeout => {
                format!("{} 秒内未收到确认（超时）", approval_timeout_secs())
            }
            AskOutcome::NoChannel => "当前会话没有审批通道（本地/cron）或通道已断".to_string(),
        }
    }
}

/// 待答项类型（通道层据此决定如何消费用户的下一条文字消息）
#[derive(Debug, Clone)]
pub enum PendingKind {
    Approval,
    Choice { options: Vec<String> },
    Multi { options: Vec<String> },
}

pub struct PendingEntry {
    pub tx: oneshot::Sender<Answer>,
    pub kind: PendingKind,
}

/// 按钮点击 / 文字回复解析后的语义
#[derive(Debug, Clone)]
pub enum Click {
    Decision(Decision),
    Choice(usize),
}

pub type Pending = Arc<Mutex<HashMap<String, PendingEntry>>>;

/// 审批/提问等待时长（秒）：默认 300（对齐 Hermes approvals.timeout）；
/// env `LYZBOT_APPROVAL_TIMEOUT_SECS` 可覆盖（测试/调参）；<=0 或垃圾值回落默认
pub fn approval_timeout_secs() -> u64 {
    parse_timeout_secs(std::env::var("LYZBOT_APPROVAL_TIMEOUT_SECS").ok().as_deref())
}

fn parse_timeout_secs(v: Option<&str>) -> u64 {
    v.and_then(|x| x.trim().parse::<u64>().ok())
        .filter(|x| *x > 0)
        .unwrap_or(300)
}

pub struct Approver {
    pub session: String,
    pub pending: Pending,
    pub notify: mpsc::Sender<Prompt>,
}

impl Approver {
    /// 发审批卡并等用户决定；结果区分 通过/拒绝/超时/无通道
    pub async fn ask(&self, prompt: &str) -> AskOutcome {
        let (done, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            self.session.clone(),
            PendingEntry { tx: done, kind: PendingKind::Approval },
        );
        tracing::debug!(session = %self.session, "审批 pending 已插入，等用户回答（超时 {}s）", approval_timeout_secs());
        if self
            .notify
            .send(Prompt::Approval { text: prompt.to_string() })
            .await
            .is_err()
        {
            self.pending.lock().await.remove(&self.session);
            return AskOutcome::NoChannel;
        }
        match tokio::time::timeout(Duration::from_secs(approval_timeout_secs()), rx).await {
            Ok(Ok(Answer::Decision(Decision::AllowOnce))) => AskOutcome::AllowOnce,
            Ok(Ok(Answer::Decision(Decision::AllowAlways))) => AskOutcome::AllowAlways,
            Ok(Ok(Answer::Decision(Decision::Deny))) | Ok(Ok(_)) => {
                // Deny，或异常答复类型（不应出现；按拒绝处理以免误放行）
                self.pending.lock().await.remove(&self.session);
                AskOutcome::Denied
            }
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&self.session);
                AskOutcome::NoChannel
            }
            Err(_) => {
                self.pending.lock().await.remove(&self.session);
                tracing::info!(session = %self.session, "审批等待超时（{}s），按拒绝处理", approval_timeout_secs());
                AskOutcome::Timeout
            }
        }
    }

    /// 发按钮选择题并等用户选；超时/通道断 = None
    pub async fn ask_choice(&self, question: &str, options: &[String]) -> Option<String> {
        let (done, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            self.session.clone(),
            PendingEntry { tx: done, kind: PendingKind::Choice { options: options.to_vec() } },
        );
        if self
            .notify
            .send(Prompt::Ask {
                question: question.to_string(),
                options: options.to_vec(),
            })
            .await
            .is_err()
        {
            self.pending.lock().await.remove(&self.session);
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(approval_timeout_secs()), rx).await {
            Ok(Ok(Answer::Choice(i))) => options.get(i).cloned(),
            Ok(Ok(Answer::Text(t))) => Some(t), // 自由文本作答（"或你自己的答案"）
            _ => {
                self.pending.lock().await.remove(&self.session);
                None
            }
        }
    }

    /// 多选题（兼容自由文本）：发文字题目（编号列表），等用户下一条文字消息作答；超时/取消 = None
    pub async fn ask_multi(&self, question: &str, options: &[String]) -> Option<String> {
        let (done, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            self.session.clone(),
            PendingEntry { tx: done, kind: PendingKind::Multi { options: options.to_vec() } },
        );
        if self
            .notify
            .send(Prompt::AskMulti {
                question: question.to_string(),
                options: options.to_vec(),
            })
            .await
            .is_err()
        {
            self.pending.lock().await.remove(&self.session);
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(approval_timeout_secs()), rx).await {
            Ok(Ok(Answer::Text(t))) => Some(t),
            _ => {
                self.pending.lock().await.remove(&self.session);
                None
            }
        }
    }
}

/// 多选题的文本提示（通道层发送）：❓ 文本选择题（QQ/企微/微信统一，不用原生按钮/卡片）
pub fn multi_prompt_text(question: &str, options: &[String]) -> String {
    let mut s = format!("❓ {question}\n（多选，可回复多个编号，如：1 3）");
    for (i, o) in options.iter().enumerate() {
        s.push_str(&format!("\n {}. {o}", i + 1));
    }
    s.push_str("\n\n回复编号、选项文字，或你自己的答案。");
    s
}

/// 通道层把一条入站文字消息当「待答项的回答」消费掉（审批回答 / 选择题 / 多选题 / 自由作答）。
/// 返回 `Some(reply)`：已消费，调用方把 reply 发回用户并跳过后续正常分发；
/// 返回 `None`：不是回答（或 pending 已被并发消费），按普通消息继续分发。
/// `prefix` 只进日志（如 "企微" / "微信"；QQ 传空串）。
///
/// ⚠️ 历史 bug（0.5.16 线上卡死根因）：曾写
/// `if let Some(kind) = pending.lock().await.get(..) { … pending.lock().await.remove(..) }`
/// —— `if let` 条件里的临时 `MutexGuard` 活到整个块结束，块内再 `lock().await` 同一个
/// tokio Mutex 永不返回 → 整个通道分发任务永久卡死（审批超时分支同样拿不到锁）。
/// 必须先把 kind 取到独立变量（语句结束 Guard 即释放）再进 `if let`。改这里前先看本注释。
pub async fn take_pending_text(
    pending: &Pending,
    sess: &str,
    content: &str,
    prefix: &str,
) -> Option<String> {
    let kind = { pending.lock().await.get(sess).map(|e| e.kind.clone()) };
    let kind = kind?;
    match kind {
        PendingKind::Approval => {
            let v = approval_answer(content)?;
            let pend = pending.lock().await.remove(sess)?;
            tracing::info!(sess = %sess, "{prefix}审批回答: {v:?}");
            let _ = pend.tx.send(Answer::Decision(v));
            Some(if matches!(v, Decision::Deny) { "已拒绝。".to_string() } else { "已确认。".to_string() })
        }
        PendingKind::Choice { options } => {
            // 文字回编号 / 选项文字 → 选中；其它文字 → 当自由文本作答
            if let Some(i) = choice_index(content, &options) {
                let label = options[i].clone();
                let pend = pending.lock().await.remove(sess)?;
                tracing::info!(sess = %sess, "{prefix}文字选择: {label}");
                let _ = pend.tx.send(Answer::Choice(i));
                Some(format!("✅ 已选择：{label}"))
            } else {
                let free: String = content.trim().chars().take(200).collect();
                let pend = pending.lock().await.remove(sess)?;
                tracing::info!(sess = %sess, "{prefix}文字作答(自由): {free}");
                let _ = pend.tx.send(Answer::Text(free));
                Some("✅ 已收到你的作答。".to_string())
            }
        }
        PendingKind::Multi { options } => {
            // 多选/自由文本：下一条文字消息即作答
            let ans = multi_answer_text(content, &options);
            let pend = pending.lock().await.remove(sess)?;
            tracing::info!(sess = %sess, "{prefix}文字作答(多选): {}", content.trim());
            let _ = pend.tx.send(Answer::Text(ans));
            Some("✅ 已收到你的作答。".to_string())
        }
    }
}

/// 单选题的文本提示（通道层发送）：❓ 文本选择题
pub fn ask_prompt_text(question: &str, options: &[String]) -> String {
    let mut s = format!("❓ {question}");
    for (i, o) in options.iter().enumerate() {
        s.push_str(&format!("\n {}. {o}", i + 1));
    }
    s.push_str("\n\n回复编号、选项文字，或你自己的答案。");
    s
}

/// 审批「始终允许」的**规则键**：把原因文本里随命令变化的部分归一掉（rules.py 的
/// 「（命中行：…）」等），使同一审批规则下次命中能直接命中白名单（对齐 Hermes permanent_allowlist 的 pattern_key）
pub fn rule_key(tool: &str, reason: &str) -> String {
    let mut r = reason.trim();
    for marker in ["（命中行", "(命中行"] {
        if let Some(i) = r.find(marker) {
            r = &r[..i];
        }
    }
    let head: String = r.chars().take(120).collect();
    format!("{tool}|{}", head.trim())
}

// ── 连拒熔断（学 Hermes approval/gate.py 的 denial breaker）─────────────────────
// 同一会话连续 N 次「智能复核 DENY」后，在拒绝消息后追加熔断提示（别再换写法重试）；
// 任意一次审批通过会清零。阈值来自 config `denial_breaker_threshold`（默认 3，0 关闭）。
use std::sync::OnceLock;

static DENIAL_TALLY: OnceLock<std::sync::Mutex<HashMap<String, u32>>> = OnceLock::new();

fn denial_tally() -> &'static std::sync::Mutex<HashMap<String, u32>> {
    DENIAL_TALLY.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 记一次智能复核拒绝，返回该会话连续被拒次数（>512 个会话时丢最早的一个，防内存涨）
pub fn record_denial(session: &str) -> u32 {
    let mut m = denial_tally().lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > 512 && !m.contains_key(session) {
        if let Some(k) = m.keys().next().cloned() {
            m.remove(&k);
        }
    }
    let c = m.entry(session.to_string()).or_insert(0);
    *c += 1;
    *c
}

/// 审批通过 → 连续拒绝计数清零
pub fn reset_denials(session: &str) {
    let mut m = denial_tally().lock().unwrap_or_else(|e| e.into_inner());
    m.remove(session);
}

/// 连续拒绝次数（测试/诊断用）
pub fn denial_count(session: &str) -> u32 {
    let m = denial_tally().lock().unwrap_or_else(|e| e.into_inner());
    m.get(session).copied().unwrap_or(0)
}

/// 生效阈值：config 的 denial_breaker_threshold，缺省 3；0 = 关闭
pub fn breaker_threshold(cfg_threshold: Option<u32>) -> u32 {
    cfg_threshold.unwrap_or(3)
}

/// 达到阈值（count >= threshold 且 threshold > 0）时追加的熔断提示；否则空串
pub fn denial_addendum(count: u32, threshold: u32) -> String {
    if threshold == 0 || count < threshold {
        return String::new();
    }
    format!(
        "\n\n⛔ 熔断（denial breaker）：本会话已连续 {count} 次被智能复核拒绝（阈值 {threshold}）。\
停止重试或改写命令绕过——改用只读方式核实，或直接把被拒原因告诉用户、请用户决定。"
    )
}

// ── 审批超时后的「规则提案」（对齐 Hermes approval/expired_rules.py）────────────────
// 审批卡超时未答 = 按拒绝处理（原命令不会执行）；但用户可能本来要选「始终允许」。把那次审批的
// 规则键按会话记住 30 分钟（每条会话最多 8 条）：下一次同类审批卡片会提示「上次同类超时未答，
// 本次可直接选始终允许」——记住的只是提案，超时的旧请求永远不会被恢复执行。
const EXPIRED_TTL_SECS: u64 = 30 * 60;
const EXPIRED_PER_SESSION: usize = 8;
const EXPIRED_MAX_SESSIONS: usize = 256;

pub struct ExpiredProposal {
    pub rule_key: String,
    pub at: std::time::Instant,
}

static EXPIRED: OnceLock<std::sync::Mutex<HashMap<String, Vec<ExpiredProposal>>>> = OnceLock::new();

fn expired_map() -> &'static std::sync::Mutex<HashMap<String, Vec<ExpiredProposal>>> {
    EXPIRED.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn prune_expired(m: &mut HashMap<String, Vec<ExpiredProposal>>) {
    let ttl = Duration::from_secs(EXPIRED_TTL_SECS);
    m.retain(|_, v| {
        v.retain(|p| p.at.elapsed() < ttl);
        !v.is_empty()
    });
    while m.len() > EXPIRED_MAX_SESSIONS {
        let Some(k) = m.keys().next().cloned() else { break };
        m.remove(&k);
    }
}

/// 记录一次「审批超时」的提案（同键刷新时间；每条会话最多 8 条，旧的先丢）
pub fn record_expired_proposal(session: &str, rule_key: &str) {
    let mut m = expired_map().lock().unwrap_or_else(|e| e.into_inner());
    prune_expired(&mut m);
    let v = m.entry(session.to_string()).or_default();
    if let Some(p) = v.iter_mut().find(|p| p.rule_key == rule_key) {
        p.at = std::time::Instant::now();
        return;
    }
    if v.len() >= EXPIRED_PER_SESSION {
        v.remove(0);
    }
    v.push(ExpiredProposal { rule_key: rule_key.to_string(), at: std::time::Instant::now() });
}

/// 当前审批的规则键命中「上次超时未答的同类提案」→ 返回提示行（空串 = 无）
pub fn expired_proposal_note(session: &str, rule_key: &str) -> String {
    let mut m = expired_map().lock().unwrap_or_else(|e| e.into_inner());
    prune_expired(&mut m);
    let hit = m
        .get(session)
        .and_then(|v| v.iter().find(|p| p.rule_key == rule_key).map(|p| p.at.elapsed().as_secs()));
    match hit {
        Some(secs) => format!(
            "\n⏰ 上一次同类审批超时未答（{} 分钟前）；本次若选「始终允许」会记住这个决定，同类请求不再问。",
            (secs / 60).max(1)
        ),
        None => String::new(),
    }
}

/// 审批文字提示（通道层发送）：❓ 问题 + 三个编号选项（允许一次/始终允许/拒绝）
/// prompt 正文由 agents.rs 生成（含命令摘要/告警行）；超时秒数在此统一附上。
pub fn approval_prompt_text(text: &str) -> String {
    format!(
        "❓ {text}\n\n 1. 允许一次 (Recommended)\n 2. 始终允许（记入白名单，后续同类跳过审批）\n 3. 拒绝\n\n回复编号、选项文字，或你自己的答案。（{} 秒内有效，超时自动拒绝）",
        approval_timeout_secs()
    )
}

/// 审批文字作答解析：编号 1/2/3 → 允许一次/始终允许/拒绝；也认文字（是/允许/始终/拒绝…）
pub fn approval_answer(text: &str) -> Option<Decision> {
    if let Some(d) = verdict(text) {
        return Some(d);
    }
    let idxs = parse_indices(text, 3)?;
    if idxs.len() != 1 {
        return None;
    }
    match idxs[0] {
        0 => Some(Decision::AllowOnce),
        1 => Some(Decision::AllowAlways),
        2 => Some(Decision::Deny),
        _ => None,
    }
}

/// 单选有字作答解析：编号 → 下标；选项文字完全匹配 → 下标；否则 None（调用方按自由文本处理）
pub fn choice_index(text: &str, options: &[String]) -> Option<usize> {
    if let Some(idxs) = parse_indices(text, options.len()) {
        if idxs.len() == 1 {
            return Some(idxs[0]);
        }
    }
    let t = text.trim();
    options.iter().position(|o| o.trim() == t)
}

/// 解析用户文字里的编号（1 起）：支持 "1 3"、"1,3"、"1、3"、"1;3"、"1+3"；含其它内容/非法 = None
pub fn parse_indices(text: &str, n: usize) -> Option<Vec<usize>> {
    let mut out: Vec<usize> = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || ",，、;；+".contains(c)) {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let v: usize = tok.parse().ok()?;
        if v == 0 || v > n {
            return None;
        }
        if !out.contains(&(v - 1)) {
            out.push(v - 1);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 多选作答解析：编号 → 对应选项文本（、连接）；不是编号 → 当自由文本（截 200 字）
pub fn multi_answer_text(text: &str, options: &[String]) -> String {
    match parse_indices(text, options.len()) {
        Some(idxs) => idxs
            .iter()
            .map(|&i| options[i].clone())
            .collect::<Vec<_>>()
            .join("、"),
        None => text.trim().chars().take(200).collect(),
    }
}

/// 解析文字回复：是/确认 → 允许一次；始终/总是 → 始终允许；否/拒绝 → 拒绝
pub fn verdict(text: &str) -> Option<Decision> {
    match text.trim().to_lowercase().as_str() {
        "是" | "确认" | "确认执行" | "同意" | "允许" | "允许一次" | "好" | "好的" | "y" | "yes" | "ok" | "okay" => {
            Some(Decision::AllowOnce)
        }
        "始终" | "总是" | "始终允许" | "always" => Some(Decision::AllowAlways),
        "否" | "拒绝" | "取消" | "不同意" | "不" | "不要" | "n" | "no" | "cancel" => {
            Some(Decision::Deny)
        }
        _ => None,
    }
}

/// 解析按钮 data（QQ 与企微共用）：approve:allow | approve:allow-always | approve:deny | ask:<idx>
pub fn parse_button_data(data: &str) -> Option<Click> {
    let d = data.trim();
    if d == "approve:allow" || d == "approve:allow-once" {
        Some(Click::Decision(Decision::AllowOnce))
    } else if d == "approve:allow-always" {
        Some(Click::Decision(Decision::AllowAlways))
    } else if d == "approve:deny" {
        Some(Click::Decision(Decision::Deny))
    } else if let Some(rest) = d.strip_prefix("ask:") {
        rest.parse::<usize>().ok().map(Click::Choice)
    } else {
        None
    }
}

/// Click → Answer（给 pending 的 oneshot）
pub fn click_to_answer(c: Click) -> Answer {
    match c {
        Click::Decision(d) => Answer::Decision(d),
        Click::Choice(i) => Answer::Choice(i),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_proposal_record_note_and_cap() {
        let s = format!("testsess_exp_{}", std::process::id());
        assert!(expired_proposal_note(&s, "terminal|rm -rf").is_empty());
        record_expired_proposal(&s, "terminal|rm -rf");
        let n = expired_proposal_note(&s, "terminal|rm -rf");
        assert!(n.contains("分钟前") && n.contains("始终允许"), "{n}");
        assert!(expired_proposal_note(&s, "terminal|别的规则").is_empty());
        // 同键刷新不产生重复条目；每会话最多 8 条，第 9 条挤掉最旧
        record_expired_proposal(&s, "terminal|rm -rf");
        for i in 0..9 {
            record_expired_proposal(&s, &format!("k{i}"));
        }
        // 现在保留最后 8 条：k1..k8
        assert!(expired_proposal_note(&s, "k0").is_empty(), "最旧的一条应被挤掉");
        assert!(!expired_proposal_note(&s, "k8").is_empty());
    }

    #[tokio::test]
    async fn ask_outcome_no_channel_and_denied() {
        // 通知通道已断 → NoChannel
        let (tx, rx) = mpsc::channel::<Prompt>(1);
        drop(rx);
        let ap = Approver {
            session: "qq:c2c:x".into(),
            pending: Arc::new(Mutex::new(HashMap::new())),
            notify: tx,
        };
        assert_eq!(ap.ask("确认?").await, AskOutcome::NoChannel);
        assert!(!AskOutcome::NoChannel.allowed());
        assert!(AskOutcome::NoChannel.reason_cn().contains("审批通道"));
        // 审批超时默认 300s（对齐 Hermes），env 解析容错
        assert_eq!(parse_timeout_secs(None), 300);
        assert_eq!(parse_timeout_secs(Some("600")), 600);
        assert_eq!(parse_timeout_secs(Some(" 45 ")), 45);
        assert_eq!(parse_timeout_secs(Some("0")), 300);
        assert_eq!(parse_timeout_secs(Some("-5")), 300);
        assert_eq!(parse_timeout_secs(Some("abc")), 300);
        assert!(AskOutcome::Timeout.reason_cn().contains("秒内未收到确认"));
        // 明确拒绝 → Denied
        let (tx, mut rx) = mpsc::channel::<Prompt>(4);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let ap = Approver { session: "qq:c2c:x".into(), pending: pending.clone(), notify: tx };
        let p2 = pending.clone();
        tokio::spawn(async move {
            let _ = rx.recv().await; // 消费审批卡通知
            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut m = p2.lock().await;
            if let Some(e) = m.remove("qq:c2c:x") {
                let _ = e.tx.send(Answer::Decision(Decision::Deny));
            }
        });
        assert_eq!(ap.ask("确认?").await, AskOutcome::Denied);
        assert!(AskOutcome::Denied.reason_cn().contains("拒绝"));
    }

    #[test]
    fn parses_verdicts() {
        assert_eq!(verdict("是"), Some(Decision::AllowOnce));
        assert_eq!(verdict(" Yes "), Some(Decision::AllowOnce));
        assert_eq!(verdict("始终"), Some(Decision::AllowAlways));
        assert_eq!(verdict("否"), Some(Decision::Deny));
        assert_eq!(verdict("今天天气怎么样"), None);
    }

    #[test]
    fn parses_button_data() {
        assert!(matches!(parse_button_data("approve:allow"), Some(Click::Decision(Decision::AllowOnce))));
        assert!(matches!(parse_button_data("approve:allow-always"), Some(Click::Decision(Decision::AllowAlways))));
        assert!(matches!(parse_button_data("approve:deny"), Some(Click::Decision(Decision::Deny))));
        assert!(matches!(parse_button_data("ask:3"), Some(Click::Choice(3))));
        assert!(parse_button_data("ask:x").is_none());
        assert!(parse_button_data("other").is_none());
    }

    #[test]
    fn parses_indices_and_multi_answer() {
        assert_eq!(parse_indices("1 3", 4), Some(vec![0, 2]));
        assert_eq!(parse_indices("2,4", 4), Some(vec![1, 3]));
        assert_eq!(parse_indices("1、1", 3), Some(vec![0])); // 去重
        assert_eq!(parse_indices("0", 3), None); // 0 非法
        assert_eq!(parse_indices("5", 3), None); // 超范围
        assert_eq!(parse_indices("1 3 备注", 4), None); // 含其它文字
        assert_eq!(parse_indices("", 3), None);
        assert_eq!(parse_indices("  2 ", 2), Some(vec![1]));

        let opts = vec!["甲".to_string(), "乙".to_string(), "丙".to_string()];
        assert_eq!(multi_answer_text("1 3", &opts), "甲、丙");
        assert_eq!(multi_answer_text("随便吧", &opts), "随便吧");
        assert!(multi_prompt_text("选哪些？", &opts).contains("1. 甲"));
        assert!(multi_prompt_text("选哪些？", &opts).contains("如：1 3"));
    }

    #[test]
    fn text_question_format_and_approval_answer() {
        // ❓ 审批文本：三选项编号 + 回复指引 + 超时
        let t = approval_prompt_text("工具 terminal 需要你确认后才会执行：\nrm -rf build");
        assert!(t.starts_with("❓ 工具 terminal"));
        assert!(t.contains(" 1. 允许一次"));
        assert!(t.contains(" 2. 始终允许"));
        assert!(t.contains(" 3. 拒绝"));
        assert!(t.contains("回复编号、选项文字，或你自己的答案"));
        assert!(t.contains("超时自动拒绝"));
        // 编号 / 文字 作答都认
        assert_eq!(approval_answer("1"), Some(Decision::AllowOnce));
        assert_eq!(approval_answer(" 2 "), Some(Decision::AllowAlways));
        assert_eq!(approval_answer("3"), Some(Decision::Deny));
        assert_eq!(approval_answer("允许"), Some(Decision::AllowOnce));
        assert_eq!(approval_answer("始终允许"), Some(Decision::AllowAlways));
        assert_eq!(approval_answer("拒绝"), Some(Decision::Deny));
        assert_eq!(approval_answer("1 2"), None); // 多编号不是合法审批答复
        assert_eq!(approval_answer("4"), None);
        assert_eq!(approval_answer("今天天气"), None);
        // ❓ 单选文本
        let opts = vec!["甲方案".to_string(), "乙方案".to_string()];
        let q = ask_prompt_text("选哪个？", &opts);
        assert!(q.starts_with("❓ 选哪个？"));
        assert!(q.contains(" 1. 甲方案") && q.contains(" 2. 乙方案"));
        assert!(q.contains("回复编号、选项文字，或你自己的答案。"));
        // 单选文字作答：编号 / 选项文字 → 下标；其它 → None（自由文本）
        assert_eq!(choice_index("2", &opts), Some(1));
        assert_eq!(choice_index("甲方案", &opts), Some(0));
        assert_eq!(choice_index(" 乙方案 ", &opts), Some(1));
        assert_eq!(choice_index("1 2", &opts), None);
        assert_eq!(choice_index("都行", &opts), None);
    }

    #[test]
    fn denial_breaker_tally_and_addendum() {
        let s = "denial:test-session";
        reset_denials(s);
        assert_eq!(denial_count(s), 0);
        assert_eq!(record_denial(s), 1);
        assert_eq!(record_denial(s), 2);
        assert_eq!(denial_count(s), 2);
        // 未到阈值 → 无熔断文案
        assert!(denial_addendum(2, 3).is_empty());
        // 到阈值 → 追加熔断提示
        let a = denial_addendum(3, 3);
        assert!(a.contains("熔断（denial breaker）"));
        assert!(a.contains("连续 3 次"));
        // 阈值 0 = 关闭
        assert!(denial_addendum(99, 0).is_empty());
        // 默认阈值 3，可配
        assert_eq!(breaker_threshold(None), 3);
        assert_eq!(breaker_threshold(Some(5)), 5);
        // 通过审批 → 清零
        reset_denials(s);
        assert_eq!(denial_count(s), 0);
        assert_eq!(record_denial(s), 1);
        reset_denials(s);
    }

    #[test]
    fn rule_key_normalizes_hit_line() {
        let a = rule_key("terminal", "rules.py: 命中危险规则：sudo 提权（命中行：echo hi | sudo tee /x）");
        let b = rule_key("terminal", "rules.py: 命中危险规则：sudo 提权（命中行：other cmd）");
        assert_eq!(a, b);
        assert!(a.starts_with("terminal|rules.py: 命中危险规则：sudo 提权"));
        let c = rule_key("terminal", "rules.py: 命中危险规则：递归删除（rm -rf）（命中行：rm -rf x）");
        assert_ne!(a, c);
        assert_eq!(
            rule_key("terminal", "strictInlineEval：内联代码（python -c）需要单独确认"),
            "terminal|strictInlineEval：内联代码（python -c）需要单独确认"
        );
        // 换工具 → 不同键
        assert_ne!(rule_key("ssh_exec", "x"), rule_key("terminal", "x"));
        // 超长原因截 120 字
        let long = "a".repeat(500);
        assert_eq!(rule_key("terminal", &long).chars().count(), "terminal|".chars().count() + 120);
    }

    // ── 0.5.16 线上卡死根因回归（sg-master 企微，2026-12-31）────────────────────
    // 旧实现：`if let Some(kind) = pending.lock().await.get(..) { … pending.lock().await.remove(..) }`
    // —— if let 条件里的临时 MutexGuard 活到块结束 → 块内重入同一个 tokio Mutex 自锁，
    // 整个通道分发任务永久卡死（审批超时分支也拿不到锁）。现在统一走 take_pending_text，
    // 用 1s timeout 包住：若回归成自锁，测试会超时失败而不是挂死。
    #[tokio::test]
    async fn take_pending_text_approval_no_deadlock() {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = oneshot::channel();
        pending
            .lock()
            .await
            .insert("s1".to_string(), PendingEntry { tx, kind: PendingKind::Approval });
        let out = tokio::time::timeout(
            Duration::from_secs(1),
            take_pending_text(&pending, "s1", "1", "企微"),
        )
        .await;
        let reply = out.expect("take_pending_text 卡住/自锁（1s 超时）");
        assert_eq!(reply.as_deref(), Some("已确认。"));
        assert!(pending.lock().await.get("s1").is_none(), "pend 未消费");
        match tokio::time::timeout(Duration::from_secs(1), rx).await {
            Ok(Ok(Answer::Decision(Decision::AllowOnce))) => {}
            other => panic!("审批等待方没收到 AllowOnce: {other:?}"),
        }
        // pending 已空 → 下一条普通消息返回 None（不会被当成回答消费）
        assert!(take_pending_text(&pending, "s1", "1", "").await.is_none());
    }

    #[tokio::test]
    async fn take_pending_text_choice_multi_and_fallthrough() {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        // 选择题：文字编号 → 选中
        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert(
            "s".to_string(),
            PendingEntry {
                tx,
                kind: PendingKind::Choice { options: vec!["甲".into(), "乙".into()] },
            },
        );
        let rep = tokio::time::timeout(
            Duration::from_secs(1),
            take_pending_text(&pending, "s", "2", "企微"),
        )
        .await
        .expect("choice 卡住");
        assert_eq!(rep.as_deref(), Some("✅ 已选择：乙"));
        assert!(matches!(rx.await.unwrap(), Answer::Choice(1)));
        assert!(pending.lock().await.is_empty());

        // 选择题：非编号文字 → 当自由文本作答
        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert(
            "s".to_string(),
            PendingEntry {
                tx,
                kind: PendingKind::Choice { options: vec!["甲".into(), "乙".into()] },
            },
        );
        let rep = take_pending_text(&pending, "s", "都不选", "企微").await;
        assert_eq!(rep.as_deref(), Some("✅ 已收到你的作答。"));
        assert!(matches!(rx.await.unwrap(), Answer::Text(t) if t == "都不选"));

        // 多选：编号列表 → 选项文字
        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert(
            "s".to_string(),
            PendingEntry {
                tx,
                kind: PendingKind::Multi { options: vec!["甲".into(), "乙".into()] },
            },
        );
        let rep = take_pending_text(&pending, "s", "1", "").await;
        assert_eq!(rep.as_deref(), Some("✅ 已收到你的作答。"));
        assert!(matches!(rx.await.unwrap(), Answer::Text(t) if t == "甲"));

        // 审批 pending 但用户回的不是答案 → None 且 pend 保留（走正常分发）
        let (tx, _rx) = oneshot::channel();
        pending
            .lock()
            .await
            .insert("s".to_string(), PendingEntry { tx, kind: PendingKind::Approval });
        assert!(take_pending_text(&pending, "s", "今天天气怎么样", "").await.is_none());
        assert!(pending.lock().await.get("s").is_some());
    }
}
