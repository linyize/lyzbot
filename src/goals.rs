//! `/goal` 持久目标（学 dsh goal + goal-round-driver）：
//! - 每会话一个目标，状态 active/paused/blocked/complete，存 store.goals 表（revision 简化=updated_at）
//! - 「armed」是进程内状态：/goal 设定或 /goal resume 才武装；进程重启后不自动续跑（防重启狂刷），需人工 resume
//! - 通道层 ticker（每 ~20s）检查 armed+active 且会话空闲 → 起一轮自动续跑，提示词由 round_prompt 生成
//! - 模型在回复末尾单独一行写 [GOAL_COMPLETE] / [GOAL_BLOCKED] <原因> 标记目标结束，标记行从用户可见文本剥离
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// 自动续跑默认轮数上限（config `goal_max_rounds` 可覆盖）
pub const DEFAULT_MAX_ROUNDS: usize = 24;
/// 目标文本长度上限
pub const GOAL_TEXT_MAX: usize = 500;

fn armed() -> &'static Mutex<HashSet<String>> {
    static A: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 武装（允许自动续跑）
pub fn arm(session: &str) {
    armed().lock().unwrap().insert(session.to_string());
}

/// 解除武装（暂停/完成/清除/重启后天然为空）
pub fn disarm(session: &str) {
    armed().lock().unwrap().remove(session);
}

pub fn is_armed(session: &str) -> bool {
    armed().lock().unwrap().contains(session)
}

/// 当前进程里已武装的会话（ticker 遍历用）
pub fn armed_sessions() -> Vec<String> {
    let mut v: Vec<String> = armed().lock().unwrap().iter().cloned().collect();
    v.sort();
    v
}

/// 自动续跑每一轮的 user 提示
pub fn round_prompt(text: &str, round: i64, cap: usize) -> String {
    format!(
        "（系统自动续跑 — 这不是用户新消息，用户在等你把目标做完。目标第 {round}/{cap} 轮）\n{text}\n\n请继续用工具推进这个目标；本轮结束时给用户一条简短进展（做了什么、当前状态）。\n目标彻底达成时：在最终答复末尾单独一行写 [GOAL_COMPLETE]。\n确实无法继续时：在最终答复末尾单独一行写 [GOAL_BLOCKED] <原因>。\n不要虚报完成，先有依据再宣布完成。"
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum GoalEnd {
    Complete,
    Blocked(String),
}

/// 剥离目标结束标记行：[GOAL_COMPLETE] / [GOAL_BLOCKED] <原因>（整行删除）。
/// 返回 (给用户看的正文, 是否有结束标记)。
pub fn strip_end_markers(text: &str) -> (String, Option<GoalEnd>) {
    let mut end: Option<GoalEnd> = None;
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t == "[GOAL_COMPLETE]" {
            end = Some(GoalEnd::Complete);
            continue;
        }
        if let Some(rest) = t.strip_prefix("[GOAL_BLOCKED]") {
            end = Some(GoalEnd::Blocked(rest.trim().to_string()));
            continue;
        }
        kept.push(line);
    }
    let body = kept.join("\n").trim().to_string();
    (body, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_strip_and_parse() {
        let (b, e) = strip_end_markers("都做完了\n[GOAL_COMPLETE]\n");
        assert_eq!(b, "都做完了");
        assert_eq!(e, Some(GoalEnd::Complete));
        let (b, e) = strip_end_markers("卡住了\n[GOAL_BLOCKED] 缺 access key");
        assert_eq!(b, "卡住了");
        assert_eq!(e, Some(GoalEnd::Blocked("缺 access key".to_string())));
        let (b, e) = strip_end_markers("普通回复");
        assert_eq!(b, "普通回复");
        assert_eq!(e, None);
        // 行中出现不算（要求整行）
        let (b, e) = strip_end_markers("别写 [GOAL_COMPLETE] 这种标记");
        assert_eq!(e, None);
        assert!(b.contains("[GOAL_COMPLETE]"));
    }

    #[test]
    fn arm_disarm_and_prompt() {
        let s = "test:goal:arm";
        assert!(!is_armed(s));
        arm(s);
        assert!(is_armed(s));
        assert!(armed_sessions().contains(&s.to_string()));
        disarm(s);
        assert!(!is_armed(s));
        let p = round_prompt("把文件处理完", 2, 24);
        assert!(p.contains("第 2/24 轮") && p.contains("[GOAL_COMPLETE]") && p.contains("[GOAL_BLOCKED]"));
    }
}
