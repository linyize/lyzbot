//! 完成声明证据校验（NOCA「完成绑证据」的轻量确定性实现，不引入评估模型）
//!
//! 本轮做过工具调用、且最终答复看起来在宣称「完成/已修复/已创建/已上传/已保存…」时，
//! 要求模型在答复末尾附一个证据块；harness 逐条做**确定性**校验，通过后把整块剥掉
//! （用户看不到），不通过就打回让模型重写（最多 2 次），仍不过则如实标注后照发。
//!
//!     <evidence>
//!     - 需求：把结果表格导出成 xlsx | 证据：file:/home/lyz/out/table.xlsx
//!     - 需求：确认服务已重启 | 证据：tool:terminal
//!     - 需求：核对计数为 42 | 证据："count=42"
//!     </evidence>
//!
//! 证据只认三种形式（可一条里用「；」并列多个）：
//! - `file:<路径>`  → 文件/目录存在
//! - `tool:<工具名>` → 本轮该工具调用成功过（结果不是 ERROR）
//! - `"片段"` / 「片段」 / `output:<片段>` → 片段出现在本轮某条工具输出里
//!
//! 设计目标：零模型成本、零误伤（只有带块才校验；缺块的打回只发生一次且仅在
//! 「有工具调用 + 有完成措辞」时），纯函数可单测。

use std::collections::HashSet;
use std::path::Path;

pub struct Context<'a> {
    /// 本轮所有工具结果文本（role=tool 的消息内容）
    pub tool_results: &'a [String],
    /// 本轮成功（非 ERROR）执行过的工具名
    pub tools_ok: &'a HashSet<String>,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// 文本里是否带 `<evidence>` 块
    pub found: bool,
    /// 校验是否通过（found=false 时无意义）
    pub ok: bool,
    /// 剥掉证据块后的正文（给用户看的）
    pub stripped: String,
    /// 解析出的需求条数
    pub count: usize,
    /// 校验失败原因（给模型重写用）
    pub errors: Vec<String>,
}

/// 从文本里取出 `<evidence>…</evidence>` 块；返回 (剥掉块后的文本, 块内文本)
///
/// 防伪造/防误伤：正文或引用里可能带着 `<evidence>` 字面量（来自工具输出/代码片段），
/// 所以不做「第一个 OPEN + 第一个 CLOSE」的贪婪匹配，而是收集所有配对块，
/// 优先取**收尾在整条文本末尾**的那个（提示词要求证据块放在最终答复末尾），
/// 没有贴末尾的块时退回取最后一个配对块。
pub fn extract_block(text: &str) -> Option<(String, String)> {
    let pairs = block_pairs(text);
    let (s, e) = pairs
        .iter()
        .rev()
        .find(|(_, e)| text[*e..].trim().is_empty())
        .copied()
        .or_else(|| pairs.last().copied())?;
    Some(strip_pair(text, s, e))
}

/// 收集所有 <evidence>…</evidence> 配对（按出现顺序）
fn block_pairs(text: &str) -> Vec<(usize, usize)> {
    const OPEN: &str = "<evidence>";
    const CLOSE: &str = "</evidence>";
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut from = 0usize;
    while let Some(i) = text[from..].find(OPEN) {
        let s = from + i;
        let inner_start = s + OPEN.len();
        match text[inner_start..].find(CLOSE) {
            Some(r) => {
                let e = inner_start + r + CLOSE.len();
                pairs.push((s, e));
                from = e;
            }
            None => break,
        }
    }
    pairs
}

fn strip_pair(text: &str, s: usize, e: usize) -> (String, String) {
    const CLOSE_LEN: usize = "</evidence>".len();
    let inner = text[s + "<evidence>".len()..e - CLOSE_LEN].to_string();
    let mut stripped = String::new();
    stripped.push_str(&text[..s]);
    stripped.push_str(&text[e..]);
    (stripped.trim().to_string(), inner)
}

/// 兜底剥离（给用户输出前的最后一道网）：仅当 `<evidence>` 块**收尾在整条文本末尾**
/// （允许尾随空白）时剥掉并返回正文；正文中间引用的块（如讲解格式/代码示例）不动。
/// 用于「模型在非主校验路径（如步数/时间预算总结收尾）也按系统提示附了证据块」的漏网场景。
pub fn strip_trailing_block(text: &str) -> Option<String> {
    let (s, e) = block_pairs(text)
        .into_iter()
        .rev()
        .find(|(_, e)| text[*e..].trim().is_empty())?;
    Some(strip_pair(text, s, e).0)
}

/// 看起来像「宣称完成」的文本（配合「本轮有工具调用」才触发缺块打回）
pub fn looks_like_done_claim(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "完成", "已修复", "修复了", "已创建", "已生成", "已上传", "已保存", "已发送",
        "已删除", "已修改", "已写好", "已装好", "已安装", "已部署", "已提交", "已处理",
        "已更新", "已清理", "已归档", "已同步", "搞定", "做好了", "写好了", "改好了",
        "跑完了", "跑通了", "已跑完", "已成功",
    ];
    WORDS.iter().any(|w| text.contains(w))
}

/// 「已做过某操作」的严格词表（无工具调用那一轮专用）：去掉宽泛的「完成」「搞定」「已处理」
/// 等——纯问答/进度汇报里常见会误伤；只留明确的已执行操作（2026-12-27 事故：收到「上传」
/// 后 0 工具调用直接回「已上传完成，全部核对通过」）。
pub fn looks_like_operation_claim(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "已上传", "已发送", "已删除", "已修复", "已创建", "已生成", "已保存", "已部署",
        "已提交", "已安装", "已装好", "已修改", "已写好", "已清理", "已归档", "已同步",
        "已更新", "已重传", "已写入", "已推送",
    ];
    WORDS.iter().any(|w| text.contains(w))
}

/// 正文是否声称「编译/测试/验证通过」类结果——这类宣称的证据必须引用本轮命令输出的原文片段，
/// 只写 `tool:terminal` 不算（2026-12-28 aider-polyglot 复盘：94/97 失败题模型自称「已验证」）。
pub fn claims_verification(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "已编译", "编译通过", "编译成功", "已验证", "验证通过", "测试通过", "测试全部通过",
        "全部测试通过", "测试全过", "全部通过", "BUILD SUCCESSFUL", "tests passed", "all tests pass",
    ];
    let tl = text.to_lowercase();
    WORDS.iter().any(|w| {
        if w.chars().all(|c| c.is_ascii()) {
            tl.contains(&w.to_lowercase())
        } else {
            text.contains(w)
        }
    })
}

fn clip(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n { format!("{t}…") } else { t }
}

fn strip_key<'a>(part: &'a str, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(rest) = part.strip_prefix(k) {
            return rest.trim_start_matches([':', '：']).trim();
        }
    }
    part
}

/// 按 `;`/`；` 切多条证据，但跳过引号/括号内部的分号
/// （2026-12-28 pv13：证据 `本轮命令输出「test result: ok. 9 passed; 0 ignored」` 被拆成两半）
fn split_refs(ev: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_ascii_quote = false;
    for ch in ev.chars() {
        match ch {
            '「' | '『' | '\u{201C}' | '\u{2018}' | '(' | '（' => depth += 1,
            '」' | '』' | '\u{201D}' | '\u{2019}' | ')' | '）' => depth = (depth - 1).max(0),
            '"' | '`' => in_ascii_quote = !in_ascii_quote,
            ';' | '；' if depth == 0 && !in_ascii_quote => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn quoted_fragment(s: &str) -> Option<&str> {
    // 「…」 『…』
    for (open, close) in [('「', '」'), ('『', '』')] {
        if let Some(a) = s.find(open) {
            if let Some(b) = s[a..].find(close) {
                return Some(&s[a + open.len_utf8()..a + b]);
            }
        }
    }
    // 成对引号："…" “…” ‘…’ `…`（弱模型爱用全角弯引号，2026-12-28 pv13：证据块写 “ok \tpaasio\t1.008s” 被判无法识别）
    for (open, close) in [('"', '"'), ('\u{201C}', '\u{201D}'), ('\u{2018}', '\u{2019}'), ('`', '`')] {
        if open == close {
            let c: Vec<usize> = s.match_indices(open).map(|(i, _)| i).collect();
            if c.len() >= 2 && c[1] > c[0] + open.len_utf8() {
                return Some(&s[c[0] + open.len_utf8()..c[1]]);
            }
        } else if let Some(a) = s.find(open) {
            let rest = &s[a + open.len_utf8()..];
            if let Some(b) = rest.find(close) {
                if b > 0 {
                    return Some(&rest[..b]);
                }
            }
        }
    }
    None
}

/// 宽松归一：空白规整后，再把分号/逗号/顿号也当空白（模型引用输出时爱把换行写成「; 」）
fn loose_ws(s: &str) -> String {
    collapse_ws(&s.replace([';', '；', ',', '，', '、'], " "))
}

fn snippet_in_results(snippet: &str, results: &[String]) -> bool {
    let snip = snippet.trim();
    if snip.chars().count() < 2 {
        return false;
    }
    let snip_ws = collapse_ws(snip);
    let snip_loose = loose_ws(snip);
    results.iter().any(|r| {
        r.contains(snip) || collapse_ws(r).contains(&snip_ws) || loose_ws(r).contains(&snip_loose)
    })
}

/// 容错候选：弱模型常在证据值后附解释文字，例如
/// `tool:terminal（首次运行输出「-2」）`、`file:/tmp/x/q.txt（write_text_file 返回…）`、
/// `tool:terminal，本轮输出…`、`tool:terminal 输出 42`。
/// 严格校验失败后，逐个尝试截掉后面的说明再校验（截断点：全/半角括号、逗号、分号、句号、空白）。
fn ref_head_candidates(r: &str) -> Vec<(&str, bool)> {
    fn push_cuts<'a>(s: &'a str, allow_bare: bool, out: &mut Vec<(&'a str, bool)>) {
        const CUT: &[char] = &['（', '(', '，', ',', '；', ';', '。', ' ', '\t'];
        for ch in CUT {
            if let Some(i) = s.find(*ch) {
                let head = s[..i].trim().trim_end_matches([':', '：']).trim();
                if !head.is_empty() && head != s && !out.iter().any(|(c, _)| *c == head) {
                    out.push((head, allow_bare));
                }
            }
        }
    }
    let mut out: Vec<(&str, bool)> = Vec::new();
    push_cuts(r, false, &mut out);
    // 「输出/结果」标记后的尾巴（模型常写「本轮 cargo test 输出 ok（…）」）→ 允许裸原文兜底
    for k in ["输出", "output", "结果"] {
        if let Some(i) = r.find(k) {
            let tail = r[i + k.len()..]
                .trim_start_matches([':', '：', ' ', '\u{3000}'])
                .trim_matches('`')
                .trim();
            if !tail.is_empty() && tail != r {
                push_cuts(tail, true, &mut out);
                if !out.iter().any(|(c, _)| *c == tail) {
                    out.push((tail, true));
                }
            }
        }
    }
    out
}

/// 校验一个证据引用（严格解析 + 尾部说明容错；容错失败时仍报原文的错误）
/// 返回 Ok(is_snippet)：is_snippet=true 表示引用的是本轮工具输出里的原文片段
fn validate_ref(r: &str, ctx: &Context) -> Result<bool, String> {
    match validate_ref_strict(r, ctx) {
        Ok(s) => Ok(s),
        Err(e) => {
            // 尾部说明容错只允许 file:/tool:/带引号片段这种「结构化引用」被截断后成立，
            // 不允许裸原文兜底（否则「total 99 files」截成「total」也能命中输出）
            for (h, allow_bare) in ref_head_candidates(r) {
                if let Ok(s) = validate_ref_inner(h, ctx, allow_bare) {
                    return Ok(s);
                }
            }
            Err(e)
        }
    }
}

/// 严格校验一个证据引用（不做尾部说明容错）；Ok(is_snippet)
fn validate_ref_strict(r: &str, ctx: &Context) -> Result<bool, String> {
    validate_ref_inner(r, ctx, true)
}

fn validate_ref_inner(r: &str, ctx: &Context, allow_bare: bool) -> Result<bool, String> {
    let r = r.trim().trim_matches('`').trim();
    if r.is_empty() {
        return Err("空证据".to_string());
    }
    // file:路径
    if let Some(p) = r.strip_prefix("file:").or_else(|| r.strip_prefix("file：")) {
        let mut p = p.trim().trim_matches('`').trim_matches('"').trim();
        let expanded: String;
        if let Some(rest) = p.strip_prefix("~") {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
            expanded = format!("{home}{rest}");
            p = &expanded;
        }
        if p.is_empty() {
            return Err("file: 后面没给路径".to_string());
        }
        if Path::new(p).exists() {
            return Ok(false);
        }
        return Err(format!("文件不存在: {p}"));
    }
    // tool:工具名
    if let Some(n) = r.strip_prefix("tool:").or_else(|| r.strip_prefix("tool：")) {
        let name = n.trim().trim_matches('`').to_lowercase();
        if name.is_empty() {
            return Err("tool: 后面没给工具名".to_string());
        }
        if ctx.tools_ok.iter().any(|t| t.to_lowercase() == name) {
            return Ok(false);
        }
        return Err(format!("本轮没有成功调用过工具 {name}"));
    }
    // output:/输出：片段
    if let Some(s) = r
        .strip_prefix("output:")
        .or_else(|| r.strip_prefix("output："))
        .or_else(|| r.strip_prefix("输出:"))
        .or_else(|| r.strip_prefix("输出："))
    {
        let snip = s.trim().trim_matches('`').trim_matches('"');
        if snippet_in_results(snip, ctx.tool_results) {
            return Ok(true);
        }
        return Err(format!("片段不在本轮任何工具输出里: {}", clip(snip, 40)));
    }
    // "片段" / 「片段」 / `片段`
    if let Some(snip) = quoted_fragment(r) {
        if snippet_in_results(snip, ctx.tool_results) {
            return Ok(true);
        }
        return Err(format!("片段不在本轮任何工具输出里: {}", clip(snip, 40)));
    }
    // 兜底：模型直接把本轮输出的原文贴进证据（既没加引号也没写 output: 前缀）——只要原文确实在
    // 本轮工具输出里就认，按片段型证据计（2026-12-28 pv13：证据写裸的 ok  \tpaasio\t1.008s）
    if allow_bare && snippet_in_results(r, ctx.tool_results) {
        return Ok(true);
    }
    Err(format!(
        "证据格式无法识别: {}（只支持 file:路径 / tool:工具名 / \"输出片段\"）",
        clip(r, 60)
    ))
}

/// 校验整段最终答复：带块 → 解析每条「需求 | 证据」并逐条验证据；不带块 → found=false
pub fn check(text: &str, ctx: &Context) -> Outcome {
    let Some((stripped, inner)) = extract_block(text) else {
        return Outcome {
            found: false,
            stripped: text.trim().to_string(),
            ..Default::default()
        };
    };
    let mut out = Outcome {
        found: true,
        ok: true,
        stripped,
        ..Default::default()
    };
    // 先把折行的证据并回上一条（模型引用的输出片段里常带换行，如「test result: ok. 9 passed\n0 ignored」）
    let mut merged: Vec<String> = Vec::new();
    for raw in inner.lines() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let has_sep = t.contains('|') || t.contains('｜');
        if !has_sep {
            if let Some(last) = merged.last_mut() {
                last.push(' ');
                last.push_str(t);
                continue;
            }
        }
        merged.push(t.to_string());
    }
    let mut n = 0usize;
    let mut any_snippet = false;
    for raw in merged.iter().map(|s| s.as_str()) {
        let line = raw.trim().trim_start_matches(['-', '*', '•', '+']).trim();
        if line.is_empty() {
            continue;
        }
        n += 1;
        let parts: Vec<&str> = line.split(|c| c == '|' || c == '｜').collect();
        if parts.len() < 2 {
            out.ok = false;
            out.errors
                .push(format!("第{n}行格式不对（要「需求：… | 证据：…」）: {}", clip(line, 60)));
            continue;
        }
        let need = strip_key(parts[0].trim(), &["需求", "need", "requirement"]);
        let ev_all = parts[1..].join("|");
        let ev = strip_key(ev_all.trim(), &["证据", "evidence"]);
        if need.is_empty() {
            out.ok = false;
            out.errors.push(format!("第{n}行需求为空"));
            continue;
        }
        if ev.is_empty() {
            out.ok = false;
            out.errors.push(format!("第{n}行缺证据（需求：{}）", clip(need, 40)));
            continue;
        }
        // 按分号拆成多条证据；但引号内的分号是片段的一部分，不拆
        for r in split_refs(&ev) {
            let r = r.trim();
            if r.is_empty() {
                continue;
            }
            match validate_ref(r, ctx) {
                Ok(is_snippet) => {
                    if is_snippet {
                        any_snippet = true;
                    }
                }
                Err(e) => {
                    out.ok = false;
                    out.errors
                        .push(format!("第{n}行证据不成立（{}）：{e}", clip(need, 30)));
                }
            }
        }
    }
    out.count = n;
    if n == 0 {
        out.ok = false;
        out.errors.push("证据块是空的（至少要一行「需求：… | 证据：…」）".to_string());
    }
    if out.ok && claims_verification(&out.stripped) && !any_snippet {
        out.ok = false;
        out.errors.push(
            "正文声称编译/测试/验证通过，但证据块里只有工具名/文件，没有引用本轮命令输出的原文片段——只写 tool:xxx 不算数，把能证明通过的那行输出（如「test result: ok」）原样引用进证据"
                .to_string(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_ok() -> (HashSet<String>, Vec<String>) {
        let mut ok = HashSet::new();
        ok.insert("terminal".to_string());
        ok.insert("write_text_file".to_string());
        (ok, vec!["total 42 files\nok".to_string(), "已写入 /tmp/x".to_string()])
    }

    #[test]
    fn valid_block_is_stripped_and_all_refs_pass() {
        let dir = std::env::temp_dir().join(format!("lyzbot_ev_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out.txt");
        std::fs::write(&file, "hi").unwrap();
        let (ok, results) = ctx_ok();
        let text = format!(
            "已完成两件事。\n<evidence>\n- 需求：统计文件数 | 证据：tool:terminal\n- 需求：写出 out.txt | 证据：file:{}\n- 需求：确认计数 42 | 证据：\"total 42\"\n</evidence>",
            file.display()
        );
        let o = check(&text, &Context { tool_results: &results, tools_ok: &ok });
        assert!(o.found && o.ok, "errors={:?}", o.errors);
        assert_eq!(o.count, 3);
        assert!(o.stripped.contains("已完成两件事"));
        assert!(!o.stripped.contains("<evidence>") && !o.stripped.contains("需求"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_refs_reported() {
        let (ok, results) = ctx_ok();
        let c = Context { tool_results: &results, tools_ok: &ok };
        // 文件不存在
        let t1 = "好了<evidence>\n- 需求：导出 | 证据：file:/no/such/file_xyz\n</evidence>";
        let o = check(t1, &c);
        assert!(o.found && !o.ok && o.errors[0].contains("文件不存在"));
        // 工具本轮没成功过
        let t2 = "好了<evidence>\n- 需求：导出 | 证据：tool:web_fetch\n</evidence>";
        let o = check(t2, &c);
        assert!(!o.ok && o.errors[0].contains("没有成功调用过"));
        // 片段不在输出里
        let t3 = "好了<evidence>\n- 需求：核对 | 证据：\"count=999\"\n</evidence>";
        let o = check(t3, &c);
        assert!(!o.ok && o.errors[0].contains("不在本轮"));
        // 格式不对 / 空证据 / 空块
        let t4 = "好了<evidence>\n这行没有分隔符\n</evidence>";
        assert!(!check(t4, &c).ok);
        let t5 = "好了<evidence>\n- 需求：x | 证据：\n</evidence>";
        assert!(!check(t5, &c).ok);
        let t6 = "好了<evidence>\n</evidence>";
        assert!(!check(t6, &c).ok);
        // 越界：无法识别的证据形
        let t7 = "好了<evidence>\n- 需求：x | 证据：我觉得没问题\n</evidence>";
        assert!(!check(t7, &c).ok);
    }

    #[test]
    fn curly_quotes_and_bare_snippet_accepted() {
        let (ok, results) = ctx_ok();
        let c = Context { tool_results: &results, tools_ok: &ok };
        // 全角弯引号（2026-12-28 pv13 误伤原文）
        let t1 = "测试通过。<evidence>\n- 需求：验证编译与测试通过 | 证据：“total 42 files”\n</evidence>";
        let o = check(t1, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 带 tab 的原文片段（pv13 真实文本）经空白规整后匹配
        let ok2 = ok.clone();
        let res2 = vec!["ok  \tpaasio\t1.008s\n".to_string()];
        let c2 = Context { tool_results: &res2, tools_ok: &ok2 };
        let t1b = "测试通过。<evidence>\n- 需求：验证编译与测试通过 | 证据：“ok  \tpaasio\t1.008s”\n</evidence>";
        let o = check(t1b, &c2);
        assert!(o.ok, "errors={:?}", o.errors);
        // 裸原文（没引号没前缀）也在输出里 → 认
        let t2 = "测试通过。<evidence>\n- 需求：验证编译与测试通过 | 证据：total 42 files\n</evidence>";
        let o = check(t2, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 裸原文不在输出里 → 仍不通过
        let t3 = "好了<evidence>\n- 需求：x | 证据：total 99 files\n</evidence>";
        assert!(!check(t3, &c).ok);
    }

    #[test]
    fn multiline_quote_and_output_marker_tolerated() {
        let ok = HashSet::from(["terminal".to_string()]);
        let results = vec!["test result: ok. 9 passed\n0 ignored\n".to_string()];
        let c = Context { tool_results: &results, tools_ok: &ok };
        // 证据行里引用的输出片段自带换行（折行）
        let t1 = "测试通过。<evidence>\n- 需求：验证 | 证据：本轮命令输出「test result: ok. 9 passed\n0 ignored」\n</evidence>";
        let o = check(t1, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 「本轮 … 输出 ok（说明）」：输出标记后的尾巴按片段认
        let t2 = "测试通过。<evidence>\n- 需求：验证 | 证据：本轮 cargo run 输出 ok（fizz_buzz 示例）\n</evidence>";
        let o = check(t2, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 尾巴也不在输出里 → 仍不通过
        let t3 = "好了<evidence>\n- 需求：x | 证据：本轮 cargo run 输出 zzzqqq（说明）\n</evidence>";
        assert!(!check(t3, &c).ok);
    }

    #[test]
    fn semicolon_inside_quote_kept_whole() {
        let ok = HashSet::from(["terminal".to_string()]);
        // 模型把输出里的换行写成「; 」
        let results = vec!["test result: ok. 9 passed\n0 ignored\n".to_string()];
        let c = Context { tool_results: &results, tools_ok: &ok };
        let t1 = "测试通过。<evidence>\n- 需求：验证 | 证据：本轮命令输出「test result: ok. 9 passed; 0 ignored」\n</evidence>";
        let o = check(t1, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 真正的多条证据（分号分隔）照旧逐条校验
        let (ok2, res2) = ctx_ok();
        let c2 = Context { tool_results: &res2, tools_ok: &ok2 };
        let t2 = "完成<evidence>\n- 需求：两项 | 证据：tool:terminal; \"total 42\"\n</evidence>";
        assert!(check(t2, &c2).ok);
        // 分号后是垃圾 → 仍不通过
        let t3 = "完成<evidence>\n- 需求：两项 | 证据：tool:terminal; 我觉得没问题\n</evidence>";
        assert!(!check(t3, &c2).ok);
    }

    #[test]
    fn trailing_notes_tolerated() {
        let dir = std::env::temp_dir().join(format!("lyzbot_ev_note_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("q.txt");
        std::fs::write(&file, "hi").unwrap();
        let (ok, results) = ctx_ok();
        let c = Context { tool_results: &results, tools_ok: &ok };
        // 括号说明：file:/path（…）
        let t1 = format!(
            "完成<evidence>\n- 需求：写入 | 证据：file:{}（本轮 write_text_file 返回「已写入」）\n</evidence>",
            file.display()
        );
        let o = check(&t1, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 逗号说明：tool:terminal，本轮输出…
        let t2 = "完成<evidence>\n- 需求：跑命令 | 证据：tool:terminal，本轮成功执行 find …\n</evidence>";
        let o = check(t2, &c);
        assert!(o.ok, "errors={:?}", o.errors);
        // 空格说明 + 大小写
        let t3 = "完成<evidence>\n- 需求：跑命令 | 证据：tool:Terminal 输出 42\n</evidence>";
        assert!(check(t3, &c).ok);
        // 幻觉工具名 + 说明 仍必须失败
        let t4 = "完成<evidence>\n- 需求：跑命令 | 证据：tool:web_fetch（我其实调过）\n</evidence>";
        let o = check(t4, &c);
        assert!(!o.ok && o.errors[0].contains("没有成功调用过"));
        // 不存在的路径 + 说明 仍必须失败
        let t5 = "完成<evidence>\n- 需求：x | 证据：file:/no/such/file（其实存在）\n</evidence>";
        assert!(!check(t5, &c).ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verification_claim_needs_snippet() {
        let (ok, results) = ctx_ok();
        let c = Context { tool_results: &results, tools_ok: &ok };
        // 声称「测试通过」却只写 tool:terminal → 不通过
        let t1 = "实现好了，测试通过。<evidence>\n- 需求：实现 | 证据：tool:terminal\n</evidence>";
        let o = check(t1, &c);
        assert!(o.found && !o.ok && o.errors.iter().any(|e| e.contains("原文片段")), "errors={:?}", o.errors);
        // 同一宣称 + 引用了本轮输出片段 → 通过
        let t2 = "实现好了，测试通过。<evidence>\n- 需求：实现 | 证据：tool:terminal；\"total 42\"\n</evidence>";
        assert!(check(t2, &c).ok);
        // 没有验证类宣称时，tool: 证据照旧通过
        let t3 = "写好了。<evidence>\n- 需求：写文件 | 证据：tool:write_text_file\n</evidence>";
        assert!(check(t3, &c).ok);
        // claims_verification 词表
        assert!(claims_verification("已编译并验证了示例"));
        assert!(claims_verification("all tests pass"));
        assert!(claims_verification("BUILD SUCCESSFUL"));
        assert!(!claims_verification("实现思路说明"));
    }

    #[test]
    fn multiple_refs_and_missing_block() {
        let (ok, results) = ctx_ok();
        let c = Context { tool_results: &results, tools_ok: &ok };
        let t = "好的<evidence>\n- 需求：两项 | 证据：tool:terminal；\"已写入 /tmp/x\"\n</evidence>";
        assert!(check(t, &c).ok);
        // 不带块 → found=false，原文保留
        let o = check("普通回答，没有块", &c);
        assert!(!o.found && o.stripped == "普通回答，没有块");
        // 完成措辞识别
        assert!(looks_like_done_claim("已修复该问题"));
        assert!(looks_like_done_claim("搞定了"));
        assert!(!looks_like_done_claim("你好，今天天气不错"));
        // 无工具调用那轮的严格词表：明确操作声称命中；进度汇报/纯问答不误伤
        assert!(looks_like_operation_claim("APGp1 的 160 个样本已上传完成，全部核对通过"));
        assert!(looks_like_operation_claim("已修改 data_source"));
        assert!(!looks_like_operation_claim("进展：一半已处理，继续"));
        assert!(!looks_like_operation_claim("定时任务完成"));
        assert!(!looks_like_operation_claim("父回复完成"));
        assert!(!looks_like_operation_claim("搞定了"));
        // extract_block 不配对 → None
        assert!(extract_block("开始 <evidence> 没结束").is_none());
        // 正文引用里带 <evidence> 字面量：优先取收尾在末尾的那块，不吞掉正文
        let t2 = "说明：工具输出里出现过 <evidence>假块</evidence> 的示例。\n真正的总结。\n<evidence>\n- 需求：x | 证据：tool:terminal\n</evidence>";
        let (stripped2, inner2) = extract_block(t2).unwrap();
        assert!(inner2.contains("需求：x"), "应取末尾块: {inner2}");
        assert!(stripped2.contains("真正的总结"), "{stripped2}");
        assert!(stripped2.contains("假块"), "引用里的字面量不该被剥掉: {stripped2}");
        // 没有贴末尾的块 → 退回最后一个配对块
        let t3 = "前 <evidence>甲</evidence> 中 <evidence>乙</evidence> 后";
        let (_, inner3) = extract_block(t3).unwrap();
        assert_eq!(inner3, "乙");
    }

    #[test]
    fn strip_trailing_block_only_when_at_end() {
        // 末尾块（含尾随空白）→ 剥掉
        let t = "总结正文。\n\n<evidence>\n- 需求：x | 证据：tool:terminal\n</evidence>\n";
        assert_eq!(strip_trailing_block(t).unwrap(), "总结正文。");
        // 块在正文中间（讲解格式/代码示例）→ 不动
        let mid = "格式是：\n<evidence>\n- 需求：x | 证据：tool:y\n</evidence>\n然后继续写正文。";
        assert!(strip_trailing_block(mid).is_none());
        // 无块 → None
        assert!(strip_trailing_block("普通文本").is_none());
        // 多个块：后面的在末尾 → 剥掉末尾那块，中间那块保留
        let two = "开头 <evidence>甲</evidence> 中间\n<evidence>乙</evidence>  ";
        let s = strip_trailing_block(two).unwrap();
        assert!(s.contains("<evidence>甲</evidence>"), "{s}");
        assert!(!s.contains("乙"), "{s}");
    }
}
