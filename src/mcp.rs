//! 极简 MCP（Model Context Protocol）stdio 客户端。
//! config.toml：
//!   [[mcp_servers]]
//!   name = "fs"
//!   command = "npx"
//!   args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]
//!   [mcp_servers.env]      # 可选
//!   KEY = "V"
//! 每个 server 常驻一个子进程（JSON-RPC 2.0 按行），initialize → notifications/initialized → tools/list；
//! 工具在 ToolRegistry 里注册为 `mcp__<server>__<tool>`（deferred=false），调用走 tools/call。

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Client {
    child: Child,
    out: BufReader<ChildStdout>,
    next_id: u64,
    tools: Vec<(String, String, Value)>,
}

fn map() -> &'static Mutex<HashMap<String, Client>> {
    static M: OnceLock<Mutex<HashMap<String, Client>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

impl Client {
    fn send(&mut self, v: &Value) -> Result<()> {
        let line = serde_json::to_string(v)?;
        let stdin = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("MCP stdin 不可用"))?;
        stdin.write_all(line.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut line = String::new();
        for _ in 0..500 {
            line.clear();
            let n = self
                .out
                .read_line(&mut line)
                .map_err(|e| anyhow!("读取 MCP 响应失败: {e}"))?;
            if n == 0 {
                return Err(anyhow!("MCP server 已关闭连接"));
            }
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let v: Value = match serde_json::from_str(t) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let rid = v.get("id").and_then(|x| {
                x.as_u64()
                    .or_else(|| x.as_str().and_then(|s| s.parse::<u64>().ok()))
            });
            if rid == Some(id) {
                if let Some(err) = v.get("error") {
                    if !err.is_null() {
                        return Err(anyhow!("MCP 错误: {err}"));
                    }
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            // 通知 / 其他响应：跳过
        }
        Err(anyhow!("MCP 未收到匹配响应（方法 {method}）"))
    }
}

fn spawn_client(sc: &crate::config::McpServerCfg) -> Result<Client> {
    let mut cmd = Command::new(&sc.command);
    cmd.args(&sc.args);
    for (k, v) in &sc.env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow!("启动 MCP server {} 失败: {e}", sc.name))?;
    let out = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP server {} 无 stdout", sc.name))?,
    );
    let mut c = Client { child, out, next_id: 1, tools: Vec::new() };
    let _ = c.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "lyzbot", "version": "0.1"}
        }),
    )?;
    c.notify("notifications/initialized", json!({}))?;
    let tl = c.request("tools/list", json!({}))?;
    if let Some(arr) = tl["tools"].as_array() {
        for t in arr {
            let name = t["name"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            c.tools.push((
                name,
                t["description"].as_str().unwrap_or("").to_string(),
                t["inputSchema"].clone(),
            ));
        }
    }
    tracing::info!("MCP server {} 已连接，{} 个工具", sc.name, c.tools.len());
    Ok(c)
}

/// 拿到 server 的工具列表（首次调用时启动进程并握手；进程挂了会重启）
pub fn list_tools(sc: &crate::config::McpServerCfg) -> Result<Vec<McpTool>> {
    let mut m = map().lock().unwrap();
    let dead = match m.get_mut(&sc.name) {
        Some(c) => matches!(c.child.try_wait(), Ok(Some(_))),
        None => true,
    };
    if dead {
        if let Some(mut old) = m.remove(&sc.name) {
            let _ = old.child.kill();
        }
        let c = spawn_client(sc)?;
        m.insert(sc.name.clone(), c);
    }
    let c = m.get(&sc.name).unwrap();
    Ok(c.tools
        .iter()
        .map(|(n, d, s)| McpTool {
            name: n.clone(),
            description: d.clone(),
            input_schema: s.clone(),
        })
        .collect())
}

/// 调用某个 MCP server 的工具，返回文本结果
pub fn call_tool(server: &str, tool: &str, arguments: Value) -> Result<String> {
    let mut m = map().lock().unwrap();
    let c = m
        .get_mut(server)
        .ok_or_else(|| anyhow!("MCP server {server} 未初始化（检查 config mcp_servers）"))?;
    let r = c.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
    let is_err = r["isError"].as_bool().unwrap_or(false);
    let mut texts: Vec<String> = Vec::new();
    if let Some(arr) = r["content"].as_array() {
        for it in arr {
            match it["type"].as_str().unwrap_or("") {
                "text" => texts.push(it["text"].as_str().unwrap_or("").to_string()),
                other => texts.push(format!("[{other} 内容省略]")),
            }
        }
    }
    if texts.is_empty() {
        texts.push(serde_json::to_string(&r).unwrap_or_default());
    }
    let out = texts.join("\n");
    if is_err {
        return Err(anyhow!(out));
    }
    Ok(out)
}
