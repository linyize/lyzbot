//! 内置（native）工具：编译进二进制、进程内直接执行的工具，不起 Python 子进程。
//!
//! 覆盖范围（v0.5.12 起）：read_file / find_files / search_files / web_search / ssh_exec /
//! approve_echo / macos（仅 macOS 注册）。
//!
//! 优先级：同名工具内置优先——`~/.lyzbot/tools/<name>.json` 里同名的 JSON 模板会被忽略
//! （`ToolRegistry::discover` 打 info 日志），旧安装的 JSON/Python 残留可删。
//!
//! 审批（needs_approval）/ deferred / 并行策略 / 子代理可见性 与 JSON 工具一致：
//! 这些都由 `ToolDef` 字段驱动，native 工具就是普通 `ToolDef`（`native: true`，不走子进程协议）。

use crate::tools::ToolDef;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

#[cfg_attr(not(test), allow(dead_code))]
pub const NATIVE_NAMES: &[&str] = &[
    "read_file",
    "find_files",
    "search_files",
    "web_search",
    "ssh_exec",
    "approve_echo",
    "macos",
    "record_lesson",
];

/// 内置工具的 ToolDef 列表（macos 只在 macOS 目标上注册）
pub fn defs() -> Vec<ToolDef> {
    let mut v = vec![
        ToolDef {
            name: "read_file".into(),
            description: "读取文本文件，返回带行号内容（offset/limit 分页）。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "文件绝对路径"},
                    "offset": {"type": "integer", "description": "起始行号（1 起），默认 1"},
                    "limit": {"type": "integer", "description": "最多读多少行，默认 200"}
                },
                "required": ["path"]
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "find_files".into(),
            description: "按文件名关键词或扩展名搜索本地文件，返回绝对路径列表（每行带文件大小）。用于需要找某个 txt/md/图片等文件时。最多递归 8 层子目录（更深的文件找不到，需要时对更深目录直接用 search_files target=files 或 terminal）。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "keyword": {"type": "string", "description": "文件名包含的关键词（不区分大小写），可省略"},
                    "ext": {"type": "string", "description": "扩展名，如 txt、md、jpg，可省略"},
                    "dirs": {"type": "array", "items": {"type": "string"}, "description": "搜索目录列表，默认 ~ 和 /tmp"},
                    "max": {"type": "integer", "description": "最多返回条数，默认 20"}
                }
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "search_files".into(),
            description: "搜索文件内容（正则/字面量，rg -n；无 rg 时内置实现同样支持正则，非法正则退回字面量）或按文件名关键词找文件（target=files，支持 glob 参数）。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "内容搜索的正则，或 target=files 时的文件名关键词"},
                    "path": {"type": "string", "description": "搜索根目录，默认 ~"},
                    "target": {"type": "string", "description": "content（默认）或 files"},
                    "glob": {"type": "string", "description": "文件过滤 glob，如 *.py"},
                    "limit": {"type": "integer", "description": "最多返回行数，默认 50"}
                },
                "required": ["pattern"]
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "web_search".into(),
            description: "联网搜索网页（DeepSeek 搜索 API），返回标题/URL/摘要，可选返回正文。支持搜索语法: site:domain, -site:, OR, lang:zh, after:2025, before:2025-06。按成功请求计费(5元/千次)，非必要不滥用。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "搜索词，支持 site:/OR/lang:/after:/before: 语法"},
                    "count": {"type": "integer", "description": "返回条数 1-50，默认 10"},
                    "need_content": {"type": "boolean", "description": "是否返回网页正文（每条截断 4000 字符），默认 false；只看摘要时别开"},
                    "ori_question": {"type": "string", "description": "用户原始问题（可选，帮助理解搜索意图）"}
                },
                "required": ["query"]
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "ssh_exec".into(),
            description: "在「已登记」的远端机器（<data_dir>/machines.json 里的 id）上执行一条 shell 命令，返回 stdout+stderr 合并输出。未登记的机器一律拒绝。带退出码与耗时。常用于服务器巡检/部署/看日志（先看 systemctl status → journalctl -n 100 → 改前备份 → 重启 → 验证）。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "host": {"type": "string", "description": "机器 id（machines.json 里登记的，如 vps1），不是任意 hostname"},
                    "command": {"type": "string", "description": "要在远端执行的 shell 命令（sh -c）"},
                    "timeout": {"type": "integer", "description": "超时秒数，默认 60，最大 600"},
                    "cwd": {"type": "string", "description": "远端工作目录（可选，等价 cd <cwd> && command）"}
                },
                "required": ["host", "command"]
            }),
            command: vec![],
            needs_approval: true,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "approve_echo".into(),
            description: "审批流程测试工具：执行前必须用户确认（「是/否」）。实际只把参数回显，安全无害。用户说「测试审批」时调用它。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"x": {"type": "string", "description": "要回显的文字"}},
                "required": ["x"]
            }),
            command: vec![],
            needs_approval: true,
            deferred: true,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
        ToolDef {
            name: "record_lesson".into(),
            description: "把这轮踩的坑记成一条「经验教训」（跨集群共享的故障志，持久化到 <data_dir>/lessons/，集群可拉取导出）：写清现象/经过/根因/修法。同 title 再记录 = 更新同一条（只传要补的字段，其余沿用旧值，例如之后补 fix 或改 status=fixed）。踩了有教学价值的坑（绕了半天才定位、换方案才修好、环境/版本陷阱、工具/命令的坑）就记，别只留在会话里。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "一句话标题（同 title 归一化后为同一条；必填）"},
                    "symptom": {"type": "string", "description": "现象：报错/表现是什么"},
                    "process": {"type": "string", "description": "经过：怎么排查的、试了什么、哪条路走不通"},
                    "root_cause": {"type": "string", "description": "分析/根因：为什么"},
                    "fix": {"type": "string", "description": "结论/修法/绕过方案"},
                    "status": {"type": "string", "enum": ["open", "fixed", "workaround", "wontfix"], "description": "当前状态（默认 open；已解决就 fixed）"},
                    "severity": {"type": "string", "enum": ["low", "medium", "high"], "description": "严重度（默认 medium）"},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "标签（最多 8 个）"},
                    "fingerprint": {"type": "string", "description": "可选：关联 incidents 的 12 位指纹（lyzbot incidents 里看得到）"},
                    "session": {"type": "string", "description": "可选：会话标识（会脱敏成前缀）"}
                },
                "required": ["title"]
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        },
    ];
    if cfg!(target_os = "macos") {
        v.push(ToolDef {
            name: "macos".into(),
            description: "macOS 原生系统能力（仅 macOS 可用，其它系统报错）。action: clipboard_get 读剪贴板 / clipboard_set 写剪贴板 / notify 发系统通知 / say 离线语音合成生成 aiff 文件 / mdfind Spotlight 搜索文件 / open 用默认程序打开文件或 URL。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["clipboard_get", "clipboard_set", "notify", "say", "mdfind", "open"],
                        "description": "要做的操作"
                    },
                    "text": {"type": "string", "description": "clipboard_set：写入剪贴板的文本；say：要朗读的文本"},
                    "title": {"type": "string", "description": "notify：通知标题（默认 lyzbot）"},
                    "message": {"type": "string", "description": "notify：通知正文"},
                    "subtitle": {"type": "string", "description": "notify：副标题（可选）"},
                    "sound": {"type": "string", "description": "notify：提示音名，如 Glass / Ping（可选）"},
                    "voice": {"type": "string", "description": "say：语音名，如 Tingting（可选，默认系统语音）"},
                    "rate": {"type": "integer", "description": "say：语速（词/分钟，可选）"},
                    "query": {"type": "string", "description": "mdfind：Spotlight 搜索词"},
                    "only_in": {"type": "string", "description": "mdfind：限定目录（可选，支持 ~）"},
                    "limit": {"type": "integer", "description": "mdfind：最多返回条数（默认 20，上限 200）"},
                    "target": {"type": "string", "description": "open：文件路径或 URL"},
                    "app": {"type": "string", "description": "open：指定打开的程序名，如 Preview / Safari（可选）"}
                },
                "required": ["action"]
            }),
            command: vec![],
            needs_approval: false,
            deferred: false,
            mcp: None,
            protocol: crate::tools::TOOL_PROTOCOL,
            native: true,
        });
    }
    v
}

/// 执行内置工具。Ok(text) = 成功文本；Err(msg) = 失败原因（调用方包成「工具 X 返回失败: msg」）
pub async fn call(name: &str, args: &Value) -> Result<String, String> {
    match name {
        "read_file" => read_file(args),
        "find_files" => {
            let a = args.clone();
            tokio::task::spawn_blocking(move || find_files(&a))
                .await
                .map_err(|e| format!("find_files 线程失败: {e}"))?
        }
        "search_files" => search_files(args).await,
        "web_search" => web_search(args).await,
        "ssh_exec" => ssh_exec(args).await,
        "approve_echo" => Ok(format!(
            "已执行危险操作（测试）：{}",
            sarg(args, "x")
        )),
        "macos" => macos(args).await,
        "record_lesson" => record_lesson(args),
        _ => Err(format!("未知内置工具: {name}")),
    }
}

// ───────────────────────── 通用小工具 ─────────────────────────

fn sarg<'a>(args: &'a Value, k: &str) -> &'a str {
    args.get(k).and_then(|v| v.as_str()).unwrap_or("")
}

fn iarg(args: &Value, k: &str) -> Option<i64> {
    args.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        if p == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = p.strip_prefix("~/") {
            return PathBuf::from(home).join(rest.trim_start_matches('/'));
        }
    }
    PathBuf::from(p)
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// PATH 里找可执行文件（对应 Python shutil.which）。Windows 下按 PATHEXT 补 .exe 等后缀
pub fn which(prog: &str) -> Option<String> {
    if prog.contains('/') || prog.contains('\\') {
        let p = Path::new(prog);
        return if is_executable(p) { Some(prog.to_string()) } else { None };
    }
    let path = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: Vec<String> = {
        let pe = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut v = vec![String::new()];
        v.extend(
            pe.split(';')
                .map(|e| e.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty()),
        );
        v
    };
    #[cfg(not(windows))]
    let exts: Vec<String> = vec![String::new()];
    for d in std::env::split_paths(&path) {
        for ext in &exts {
            let c = d.join(format!("{prog}{ext}"));
            if is_executable(&c) {
                return Some(c.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// 按字符数截取头尾（char 安全）
fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        return s.to_string();
    }
    s.chars().skip(total - n).collect()
}

fn head_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ───────────────────────── read_file ─────────────────────────

fn read_file(args: &Value) -> Result<String, String> {
    let path = sarg(args, "path");
    let offset = iarg(args, "offset").filter(|n| *n > 0).unwrap_or(1) as usize;
    let limit = iarg(args, "limit").filter(|n| *n > 0).unwrap_or(200).min(2000) as usize;
    const MAX_CHARS: usize = 60000;
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("文件不存在: {path}"));
    }
    if p.is_dir() {
        return Err(format!("是目录不是文件: {path}"));
    }
    let bytes = std::fs::read(p).map_err(|e| format!("读取失败: {e}"))?;
    let content = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let total = lines.len();
    let start = offset - 1;
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    if start < total {
        for (i, ln) in lines[start..(start + limit).min(total)].iter().enumerate() {
            let row = format!("{}|{}", start + i + 1, ln.trim_end_matches('\n'));
            let n = row.chars().count();
            if used + n > MAX_CHARS {
                out.push("…[输出超限，已截断；用 offset/limit 翻页]".to_string());
                break;
            }
            out.push(row);
            used += n;
        }
    }
    if out.is_empty() {
        out.push("（offset 超出文件范围）".to_string());
    }
    out.push(format!("[共 {total} 行]"));
    Ok(out.join("\n"))
}

// ───────────────────────── find_files ─────────────────────────

fn find_files(args: &Value) -> Result<String, String> {
    let keyword = sarg(args, "keyword").to_lowercase();
    let ext_raw = sarg(args, "ext").to_lowercase();
    let ext = ext_raw.trim_start_matches('.');
    let mut dirs: Vec<String> = args
        .get("dirs")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if dirs.is_empty() {
        dirs = vec!["~".to_string(), std::env::temp_dir().to_string_lossy().to_string()];
    }
    let maxn = iarg(args, "max").filter(|n| *n > 0).unwrap_or(20) as usize;
    const SKIP: &[&str] = &[
        ".cache", ".git", ".config", ".local", ".hermes", ".lyzbot", "target", "node_modules",
        "__pycache__", ".venv", "venv", ".rustup", ".cargo", "snap",
    ];
    let mut found: Vec<PathBuf> = Vec::new();
    'outer: for root in &dirs {
        let root = expand_tilde(root);
        if !root.is_dir() {
            continue;
        }
        let mut stack: Vec<(PathBuf, usize)> = vec![(root, 0)];
        while let Some((dir, lvl)) = stack.pop() {
            if found.len() >= 60 {
                break 'outer;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            let mut subdirs: Vec<(PathBuf, usize)> = Vec::new();
            for e in entries {
                if found.len() >= 60 {
                    break;
                }
                let fname = e.file_name().to_string_lossy().to_string();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    if lvl < 8 && !fname.starts_with('.') && !SKIP.contains(&fname.as_str()) {
                        subdirs.push((e.path(), lvl + 1));
                    }
                    continue;
                }
                let fe = if fname.contains('.') {
                    fname.rsplit('.').next().unwrap_or("").to_lowercase()
                } else {
                    String::new()
                };
                if !ext.is_empty() && fe != ext {
                    continue;
                }
                if !keyword.is_empty() && !fname.to_lowercase().contains(&keyword) {
                    continue;
                }
                found.push(e.path());
            }
            for s in subdirs.into_iter().rev() {
                stack.push(s);
            }
        }
    }
    found.truncate(maxn);
    if found.is_empty() {
        return Ok("（未找到匹配文件）".to_string());
    }
    let lines: Vec<String> = found
        .iter()
        .map(|p| match std::fs::metadata(p) {
            Ok(m) => format!("{}\t{} 字节", p.display(), m.len()),
            Err(_) => format!("{}", p.display()),
        })
        .collect();
    Ok(lines.join("\n"))
}

// ───────────────────────── search_files ─────────────────────────

async fn search_files(args: &Value) -> Result<String, String> {
    let pattern = sarg(args, "pattern");
    if pattern.is_empty() {
        return Err("pattern 不能为空".to_string());
    }
    let path_arg = {
        let p = sarg(args, "path");
        if p.is_empty() { "~".to_string() } else { p.to_string() }
    };
    let path = if path_arg == "~" || path_arg.starts_with("~/") {
        expand_tilde(&path_arg).to_string_lossy().to_string()
    } else {
        path_arg
    };
    let target = {
        let t = sarg(args, "target");
        if t.is_empty() { "content".to_string() } else { t.to_string() }
    };
    let limit = iarg(args, "limit").filter(|n| *n > 0).unwrap_or(50).min(200) as usize;
    let glob = args.get("glob").and_then(|v| v.as_str());
    let rg = which("rg");
    // target=files 恒走纯 Rust 实现：Windows 自带同名 find.exe（文本查找工具）不是 POSIX find，
    // 不能靠 which("find") 判断可用性；内容模式 rg 优先，否则纯 Rust（同样支持正则/字面量）
    if target == "files" || rg.is_none() {
        let lines = native_search(&path, pattern, &target, glob);
        return Ok(format_search_lines(lines, limit));
    }
    let (prog, pargs): (String, Vec<String>) = {
        let rg = rg.expect("上面已保证 rg 存在");
        let mut a: Vec<String> = vec!["-n".into(), "--no-heading".into(), pattern.to_string(), path.clone()];
        if let Some(g) = glob {
            a.push("--glob".into());
            a.push(g.to_string());
        }
        (rg, a)
    };
    let out = tokio::process::Command::new(&prog)
        .args(&pargs)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("{prog} 启动失败: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Ok("（无匹配）".to_string());
    }
    Ok(format_search_lines(
        lines.iter().map(|s| s.to_string()).collect(),
        limit,
    ))
}

fn format_search_lines(lines: Vec<String>, limit: usize) -> String {
    if lines.is_empty() {
        return "（无匹配）".to_string();
    }
    let extra = if lines.len() > limit {
        format!("\n…[共 {} 条，仅显示前 {limit}]", lines.len())
    } else {
        String::new()
    };
    format!("{}{extra}", lines[..limit.min(lines.len())].join("\n"))
}

/// 简易通配符匹配（* / ?），大小写敏感
pub(crate) fn glob_match(pat: &str, s: &str) -> bool {
    fn m(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') => (0..=s.len()).any(|i| m(&p[1..], &s[i..])),
            Some('?') => !s.is_empty() && m(&p[1..], &s[1..]),
            Some(c) => !s.is_empty() && s[0] == *c && m(&p[1..], &s[1..]),
        }
    }
    let p: Vec<char> = pat.chars().collect();
    let sc: Vec<char> = s.chars().collect();
    m(&p, &sc)
}

/// 行匹配器：pattern 能编译成正则就按正则（与 rg/grep 语义一致），非法正则退回字面量
enum LineMatcher {
    Regex(regex_automata::meta::Regex),
    Literal(String),
}

impl LineMatcher {
    fn new(pattern: &str) -> Self {
        match regex_automata::meta::Regex::new(pattern) {
            Ok(re) => Self::Regex(re),
            Err(_) => Self::Literal(pattern.to_string()),
        }
    }
    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(line.as_bytes()),
            Self::Literal(s) => line.contains(s),
        }
    }
}

/// 纯 Rust 搜索（不依赖 rg/grep/find）：跳过隐藏项与 .git；内容模式按行匹配（正则优先，非法则字面量）
fn native_search(root: &str, pattern: &str, target: &str, glob: Option<&str>) -> Vec<String> {
    let matcher = if target == "files" { None } else { Some(LineMatcher::new(pattern)) };
    fn walk(
        dir: &std::path::Path,
        pattern: &str,
        matcher: Option<&LineMatcher>,
        target: &str,
        glob: Option<&str>,
        out: &mut Vec<String>,
        depth: usize,
    ) {
        if depth > 40 || out.len() > 5000 {
            return;
        }
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let p = e.path();
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_dir() {
                walk(&p, pattern, matcher, target, glob, out, depth + 1);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let ps = p.to_string_lossy().to_string();
            if target == "files" {
                let hit = match glob {
                    Some(g) => glob_match(g, &name),
                    None => name.to_lowercase().contains(&pattern.to_lowercase()),
                };
                if hit {
                    out.push(ps);
                }
            } else {
                if let Some(g) = glob {
                    if !glob_match(g, &name) {
                        continue;
                    }
                }
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    for (i, line) in txt.lines().enumerate() {
                        let hit = match matcher {
                            Some(m) => m.is_match(line),
                            None => line.contains(pattern),
                        };
                        if hit {
                            out.push(format!("{ps}:{}:{line}", i + 1));
                            if out.len() > 5000 {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(std::path::Path::new(root), pattern, matcher.as_ref(), target, glob, &mut out, 0);
    out
}

// ───────────────────────── web_search ─────────────────────────

async fn web_search(args: &Value) -> Result<String, String> {
    let query = sarg(args, "query").trim().to_string();
    if query.is_empty() {
        return Err("query 不能为空".to_string());
    }
    let count = iarg(args, "count").filter(|n| *n > 0).unwrap_or(10).min(50);
    let need_content = args.get("need_content").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut payload = json!({"query": query, "count": count});
    if need_content {
        payload["need_content"] = json!(true);
    }
    if let Some(oq) = args.get("ori_question").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        payload["ori_question"] = json!(oq);
    }
    let (key, base) = {
        let mut key = String::new();
        let mut base = "https://api.deepseek.com".to_string();
        if let Ok(cfg) = crate::config::Config::load() {
            if !cfg.model.api_key.is_empty() {
                key = cfg.model.api_key.clone();
            }
            if !cfg.model.api_base.is_empty() {
                base = cfg.model.api_base.clone();
            }
        }
        if key.is_empty() {
            key = std::env::var("DEEPSEEK_API_KEY").unwrap_or_default();
        }
        let mut base = base.trim_end_matches('/').to_string();
        if base.ends_with("/v1") {
            let n = base.len() - 3;
            base.truncate(n);
        }
        (key, base)
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("搜索失败: {e}"))?;
    let resp = client
        .post(format!("{base}/v1/tools/search"))
        .header("Authorization", format!("Bearer {key}"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("搜索失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("搜索失败 HTTP {}: {}", status.as_u16(), head_chars(&body, 500)));
    }
    let data: Value = resp.json().await.map_err(|e| format!("搜索失败: {e}"))?;
    let results = data
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if results.is_empty() {
        return Ok("（无搜索结果）".to_string());
    }
    let out: Vec<String> = results
        .iter()
        .enumerate()
        .map(|(i, it)| render_result_row(i + 1, it, need_content))
        .collect();
    let mut text = format!("[搜索: {query} | {} 条]\n{}", results.len(), out.join("\n\n"));
    if text.chars().count() > 30000 {
        text = format!(
            "{}\n…[输出超限已截断，可调小 count 或关 need_content]…\n{}",
            head_chars(&text, 15000),
            tail_chars(&text, 15000)
        );
    }
    Ok(text)
}

/// 单条搜索结果的渲染（与旧 web_search.py 输出格式逐字一致）
fn render_result_row(i: usize, it: &Value, need_content: bool) -> String {
    let gs = |k: &str| it.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let title = {
        let t = gs("title");
        if t.is_empty() { "(无标题)".to_string() } else { t }
    };
    let url = gs("url");
    let snip = {
        let s = gs("snippet");
        if s.is_empty() { gs("summary") } else { s }
    };
    let date = gs("date");
    let site = gs("site_name");
    let mut body = gs("content");
    let mut row: Vec<String> = vec![format!("{i}. {title}\n   {url}")];
    if !site.is_empty() || !date.is_empty() {
        let parts: Vec<&str> = [site.as_str(), date.as_str()]
            .into_iter()
            .filter(|x| !x.is_empty())
            .collect();
        row.push(format!("   [{}]", parts.join(" | ")));
    }
    if !snip.is_empty() {
        row.push(format!("   {snip}"));
    }
    if need_content && !body.is_empty() {
        const CAP: usize = 4000;
        if body.chars().count() > CAP {
            body = format!("{}\n…[截断]\n{}", head_chars(&body, CAP / 2), tail_chars(&body, CAP / 2));
        }
        row.push(format!("   ---\n   {}", body.replace('\n', "\n   ")));
    }
    row.join("\n")
}

// ───────────────────────── ssh_exec ─────────────────────────

fn machines_path() -> PathBuf {
    if let Some(p) = std::env::var_os("LYZBOT_MACHINES") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    crate::config::data_dir().join("machines.json")
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn ssh_truncate(text: &str, limit: usize) -> String {
    let n = text.chars().count();
    if n <= limit {
        return text.to_string();
    }
    let head = limit * 2 / 3;
    let tail = limit.saturating_sub(head + 80);
    format!(
        "{}\n…[输出过长 {n} 字符，中间已裁剪；缩小命令输出或分段查]…\n{}",
        head_chars(text, head),
        tail_chars(text, tail)
    )
}

async fn ssh_exec(args: &Value) -> Result<String, String> {
    let mid = sarg(args, "host").trim().to_string();
    let command = sarg(args, "command").trim().to_string();
    if mid.is_empty() || command.is_empty() {
        return Err("需要参数 host(机器id) 和 command".to_string());
    }
    let timeout_s = iarg(args, "timeout").filter(|n| *n > 0).unwrap_or(60).clamp(1, 600) as u64;

    let reg = machines_path();
    if !reg.is_file() {
        let example = json!([
            {"id": "vps1", "host": "1.2.3.4", "user": "root", "port": 22, "key": "~/.ssh/id_ed25519"},
            {"id": "nas", "host": "nas.lan"}
        ]);
        return Err(format!(
            "机器登记表不存在: {}\n先登记（只允许连这里列出的机器），例如写入：\n{}",
            reg.display(),
            serde_json::to_string_pretty(&example).unwrap_or_default()
        ));
    }
    let txt = std::fs::read_to_string(&reg).map_err(|e| format!("machines.json 解析失败: {e}"))?;
    let data: Value =
        serde_json::from_str(&txt).map_err(|e| format!("machines.json 解析失败: {e}"))?;
    let rows: Vec<Value> = match &data {
        Value::Array(a) => a.clone(),
        Value::Object(o) => match o.get("machines") {
            Some(Value::Array(a)) => a.clone(),
            _ => {
                return Err("machines.json 顶层应为 [{...}] 或 {\"machines\": [{...}]}".to_string());
            }
        },
        _ => return Err("machines.json 顶层应为 [{...}] 或 {\"machines\": [{...}]}".to_string()),
    };
    let mut map: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    for r in rows {
        let (Some(id), Some(host)) = (
            r.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()),
            r.get("host").and_then(|v| v.as_str()).filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        let _ = host;
        map.insert(id.to_string(), r);
    }
    let Some(m) = map.get(&mid) else {
        let known: Vec<&str> = map.keys().map(|s| s.as_str()).collect();
        let known = if known.is_empty() { "（空）".to_string() } else { known.join(", ") };
        return Err(format!(
            "机器「{mid}」未登记，拒绝连接。已登记: {known}。登记方式见 {}",
            reg.display()
        ));
    };
    let user = m
        .get("user")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| std::env::var("USER").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("USERNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let host = m.get("host").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let target = if user.is_empty() { host } else { format!("{user}@{host}") };

    let mut ssh_args: Vec<String> = vec![
        "-o".into(), "BatchMode=yes".into(),
        "-o".into(), "ConnectTimeout=10".into(),
        "-o".into(), "StrictHostKeyChecking=accept-new".into(),
        "-o".into(), "ServerAliveInterval=15".into(),
        "-o".into(), "ServerAliveCountMax=3".into(),
    ];
    if let Some(port) = m.get("port").filter(|v| !v.is_null()) {
        let ps = match port {
            Value::Number(n) => n.to_string(),
            Value::String(s) if !s.is_empty() => s.clone(),
            _ => String::new(),
        };
        if !ps.is_empty() {
            ssh_args.push("-p".into());
            ssh_args.push(ps);
        }
    }
    if let Some(key) = m.get("key").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        ssh_args.push("-i".into());
        ssh_args.push(expand_tilde(key).to_string_lossy().to_string());
    }
    let cwd = {
        let a = sarg(args, "cwd").trim().to_string();
        if a.is_empty() {
            m.get("cwd").and_then(|v| v.as_str()).unwrap_or("").trim().to_string()
        } else {
            a
        }
    };
    let remote = if cwd.is_empty() {
        command
    } else {
        format!("cd {} && {command}", sh_quote(&cwd))
    };
    ssh_args.push(target);
    ssh_args.push(remote);

    let t0 = Instant::now();
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(&ssh_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("本机没有 ssh 命令（装 openssh-client）".to_string())
        }
        Err(e) => return Err(format!("ssh_exec 失败: {e}")),
    };
    let out = match tokio::time::timeout(Duration::from_secs(timeout_s), child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("ssh_exec 失败: {e}")),
        Err(_) => {
            return Err(format!("[{mid}@ssh 超时 {timeout_s}s，进程已终止]").to_string());
        }
    };
    let dt = t0.elapsed().as_secs_f64();
    let mut raw = String::from_utf8_lossy(&out.stdout).to_string();
    raw.push_str(&String::from_utf8_lossy(&out.stderr));
    let text = ssh_truncate(raw.trim_end_matches('\n'), 55000);
    let rc = out.status.code().unwrap_or(-1);
    let head = format!("[{mid}@ssh exit={rc} {dt:.1}s]");
    let body = if text.is_empty() { head } else { format!("{head}\n{text}") };
    if rc == 0 {
        Ok(body)
    } else {
        Err(body)
    }
}

// ───────────────────────── macos ─────────────────────────

fn sysname() -> String {
    match std::env::consts::OS {
        "macos" => "Darwin".to_string(),
        "linux" => "Linux".to_string(),
        "windows" => "Windows".to_string(),
        other => other.to_string(),
    }
}

fn need_cmd(name: &str) -> Result<(), String> {
    if which(name).is_none() {
        return Err(format!("找不到系统命令 {name}（macOS 自带；请确认 PATH 含 /usr/bin）"));
    }
    Ok(())
}

/// 跑一个外部命令，带超时；返回 (exit_code, stdout, stderr)
async fn run_cmd(
    prog: &str,
    args: &[String],
    stdin_data: Option<&str>,
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let mut c = tokio::process::Command::new(prog);
    c.args(args)
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = c.spawn().map_err(|e| format!("{prog} 失败: {e}"))?;
    if let Some(d) = stdin_data {
        if let Some(mut si) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = si.write_all(d.as_bytes()).await;
            let _ = si.shutdown().await;
        }
    }
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => Ok((
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).to_string(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )),
        Ok(Err(e)) => Err(format!("{prog} 失败: {e}")),
        Err(_) => Err(format!("{prog} 超时")),
    }
}

async fn macos(args: &Value) -> Result<String, String> {
    let action = sarg(args, "action").trim().to_lowercase();
    if !matches!(
        action.as_str(),
        "clipboard_get" | "clipboard_set" | "notify" | "say" | "mdfind" | "open"
    ) {
        return Err("action 必须是 clipboard_get / clipboard_set / notify / say / mdfind / open".to_string());
    }
    let sys = sysname();
    if sys != "Darwin" {
        return Err(format!("macos 工具仅支持 macOS（当前系统: {sys}）"));
    }
    match action.as_str() {
        "clipboard_get" => {
            need_cmd("pbpaste")?;
            let (rc, out, err) = run_cmd("pbpaste", &[], None, Duration::from_secs(10))
                .await
                .map_err(|e| format!("pbpaste 失败: {e}"))?;
            if rc != 0 {
                return Err(format!("pbpaste 退出码 {rc}: {}", err.trim()));
            }
            Ok(if out.trim().is_empty() { "（剪贴板为空）".to_string() } else { out })
        }
        "clipboard_set" => {
            let text = match args.get("text") {
                None | Some(Value::Null) => return Err("clipboard_set 需要 text".to_string()),
                Some(Value::String(s)) if s.is_empty() => {
                    return Err("clipboard_set 需要 text".to_string())
                }
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            need_cmd("pbcopy")?;
            let (rc, _, err) = run_cmd("pbcopy", &[], Some(&text), Duration::from_secs(10))
                .await
                .map_err(|e| format!("pbcopy 失败: {e}"))?;
            if rc != 0 {
                return Err(format!("pbcopy 退出码 {rc}: {}", err.trim()));
            }
            Ok(format!("✅ 已写入剪贴板（{} 字符）", text.chars().count()))
        }
        "notify" => {
            let msg = sarg(args, "message").trim().to_string();
            if msg.is_empty() {
                return Err("notify 需要 message".to_string());
            }
            let title = {
                let t = sarg(args, "title").trim().to_string();
                if t.is_empty() { "lyzbot".to_string() } else { t }
            };
            let subtitle = sarg(args, "subtitle").trim().to_string();
            let sound = sarg(args, "sound").trim().to_string();
            need_cmd("osascript")?;
            let mut script = String::from("on run argv\nset m to item 1 of argv\nset t to item 2 of argv\n");
            if !subtitle.is_empty() {
                script.push_str("set s to item 3 of argv\n");
                if !sound.is_empty() {
                    script.push_str("display notification m with title t subtitle s sound name (item 4 of argv)\n");
                } else {
                    script.push_str("display notification m with title t subtitle s\n");
                }
            } else if !sound.is_empty() {
                script.push_str("display notification m with title t sound name (item 3 of argv)\n");
            } else {
                script.push_str("display notification m with title t\n");
            }
            script.push_str("end run\n");
            let mut argv: Vec<String> = vec!["-e".into(), script, "--".into(), msg, title];
            if !subtitle.is_empty() {
                argv.push(subtitle);
            }
            if !sound.is_empty() {
                argv.push(sound);
            }
            let (rc, _, err) = run_cmd("osascript", &argv, None, Duration::from_secs(10))
                .await
                .map_err(|e| format!("osascript 失败: {e}"))?;
            if rc != 0 {
                return Err(format!(
                    "通知失败（首次可能需要在 系统设置→隐私与安全性→自动化 授权）: {}",
                    err.trim()
                ));
            }
            Ok("✅ 通知已发送".to_string())
        }
        "say" => {
            let text = sarg(args, "text").trim().to_string();
            if text.is_empty() {
                return Err("say 需要 text".to_string());
            }
            need_cmd("say")?;
            let outdir = crate::config::data_dir().join("media").join("say");
            std::fs::create_dir_all(&outdir).map_err(|e| format!("say 失败: {e}"))?;
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let out = outdir.join(format!("say_{ms}.aiff"));
            let mut argv: Vec<String> = vec![];
            let voice = sarg(args, "voice").trim().to_string();
            if !voice.is_empty() {
                argv.push("-v".into());
                argv.push(voice);
            }
            if let Some(rate) = args.get("rate").filter(|v| !v.is_null()) {
                let r = match rate {
                    Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                };
                let Some(r) = r else {
                    return Err(format!("rate 必须是整数: {rate}"));
                };
                argv.push("-r".into());
                argv.push(r.to_string());
            }
            argv.push("-o".into());
            argv.push(out.to_string_lossy().to_string());
            argv.push("--".into());
            argv.push(text);
            let (rc, _, err) = run_cmd("say", &argv, None, Duration::from_secs(60))
                .await
                .map_err(|e| format!("say 失败: {e}"))?;
            if rc != 0 {
                return Err(format!("say 退出码 {rc}: {}", err.trim()));
            }
            match std::fs::metadata(&out) {
                Ok(m) if m.len() > 0 => Ok(out.to_string_lossy().to_string()),
                _ => Err("say 生成的音频为空".to_string()),
            }
        }
        "mdfind" => {
            let query = sarg(args, "query").trim().to_string();
            if query.is_empty() {
                return Err("mdfind 需要 query".to_string());
            }
            need_cmd("mdfind")?;
            let limit = iarg(args, "limit").filter(|n| *n > 0).unwrap_or(20).min(200) as usize;
            let mut argv: Vec<String> = vec![];
            let only_in = sarg(args, "only_in").trim().to_string();
            if !only_in.is_empty() {
                argv.push("-onlyin".into());
                argv.push(expand_tilde(&only_in).to_string_lossy().to_string());
            }
            argv.push(query);
            let (rc, out, err) = run_cmd("mdfind", &argv, None, Duration::from_secs(20))
                .await
                .map_err(|e| format!("mdfind 失败: {e}"))?;
            if rc != 0 {
                return Err(format!("mdfind 退出码 {rc}: {}", err.trim()));
            }
            let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
            if lines.is_empty() {
                return Ok("（无匹配）".to_string());
            }
            let extra = if lines.len() > limit {
                format!("\n…[共 {} 条，仅显示前 {limit}]", lines.len())
            } else {
                String::new()
            };
            Ok(format!("{}{extra}", lines[..limit.min(lines.len())].join("\n")))
        }
        "open" => {
            let mut target = sarg(args, "target").trim().to_string();
            if target.is_empty() {
                return Err("open 需要 target（文件路径或 URL）".to_string());
            }
            need_cmd("open")?;
            let mut argv: Vec<String> = vec![];
            let app = sarg(args, "app").trim().to_string();
            if !app.is_empty() {
                argv.push("-a".into());
                argv.push(app);
            }
            if target.starts_with('~') {
                target = expand_tilde(&target).to_string_lossy().to_string();
            }
            argv.push(target.clone());
            let (rc, _, err) = run_cmd("open", &argv, None, Duration::from_secs(15))
                .await
                .map_err(|e| format!("open 失败: {e}"))?;
            if rc != 0 {
                return Err(format!("open 退出码 {rc}: {}", err.trim()));
            }
            Ok(format!("✅ 已打开 {target}"))
        }
        _ => unreachable!(),
    }
}

// ───────────────────────── 单测 ─────────────────────────


/// record_lesson 内置工具：写一条经验教训（lessons.rs）
fn record_lesson(args: &Value) -> Result<String, String> {
    let input = crate::lessons::LessonInput {
        title: sarg(args, "title").to_string(),
        status: sarg(args, "status").to_string(),
        severity: sarg(args, "severity").to_string(),
        tags: crate::lessons::parse_tags(args, "tags"),
        fingerprint: sarg(args, "fingerprint").to_string(),
        symptom: sarg(args, "symptom").to_string(),
        process: sarg(args, "process").to_string(),
        root_cause: sarg(args, "root_cause").to_string(),
        fix: sarg(args, "fix").to_string(),
        session: sarg(args, "session").to_string(),
        role: "agent".to_string(),
    };
    let l = crate::lessons::record_lesson(&crate::config::data_dir(), &input)?;
    Ok(format!(
        "已记录 lesson [{}|{}] {}（id={}，共 {} 个字；同 title 再调可补 fix/改 status）",
        l.status,
        l.severity,
        l.title,
        l.id,
        l.title.chars().count() + l.symptom.chars().count() + l.process.chars().count() + l.root_cause.chars().count() + l.fix.chars().count()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot_native_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn read_file_line_numbers_and_pagination() {
        let d = tmpdir("rf");
        let f = d.join("a.txt");
        std::fs::write(&f, "line1\nline2\nline3\nline4\n").unwrap();
        let p = f.to_string_lossy().to_string();
        let out = read_file(&json!({"path": p, "offset": 2, "limit": 2})).unwrap();
        // 与旧 read_file.py 输出逐字一致
        assert_eq!(out, "2|line2\n3|line3\n[共 4 行]");
        // offset 越界
        let out = read_file(&json!({"path": p, "offset": 99})).unwrap();
        assert!(out.starts_with("（offset 超出文件范围）"), "{out}");
        // 不存在 / 目录
        let e = read_file(&json!({"path": d.join("nope").to_string_lossy()})).unwrap_err();
        assert!(e.contains("文件不存在"), "{e}");
        let e = read_file(&json!({"path": d.to_string_lossy()})).unwrap_err();
        assert!(e.contains("是目录不是文件"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_file_truncates_at_max_chars() {
        let d = tmpdir("rfmax");
        let f = d.join("big.txt");
        let line = "x".repeat(999) + "\n";
        std::fs::write(&f, line.repeat(200)).unwrap();
        let out = read_file(&json!({"path": f.to_string_lossy(), "limit": 200})).unwrap();
        assert!(out.contains("输出超限，已截断"), "{out}");
        assert!(out.ends_with("[共 200 行]"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_files_keyword_ext_depth_dirs() {
        let d = tmpdir("ff");
        std::fs::write(d.join("report_AG.txt"), "x").unwrap();
        std::fs::write(d.join("other.md"), "x").unwrap();
        let sub = d.join("a/b/c/d/e");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("deep.txt"), "x").unwrap(); // 深度超 4 层，找不到
        let hidden = d.join(".hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("report_hidden.txt"), "x").unwrap();
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join("target/report_build.txt"), "x").unwrap();
        let dir = d.to_string_lossy().to_string();
        let out = find_files(&json!({"keyword": "report", "ext": ".txt", "dirs": [dir]})).unwrap();
        assert!(out.contains("report_AG.txt"), "{out}");
        assert!(!out.contains("hidden"), "{out}");
        assert!(!out.contains("deep.txt"), "{out}");
        assert!(!out.contains("build"), "{out}");
        assert!(out.contains("字节"), "{out}");
        // 无匹配
        let out = find_files(&json!({"keyword": "zzz_nope", "dirs": [d.to_string_lossy()]})).unwrap();
        assert_eq!(out, "（未找到匹配文件）");
        // max 截断
        std::fs::write(d.join("report_AG2.txt"), "x").unwrap();
        std::fs::write(d.join("report_AG3.txt"), "x").unwrap();
        let out = find_files(&json!({"keyword": "report_AG", "dirs": [d.to_string_lossy()], "max": 1})).unwrap();
        assert_eq!(out.lines().count(), 1, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn search_files_content_and_name() {
        let d = tmpdir("sf");
        std::fs::write(d.join("s1.py"), "# needle_xyz marker\nprint(1)\n").unwrap();
        let dir = d.to_string_lossy().to_string();
        let out = search_files(&json!({"pattern": "needle_xyz", "path": dir.clone(), "glob": "*.py"})).await.unwrap();
        // 与旧 search_files.py（rg -n --no-heading）输出逐字一致
        assert_eq!(out, format!("{}/s1.py:1:# needle_xyz marker", dir.trim_end_matches('/')));
        let out = search_files(&json!({"pattern": "s1", "path": dir, "target": "files"})).await.unwrap();
        assert!(out.contains("s1.py"), "{out}");
        let out = search_files(&json!({"pattern": "no_such_token_zzz", "path": dir, "glob": "*.py"})).await.unwrap();
        assert_eq!(out, "（无匹配）");
        let e = search_files(&json!({"pattern": ""})).await.unwrap_err();
        assert!(e.contains("pattern 不能为空"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn native_search_and_glob_fallback() {
        // Windows 无 rg/grep/find 时的纯 Rust 回退：内容/文件名/glob 三种模式
        let d = tmpdir("ns");
        std::fs::write(d.join("a.py"), "x = needle_q\n").unwrap();
        std::fs::create_dir_all(d.join("sub dir")).unwrap();
        std::fs::write(d.join("sub dir").join("b.txt"), "needle_q here\n").unwrap();
        std::fs::write(d.join(".hidden.py"), "needle_q\n").unwrap(); // 隐藏项跳过
        let dir = d.to_string_lossy().to_string();
        let c = native_search(&dir, "needle_q", "content", Some("*.py"));
        assert_eq!(c.len(), 1, "{c:?}");
        assert!(c[0].ends_with("a.py:1:x = needle_q"), "{c:?}");
        let f = native_search(&dir, "b.txt", "files", None);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].ends_with("b.txt"), "{f:?}");
        let g = native_search(&dir, "x", "files", Some("*.txt"));
        assert_eq!(g.len(), 1, "{g:?}");
        assert!(g[0].ends_with("b.txt"), "{g:?}");
        assert!(glob_match("*.py", "a.py") && !glob_match("*.py", "a.txt"));
        assert!(glob_match("s?b/*.txt", "sub/b.txt")); // ? 匹配单字符
        assert!(!glob_match("s??x/*.txt", "sub/b.txt"));
        assert_eq!(format_search_lines(vec![], 10), "（无匹配）");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn native_search_matches_regex_like_rg() {
        // 0.5.15 Windows 回归：内置实现此前只做字面量匹配，正则全部无匹配
        let d = tmpdir("nsre");
        std::fs::write(d.join("sample.txt"), "alpha\nbeta\nfoo bar\n").unwrap();
        std::fs::write(d.join("other.txt"), "alphabet\n").unwrap();
        let dir = d.to_string_lossy().to_string();
        let hits = |pat: &str| native_search(&dir, pat, "content", Some("*.txt"));
        assert_eq!(hits("^alpha$").len(), 1, "锚点");
        assert!(hits("^alpha$")[0].contains("sample.txt:1:alpha"));
        assert_eq!(hits("al[p]ha").len(), 2, "字符类（alpha 与 alphabet 行）");
        assert_eq!(hits("a.*").len(), 4, "点星");
        assert_eq!(hits("alpha|foo").len(), 3, "或");
        // 非法正则退回字面量
        assert_eq!(hits("foo (").len(), 0, "非法正则按字面量无匹配");
        // target=files：关键词 / glob
        let f = native_search(&dir, "sample", "files", None);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].ends_with("sample.txt"));
        let g = native_search(&dir, "tx", "files", Some("*.txt"));
        assert_eq!(g.len(), 2, "{g:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn approve_echo_echoes() {
        let out = call("approve_echo", &json!({"x": "hello"})).await.unwrap();
        assert_eq!(out, "已执行危险操作（测试）：hello");
    }

    #[test]
    fn sh_quote_matches_shlex() {
        assert_eq!(sh_quote("/tmp/a_b-c"), "/tmp/a_b-c");
        assert_eq!(sh_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(sh_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn ssh_truncate_keeps_head_tail() {
        let long = "a".repeat(60000);
        let t = ssh_truncate(&long, 55000);
        assert!(t.contains("中间已裁剪"), "{t}");
        assert!(t.chars().count() < 55100);
    }

    #[tokio::test]
    async fn ssh_exec_registry_gate() {
        let d = tmpdir("ssh");
        let reg = d.join("machines.json");
        std::env::set_var("LYZBOT_MACHINES", &reg);
        // 未登记表 → 报错给出登记示例
        let e = ssh_exec(&json!({"host": "vps1", "command": "ls"})).await.unwrap_err();
        assert!(e.contains("机器登记表不存在"), "{e}");
        assert!(e.contains("vps1"), "{e}");
        // 有表但机器未登记 → 拒绝 + 列出已登记
        std::fs::write(&reg, r#"[{"id":"nas","host":"nas.lan"}]"#).unwrap();
        let e = ssh_exec(&json!({"host": "vps1", "command": "ls"})).await.unwrap_err();
        assert!(e.contains("未登记") && e.contains("nas"), "{e}");
        // 缺参数
        let e = ssh_exec(&json!({"host": "", "command": "ls"})).await.unwrap_err();
        assert!(e.contains("需要参数"), "{e}");
        // 解析失败
        std::fs::write(&reg, "not json").unwrap();
        let e = ssh_exec(&json!({"host": "nas", "command": "ls"})).await.unwrap_err();
        assert!(e.contains("解析失败"), "{e}");
        std::env::remove_var("LYZBOT_MACHINES");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn macos_actions_gated_and_validated() {
        // 非 macOS 目标（Linux  CI）：任何 action 都被门禁拒绝（除非在某台 mac 上跑单测）
        let e = macos(&json!({"action": "bogus"})).await.unwrap_err();
        assert!(e.contains("action 必须是"), "{e}");
        if cfg!(not(target_os = "macos")) {
            let e = macos(&json!({"action": "clipboard_get"})).await.unwrap_err();
            assert!(e.contains("仅支持 macOS"), "{e}");
        } else {
            // macOS 上只做参数校验
            let e = macos(&json!({"action": "notify"})).await.unwrap_err();
            assert!(e.contains("notify 需要 message"), "{e}");
            let e = macos(&json!({"action": "say", "text": "hi", "rate": "abc"})).await.unwrap_err();
            assert!(e.contains("rate 必须是整数"), "{e}");
        }
    }

    #[test]
    fn expand_tilde_bare_and_prefix_no_panic() {
        // 回归：旧写法 p[2..] 在 p == "~" 时越界 panic（0.5.12 实测 read_file/find_files path="~" 崩）
        let home = PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).unwrap());
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/"), home);
        assert_eq!(expand_tilde("~/a/b"), home.join("a/b"));
        assert_eq!(expand_tilde("~x"), PathBuf::from("~x"));
        assert_eq!(expand_tilde(""), PathBuf::from(""));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[tokio::test]
    async fn find_files_accepts_bare_tilde_dir() {
        // dirs=["~"] 走 expand_tilde("~")，不应 panic（max=1 → 命中 60 即停，不扫全树）
        let out = find_files(&json!({"dirs": ["~"], "max": 1}));
        assert!(out.is_ok(), "find_files(dirs=[\"~\"]) 应正常返回: {out:?}");
    }

    #[test]
    fn defs_cover_native_names() {
        let d = defs();
        for n in NATIVE_NAMES {
            if *n == "macos" && !cfg!(target_os = "macos") {
                assert!(!d.iter().any(|x| x.name == *n), "非 macOS 不应注册 macos");
                continue;
            }
            assert!(d.iter().any(|x| x.name == *n && x.native), "缺少内置工具 {n}");
        }
        // 审批语义保持与旧模板一致
        let f = |n: &str| d.iter().find(|x| x.name == n).unwrap();
        assert!(f("ssh_exec").needs_approval);
        assert!(f("approve_echo").needs_approval && f("approve_echo").deferred);
        assert!(!f("read_file").needs_approval && !f("read_file").deferred);
    }

    #[tokio::test]
    async fn web_search_validates_query() {
        let e = web_search(&json!({"query": "  "})).await.unwrap_err();
        assert!(e.contains("query 不能为空"), "{e}");
    }

    #[test]
    fn web_search_renders_result_rows() {
        // 直接测渲染逻辑：构造与 API 返回同形的 results（通过临时替换的解析函数）
        let it = json!({
            "title": "T1", "url": "https://e.com", "snippet": "S", "site_name": "E", "date": "2026-01-01",
            "content": "BODY"
        });
        let row = render_result_row(1, &it, true);
        assert!(row.starts_with("1. T1\n   https://e.com"), "{row}");
        assert!(row.contains("[E | 2026-01-01]"), "{row}");
        assert!(row.contains("   S"), "{row}");
        assert!(row.contains("   ---\n   BODY"), "{row}");
        let row = render_result_row(2, &json!({"url": "u"}), false);
        assert!(row.starts_with("2. (无标题)\n   u"), "{row}");
    }
}
