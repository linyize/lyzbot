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
}

pub struct ToolRegistry {
    pub defs: Vec<ToolDef>,
    pub timeout: Duration,
}

impl ToolRegistry {
    pub fn discover(dir: &Path) -> Result<Self> {
        let mut defs = Vec::new();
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
                    Ok(v) => {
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
                        if defs.iter().any(|x: &ToolDef| x.name == name) {
                            tracing::warn!("跳过重名工具 {name}（{}）", p.display());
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
        match tokio::time::timeout(self.timeout, fut).await {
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

#[cfg(test)]
mod tests {
    use super::*;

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
