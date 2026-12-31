//! 会话级执行调度：
//! - 同一 session 的任务串行执行（per-session async Mutex），避免连发消息把历史写乱
//! - 记录每个 session 在跑/排队的任务 AbortHandle，支持「停止」指令中断
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::AbortHandle;

pub struct SessionExec {
    /// session → [(task_id, abort_handle)]
    running: Mutex<HashMap<String, Vec<(u64, AbortHandle)>>>,
    /// session → 串行锁
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    next: AtomicU64,
}

impl SessionExec {
    pub fn new() -> Arc<Self> {
        Arc::new(SessionExec {
            running: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        })
    }

    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }

    /// 该 session 的串行锁（同一 session 同一把）
    pub fn lock_for(&self, session: &str) -> Arc<AsyncMutex<()>> {
        let mut m = self.locks.lock().unwrap();
        m.entry(session.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn register(&self, session: &str, id: u64, handle: AbortHandle) {
        let mut m = self.running.lock().unwrap();
        m.entry(session.to_string()).or_default().push((id, handle));
    }

    pub fn unregister(&self, session: &str, id: u64) {
        let mut m = self.running.lock().unwrap();
        if let Some(v) = m.get_mut(session) {
            v.retain(|(tid, _)| *tid != id);
            if v.is_empty() {
                m.remove(session);
            }
        }
    }

    /// 中断该 session 所有在跑/排队的任务，返回中断数量
    pub fn abort_all(&self, session: &str) -> usize {
        let mut m = self.running.lock().unwrap();
        match m.remove(session) {
            Some(v) => {
                let n = v.len();
                for (_, h) in v {
                    h.abort();
                }
                n
            }
            None => 0,
        }
    }

    /// 该 session 在跑/排队的任务数（/agents 用）
    pub fn count(&self, session: &str) -> usize {
        self.running
            .lock()
            .unwrap()
            .get(session)
            .map(|v| v.len())
            .unwrap_or(0)
    }
}

/// 任务退出（含被 abort）时自动从注册表移除
pub struct UnregisterGuard {
    pub exec: Arc<SessionExec>,
    pub session: String,
    pub id: u64,
}

impl Drop for UnregisterGuard {
    fn drop(&mut self) {
        self.exec.unregister(&self.session, self.id);
    }
}

/// 用户发来的「停止」指令
pub fn is_stop_command(content: &str) -> bool {
    matches!(
        content.trim(),
        "/stop" | "/cancel" | "停" | "停止" | "停下" | "中断" | "取消"
    )
}

/// /btw 帮助/用法文案
pub const BTW_HELP: &str =
    "💬 /btw <问题> — 旁路提问：一次性直接回答，不写入对话历史、不打断正在执行的任务、不可用工具（只依据当前上下文；学 Claude Code sideQuestion）";

/// 解析旁路提问命令：`/btw <问题>`（大小写不敏感；允许 `:`/`：`/空白 分隔）。
/// 返回 Some(问题文本)（可能为空串 = 只发了 /btw，应回帮助）；不是 /btw 返回 None。
pub fn parse_btw(content: &str) -> Option<String> {
    let t = content.trim();
    let low = t.to_ascii_lowercase();
    if !low.starts_with("/btw") {
        return None;
    }
    let rest = &t[4..];
    let is_sep = |c: char| c.is_whitespace() || c == ':' || c == '：' || c == '，' || c == ',';
    let ok = rest.is_empty() || rest.starts_with(is_sep);
    if !ok {
        return None;
    }
    Some(rest.trim_start_matches(is_sep).trim().to_string())
}

/// 内置会话命令：返回 Some(回复文本) 表示已处理、不走模型。
/// /retry /compress /agents 在 main 通道循环里单独处理（需要异步/执行态）。
pub fn session_command(
    content: &str,
    store: &crate::store::Store,
    cfg: &crate::config::Config,
    session: &str,
) -> Option<String> {
    let t = content.trim();
    // 容忍尾随反斜杠/标点（用户常手滑带出 "/skills\" 之类）——只对 / 开头的命令生效
    let t = {
        let stripped = t.trim_end_matches(['\\', '。', '；', ';', '，', ',']);
        if stripped.starts_with('/') { stripped.trim() } else { t }
    };
    let lower = t.to_ascii_lowercase();
    let cap = cfg.goal_max_rounds.unwrap_or(crate::goals::DEFAULT_MAX_ROUNDS);
    // /rollback list | /rollback <ts>：多轮快照（列表 / 回滚到指定时间戳）
    if lower.starts_with("/rollback ") || lower.starts_with("/恢复文件 ") {
        let arg = t.split_once(' ').map(|(_, a)| a.trim()).unwrap_or("");
        if arg == "list" || arg == "列表" {
            return Some(format!(
                "📦 文件快照（新 → 旧）:\n{}\n\n🌳 整树检查点（新 → 旧）:\n{}",
                crate::snapshot::list_text(),
                crate::checkpoint::list_text()
            ));
        }
        if !arg.is_empty() {
            // 先找 pre-image 快照；找不到再看整树检查点
            if crate::checkpoint::exists(arg) {
                return Some(match crate::checkpoint::restore_ts(arg) {
                    Ok(msg) => format!("✅ 已回滚到整树检查点 {arg}:\n{msg}"),
                    Err(e) => format!("回滚检查点 {arg} 失败: {e}"),
                });
            }
            return Some(match crate::snapshot::restore_ts(arg) {
                Ok(msg) => format!("✅ 已回滚到快照 {arg}:\n{msg}"),
                Err(e) => format!("回滚 {arg} 失败: {e}"),
            });
        }
    }
    match lower.as_str() {
        "/new" | "/reset" | "/clear" | "新对话" | "清空对话" | "重新开始" => {
            Some(match store.clear_session(session) {
                Ok(n) => format!("✅ 已开启新对话（清空了本会话 {n} 条历史）"),
                Err(e) => format!("清空会话失败: {e}"),
            })
        }
        "/undo" => Some(match store.pop_last_exchange(session) {
            Ok(Some(prev)) => {
                let s: String = prev.chars().take(60).collect();
                format!("↩️ 已撤销上一轮对话（用户: {s}）")
            }
            Ok(None) => "没有可撤销的对话".to_string(),
            Err(e) => format!("撤销失败: {e}"),
        }),
        "/rollback" | "/恢复文件" => Some(match crate::snapshot::restore_latest() {
            Ok(Some(msg)) => format!("✅ 已回滚最近一次写文件快照:\n{msg}"),
            Ok(None) => "没有可回滚的写文件快照（写文件工具写入前会自动快照）；整树检查点见 /rollback list".to_string(),
            Err(e) => format!("回滚失败: {e}"),
        }),
        "/usage" => Some(match store.usage_for_session(session) {
            Ok((p, c)) => format!("本会话 token 用量: prompt={p} completion={c} 合计={}", p + c),
            Err(e) => format!("查询失败: {e}"),
        }),
        "/ctxreset" | "/预算重置" => {
            let p = crate::ctxplan::default_path();
            let a = crate::ctxplan::load(&p);
            if crate::ctxplan::reset(&p) {
                Some(format!(
                    "✅ 已重置上下文预算自适应（原 auto ×{:.2}，{}）；现在回到默认推导。",
                    a.mult,
                    if a.reason.is_empty() { "无原因记录" } else { &a.reason }
                ))
            } else {
                Some("上下文预算自适应已处于默认状态（无 ctx_auto.json）。".to_string())
            }
        }
        "/status" => {
            let model = crate::model::effective_model(&cfg.model);
            let n = store.count_messages(session).unwrap_or(0);
            let sum = store
                .summary(session)
                .ok()
                .flatten()
                .map(|s| s.chars().count())
                .unwrap_or(0);
            let has_sum = if sum > 0 {
                format!("有（{sum} 字）")
            } else {
                "无".to_string()
            };
            Some(format!(
                "会话: {session}\n模型: {model}\n消息数: {n}\n历史摘要: {has_sum}"
            ))
        }
        "/skills" => {
            let items: Vec<String> = crate::skills::index(&cfg.skills_dir())
                .into_iter()
                .map(|s| {
                    let mut t = s.name.clone();
                    if !s.model_invocable {
                        t.push_str("（仅人工·/名直呼）");
                    }
                    if !s.user_invocable {
                        t.push_str("（仅模型）");
                    }
                    t
                })
                .collect();
            Some(if items.is_empty() {
                "（还没有技能；可用 skill_manage 创建）".to_string()
            } else {
                format!(
                    "可用技能 {} 个: {}\n（可直接发 /<技能名> [请求] 直呼某个技能）",
                    items.len(),
                    items.join(", ")
                )
            })
        }
        "/tools" => {
            let mut names: Vec<String> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(cfg.tools_dir()) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.extension().and_then(|s| s.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(t) = std::fs::read_to_string(&p) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                            if let Some(n) = v["name"].as_str() {
                                let mut name = n.to_string();
                                if v["deferred"].as_bool().unwrap_or(false) {
                                    name.push_str("*");
                                }
                                names.push(name);
                            }
                        }
                    }
                }
            }
            names.sort();
            Some(format!(
                "JSON 工具 {} 个（* = deferred）: {}\n内置: send_media/send_voice/search_history/ask_user/remember/forget_memory/skill_view/skill_manage/cron_manage/delegate_task/tool_search/tool_describe/tool_call",
                names.len(),
                names.join(", ")
            ))
        }
        "/plan" | "/规划" => {
            let on = !store.get_flag(session, "plan_mode").unwrap_or(false);
            Some(match store.set_flag(session, "plan_mode", on) {
                Ok(_) if on => "📝 已进入规划模式：只做只读调研并给执行计划，不执行改动（/plan off 退出）".to_string(),
                Ok(_) => "📝 已退出规划模式，恢复正常执行".to_string(),
                Err(e) => format!("切换规划模式失败: {e}"),
            })
        }
        "/plan on" => Some(match store.set_flag(session, "plan_mode", true) {
            Ok(_) => "📝 已进入规划模式：只做只读调研并给执行计划，不执行改动（/plan off 退出）".to_string(),
            Err(e) => format!("开启规划模式失败: {e}"),
        }),
        "/plan off" => Some(match store.set_flag(session, "plan_mode", false) {
            Ok(_) => "📝 已退出规划模式，恢复正常执行".to_string(),
            Err(e) => format!("退出规划模式失败: {e}"),
        }),
        "/goal" => Some(goal_command("", store, session, cap)),
        _ if lower.starts_with("/goal ") || lower.starts_with("/goal\t") => {
            Some(goal_command(&t[5..], store, session, cap))
        }
        "/btw" => Some(BTW_HELP.to_string()),
        "/memory" => Some(memory_help_text()),
        _ if lower.starts_with("/memory ") || lower.starts_with("/memory\t") => {
            Some(memory_command(&t[8..], store, cfg))
        }
        _ if lower.starts_with("/skills ") || lower.starts_with("/skills\t") => {
            Some(skills_command(&t[8..], cfg))
        }
        "/help" | "帮助" | "/帮助" => Some(help_text()),
        _ => None,
    }
}

fn goal_status_text(store: &crate::store::Store, session: &str, cap: usize) -> String {
    match store.goal_get(session) {
        Ok(Some((text, state, rounds, _))) => {
            let st_cn = match state.as_str() {
                "active" => "进行中",
                "paused" => "已暂停",
                "blocked" => "已阻塞",
                "complete" => "已完成",
                s => s,
            };
            let armed = if crate::goals::is_armed(session) {
                "已武装（会自动续跑）"
            } else {
                "未武装（进程重启后需 /goal resume 才继续）"
            };
            format!(
                "🎯 目标[{st_cn}]（第 {rounds}/{cap} 轮，{armed}）：{text}\n命令：/goal pause｜/goal resume｜/goal done｜/goal clear｜/goal <新目标文本>"
            )
        }
        Ok(None) => "没有进行中的目标。用法：/goal <目标文本>（设定并自动续跑，最多 {N} 轮）｜/goal pause｜/goal resume｜/goal done｜/goal clear"
            .replace("{N}", &cap.to_string()),
        Err(e) => format!("goal 查询失败: {e}"),
    }
}

/// /goal 子命令：rest = "/goal " 之后的内容（保留原始大小写）
fn goal_command(rest: &str, store: &crate::store::Store, session: &str, cap: usize) -> String {
    let t = rest.trim();
    let low = t.to_ascii_lowercase();
    match low.as_str() {
        "" => goal_status_text(store, session, cap),
        "pause" => match store.goal_get(session) {
            Ok(Some(_)) => {
                let _ = store.goal_set_state(session, "paused");
                crate::goals::disarm(session);
                "⏸ 目标已暂停（/goal resume 恢复）".to_string()
            }
            Ok(None) => "没有可暂停的目标".to_string(),
            Err(e) => format!("goal 查询失败: {e}"),
        },
        "resume" => match store.goal_get(session) {
            Ok(Some((text, state, _, _))) => {
                if state == "complete" {
                    "目标已完成；要新目标请发 /goal <新文本>".to_string()
                } else {
                    // 重新武装并清零轮数（阻塞/上限后 resume 视为新预算，学 dsh 的 raise-cap 提醒）
                    match store.goal_set(session, &text) {
                        Ok(_) => {
                            crate::goals::arm(session);
                            format!("▶️ 目标已恢复并武装（轮数清零，最多 {cap} 轮自动续跑）")
                        }
                        Err(e) => format!("恢复失败: {e}"),
                    }
                }
            }
            Ok(None) => "没有可恢复的目标（先 /goal <目标文本> 设定）".to_string(),
            Err(e) => format!("goal 查询失败: {e}"),
        },
        "done" | "complete" => match store.goal_get(session) {
            Ok(Some(_)) => {
                let _ = store.goal_set_state(session, "complete");
                crate::goals::disarm(session);
                "✅ 目标已标记完成，停止自动续跑".to_string()
            }
            Ok(None) => "没有目标".to_string(),
            Err(e) => format!("goal 查询失败: {e}"),
        },
        "clear" => match store.goal_clear(session) {
            Ok(n) if n > 0 => {
                crate::goals::disarm(session);
                "🗑 目标已清除".to_string()
            }
            Ok(_) => "没有目标".to_string(),
            Err(e) => format!("清除失败: {e}"),
        },
        _ if low == "block" || low.starts_with("block ") => {
            match store.goal_get(session) {
                Ok(Some(_)) => {
                    let _ = store.goal_set_state(session, "blocked");
                    crate::goals::disarm(session);
                    format!("⛔ 目标已标记阻塞{}", if t.len() > 5 { format!("：{}", t[5..].trim()) } else { String::new() })
                }
                Ok(None) => "没有目标".to_string(),
                Err(e) => format!("goal 查询失败: {e}"),
            }
        }
        _ => {
            // 设定/覆盖目标（原始大小写文本）
            if t.chars().count() > crate::goals::GOAL_TEXT_MAX {
                format!("目标太长（上限 {} 字）", crate::goals::GOAL_TEXT_MAX)
            } else {
                match store.goal_set(session, t) {
                    Ok(_) => {
                        crate::goals::arm(session);
                        format!(
                            "🎯 已设定目标并武装（最多 {cap} 轮自动续跑）：{t}\n每轮把进展发给你；达成时模型写 [GOAL_COMPLETE] 自动停；/goal pause 随时暂停。"
                        )
                    }
                    Err(e) => format!("设定失败: {e}"),
                }
            }
        }
    }
}

fn memory_help_text() -> String {
    [
        "用法：",
        "/memory pending — 列出待审批的记忆写入",
        "/memory approve <id|all> — 应用某条/全部待审批写入",
        "/memory reject <id|all> — 丢弃某条/全部",
        "/memory approval [on|off] — 开/关记忆写入审批（remember/patch_memory/forget_memory 及后台抽记忆/整理先暂存，即时生效）",
    ]
    .join("\n")
}

fn split_cmd(rest: &str) -> (String, &str) {
    let t = rest.trim();
    match t.split_once(char::is_whitespace) {
        Some((c, r)) => (c.to_ascii_lowercase(), r.trim()),
        None => (t.to_ascii_lowercase(), ""),
    }
}

fn gate_toggle_text(kind: &str, arg: &str, cfg: &crate::config::Config) -> String {
    let base = crate::config::data_dir();
    let now = crate::gate::enabled_in(&base, cfg, kind);
    let label = if kind == "memory" { "记忆" } else { "技能" };
    match arg.trim().to_ascii_lowercase().as_str() {
        "on" | "开" => match crate::gate::set_gate(kind, true) {
            Ok(_) => format!("🔒 已开启{label}写入审批：{label}写操作会先暂存，批准后才落盘（即时生效，写入 approval_gates.json）"),
            Err(e) => format!("设置失败: {e}"),
        },
        "off" | "关" => match crate::gate::set_gate(kind, false) {
            Ok(_) => format!("🔓 已关闭{label}写入审批：{label}写操作直接生效"),
            Err(e) => format!("设置失败: {e}"),
        },
        "" => format!(
            "{label}写入审批：{}（用法：/{} approval on|off）",
            if now { "开" } else { "关" },
            if kind == "memory" { "memory" } else { "skills" }
        ),
        other => format!("用法：/{} approval [on|off]（不认 {other}）", if kind == "memory" { "memory" } else { "skills" }),
    }
}

fn memory_command(rest: &str, store: &crate::store::Store, cfg: &crate::config::Config) -> String {
    let (cmd, arg) = split_cmd(rest);
    let base = crate::config::data_dir();
    match cmd.as_str() {
        "pending" | "待审" => crate::gate::pending_list_text_in(&base, cfg, "memory"),
        "approve" | "批准" => crate::gate::approve_memory_in(&base, store, cfg, arg),
        "reject" | "丢弃" | "拒绝" => crate::gate::reject_memory_in(&base, arg),
        "approval" => gate_toggle_text("memory", arg, cfg),
        _ => memory_help_text(),
    }
}

fn skills_command(rest: &str, cfg: &crate::config::Config) -> String {
    let (cmd, arg) = split_cmd(rest);
    let base = crate::config::data_dir();
    match cmd.as_str() {
        "pending" | "待审" => crate::gate::pending_list_text_in(&base, cfg, "skills"),
        "diff" => crate::gate::skills_diff_in(&base, arg),
        "approve" | "批准" => crate::gate::approve_skills_in(&base, cfg, arg),
        "reject" | "丢弃" | "拒绝" => crate::gate::reject_skills_in(&base, arg),
        "approval" => gate_toggle_text("skills", arg, cfg),
        _ => "用法：/skills（列表）｜/skills pending｜/skills diff <id>｜/skills approve <id|all>｜/skills reject <id|all>｜/skills approval on|off".to_string(),
    }
}

fn help_text() -> String {
    [
        "可用指令：",
        "/new — 清空本会话上下文，开新对话（也认 /reset 新对话）",
        "/undo — 撤销上一轮对话",
        "/rollback — 把文件回滚到最近一次快照（写文件工具 & terminal 的 rm/mv/sed -i/重定向/脚本内删除 执行前自动快照）；/rollback list 列快照；/rollback <ts> 回滚到指定快照",
        "/retry — 重发上一条消息",
        "/stop — 中断正在执行的任务（也认 停/停止）",
        "/restart — 重启 lyzbot 服务（也认 /重启）",
        "/update — 检查并升级 lyzbot 到最新版本（/update check 只查不装；也认 /升级 /更新检查）",
        "/compress — 立即压缩历史为摘要",
        "/ctxreset — 重置上下文预算自适应（回到按模型窗口推导的默认预算）",
        "/model [供应商名|模型名|reset] — 查看/切换模型或供应商（无参数列出可用供应商）",
        "/usage — 本会话 token 用量",
        "/status — 会话状态（模型/消息数/摘要）",
        "/plan [on|off] — 规划模式：只读调研并给执行计划，不执行改动",
        "/btw <问题> — 旁路提问：一次性回答，不进历史、不打断在跑任务、无工具",
        "/goal <目标> — 持久目标：设定后自动续跑（最多 N 轮）；pause/resume/done/clear 管理",
        "/memory [pending|approve <id|all>|reject <id|all>|approval on|off] — 记忆写入审批（暂存/应用/丢弃/开关）",
        "/skills pending|diff <id>|approve <id|all>|reject <id|all>|approval on|off — 技能写入审批",
        "/<技能名> [请求] — 直接调用某个技能（/skills 看名单）",
        "/agents — 本会话执行中的任务数",
        "/skills — 已装技能列表",
        "/tools — 工具列表",
        "/help — 显示本帮助",
        "其他消息直接对话即可；发语音会自动转文字；图片/文件可直接发。",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_command_lifecycle() {
        let dir = std::env::temp_dir().join(format!("lyzbot_goalcmd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::store::Store::open(&dir.join("t.db")).unwrap();
        let cfg: crate::config::Config = serde_json::from_value(serde_json::json!({
            "model": {"api_base": "http://x", "api_key": "k", "model": "m"},
            "goal_max_rounds": 5
        }))
        .unwrap();
        let s = "test:goal:cmd";
        // 初始状态
        let r = session_command("/goal", &st, &cfg, s).unwrap();
        assert!(r.contains("没有进行中的目标"), "{r}");
        // 设定目标 → active + armed + rounds 0
        let r = session_command("/goal 把 A 和 B 处理完", &st, &cfg, s).unwrap();
        assert!(r.contains("已设定目标并武装") && r.contains("最多 5 轮"), "{r}");
        assert!(crate::goals::is_armed(s));
        let (text, state, rounds, _) = st.goal_get(s).unwrap().unwrap();
        assert_eq!(text, "把 A 和 B 处理完");
        assert_eq!(state, "active");
        assert_eq!(rounds, 0);
        // 参数大小写保留
        assert!(st.goal_get(s).unwrap().unwrap().0.contains("A 和 B"));
        // bump 轮数 + /goal 状态
        st.goal_bump_round(s).unwrap();
        let r = session_command("/goal", &st, &cfg, s).unwrap();
        assert!(r.contains("进行中") && r.contains("1/5") && r.contains("已武装"), "{r}");
        // pause → 解除武装
        let r = session_command("/goal pause", &st, &cfg, s).unwrap();
        assert!(r.contains("暂停"), "{r}");
        assert!(!crate::goals::is_armed(s));
        assert_eq!(st.goal_get(s).unwrap().unwrap().1, "paused");
        // resume → active + armed + 轮数清零
        let r = session_command("/goal resume", &st, &cfg, s).unwrap();
        assert!(r.contains("已恢复并武装"), "{r}");
        assert!(crate::goals::is_armed(s));
        assert_eq!(st.goal_get(s).unwrap().unwrap().2, 0);
        // block
        let r = session_command("/goal block 缺权限", &st, &cfg, s).unwrap();
        assert!(r.contains("阻塞") && r.contains("缺权限"), "{r}");
        assert_eq!(st.goal_get(s).unwrap().unwrap().1, "blocked");
        assert!(!crate::goals::is_armed(s));
        // done
        session_command("/goal resume", &st, &cfg, s).unwrap();
        let r = session_command("/goal done", &st, &cfg, s).unwrap();
        assert!(r.contains("已标记完成"), "{r}");
        assert_eq!(st.goal_get(s).unwrap().unwrap().1, "complete");
        // resume 已完成 → 提示新目标
        let r = session_command("/goal resume", &st, &cfg, s).unwrap();
        assert!(r.contains("已完成"), "{r}");
        // clear
        let r = session_command("/goal clear", &st, &cfg, s).unwrap();
        assert!(r.contains("已清除"), "{r}");
        assert!(st.goal_get(s).unwrap().is_none());
        // 太长目标
        let long = format!("/goal {}", "x".repeat(600));
        let r = session_command(&long, &st, &cfg, s).unwrap();
        assert!(r.contains("目标太长"), "{r}");
        // 帮助有 /goal
        let h = session_command("/help", &st, &cfg, s).unwrap();
        assert!(h.contains("/goal <目标>"), "{h}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skills_command_flags_annotate() {
        let dir = std::env::temp_dir().join(format!("lyzbot_skcmd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sk = dir.join("skills");
        std::fs::create_dir_all(&sk).unwrap();
        std::fs::write(sk.join("plain.md"), "---\ndescription: 普通\n---\n正文").unwrap();
        std::fs::write(sk.join("human.md"), "---\ndescription: 人\ndisable-model-invocation: true\n---\n正文").unwrap();
        std::fs::write(sk.join("model.md"), "---\ndescription: 模\nuser-invocable: false\n---\n正文").unwrap();
        let db = dir.join("t.db");
        let st = crate::store::Store::open(&db).unwrap();
        let cfg: crate::config::Config = serde_json::from_value(serde_json::json!({
            "model": {"api_base": "http://x", "api_key": "k", "model": "m"},
            "skills_dir": sk.to_string_lossy()
        }))
        .unwrap();
        let out = session_command("/skills", &st, &cfg, "s1").unwrap();
        assert!(out.contains("human（仅人工·/名直呼）"), "{out}");
        assert!(out.contains("model（仅模型）"), "{out}");
        assert!(out.contains("plain") && !out.contains("plain（"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_btw_cases() {
        assert_eq!(parse_btw("/btw 这是什么").as_deref(), Some("这是什么"));
        assert_eq!(parse_btw("/BTW   uppercase q").as_deref(), Some("uppercase q"));
        assert_eq!(parse_btw("/btw：冒号问题").as_deref(), Some("冒号问题"));
        assert_eq!(parse_btw("/btw").as_deref(), Some(""));
        assert!(parse_btw("/btwx 不是命令").is_none());
        assert!(parse_btw("/btw话").is_none());
        assert!(parse_btw("hello /btw 不是开头").is_none());
        // 裸 /btw 走 session_command 回帮助
        let dir = std::env::temp_dir().join(format!("lyzbot_btw_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let st = crate::store::Store::open(&dir).unwrap();
        let cfg: crate::config::Config = serde_json::from_value(serde_json::json!({
            "model": {"api_base": "http://x", "api_key": "k", "model": "m"}
        }))
        .unwrap();
        let r = session_command("/btw", &st, &cfg, "s1").unwrap();
        assert!(r.contains("/btw <问题>"));
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn plan_mode_command_toggles() {
        let dir = std::env::temp_dir().join(format!("lyzbot_plan_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let st = crate::store::Store::open(&dir).unwrap();
        let cfg: crate::config::Config = serde_json::from_value(serde_json::json!({
            "model": {"api_base": "http://x", "api_key": "k", "model": "m"}
        }))
        .unwrap();
        let r = session_command("/plan", &st, &cfg, "s1").unwrap();
        assert!(r.contains("已进入规划模式"), "{r}");
        assert!(st.get_flag("s1", "plan_mode").unwrap());
        let r = session_command("/plan", &st, &cfg, "s1").unwrap();
        assert!(r.contains("已退出规划模式"), "{r}");
        assert!(!st.get_flag("s1", "plan_mode").unwrap());
        let r = session_command("/plan on", &st, &cfg, "s1").unwrap();
        assert!(r.contains("已进入规划模式"));
        let r = session_command("/plan off", &st, &cfg, "s1").unwrap();
        assert!(r.contains("已退出规划模式"));
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn stop_commands() {
        for s in ["/stop", "停", "停止", " 停 ", "中断", "/cancel"] {
            assert!(is_stop_command(s), "{s}");
        }
        for s in ["停一下是什么意思", "hello", ""] {
            assert!(!is_stop_command(s), "{s}");
        }
    }

    #[test]
    fn lock_per_session() {
        let ex = SessionExec::new();
        let a1 = ex.lock_for("s1");
        let a2 = ex.lock_for("s1");
        let b = ex.lock_for("s2");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));
    }

    #[test]
    fn register_and_abort() {
        let ex = SessionExec::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let h = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await });
            let id = ex.next_id();
            ex.register("s1", id, h.abort_handle());
            assert_eq!(ex.abort_all("s1"), 1);
            assert_eq!(ex.abort_all("s1"), 0);
            let _ = h.await; // aborted
            ex.unregister("s1", id); // no-op
        });
    }
    fn tmp_cfg(tag: &str) -> (crate::config::Config, crate::store::Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lyzbot_exec_test_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let cfg = crate::config::Config {
            model: crate::config::ModelCfg {
                api_base: "http://127.0.0.1:1".into(),
                api_key: "x".into(),
                model: "test-model".into(),
                reasoning_effort: None,
                web_tools: false,
                fallback: vec![],
                providers: vec![],
                name: None,
                tier: None,
            },
            qq: None,
            wecom: None,
            weixin: None,
            supervise: None,
            db_path: Some(dir.join("t.db").to_string_lossy().to_string()),
            tools_dir: Some(dir.join("tools").to_string_lossy().to_string()),
            skills_dir: Some(dir.join("skills").to_string_lossy().to_string()),
            context_budget: None,
            context_tokens: None,
            context_window: None,
            context_cap_tokens: None,
            context_auto: None,
            keep_recent: None,
            memory_budget: None,
            user_budget: None,
            owners: vec![],
            max_steps: None,
            turn_max_seconds: None,
            max_verify_nudges: None,
            goal_max_rounds: None,
            curator: None,
            update: None,
            mcp_servers: vec![],
            sandbox: None,
            selfheal: None,
            link: None,
            dashboard: None,
            approvals_mode: None,
            approve_deny: None,
            denial_breaker_threshold: None,
            approve_ttl_days: None,
            retain_tool_outputs: None,
            idle_tool_clear_minutes: None,
            away_summary_hours: None,
            extract_memories: None,
            auto_dream: None,
            auto_dream_hours: None,
            skill_review: None,
            skill_review_iters: None,
            memory_write_approval: None,
            skills_write_approval: None,
            review_max_input_tokens: None,
            review_defer: None,
            review_defer_settle_secs: None,
            review_defer_max_age_secs: None,
        };
        let st = crate::store::Store::open(&cfg.db_path()).unwrap();
        (cfg, st, dir)
    }

    #[test]
    fn session_commands_slash_set() {
        let (cfg, st, dir) = tmp_cfg("cmds");
        let s = "sess-test";
        // 非命令 → None（交给模型）
        assert!(session_command("hello", &st, &cfg, s).is_none());
        // /help 列出全部命令
        let h = session_command("/help", &st, &cfg, s).unwrap();
        for k in ["/new", "/undo", "/rollback", "/retry", "/stop", "/compress", "/model", "/usage", "/status", "/agents", "/skills", "/tools"] {
            assert!(h.contains(k), "help 缺少 {k}");
        }
        // 空会话
        assert!(session_command("/status", &st, &cfg, s).unwrap().contains("test-model"));
        assert!(session_command("/usage", &st, &cfg, s).unwrap().contains("合计=0"));
        assert!(session_command("/undo", &st, &cfg, s).unwrap().contains("没有可撤销"));
        // 两轮对话 → /undo 撤一轮，/usage 统计
        st.add_message(s, "user", "q1").unwrap();
        st.add_message(s, "assistant", "a1").unwrap();
        st.add_message(s, "user", "q2").unwrap();
        st.add_message(s, "assistant", "a2").unwrap();
        st.add_usage(s, 10, 5).unwrap();
        assert!(session_command("/undo", &st, &cfg, s).unwrap().contains("q2"));
        assert_eq!(st.count_messages(s).unwrap(), 2);
        let u = session_command("/usage", &st, &cfg, s).unwrap();
        assert!(u.contains("prompt=10") && u.contains("合计=15"), "usage={u}");
        // /skills /tools 空目录也有输出
        assert!(session_command("/skills", &st, &cfg, s).unwrap().contains("skill_manage"));
        // 尾随反斜杠/标点也认（用户手滑 "/skills\" 曾导致命令没命中）
        assert!(session_command("/skills\\", &st, &cfg, s).unwrap().contains("skill_manage"));
        assert!(session_command("/skills。", &st, &cfg, s).unwrap().contains("skill_manage"));
        let t = session_command("/tools", &st, &cfg, s).unwrap();
        assert!(t.contains("JSON 工具") && t.contains("内置"));
        // 中文别名 + /reset 清空
        assert!(session_command("/reset", &st, &cfg, s).unwrap().contains("清空"));
        assert_eq!(st.count_messages(s).unwrap(), 0);
        assert!(session_command("新对话", &st, &cfg, s).unwrap().contains("清空"));
        let _ = std::fs::remove_dir_all(&dir);
    }

}
