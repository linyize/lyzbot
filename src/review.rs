//! 回合后台复盘（学 Hermes `background_review`）：
//! 1) `review_snapshot` —— 重放快照：带工具名/参数/结果细节的对话快照（extractMemories 与本模块的技能复盘共用；
//!    替代早先只拼纯文本转写的 `memory_transcript_excerpt`，能看到工具细节才知道技能该补什么坑）；
//! 2) `spawn_skill_review` —— 技能复盘：按工具迭代节流（默认每 10 次工具迭代一次，状态落 `<data_dir>/skill_review.json`），
//!    回合结束后 fork 一个独立小循环（同一模型、只开放 skill_manage 工具），由模型自行决定创建/更新技能；
//!    写坏也由 `skill_manage_exec` 的校验兜底（锁定技能拒绝改动、update 需唯一命中）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::{self, Config};
use crate::model::{self, Message};

fn state_path() -> PathBuf {
    config::data_dir().join("skill_review.json")
}

/// 节流核心（纯函数、路径可注入，便于单测）：累计迭代数；达到 interval 清零并返回 true。
pub fn due_at(path: &Path, interval: u64, iters_this_turn: u64) -> bool {
    let interval = interval.max(1);
    let mut cur: u64 = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["iters"].as_u64())
        .unwrap_or(0);
    cur = cur.saturating_add(iters_this_turn.max(1));
    if cur < interval {
        let _ = std::fs::write(path, serde_json::json!({"iters": cur}).to_string());
        return false;
    }
    let _ = std::fs::write(
        path,
        serde_json::json!({"iters": 0, "last": crate::skills::now_unix()}).to_string(),
    );
    true
}

/// 本轮结束后该不该做技能复盘（配置 skill_review 默认开；skill_review_iters 默认 10）
pub fn skill_review_due(cfg: &Config, iters_this_turn: u64) -> bool {
    if !cfg.skill_review.unwrap_or(true) {
        return false;
    }
    let interval = cfg.skill_review_iters.unwrap_or(10);
    if interval == 0 {
        return false;
    }
    due_at(&state_path(), interval, iters_this_turn)
}

/// 对话快照（重放用）：最近 `tail` 条，含 assistant 的工具调用（名 + 参数截 300 字）与工具结果（截 600 字）；
/// 总长封顶 14000 字。
pub fn review_snapshot(msgs: &[Message], tail: usize) -> String {
    let start = msgs.len().saturating_sub(tail);
    let mut out = String::new();
    for m in &msgs[start..] {
        if m.role == "system" {
            continue;
        }
        if m.role == "assistant" {
            if let Some(tc) = &m.tool_calls {
                if let Some(arr) = tc.as_array() {
                    for c in arr {
                        let name = c["function"]["name"].as_str().unwrap_or("?");
                        let args = c["function"]["arguments"].as_str().unwrap_or("");
                        out.push_str(&format!(
                            "[助手调用 {name}] {}\n",
                            args.chars().take(300).collect::<String>()
                        ));
                    }
                }
            }
        }
        let body = match &m.content {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => continue,
        };
        if body.trim().is_empty() {
            continue;
        }
        match m.role.as_str() {
            "assistant" => out.push_str(&format!("[助手] {}\n", body.chars().take(800).collect::<String>())),
            "tool" => out.push_str(&format!("[工具结果] {}\n", body.chars().take(600).collect::<String>())),
            _ => out.push_str(&format!("[用户] {}\n", body.chars().take(800).collect::<String>())),
        }
        if out.chars().count() > 14_000 {
            break;
        }
    }
    out
}

/// 技能复盘（后台，不阻塞回复）：模型只能调 skill_manage，最多 4 次模型调用。
pub fn spawn_skill_review(cfg: Config, session: String, snapshot: String) {
    tokio::spawn(async move {
        let dir = cfg.skills_dir();
        let mut catalog = String::new();
        for s in crate::skills::index_for_model(&dir).into_iter().take(60) {
            catalog.push_str(&format!(
                "- {}: {}\n",
                s.name,
                crate::skills::truncate_desc(&s.description, 60)
            ));
        }
        let sys = Message::system(
            "你是技能复盘器（后台复盘，学 Hermes background review）。刚刚结束了一轮真实工作对话，快照给你。\
判断：这轮里有没有值得沉淀进技能库的打法/命令/踩过的坑？\
规则：1) 优先更新已有技能（用 op=update + old_string/new_string 打补丁，old_string 必须是原文里唯一命中的片段）；\
2) 只有确实没有相关技能时才 op=create 建新技能（frontmatter 要有 name/description，正文写清关键命令和坑）；\
3) 禁止 op=delete；最多改 2 个技能；一次性的任务内容不要写成技能；\
4) 没有值得沉淀的就不要调任何工具，只回复 NONE。",
        );
        let usr = Message::text(
            "user",
            &format!(
                "对话快照：\n{snapshot}\n现有技能目录（改已有技能时用这些名字）：\n{catalog}\n请判断并按规则处理。"
            ),
        );
        let tools = vec![crate::agents::builtin_skill_manage_schema()];
        let mut msgs = vec![sys, usr];
        let mut calls = 0u32;
        for _ in 0..4 {
            let r = match model::chat_stream(&cfg.model, &msgs, tools.clone()).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(%session, "skill review 调用失败: {e}");
                    return;
                }
            };
            if r.tool_calls.is_empty() {
                break;
            }
            msgs.push(Message::assistant_raw(&r.message));
            for tc in &r.tool_calls {
                let out = if tc.name == "skill_manage" {
                    calls += 1;
                    let args: Value = serde_json::from_str(&tc.arguments).unwrap_or_default();
                    let out = crate::agents::skill_manage_exec(&dir, &args);
                    tracing::info!(
                        %session,
                        op = args["op"].as_str().unwrap_or(""),
                        name = args["name"].as_str().unwrap_or(""),
                        "skill review 操作: {out}"
                    );
                    out
                } else {
                    "ERROR: 只允许 skill_manage 工具".to_string()
                };
                msgs.push(Message::tool_result(&tc.id, out));
            }
        }
        if calls > 0 {
            tracing::info!(%session, calls, "skill review 完成");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshot_carries_tool_details() {
        let raw = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "c1",
                "type": "function",
                "function": {"name": "terminal", "arguments": "{\"command\": \"ls -la /home/lyz/sra\"}"}
            }]
        });
        let msgs = vec![
            Message::text("user", "看看 sra 目录"),
            Message::assistant_raw(&raw),
            Message::tool_result("c1", "drwxr-xr-x projects\n".repeat(50)),
            Message::text("assistant", "看过了，sra 下有 projects。"),
        ];
        let s = review_snapshot(&msgs, 10);
        assert!(s.contains("[用户] 看看 sra 目录"), "{s}");
        assert!(s.contains("[助手调用 terminal]"), "{s}");
        assert!(s.contains("ls -la /home/lyz/sra"), "工具参数要进快照: {s}");
        assert!(s.contains("[工具结果] drwxr-xr-x projects"), "{s}");
        assert!(s.contains("[助手] 看过了"), "{s}");
        // 长工具结果截断（600 字）
        assert!(!s.contains(&"drwxr-xr-x projects\n".repeat(40)), "工具结果应截断");
    }

    #[test]
    fn cadence_fires_every_interval() {
        let dir = std::env::temp_dir().join(format!("lyzbot_review_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("skill_review.json");
        // 每次 3 个工具迭代，间隔 10 → 第 4 次累计 12 触发并清零
        assert!(!due_at(&p, 10, 3)); // 3
        assert!(!due_at(&p, 10, 3)); // 6
        assert!(!due_at(&p, 10, 3)); // 9
        assert!(due_at(&p, 10, 3)); // 12 → fire
        assert!(!due_at(&p, 10, 3)); // 清零后重新计
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["iters"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_skill_refuses_agent_writes() {
        let dir = std::env::temp_dir().join(format!("lyzbot_lock_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::skills::save(&dir, "locked-one", "---\nname: locked-one\ndescription: x\n---\n正文\n", None).unwrap();
        crate::skills::save(&dir, "open-one", "---\nname: open-one\ndescription: y\n---\n正文\n", None).unwrap();
        crate::skills::set_locked(&dir, "locked-one", true);
        assert!(crate::skills::is_locked(&dir, "locked-one"));
        // 锁定技能：update / delete 被拒
        let out = crate::agents::skill_manage_exec(
            &dir,
            &json!({"op": "update", "name": "locked-one", "old_string": "正文", "new_string": "改"}),
        );
        assert!(out.starts_with("ERROR:") && out.contains("已锁定"), "{out}");
        let out = crate::agents::skill_manage_exec(&dir, &json!({"op": "delete", "name": "locked-one"}));
        assert!(out.contains("已锁定"), "{out}");
        // 未锁定技能照常改
        let out = crate::agents::skill_manage_exec(
            &dir,
            &json!({"op": "update", "name": "open-one", "old_string": "正文", "new_string": "改"}),
        );
        assert!(out.starts_with("已更新"), "{out}");
        // 解锁后可改
        crate::skills::set_locked(&dir, "locked-one", false);
        let out = crate::agents::skill_manage_exec(
            &dir,
            &json!({"op": "update", "name": "locked-one", "old_string": "正文", "new_string": "改"}),
        );
        assert!(out.starts_with("已更新"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_skill_exempt_from_curator_transitions() {
        let dir = std::env::temp_dir().join(format!("lyzbot_lock_cur_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::skills::save(&dir, "oldie", "---\nname: oldie\ndescription: x\n---\n正文\n", None).unwrap();
        crate::skills::set_locked(&dir, "oldie", true);
        // created_by=agent 且 100 天没动：正常会被自动归档；locked 豁免
        let mut m = serde_json::Map::new();
        m.insert(
            "oldie".to_string(),
            json!({"created_by": "agent", "state": "active", "locked": true, "created_at": 1000u64, "last_used_at": 1000u64}),
        );
        std::fs::write(dir.join(".usage.json"), Value::Object(m).to_string()).unwrap();
        let pol = crate::skills::CuratorPolicy::default();
        let rep = crate::skills::curator_run(&dir, &pol, 1000 + 100 * 86_400, true, "test").unwrap();
        assert!(rep.archived.is_empty(), "locked 技能不应被归档: {:?}", rep.archived);
        assert!(rep.kept_pinned.contains(&"oldie".to_string()));
        assert!(crate::skills::locate(&dir, "oldie").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
