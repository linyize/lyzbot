pub mod qq;
pub mod wecom;
pub mod weixin;

/// markdown 感知切块（移植自 Hermes gateway/platforms/base_chunking.py 的思路）：
/// - 优先在换行处切，保证不把一行拆散（单行超长时才按字符硬切）
/// - 代码块（```）跨块时旧块自动补 ``` 闭合，下一块以原开 fence 行（含语言标记）重开
/// - 管道表格跨块时下一块重复表头 + 分隔行
/// - 多块时每块末尾加 " (i/n)" 序号
pub(crate) fn chunk_markdown(s: &str, limit: usize) -> Vec<String> {
    if s.chars().count() <= limit {
        return vec![s.to_string()];
    }
    const INDICATOR_RESERVE: usize = 10; // " (12/12)"
    let body_limit = limit.saturating_sub(INDICATOR_RESERVE).max(64);
    let lines: Vec<&str> = s.split_inclusive('\n').collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut in_fence = false;
    let mut fence_open = String::new(); // 开 fence 那一整行（含语言标记与换行）
    let mut table_hdr: Option<(String, String)> = None; // (表头行, 分隔行)
    let mut in_table = false;

    for i in 0..lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // 表头对检测（代码块外）
        if !in_fence && is_table_row(line) && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            table_hdr = Some((line.to_string(), lines[i + 1].to_string()));
            in_table = true;
        }
        if !in_fence && !is_table_row(line) {
            in_table = false; // 空行/普通行/标题都结束表格
        }

        let need = line.chars().count();

        // 放不下 → 收尾当前块，续块加前缀（重开代码块 / 重复表头）
        if !cur.is_empty() && cur_len + need > body_limit {
            if in_fence && !cur.ends_with('\n') {
                cur.push('\n');
            }
            if in_fence {
                cur.push_str("```");
            }
            chunks.push(std::mem::take(&mut cur));
            cur_len = 0;
            if in_fence && !fence_open.is_empty() {
                cur.push_str(&fence_open);
                cur_len += fence_open.chars().count();
            }
            if in_table {
                if let Some((h, sep)) = &table_hdr {
                    cur.push_str(h);
                    cur.push_str(sep);
                    cur_len += h.chars().count() + sep.chars().count();
                }
            }
        }

        if need > body_limit {
            // 单行本身超长：按字符硬切
            for c in line.chars() {
                if cur_len >= body_limit {
                    if in_fence && !cur.ends_with('\n') {
                        cur.push('\n');
                    }
                    if in_fence {
                        cur.push_str("```");
                    }
                    chunks.push(std::mem::take(&mut cur));
                    cur_len = 0;
                    if in_fence && !fence_open.is_empty() {
                        cur.push_str(&fence_open);
                        cur_len += fence_open.chars().count();
                    }
                }
                cur.push(c);
                cur_len += 1;
            }
        } else {
            cur.push_str(line);
            cur_len += need;
        }

        // fence 状态切换（``` 行本身已计入内容）
        if trimmed.starts_with("```") {
            if in_fence {
                in_fence = false;
                fence_open.clear();
            } else {
                in_fence = true;
                let mut fl = line.trim_end().to_string();
                fl.push('\n');
                fence_open = fl;
            }
        }
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    if chunks.len() > 1 {
        let n = chunks.len();
        chunks = chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| format!("{c} ({}/{})", i + 1, n))
            .collect();
    }
    chunks
}

fn is_table_row(l: &str) -> bool {
    l.trim_start().starts_with('|')
}

/// 表格分隔行：| --- | :---: |
fn is_table_sep(l: &str) -> bool {
    let t = l.trim();
    t.starts_with('|')
        && t.contains('-')
        && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t' | '\r'))
}

/// 极简 markdown 剥离：markdown 发送被拒时降级纯文本用（对照 Hermes helpers.strip_markdown）
/// 去 **加粗**、`行内代码`、``` 行、# 标题前缀、[label](url)→label；压连续空行
pub(crate) fn strip_markdown(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            continue; // 去 fence 行，保留块内内容
        }
        let mut l = strip_inline(line);
        let tl = l.trim_start().to_string();
        if tl.starts_with('#') {
            let hashes = tl.len() - tl.trim_start_matches('#').len();
            if (1..=6).contains(&hashes) && tl[hashes..].starts_with(' ') {
                l = tl[hashes..].trim_start().to_string();
            }
        }
        out.push(l);
    }
    let joined = out.join("\n");
    let mut squeezed = String::new();
    let mut nl_run = 0usize;
    for c in joined.chars() {
        if c == '\n' {
            nl_run += 1;
            if nl_run <= 2 {
                squeezed.push(c);
            }
        } else {
            nl_run = 0;
            squeezed.push(c);
        }
    }
    squeezed.trim().to_string()
}

fn strip_inline(s: &str) -> String {
    // 链接 [label](url) → label（不保留 URL，纯文本通道）
    let mut l = s.to_string();
    loop {
        let Some(b) = l.find('[') else { break };
        let Some(mb) = l[b..].find("](") else { break };
        let label_end = b + mb;
        let Some(pc) = l[label_end..].find(')') else { break };
        let label = l[b + 1..label_end].to_string();
        let end = label_end + pc;
        l = format!("{}{}{}", &l[..b], label, &l[end + 1..]);
    }
    l.replace("**", "").replace('`', "")
}

/// 出站统一整形：去首尾空白；整条只是「静默叙述」（*(silent)* / 🔇 / 孤立 "." 等）→ None（不发）
/// 对照 Hermes gateway/delivery.py 的 silence-narration 过滤
pub(crate) fn shape_outbound(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || is_silence_narration(t) {
        return None;
    }
    Some(t.to_string())
}

fn is_silence_narration(t: &str) -> bool {
    fn strip_wrap(x: &str) -> &str {
        x.trim_matches(|c: char| matches!(c, '*' | '_' | '~' | '`' | ' ' | '\t' | '\n'))
    }
    let mut x = strip_wrap(t);
    for (l, r) in [('(', ')'), ('（', '）')] {
        if let Some(inner) = x.strip_prefix(l).and_then(|y| y.strip_suffix(r)) {
            x = strip_wrap(inner);
        }
    }
    let low = x.to_ascii_lowercase();
    let core = low.trim().trim_end_matches('.').trim();
    if matches!(
        core,
        "silent" | "silence" | "no response" | "no reply" | "no_reply" | "no-response" | "no-reply"
    ) {
        return true;
    }
    matches!(x, "🔇" | "." | "。" | "…" | "...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_markdown_short_passthrough() {
        assert_eq!(chunk_markdown("hi", 100), vec!["hi".to_string()]);
    }

    #[test]
    fn chunk_markdown_splits_and_numbers() {
        let s: String = (1..=40).map(|i| format!("行{i} 内容一些文字\n")).collect();
        let chunks = chunk_markdown(&s, 200);
        let n = chunks.len();
        assert!(n > 1, "{n}");
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.ends_with(&format!(" ({}/{})", i + 1, n)), "{c}");
            assert!(c.chars().count() <= 200, "超限: {}", c.chars().count());
        }
    }

    #[test]
    fn chunk_markdown_closes_and_reopens_code_fence() {
        let code: String = (1..=60).map(|i| format!("let x{i} = {i};\n")).collect();
        let s = format!("前文\n```rust\n{code}```\n后文\n");
        let chunks = chunk_markdown(&s, 200);
        assert!(chunks.len() > 1);
        for c in &chunks {
            let fences = c.lines().filter(|l| l.trim_start().starts_with("```")).count();
            assert!(fences % 2 == 0, "fence 不成对: {c}");
        }
        assert!(chunks[1].starts_with("```rust"), "{}", chunks[1]);
    }

    #[test]
    fn chunk_markdown_repeats_table_header() {
        let mut rows = String::new();
        for i in 1..=40 {
            rows.push_str(&format!("| row{i} | val{i} |\n"));
        }
        let s = format!("| name | value |\n|---|---|\n{rows}");
        let chunks = chunk_markdown(&s, 150);
        assert!(chunks.len() > 1);
        assert!(chunks[1].starts_with("| name | value |"), "{}", chunks[1]);
        assert!(chunks[1].contains("|---|---|"), "{}", chunks[1]);
    }

    #[test]
    fn strip_markdown_removes_marks() {
        let s = "**粗** 和 `code` 和 [链接](https://a.b)\n# 标题\n```\nx\n```";
        assert_eq!(strip_markdown(s), "粗 和 code 和 链接\n标题\nx");
    }
    #[test]
    fn outbound_shape_drops_silence_narration() {
        for s in [
            "*(silent)*",
            "silent",
            "Silence.",
            "(silent)",
            "（silent）",
            "no response",
            "No reply.",
            "NO_REPLY",
            "🔇",
            ".",
            "。",
            "…",
            "   \n  ",
        ] {
            assert!(shape_outbound(s).is_none(), "应丢弃: {s:?}");
        }
        assert!(shape_outbound("sorry, no reply was received").is_some());
        assert_eq!(shape_outbound("  hi\n\n").as_deref(), Some("hi"));
        assert_eq!(shape_outbound("**ok**").as_deref(), Some("**ok**"));
    }
}
