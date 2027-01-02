use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// 工具定义：`~/.lyzbot/tools/<name>.json`
/// {
///   "name": "sra_lookup",
///   "description": "...",
///   "input_schema": { "type": "object", "properties": { ... } },
///   "command": ["python3", "/path/to/some_tool.py"]
/// }
///
/// 调用协议（子进程 JSONL）：
///   stdin  ← {"id":"<call_id>","args":{...}}\n
///   stdout → 若干行 {"type":"progress","text":"..."}，最后一行 {"type":"result","ok":true,"text":"..."}
///
/// 协议版本：工具 JSON 可写 `"protocol": 1`（省略 = 1）。与 TOOL_PROTOCOL 不一致的工具会被跳过并告警
/// （抄 opencode 插件 contract 版本号的做法，防旧工具按旧协议默默跑）。
pub const TOOL_PROTOCOL: u32 = 1;

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub command: Vec<String>,
    /// true = 执行前必须经用户审批（聊天里回复「是/否」；无审批通道时直接拒绝）
    pub needs_approval: bool,
    /// true = 不在初始 schema 里直接注入（省 context），需 tool_search/tool_describe/tool_call 按需发现与调用
    pub deferred: bool,
    /// Some((server, tool)) = 这个工具来自 MCP server（走 JSON-RPC 调用，不经子进程 JSONL）
    pub mcp: Option<(String, String)>,
    /// 工具协议版本（JSON 的 "protocol" 字段，缺省 1；≠ TOOL_PROTOCOL 的在 discover 时跳过）
    pub protocol: u32,
    /// true = 内置（Rust 原生实现，见 native_tools.rs）：不经子进程协议，command 为空
    pub native: bool,
}

pub struct ToolRegistry {
    pub defs: Vec<ToolDef>,
    pub timeout: Duration,
}

/// JSON 工具模板占位符展开：`{PYTHON}` → python 解释器（探测到前缀参数如 Windows `py -3` 时
/// 展开成多个数组元素）；`{LYZBOT_TOOLS}` → 该 JSON 所在目录（工具脚本与 JSON 同目录）。
/// 让模板可以原样复制进 tools/ 目录直接可用（安装脚本没替换占位符也不报 os error 2）。
fn expand_tool_placeholders(v: &mut Value, tools_dir: &Path) {
    let Some(rest) = v.get_mut("command") else {
        return;
    };
    let Some(arr) = rest.as_array_mut() else {
        return;
    };
    let dir = tools_dir.to_string_lossy().to_string();
    let (prog, prefix) = crate::agents::python_prog();
    let mut out: Vec<Value> = Vec::with_capacity(arr.len() + prefix.len());
    for it in std::mem::take(arr) {
        match it.as_str() {
            Some("{PYTHON}") => {
                out.push(Value::String(prog.clone()));
                for a in &prefix {
                    out.push(Value::String(a.clone()));
                }
            }
            Some(s) => out.push(Value::String(s.replace("{LYZBOT_TOOLS}", &dir))),
            None => out.push(it),
        }
    }
    *arr = out;
}

/// 工具清单里的"禁用名单"文件名（放在 profile 的 tools 目录下，每行一个工具名）
pub const TOOLS_DISABLED_FILE: &str = ".disabled";

/// 读禁用名单（`<tool_dir>/.disabled`，每行一个名字；空行与 `#` 注释忽略）
pub fn disabled_tool_names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(txt) = std::fs::read_to_string(dir.join(TOOLS_DISABLED_FILE)) {
        for line in txt.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            if !out.iter().any(|x| x == l) {
                out.push(l.to_string());
            }
        }
    }
    out
}

/// 写禁用名单（去重排序，原子 tmp+rename）
pub fn write_disabled_tool_names(dir: &Path, names: &[String]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut v: Vec<String> = names.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    v.sort();
    v.dedup();
    let body = if v.is_empty() { String::new() } else { v.join("\n") + "\n" };
    let tmp = dir.join(format!("{TOOLS_DISABLED_FILE}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, dir.join(TOOLS_DISABLED_FILE))
}

impl ToolRegistry {
    /// 正常 discover：发现全部工具后应用禁用名单（<tool_dir>/.disabled）
    pub fn discover(dir: &Path) -> Result<Self> {
        let mut reg = Self::discover_all(dir)?;
        let disabled = disabled_tool_names(dir);
        if !disabled.is_empty() {
            reg.defs.retain(|d| !disabled.iter().any(|n| n == &d.name));
        }
        Ok(reg)
    }

    /// 与 discover 相同但**不**应用禁用名单（dashboard 展示"已停用"工具的来源/描述用）
    pub fn discover_all(dir: &Path) -> Result<Self> {
        // 内置（native）工具优先注册；同名 JSON 模板被忽略（旧安装的 Python 残留可删）
        let mut defs = crate::native_tools::defs();
        let mut dirs: Vec<PathBuf> = vec![dir.to_path_buf()];
        if let Some(parent) = dir.parent() {
            dirs.extend(crate::plugins::plugin_subdirs(parent, "tools"));
        }
        for d in dirs {
            if !d.exists() {
                continue;
            }
            for entry in std::fs::read_dir(&d)? {
                let p: PathBuf = entry?.path();
                if p.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let txt = std::fs::read_to_string(&p)?;
                match serde_json::from_str::<Value>(&txt) {
                    Ok(mut v) => {
                        expand_tool_placeholders(&mut v, &d);
                        let name = v["name"].as_str().unwrap_or_default().to_string();
                        if name.is_empty() {
                            continue;
                        }
                        // 协议版本校验（省略 = 1）：不认识的版本跳过并告警
                        let proto = v["protocol"].as_u64().unwrap_or(TOOL_PROTOCOL as u64) as u32;
                        if proto != TOOL_PROTOCOL {
                            tracing::warn!(
                                "跳过工具 {name}（{}）：protocol={proto}，本程序只支持 {TOOL_PROTOCOL}",
                                p.display()
                            );
                            continue;
                        }
                        if let Some(ex) = defs.iter().find(|x| x.name == name) {
                            if ex.native {
                                tracing::debug!(
                                    "工具 {name} 已内置，忽略 {}（内置优先）",
                                    p.display()
                                );
                            } else {
                                tracing::warn!("跳过重名工具 {name}（{}）", p.display());
                            }
                            continue;
                        }
                        let command: Vec<String> = v["command"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                            .unwrap_or_default();
                        if command.is_empty() {
                            continue;
                        }
                        defs.push(ToolDef {
                            name,
                            description: v["description"].as_str().unwrap_or("").to_string(),
                            input_schema: v["input_schema"].clone(),
                            command,
                            needs_approval: v["needs_approval"].as_bool().unwrap_or(false),
                            deferred: v["deferred"].as_bool().unwrap_or(false),
                            mcp: None,
                            protocol: proto,
                            native: false,
                        });
                    }
                    Err(e) => {
                        tracing::warn!("跳过 {}: {}", p.display(), e);
                    }
                }
            }
        }
        // MCP servers（config 里 [[mcp_servers]]）：注册为 mcp__<server>__<tool>
        if let Ok(cfg) = crate::config::Config::load() {
            for sc in &cfg.mcp_servers {
                if sc.name.is_empty() || sc.command.is_empty() {
                    continue;
                }
                match crate::mcp::list_tools(sc) {
                    Ok(ts) => {
                        for t in ts {
                            defs.push(ToolDef {
                                name: format!("mcp__{}__{}", sc.name, t.name),
                                description: format!("[MCP {}] {}", sc.name, t.description),
                                input_schema: t.input_schema,
                                command: vec![],
                                needs_approval: false,
                                deferred: false,
                                mcp: Some((sc.name.clone(), t.name)),
                                protocol: TOOL_PROTOCOL,
                                native: false,
                            });
                        }
                    }
                    Err(e) => tracing::warn!("MCP server {} 不可用: {e}", sc.name),
                }
            }
        }
        Ok(ToolRegistry { defs, timeout: tool_timeout() })
    }

    /// 初始注入的 schema：跳过 deferred 工具（它们经 tool_search/tool_describe/tool_call 按需使用）
    pub fn schemas(&self) -> Vec<Value> {
        self.defs
            .iter()
            .filter(|d| !d.deferred)
            .map(|d| {
                json!({
                    "type": "function",
                    "function": {
                        "name": d.name,
                        "description": d.description,
                        "parameters": if d.input_schema.is_null() { json!({"type":"object","properties":{}}) } else { d.input_schema.clone() }
                    }
                })
            })
            .collect()
    }

    /// 全部工具 schema（含 deferred，给子代理用）
    pub fn schemas_all(&self) -> Vec<Value> {
        self.defs
            .iter()
            .map(|d| {
                json!({
                    "type": "function",
                    "function": {
                        "name": d.name,
                        "description": d.description,
                        "parameters": if d.input_schema.is_null() { json!({"type":"object","properties":{}}) } else { d.input_schema.clone() }
                    }
                })
            })
            .collect()
    }

    pub async fn call(&self, call_id: &str, name: &str, arguments: &str) -> Result<String> {
        let def = self
            .defs
            .iter()
            .find(|d| d.name == name)
            .ok_or_else(|| anyhow!("未知工具: {name}"))?;
        let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
        // sleep 轮询护栏（terminal）：顶层首条命令是裸 `sleep N>=2` 且非 background → 直接打回不执行
        if name == "terminal" {
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let bg = args.get("background").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(msg) = sleep_guard(command, bg) {
                return Err(anyhow!(msg));
            }
        }
        // 内置（native）工具：进程内直接执行（不 spawn 子进程，不走 JSONL 协议）
        if def.native {
            let t = effective_timeout(self.timeout, &args);
            return match tokio::time::timeout(t, crate::native_tools::call(name, &args)).await {
                Ok(r) => r.map_err(|m| anyhow!("工具 {name} 返回失败: {m}")),
                Err(_) => Err(anyhow!(
                    "工具 {name} 超时（已强制终止）。该调用是否已经产生副作用未知：重试前先用只读方式确认状态（ls/cat/查进程等），不要原样再跑一遍"
                )),
            };
        }
        // 文件写前快照（write_text_file / patch_file）：改之前备份旧内容，可 /rollback 恢复
        crate::snapshot::backup_for_tool(name, arguments);
        if let Some((srv, tool)) = def.mcp.clone() {
            let args2 = args.clone();
            return tokio::task::spawn_blocking(move || crate::mcp::call_tool(&srv, &tool, args2))
                .await
                .map_err(|e| anyhow!("MCP 调用线程失败: {e}"))?;
        }

        let mut cmd = tokio::process::Command::new(&def.command[0]);
        cmd.args(&def.command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // 外部工具多为 Python 脚本：强制 UTF-8 标准流。
        // Windows 上进程默认 locale 是 cp936/GBK：stdin 中文乱码、stdout 的 JSONL 按 UTF-8 解析失败 → 结果变空
        cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
        // 标记「工具调用发生在 agent 回合里」：`lyzbot update` 见到它会把重启推迟到本轮回复发出之后
        // （否则升级触发的服务重启会把正在跑的那轮对话一起杀掉，用户消息无回复）
        cmd.env("LYZBOT_IN_AGENT_TURN", "1");
        // 让工具进程自成进程组：agent 任务被 abort / 超时 → 连它的子进程树一起杀掉
        // （否则 /stop 中断后 bash 子进程会变孤儿继续跑，真机验收踩到过）
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            let std_cmd: &mut std::process::Command = cmd.as_std_mut();
            unsafe {
                std_cmd.pre_exec(|| {
                    libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn()?;
        let mut pg = PgGuard::new(child.id());

        {
            let mut stdin = child.stdin.take().expect("stdin");
            let req = json!({"id": call_id, "args": args});
            stdin.write_all(format!("{}\n", req).as_bytes()).await?;
            stdin.shutdown().await?;
        }

        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let mut result = String::new();
        let fut = async {
            while let Ok(Some(line)) = lines.next_line().await {
                let v: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v["type"].as_str() {
                    Some("progress") => {
                        tracing::info!(tool = name, "{}", v["text"].as_str().unwrap_or(""));
                    }
                    Some("result") => {
                        result = v["text"].as_str().unwrap_or("").to_string();
                        if v["ok"].as_bool() == Some(false) {
                            return Err(anyhow!("工具 {name} 返回失败: {result}"));
                        }
                        break;
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        match tokio::time::timeout(effective_timeout(self.timeout, &args), fut).await {
            Ok(r) => {
                let _ = child.kill().await;
                pg.disarm(); // 正常结束：不动进程组
                r?;
            }
            Err(_) => {
                let _ = child.kill().await;
                // NOCA 式语义：超时强杀后「副作用是否已发生」是未知的——不能当失败原样重放
                return Err(anyhow!(
                    "工具 {name} 超时（已强制终止）。该调用是否已经产生副作用未知：重试前先用只读方式确认状态（ls/cat/查进程等），不要原样再跑一遍"
                ));
            }
        }
        Ok(result)
    }
}

/// 单个工具的调用超时（默认 300s；LYZBOT_TOOL_TIMEOUT_SECS 可覆盖，测试用）
fn tool_timeout() -> Duration {
    std::env::var("LYZBOT_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(300))
}

/// 本次调用的有效超时：工具参数显式给了 `timeout` 秒（terminal 语义，上限 600s）且大于默认值时，
/// 放宽到 args.timeout + 15s 宽限（工具自己到点会先返回「超时 Ns」结果，harness 只兜底强杀）。
/// LYZBOT_TOOL_TIMEOUT_SECS 显式设置（测试用）时不放宽，保持可控。
fn effective_timeout(base: Duration, args: &Value) -> Duration {
    if std::env::var("LYZBOT_TOOL_TIMEOUT_SECS").is_ok() {
        return base;
    }
    let arg = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(0);
    if arg == 0 {
        return base;
    }
    base.max(Duration::from_secs(arg.min(600) + 15))
}

/// 进程组清理守卫：Drop 时（任务被 abort、提前返回、超时）对 -pgid 发 SIGKILL
struct PgGuard {
    pgid: Option<i32>,
}

impl PgGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pgid: pid.map(|p| p as i32) }
    }
    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for PgGuard {
    fn drop(&mut self) {
        if let Some(p) = self.pgid {
            #[cfg(unix)]
            unsafe {
                libc::kill(-p, libc::SIGKILL);
            }
        }
    }
}

/// sleep 轮询护栏（学 Claude Code BashTool detectBlockedSleepPattern）：
/// 顶层首条命令是裸 `sleep N`（N>=2，含 `sleep 5 && …` / `sleep 5; …`）且非 background → 拦下。
/// 管道/子 shell/脚本子句里的 sleep、`sleep <2s`（限速）、带额外参数（如 `sleep 5 &`）不拦。
pub fn sleep_guard(command: &str, background: bool) -> Option<String> {
    if background {
        return None;
    }
    // 循环内 sleep 等待（for/while/until + sleep）→ 拦
    if let Some(secs) = loop_sleep_polling_secs(command) {
        return Some(format!(
            "已拦下（循环内 sleep 轮询）: 命令用循环 + `sleep {secs}` 在工具里干等。\
跑长任务请改用: (1) terminal background=true 后台跑（完成会自动推送通知）；(2) systemd-run --unit=… 长任务（有 watcher）；(3) 定时汇报用 cron_manage；\
限速循环里的 sleep 须 <1 秒，且别在带 break/pgrep/ps 的等待循环里 sleep。"
        ));
    }
    let first = top_level_first_segment(command).trim();
    let mut first = first;
    // 剥离前导 VAR=val 赋值（FOO=1 sleep 5 也算轮询）
    loop {
        let mut it = first.splitn(2, char::is_whitespace);
        let head = it.next().unwrap_or("");
        if head.len() > 1 && head.contains('=') && !head.contains('/') && !head.contains('"') {
            first = it.next().unwrap_or("").trim();
        } else {
            break;
        }
    }
    let mut it = first.split_whitespace();
    if it.next() != Some("sleep") {
        return None;
    }
    let secs: f64 = match it.next().and_then(|x| x.parse::<f64>().ok()) {
        Some(v) => v,
        None => return None,
    };
    if it.next().is_some() {
        return None; // 还有别的参数（管道/后台 & / 后缀单位）不拦
    }
    if secs < 2.0 {
        return None; // <2s 的短 sleep 视为限速，放行
    }
    Some(polling_block_msg(secs))
}

/// 循环内 sleep 等待（`for i in $(seq 1 20); do sleep 1; … break; done` 这类干等）也拦：
/// 命令含 for/while/until 循环，且循环里出现 sleep N —— N>=2 直接拦；
/// N>=1 时若命令还带 break / pgrep / ps（等待条件轮询）也拦；<1s 或无等待条件的限速循环放行。
fn loop_sleep_polling_secs(command: &str) -> Option<f64> {
    let has_loop = ["for ", "while ", "until "].iter().any(|k| command.contains(k));
    if !has_loop {
        return None;
    }
    let has_wait_cond = command.contains("break")
        || command.contains("pgrep")
        || command.contains("ps -")
        || command.contains("ps -p");
    let bytes = command.as_bytes();
    let mut rest = command;
    let mut offset = 0usize;
    let mut hit: Option<f64> = None;
    while let Some(pos) = rest.find("sleep") {
        let abs = offset + pos;
        let prev_ok = abs == 0 || {
            let c = bytes[abs - 1];
            !(c.is_ascii_alphanumeric() || c == b'_')
        };
        let after = &rest[pos + 5..];
        let first_after = after.as_bytes().first().copied().unwrap_or(0);
        if prev_ok && (first_after == b' ' || first_after == b'\t') {
            let n = after
                .trim_start()
                .split_whitespace()
                .next()
                .and_then(|tok| {
                    // 取数字前缀（容忍 `1;` / `5s` / `0.5,` 这类粘着标点/单位）
                    let t: String = tok
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.')
                        .collect();
                    t.parse::<f64>().ok()
                });
            if let Some(n) = n {
                if n >= 2.0 || (n >= 1.0 && has_wait_cond) {
                    hit = Some(hit.map_or(n, |m: f64| m.max(n)));
                }
            }
        }
        offset += pos + 5;
        rest = after;
    }
    hit
}

fn polling_block_msg(secs: f64) -> String {
    format!(
        "已拦下（sleep 轮询）: 命令以 `sleep {secs}` 开头，禁止在工具里干等。\
等任务请改用: (1) terminal background=true 后台跑（完成会自动推送通知）；(2) systemd-run --unit=… 长任务（有 watcher）；(3) 定时汇报用 cron_manage；\
真要限速延迟须 <2 秒；只想查一次状态就去掉 sleep 直接查。"
    )
}

/// 取顶层第一条命令（按 ; / && / || / 换行 切；引号/括号内的分隔符不算）
fn top_level_first_segment(cmd: &str) -> &str {
    let b = cmd.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: u8 = 0;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && quote == b'"' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = c,
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            b';' | b'\n' if depth == 0 => return &cmd[..i],
            b'&' if depth == 0 && i + 1 < b.len() && b[i + 1] == b'&' => return &cmd[..i],
            b'|' if depth == 0 && i + 1 < b.len() && b[i + 1] == b'|' => return &cmd[..i],
            _ => {}
        }
        i += 1;
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_list_skips_tools_in_discover() {
        let dir = std::env::temp_dir().join(format!("lyz_tools_dis_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 一个 JSON 工具（假解释器也行：discover 不执行）
        std::fs::write(
            dir.join("mytool.json"),
            r#"{"name":"mytool","description":"t","input_schema":{"type":"object"},"command":["python3","/bin/true"]}"#,
        )
        .unwrap();
        // 注释 + 空行 + 一个真禁用名（native 工具 read_file）
        std::fs::write(dir.join(TOOLS_DISABLED_FILE), "# 注释\n\nread_file\nmytool\n").unwrap();
        let names = disabled_tool_names(&dir);
        assert_eq!(names, vec!["read_file".to_string(), "mytool".to_string()], "{names:?}");
        let reg = ToolRegistry::discover(&dir).unwrap();
        assert!(!reg.defs.iter().any(|d| d.name == "read_file"), "read_file 应被过滤");
        assert!(!reg.defs.iter().any(|d| d.name == "mytool"), "mytool 应被过滤");
        assert!(reg.defs.iter().any(|d| d.name == "find_files"), "其它 native 保留");
        // 去掉禁用 → 恢复
        write_disabled_tool_names(&dir, &[]).unwrap();
        assert!(disabled_tool_names(&dir).is_empty());
        let reg2 = ToolRegistry::discover(&dir).unwrap();
        assert!(reg2.defs.iter().any(|d| d.name == "read_file"));
        assert!(reg2.defs.iter().any(|d| d.name == "mytool"));
        // 去重排序
        write_disabled_tool_names(&dir, &["b".into(), "a".into(), "a".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(TOOLS_DISABLED_FILE)).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_guard_blocks_polling_but_not_legit() {
        // 顶层首条 sleep N>=2 → 拦（含 && / ; 链、前导赋值）
        assert!(sleep_guard("sleep 30; ls", false).is_some());
        assert!(sleep_guard("sleep 210 && systemctl --user is-active x", false).is_some());
        assert!(sleep_guard("  sleep 5", false).is_some());
        assert!(sleep_guard("sleep 5\nls", false).is_some());
        assert!(sleep_guard("FOO=1 sleep 9; check", false).is_some());
        assert!(sleep_guard("sleep 2", false).is_some());
        let msg = sleep_guard("sleep 30; ls", false).unwrap();
        assert!(msg.contains("background=true") && msg.contains("cron_manage"), "{msg}");
        // background=true → 放行
        assert!(sleep_guard("sleep 30; ls", true).is_none());
        // <2s 限速放任
        assert!(sleep_guard("sleep 1", false).is_none());
        assert!(sleep_guard("sleep 0.5", false).is_none());
        // 管道 / 子 shell / 非首条 / 脚本内 sleep 不拦
        assert!(sleep_guard("sleep 30 | cat", false).is_none());
        assert!(sleep_guard("(sleep 30; ls)", false).is_none());
        assert!(sleep_guard("cd /tmp; sleep 30", false).is_none());
        assert!(sleep_guard("bash -c 'sleep 30'", false).is_none());
        // 带额外参数/后缀单位（含后台 &）不拦
        assert!(sleep_guard("sleep 30 &", false).is_none());
        assert!(sleep_guard("sleep 30s", false).is_none());
        // 引号里的分隔符不当切点：命令本体不是 sleep
        assert!(sleep_guard("echo 'a; sleep 30'", false).is_none());
        assert!(sleep_guard("ls", false).is_none());
        assert!(sleep_guard("", false).is_none());
    }

    #[test]
    fn sleep_guard_blocks_loop_polling() {
        // 实测干等形态：循环 + sleep（>=2s 直接拦；>=1s 且带 break/pgrep/ps 等待条件也拦）
        assert!(sleep_guard("for i in $(seq 1 20); do sleep 1; if ! ps -p 123 >/dev/null; then break; fi; done; echo ok", false).is_some());
        assert!(sleep_guard("for i in 1 2 3 4 5 6; do sleep 5; done; ls -la admix_v2", false).is_some());
        assert!(sleep_guard("for i in $(seq 1 90); do if ! pgrep -f run.py > /dev/null; then break; fi; sleep 1; done", false).is_some());
        assert!(sleep_guard("while true; do ls f && break; sleep 3; done", false).is_some());
        // 纯限速循环（无等待条件、sleep<2）放行
        assert!(sleep_guard("for f in *.txt; do curl -s $f; sleep 1; done", false).is_none());
        assert!(sleep_guard("for i in $(seq 1 50); do x; sleep 0.5; done", false).is_none());
        // 带等待条件但 sleep<1 放行
        assert!(sleep_guard("for i in $(seq 1 50); do grep -q ok f && break; sleep 0.1; done", false).is_none());
        // background 放行
        assert!(sleep_guard("for i in 1 2 3; do sleep 5; done", true).is_none());
        // 无循环不误伤（脚本子句里的 sleep 原有行为不变）
        assert!(sleep_guard("cd /tmp; sleep 30", false).is_none());
        assert!(sleep_guard("bash -c 'sleep 30'", false).is_none());
    }

    #[test]
    fn effective_timeout_honors_tool_arg_up_to_cap() {
        let base = Duration::from_secs(300);
        assert_eq!(effective_timeout(base, &serde_json::json!({})), base);
        assert_eq!(effective_timeout(base, &serde_json::json!({"timeout": 60})), base);
        assert_eq!(effective_timeout(base, &serde_json::json!({"timeout": 600})), Duration::from_secs(615));
        // 上限封顶 600 + 15 宽限，再大也不放
        assert_eq!(effective_timeout(base, &serde_json::json!({"timeout": 9999})), Duration::from_secs(615));
    }

    #[test]
    fn expands_tool_template_placeholders_on_load() {
        let mut v = serde_json::json!({
            "name": "terminal",
            "command": ["{PYTHON}", "{LYZBOT_TOOLS}/terminal.py"]
        });
        expand_tool_placeholders(&mut v, Path::new("/opt/lyzbot/tools"));
        let cmd = v["command"].as_array().unwrap();
        let (prog, prefix) = crate::agents::python_prog();
        assert_eq!(cmd[0], serde_json::Value::String(prog));
        assert_eq!(cmd.len(), 1 + prefix.len() + 1);
        assert_eq!(cmd.last().unwrap(), "/opt/lyzbot/tools/terminal.py");
        // 无占位符的 command 原样保留
        let mut v2 = serde_json::json!({"command": ["helper", "a"]});
        expand_tool_placeholders(&mut v2, Path::new("/x"));
        assert_eq!(v2["command"], serde_json::json!(["helper", "a"]));
    }

    #[test]
    fn protocol_version_gates_tool_loading() {
        let dir = std::env::temp_dir().join(format!("lyzbot_proto_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, proto: Option<u64>| {
            let mut v = serde_json::json!({
                "name": name,
                "description": "t",
                "input_schema": {},
                "command": ["bash", "-c", "true"]
            });
            if let Some(p) = proto {
                v["protocol"] = serde_json::json!(p);
            }
            std::fs::write(dir.join(format!("{name}.json")), v.to_string()).unwrap();
        };
        put("ok_absent", None);
        put("ok_v1", Some(1));
        put("bad_v2", Some(2));
        let reg = ToolRegistry::discover(&dir).unwrap();
        let names: Vec<&str> = reg.defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"ok_absent") && names.contains(&"ok_v1"));
        assert!(!names.contains(&"bad_v2"), "protocol=2 应被跳过: {names:?}");
        assert_eq!(reg.defs.iter().find(|d| d.name == "ok_v1").unwrap().protocol, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn abort_kills_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("lyzbot_pg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sleepy.json"),
            serde_json::json!({
                "name": "sleepy",
                "description": "t",
                "input_schema": {},
                "command": ["bash", "-c", "sleep 30001"]
            })
            .to_string(),
        )
        .unwrap();
        let reg = std::sync::Arc::new(ToolRegistry::discover(&dir).unwrap());
        let alive = || -> bool {
            std::process::Command::new("pgrep")
                .args(["-f", "sleep 30001"])
                .output()
                .map(|o| !o.stdout.is_empty())
                .unwrap_or(false)
        };
        let r2 = reg.clone();
        let h = tokio::spawn(async move { r2.call("c1", "sleepy", "{}").await });
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(alive(), "子进程应已启动");
        h.abort();
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!alive(), "任务 abort 后整个进程组（含孙子进程）应被杀掉");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
