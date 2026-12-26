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

/// 多选题的文本提示（通道层发送）：编号列表 + 回复指引
pub fn multi_prompt_text(question: &str, options: &[String]) -> String {
    let mut s = format!("【提问】{question}\n（多选，可回复多个编号，如：1 3）\n");
    for (i, o) in options.iter().enumerate() {
        s.push_str(&format!("{}. {o}\n", i + 1));
    }
    s.push_str("直接回复编号即可；也可以直接打文字作答。");
    s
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
        "是" | "确认" | "确认执行" | "同意" | "好" | "好的" | "y" | "yes" | "ok" | "okay" => {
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
}
