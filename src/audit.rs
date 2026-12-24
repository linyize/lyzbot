//! 统一审计流（元数据式，不落正文）：默认 `~/.lyzbot/audit.jsonl`
//!
//! 每行一个 JSON：`{"ts":unix,"kind":"tool_call","session":"…","tool":"terminal",
//! "args_hash":"…","args_preview":"…","ok":true,"dur_ms":12,"approval":"ask_once"}`
//!
//! 只记元数据：参数只留 16 位哈希 + 截断到 160 字的预览（≥16 位连续 token 字符
//! 掩成 `***`，抄 NOCA 的 redact 思路）；工具输出正文不落盘。文件 >8MB 自动轮转
//! 到 `audit.jsonl.1`。多进程追加以 O_APPEND 单次 write 保证行不互串。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn default_path() -> PathBuf {
    crate::config::data_dir().join("audit.jsonl")
}

/// 参数 JSON 的短哈希（跨进程确定的 SipHash 十六进制，作「同一次调用」的指纹）
pub fn args_hash(args_json: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    args_json.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// 参数预览：截断到 max 字，并把 ≥16 位连续 token 字符（字母数字/下划线/连字符）掩成 `***`
pub fn redact_preview(args_json: &str, max: usize) -> String {
    let cut: String = args_json.chars().take(max).collect();
    let mut out = String::new();
    let mut run = String::new();
    let flush = |out: &mut String, run: &mut String| {
        if run.chars().count() >= 16 {
            out.push_str("***");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in cut.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            run.push(c);
        } else {
            if !run.is_empty() {
                flush(&mut out, &mut run);
            }
            out.push(c);
        }
    }
    if !run.is_empty() {
        flush(&mut out, &mut run);
    }
    if args_json.chars().count() > max {
        out.push('…');
    }
    out
}

fn append_line_to(p: &Path, line: &str) {
    if let Some(par) = p.parent() {
        let _ = std::fs::create_dir_all(par);
    }
    if let Ok(md) = std::fs::metadata(p) {
        if md.len() > 8 * 1024 * 1024 {
            let _ = std::fs::rename(p, p.with_extension("jsonl.1"));
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{line}");
    }
}

/// 写一条事件到指定目录的 audit.jsonl（测试用；生产用 `log`）
pub fn log_to(dir: &Path, kind: &str, session: &str, fields: Value) {
    let mut obj = json!({"ts": crate::skills::now_unix(), "kind": kind, "session": session});
    if let Some(m) = fields.as_object() {
        for (k, v) in m {
            obj[k] = v.clone();
        }
    }
    append_line_to(&dir.join("audit.jsonl"), &obj.to_string());
}

pub fn log(kind: &str, session: &str, fields: Value) {
    // 单测/测试用会话（test:…）不写真实审计流
    if session.starts_with("test:") {
        return;
    }
    if let Some(dir) = default_path().parent() {
        log_to(dir, kind, session, fields);
    }
}

/// 工具调用审计；approval: none | allowlist | hook_allow | ask_once | ask_always | denied | timeout | nochannel
pub fn tool_call_to(
    dir: &Path,
    session: &str,
    tool: &str,
    args_json: &str,
    ok: bool,
    dur_ms: u64,
    approval: &str,
) {
    log_to(
        dir,
        "tool_call",
        session,
        json!({
            "tool": tool,
            "args_hash": args_hash(args_json),
            "args_preview": redact_preview(args_json, 160),
            "ok": ok,
            "dur_ms": dur_ms,
            "approval": approval,
        }),
    );
}

pub fn tool_call(session: &str, tool: &str, args_json: &str, ok: bool, dur_ms: u64, approval: &str) {
    if session.starts_with("test:") {
        return;
    }
    if let Some(dir) = default_path().parent() {
        tool_call_to(dir, session, tool, args_json, ok, dur_ms, approval);
    }
}

/// 审批决策审计（decision: allow_once | allow_always | deny | timeout | nochannel | hook_allow | hook_deny | hook_ask）
pub fn approval(session: &str, tool: &str, args_json: &str, decision: &str, note: &str) {
    log(
        "approval",
        session,
        json!({
            "tool": tool,
            "args_hash": args_hash(args_json),
            "decision": decision,
            "note": note.chars().take(120).collect::<String>(),
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_preview_masks_long_tokens_keeps_paths() {
        let s = r#"{"command":"curl -H 'Authorization: Bearer sk-abcdefghijklmnopqrstuvwxyz0123' https://x/y.json","path":"/home/lyz/repos/noca/src/agents.rs"}"#;
        let p = redact_preview(s, 400);
        assert!(!p.contains("sk-abcdefghijklmnopqrstuvwxyz"), "长 token 应被掩掉: {p}");
        assert!(p.contains("***"), "应有掩码: {p}");
        assert!(p.contains("/home/lyz/repos/noca/src/agents.rs"), "路径应保留: {p}");
        // 截断 + 省略号
        let long = "x".repeat(500);
        let p2 = redact_preview(&format!(r#"{{"a":"{long}"}}"#), 50);
        assert!(p2.ends_with('…'));
        assert!(p2.chars().count() <= 51);
        // 哈希稳定且不同参数不同
        assert_eq!(args_hash("a"), args_hash("a"));
        assert_ne!(args_hash("a"), args_hash("b"));
    }

    #[test]
    fn rotation_at_8mb() {
        let dir = std::env::temp_dir().join(format!("lyzbot_audit_rot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("audit.jsonl");
        std::fs::write(&p, "x".repeat(8 * 1024 * 1024 + 10)).unwrap();
        log_to(&dir, "tool_call", "s", json!({"tool":"t"}));
        assert!(dir.join("audit.jsonl.1").is_file(), "超过 8MB 应轮转到 .1");
        let lines: Vec<String> = std::fs::read_to_string(&p).unwrap().lines().map(String::from).collect();
        assert_eq!(lines.len(), 1, "轮转后新文件只应有新写入的 1 行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_to_appends_json_lines() {
        let dir = std::env::temp_dir().join(format!("lyzbot_audit_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        tool_call_to(&dir, "sess1", "terminal", r#"{"command":"ls"}"#, true, 5, "none");
        tool_call_to(&dir, "sess1", "terminal", r#"{"command":"rm x"}"#, false, 0, "denied");
        log_to(&dir, "approval", "sess1", json!({"tool":"terminal","decision":"deny"}));
        let txt = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        let lines: Vec<&str> = txt.lines().collect();
        assert_eq!(lines.len(), 3);
        let v0: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v0["kind"], "tool_call");
        assert_eq!(v0["tool"], "terminal");
        assert_eq!(v0["ok"], true);
        assert_eq!(v0["approval"], "none");
        let v1: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v1["ok"], false);
        assert_eq!(v1["approval"], "denied");
        let v2: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(v2["kind"], "approval");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
