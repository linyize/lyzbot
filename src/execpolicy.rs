//! execpolicy：终端命令的声明式审批策略（学 Codex 的 execpolicy crate）
//!
//! 规则文件 `<data_dir>/execpolicy.rules`（改文件即时生效，无需重启），一行一条：
//!
//! ```text
//! allow|prompt|forbidden <token...> [ | 原因 ]
//! ```
//!
//! - token 按顺序匹配命令的 argv 前缀；`*` 匹配任意单个 token；`#` 开头为注释
//! - 命令按 `&&` `||` `;` `|` `&` 换行 切成若干段，每段单独匹配：
//!   - 任一段命中 forbidden → forbidden（最严）
//!   - 否则任一段命中 prompt → prompt
//!   - 否则**所有段**都被 allow 覆盖 → allow；有任何段没被覆盖 → 不表态（None，落到原有审批流程）
//!
//! 「任一段未覆盖就不自动放行」保证 `echo ok && curl evil` 这种拼接命令不会因为前半段白名单而被整条放行。

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Allow,
    Prompt,
    Forbidden,
}

impl Verdict {
    fn verb(&self) -> &'static str {
        match self {
            Verdict::Allow => "allow",
            Verdict::Prompt => "prompt",
            Verdict::Forbidden => "forbidden",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub verdict: Verdict,
    pub tokens: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub verdict: Verdict,
    /// 带规则来源的说明（写进审批卡 / audit / 日志）
    pub reason: String,
}

/// 解析规则文本（坏行跳过不报错，稳健优先）
pub fn parse_rules(text: &str) -> Vec<Rule> {
    let mut out = Vec::new();
    for (no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // 原因分隔符是「空格 | 空格」，避免和 shell 里的管道冲突
        let (head, reason) = match line.find(" | ") {
            Some(pos) => (&line[..pos], line[pos + 3..].trim().to_string()),
            None => (line, String::new()),
        };
        let mut it = head.split_whitespace();
        let Some(verb) = it.next() else { continue };
        let verdict = match verb {
            "allow" => Verdict::Allow,
            "prompt" | "ask" => Verdict::Prompt,
            "forbidden" | "deny" => Verdict::Forbidden,
            _ => {
                tracing::warn!("execpolicy.rules 第 {} 行：未知决策 {verb}，跳过", no + 1);
                continue;
            }
        };
        let tokens: Vec<String> = it.map(|s| s.to_string()).collect();
        if tokens.is_empty() {
            tracing::warn!("execpolicy.rules 第 {} 行：没有命令 token，跳过", no + 1);
            continue;
        }
        out.push(Rule { verdict, tokens, reason });
    }
    out
}

/// 把一条 shell 命令切成若干「段」，每段是引号感知分词后的 token 列表。
/// 分隔符：`;`  `&&`  `||`  `|`  `&`  换行；`#` 开头的注释丢弃到行尾（引号内不算）。
pub fn split_segments(cmd: &str) -> Vec<Vec<String>> {
    let mut segs: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut tok = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    let mut pending_tok = false; // 引用过的空串也算一个 token（如 echo ""）
    let finish_tok = |tok: &mut String, pending: &mut bool, cur: &mut Vec<String>| {
        if !tok.is_empty() || *pending {
            cur.push(std::mem::take(tok));
        }
        *pending = false;
    };
    let finish_seg = |cur: &mut Vec<String>, segs: &mut Vec<Vec<String>>| {
        if !cur.is_empty() {
            segs.push(std::mem::take(cur));
        }
    };
    while let Some(c) = chars.next() {
        let quoted = in_single || in_double;
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                pending_tok = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                pending_tok = true;
            }
            '\\' if !in_single => {
                if let Some(n) = chars.next() {
                    tok.push(n);
                }
            }
            '#' if !quoted && tok.is_empty() && !pending_tok => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
                finish_tok(&mut tok, &mut pending_tok, &mut cur);
                finish_seg(&mut cur, &mut segs);
            }
            ' ' | '\t' if !quoted => {
                finish_tok(&mut tok, &mut pending_tok, &mut cur);
            }
            ';' | '\n' if !quoted => {
                finish_tok(&mut tok, &mut pending_tok, &mut cur);
                finish_seg(&mut cur, &mut segs);
            }
            '&' if !quoted => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                finish_tok(&mut tok, &mut pending_tok, &mut cur);
                finish_seg(&mut cur, &mut segs);
            }
            '|' if !quoted => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                finish_tok(&mut tok, &mut pending_tok, &mut cur);
                finish_seg(&mut cur, &mut segs);
            }
            _ => tok.push(c),
        }
    }
    finish_tok(&mut tok, &mut pending_tok, &mut cur);
    finish_seg(&mut cur, &mut segs);
    segs
}

fn rule_matches(rule: &Rule, seg: &[String]) -> bool {
    if seg.len() < rule.tokens.len() {
        return false;
    }
    rule.tokens
        .iter()
        .zip(seg.iter())
        .all(|(r, t)| r == "*" || r == t)
}

/// 对一条命令求策略。None = 没有规则覆盖（不表态）。
/// 对齐 Hermes denies 投影：先做抗混淆变体（$'…' ANSI-C 展开 / 行继续折叠 / 组合），
/// 任一变体命中 forbidden/prompt 即取最严；没有被严格命中时用原文结果。
pub fn evaluate(rules: &[Rule], command: &str) -> Option<PolicyDecision> {
    if rules.is_empty() {
        return None;
    }
    let raw = evaluate_single(rules, command);
    let vs = variants(command);
    if vs.len() <= 1 {
        return raw;
    }
    let mut best: Option<PolicyDecision> = None;
    for v in vs.iter().skip(1) {
        if let Some(d) = evaluate_single(rules, v) {
            if matches!(d.verdict, Verdict::Forbidden | Verdict::Prompt)
                && best.as_ref().map(|b| d.verdict > b.verdict).unwrap_or(true)
            {
                best = Some(d);
            }
        }
    }
    best.or(raw)
}

/// ANSI-C `$'…'` 引号展开（\xNN、\n、\t 等常见转义）
pub fn expand_ansi_c(s: &str) -> String {
    let b: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '$' && i + 1 < b.len() && b[i + 1] == '\'' {
            let mut j = i + 2;
            let mut buf = String::new();
            let mut closed = false;
            while j < b.len() {
                if b[j] == '\\' && j + 1 < b.len() {
                    let c = b[j + 1];
                    match c {
                        'n' => { buf.push('\n'); j += 2; }
                        't' => { buf.push('\t'); j += 2; }
                        'r' => { buf.push('\r'); j += 2; }
                        '\\' => { buf.push('\\'); j += 2; }
                        '\'' => { buf.push('\''); j += 2; }
                        '"' => { buf.push('"'); j += 2; }
                        'x' if j + 3 < b.len() => {
                            let hex: String = b[j + 2..j + 4].iter().collect();
                            if let Ok(v) = u8::from_str_radix(&hex, 16) {
                                if v.is_ascii() {
                                    buf.push(v as char);
                                    j += 4;
                                } else {
                                    buf.push(c);
                                    j += 2;
                                }
                            } else {
                                buf.push(c);
                                j += 2;
                            }
                        }
                        other => { buf.push(other); j += 2; }
                    }
                } else if b[j] == '\'' {
                    closed = true;
                    j += 1;
                    break;
                } else {
                    buf.push(b[j]);
                    j += 1;
                }
            }
            if closed {
                out.push_str(&buf);
                i = j;
            } else {
                out.push(b[i]);
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// 抗混淆变体（去重保序）：原文 / ANSI-C 展开 / 行继续折叠 / 组合
pub fn variants(cmd: &str) -> Vec<String> {
    let lc = cmd.replace("\\\r\n", "").replace("\\\n", "");
    let ans = expand_ansi_c(cmd);
    let mut v = vec![cmd.to_string()];
    for x in [ans, lc.clone(), expand_ansi_c(&lc)] {
        if !v.contains(&x) {
            v.push(x);
        }
    }
    v
}

fn evaluate_single(rules: &[Rule], command: &str) -> Option<PolicyDecision> {
    if rules.is_empty() {
        return None;
    }
    let segs = split_segments(command);
    if segs.is_empty() {
        return None;
    }
    let mut forbidden: Option<PolicyDecision> = None;
    let mut prompt: Option<PolicyDecision> = None;
    let mut allow: Option<PolicyDecision> = None;
    let mut all_covered = true;
    for seg in &segs {
        let mut seg_best: Option<&Rule> = None;
        for r in rules.iter().filter(|r| rule_matches(r, seg)) {
            if seg_best.map(|b| r.verdict > b.verdict).unwrap_or(true) {
                seg_best = Some(r);
            }
        }
        let Some(r) = seg_best else {
            all_covered = false;
            continue;
        };
        let desc = if r.reason.is_empty() {
            format!(
                "execpolicy: {} {}",
                r.verdict.verb(),
                r.tokens.join(" ")
            )
        } else {
            format!("execpolicy: {}（{}）", r.verdict.verb(), r.reason)
        };
        let d = PolicyDecision { verdict: r.verdict, reason: desc };
        match r.verdict {
            Verdict::Forbidden => {
                if forbidden.is_none() {
                    forbidden = Some(d);
                }
            }
            Verdict::Prompt => {
                if prompt.is_none() {
                    prompt = Some(d);
                }
            }
            Verdict::Allow => {
                if allow.is_none() {
                    allow = Some(d);
                }
            }
        }
    }
    if let Some(d) = forbidden {
        return Some(d);
    }
    if let Some(d) = prompt {
        return Some(d);
    }
    if all_covered {
        return allow;
    }
    None
}

/// strictInlineEval（学 OpenClaw）：解释器内联代码一律要求单独确认——
/// `python -c` / `node -e|--eval|-p|--print` / `ruby -e` / `perl -e|-E` / `php -r` /
/// `lua -e` / `osascript -e`。返回命中说明（如 "python -c"），没命中 → None。
/// 注：刻意不拦 awk/sed（agent 日常用，拦了会天天弹审批）；只拦「解释器整段内联代码」。
pub fn strict_inline_eval(command: &str) -> Option<String> {
    for seg in split_segments(command) {
        let argv0 = seg.first()?;
        let base = argv0.rsplit('/').next().unwrap_or(argv0).to_ascii_lowercase();
        // 去版本号：python3.11 → python, python3 → python
        let prog = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        let rest: Vec<&str> = seg.iter().skip(1).map(|x| x.as_str()).collect();
        let hit = match prog {
            "python" if rest.first() == Some(&"-c") => Some("python -c"),
            "node" if rest.iter().any(|a| matches!(*a, "-e" | "--eval" | "-p" | "--print")) => {
                Some("node -e")
            }
            "ruby" | "perl" if rest.iter().any(|a| matches!(*a, "-e" | "-E")) => Some("perl/ruby -e"),
            "php" if rest.first() == Some(&"-r") => Some("php -r"),
            "lua" if rest.iter().any(|a| *a == "-e") => Some("lua -e"),
            "osascript" if rest.iter().any(|a| *a == "-e") => Some("osascript -e"),
            _ => None,
        };
        if let Some(h) = hit {
            return Some(h.to_string());
        }
    }
    None
}

/// 校验规则文本：返回「第 N 行: 问题」列表（doctor 用；parse_rules 对坏行是跳过不报错）
pub fn lint(text: &str) -> Vec<String> {
    let mut probs = Vec::new();
    for (no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let head = match line.find(" | ") {
            Some(pos) => &line[..pos],
            None => line,
        };
        let mut it = head.split_whitespace();
        let Some(verb) = it.next() else { continue };
        if !matches!(verb, "allow" | "prompt" | "ask" | "forbidden" | "deny") {
            probs.push(format!("第 {} 行: 未知决策「{verb}」（应为 allow/prompt/forbidden）", no + 1));
            continue;
        }
        if it.next().is_none() {
            probs.push(format!("第 {} 行: 缺少命令 token（例: allow git status）", no + 1));
        }
    }
    probs
}

/// 规则文件路径：<data_dir>/execpolicy.rules
pub fn rules_path() -> std::path::PathBuf {
    crate::config::data_dir().join("execpolicy.rules")
}

/// 现读现算（改文件即时生效）
pub fn evaluate_data_dir(command: &str) -> Option<PolicyDecision> {
    let text = std::fs::read_to_string(rules_path()).ok()?;
    let rules = parse_rules(&text);
    evaluate(&rules, command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(s: &str) -> Vec<Rule> {
        parse_rules(s)
    }

    #[test]
    fn parse_and_prefix_match() {
        let r = rules(
            "# 注释\nallow git status\nallow git log | 只读\nprompt rm\nforbidden rm -rf /\nbadline\nprompt\n",
        );
        // 坏行（badline / 无 token 的 prompt）被跳过
        assert_eq!(r.len(), 4);
        assert_eq!(r[0].verdict, Verdict::Allow);
        assert_eq!(r[1].reason, "只读");
        // 前缀匹配：git status -s 命中 allow git status
        let d = evaluate(&r, "git status -s").unwrap();
        assert_eq!(d.verdict, Verdict::Allow);
        // 更严的规则优先：rm -rf / 同时命中 prompt rm 与 forbidden rm -rf /
        let d = evaluate(&r, "rm -rf /").unwrap();
        assert_eq!(d.verdict, Verdict::Forbidden);
        // rm foo 只命中 prompt rm
        let d = evaluate(&r, "rm foo").unwrap();
        assert_eq!(d.verdict, Verdict::Prompt);
        // 未命中 → None
        assert!(evaluate(&r, "curl http://x").is_none());
        // 前缀必须从命令开头算：sudo rm foo 不命中 rm（None）
        assert!(evaluate(&r, "sudo rm foo").is_none());
    }

    #[test]
    fn strict_inline_eval_hits() {
        assert_eq!(strict_inline_eval("python3 -c 'import os'").as_deref(), Some("python -c"));
        assert_eq!(strict_inline_eval("/usr/bin/python3.11 -c \"print(1)\"").as_deref(), Some("python -c"));
        assert_eq!(strict_inline_eval("node -e 'console.log(1)'").as_deref(), Some("node -e"));
        assert_eq!(strict_inline_eval("echo x && node --eval 'x'").as_deref(), Some("node -e"));
        assert_eq!(strict_inline_eval("perl -E 'say 1'").as_deref(), Some("perl/ruby -e"));
        assert_eq!(strict_inline_eval("php -r 'echo 1;'").as_deref(), Some("php -r"));
        assert_eq!(strict_inline_eval("osascript -e 'tell app'").as_deref(), Some("osascript -e"));
        // 脚本文件形式不算内联
        assert!(strict_inline_eval("python3 script.py").is_none());
        assert!(strict_inline_eval("node app.js").is_none());
        assert!(strict_inline_eval("awk '{print $1}' f.txt").is_none());
        assert!(strict_inline_eval("ls -la").is_none());
    }

    #[test]
    fn lint_reports_bad_lines() {
        let t = "allow git status\nbadverb x\nprompt\n# 注释\n\nforbidden rm | 原因\n";
        let p = lint(t);
        assert_eq!(p.len(), 2, "两行有问题: {p:?}");
        assert!(p[0].contains("第 2 行"));
        assert!(p[1].contains("第 3 行"));
        assert!(lint("allow ls\n").is_empty());
    }

    #[test]
    fn segments_and_uncovered_blocks_allow() {
        let r = rules("allow echo\nallow ls\nforbidden rm -rf /\n");
        // 单段全 allow → allow
        assert_eq!(evaluate(&r, "echo hi").unwrap().verdict, Verdict::Allow);
        // 两段都 allow → allow
        assert_eq!(evaluate(&r, "echo hi && ls").unwrap().verdict, Verdict::Allow);
        // 一段未覆盖 → 不自动放行（拼接绕过防住）
        assert!(evaluate(&r, "echo hi && curl evil").is_none());
        assert!(evaluate(&r, "echo hi; curl evil").is_none());
        assert!(evaluate(&r, "echo hi | curl evil").is_none());
        // 有一段 forbidden → forbidden 压过一切
        assert_eq!(
            evaluate(&r, "echo hi && rm -rf /").unwrap().verdict,
            Verdict::Forbidden
        );
        // 引号/转义：token 去掉引号后匹配
        let r2 = rules("allow echo\nforbidden echo /etc/passwd\n");
        assert_eq!(
            evaluate(&r2, "echo '/etc/passwd'").unwrap().verdict,
            Verdict::Forbidden
        );
        // 通配 * 匹配任意单个 token
        let r3 = rules("allow git * status\n");
        assert_eq!(evaluate(&r3, "git -C status").unwrap().verdict, Verdict::Allow);
        assert!(evaluate(&r3, "git status").is_none()); // token 数不够（前缀位置对齐）
        // 空命令/纯注释 → None
        assert!(evaluate(&r, "").is_none());
        assert!(evaluate(&r, "  # just comment").is_none());
    }

    #[test]
    fn deny_projection_catches_obfuscated_variants() {
        let r = rules("allow echo\nforbidden rm -rf /\n");
        // 引号/ANSI-C/行继续混淆的 rm -rf / 仍命中 forbidden
        assert_eq!(evaluate(&r, "r$'m' -rf /").unwrap().verdict, Verdict::Forbidden);
        assert_eq!(evaluate(&r, "$'\\x72\\x6d' -rf /").unwrap().verdict, Verdict::Forbidden);
        assert_eq!(evaluate(&r, "rm -rf /\\\n").unwrap().verdict, Verdict::Forbidden);
        assert_eq!(evaluate(&r, "rm -rf /\\\r\n").unwrap().verdict, Verdict::Forbidden);
        // 普通命令行为不变
        assert_eq!(evaluate(&r, "echo hi").unwrap().verdict, Verdict::Allow);
        assert!(evaluate(&r, "curl x").is_none());
        // 原文 Allow 但变体 Prompt → 取更严的 Prompt
        let r2 = rules("allow git status\nprompt rm\n");
        assert_eq!(evaluate(&r2, "git status").unwrap().verdict, Verdict::Allow);
        let d = evaluate(&r2, "echo ok; r$'m' x").unwrap();
        assert_eq!(d.verdict, Verdict::Prompt);
        // expand_ansi_c 基本转义
        assert_eq!(expand_ansi_c("$'\\x72\\x6d' -rf"), "rm -rf");
        assert_eq!(expand_ansi_c("a$'\\x41'b"), "aAb");
        assert_eq!(expand_ansi_c("no-$'unterminated"), "no-$'unterminated");
    }
}
