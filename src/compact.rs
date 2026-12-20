//! 常驻压缩插件（compaction strategy plugin）
//!
//! 与 hooks/before_compact（一次性钩子、输出追加进摘要指令）不同，这里是**常驻子进程**：
//! 位置 `<data_dir>/hooks/compact/*`（及 `plugins/<name>/hooks/compact/*`），按文件名排序取第一个。
//! .py→python3 / .sh→bash / 其他直跑；进程只启动一次、长期存活，JSONL 协议：
//!   stdin 一行: {"session","transcript","prev_summary","hook_extra","budget","keep_recent","upto"}
//!   stdout: 若干 {"type":"progress","text":...}，最后 {"type":"result","ok":true,"text":"<摘要>"}
//! 返回 Some(text) 时**完全替代**内置 LLM 摘要（可用本地模型/自研分块/层级摘要等任意策略）；
//! 进程崩溃/超时(默认 120s)/ok:false → 返回 None，调用方回退内置 LLM 摘要；崩溃的进程下次调用时自动重启。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

struct Resident {
    child: Child,
    rx: Receiver<String>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Resident>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, Resident>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 找到常驻压缩插件（核心目录优先于插件包，各目录内按文件名排序取第一个非隐藏文件）
pub fn find_plugin_in(data_dir: &Path) -> Option<PathBuf> {
    let mut dirs = vec![data_dir.join("hooks").join("compact")];
    dirs.extend(crate::plugins::plugin_subdirs(data_dir, "hooks/compact"));
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .filter(|p| {
                !p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .starts_with('.')
            })
            .collect();
        files.sort();
        if let Some(p) = files.into_iter().next() {
            return Some(p);
        }
    }
    None
}

/// 当前 profile 数据目录下的压缩插件
pub fn find_plugin() -> Option<PathBuf> {
    find_plugin_in(&crate::config::data_dir())
}

fn build_cmd(path: &Path) -> Command {
    match path.extension().and_then(|s| s.to_str()) {
        Some("py") => {
            let mut c = Command::new("python3");
            c.arg(path);
            c
        }
        Some("sh") => {
            let mut c = Command::new("bash");
            c.arg(path);
            c
        }
        _ => Command::new(path),
    }
}

fn spawn_resident(plugin: &Path) -> Option<Resident> {
    let mut cmd = build_cmd(plugin);
    // 让插件知道自己的 profile 数据目录（~/.lyzbot 或 ~/.lyzbot/profiles/<name>）
    cmd.env("LYZBOT_DATA_DIR", crate::config::data_dir());
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut s = String::new();
        loop {
            s.clear();
            match reader.read_line(&mut s) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(s.trim().to_string()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Some(Resident { child, rx })
}

fn kill_resident(r: &mut Resident) {
    let _ = r.child.kill();
    let _ = r.child.wait();
}

enum Once1 {
    Text(String),
    Failed,
    Dead(String),
}

fn run_once(r: &mut Resident, line: &str, timeout: Duration) -> Once1 {
    let stdin = match r.child.stdin.as_mut() {
        Some(s) => s,
        None => return Once1::Dead("无 stdin".into()),
    };
    if let Err(e) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
        return Once1::Dead(format!("写 stdin 失败: {e}"));
    }
    let deadline = Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Once1::Dead(format!("超时（{}s）", timeout.as_secs()));
        }
        match r.rx.recv_timeout(remain) {
            Ok(line) => {
                if line.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                match v["type"].as_str().unwrap_or("") {
                    "progress" => {
                        if let Some(t) = v["text"].as_str() {
                            tracing::debug!(%t, "压缩插件进度");
                        }
                    }
                    "result" => {
                        if v["ok"].as_bool().unwrap_or(false) {
                            let t = v["text"].as_str().unwrap_or("").trim().to_string();
                            if !t.is_empty() {
                                return Once1::Text(t);
                            }
                        }
                        tracing::warn!(
                            "压缩插件返回失败: {}",
                            line.chars().take(200).collect::<String>()
                        );
                        return Once1::Failed;
                    }
                    _ => continue,
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                return Once1::Dead(format!("超时（{}s）", timeout.as_secs()));
            }
            Err(RecvTimeoutError::Disconnected) => return Once1::Dead("进程已退出".into()),
        }
    }
}

/// 让常驻插件压缩一段对话。成功返回 Some(摘要文本)；未启动/失败/超时返回 None（调用方回退内置摘要）。
pub fn try_compact(plugin: &Path, req: &serde_json::Value, timeout: Duration) -> Option<String> {
    let mut map = cache().lock().unwrap();
    let need_spawn = match map.get_mut(plugin) {
        Some(r) => matches!(r.child.try_wait(), Ok(Some(_))),
        None => true,
    };
    if need_spawn {
        if let Some(mut old) = map.remove(plugin) {
            kill_resident(&mut old);
        }
        match spawn_resident(plugin) {
            Some(r) => {
                map.insert(plugin.to_path_buf(), r);
                tracing::info!("常驻压缩插件已启动: {}", plugin.display());
            }
            None => {
                tracing::warn!("常驻压缩插件启动失败: {}", plugin.display());
                return None;
            }
        }
    }
    let line = format!("{}\n", req);
    let outcome = {
        let r = map.get_mut(plugin).unwrap();
        run_once(r, &line, timeout)
    };
    match outcome {
        Once1::Text(t) => Some(t),
        Once1::Failed => None,
        Once1::Dead(why) => {
            tracing::warn!("常驻压缩插件失效（{why}），回退内置摘要，进程将从映射移除");
            if let Some(mut old) = map.remove(plugin) {
                kill_resident(&mut old);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_once_and_respawn() {
        let dir = std::env::temp_dir().join(format!("lyzbot_compact_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cd = dir.join("hooks/compact");
        std::fs::create_dir_all(&cd).unwrap();
        let counter = dir.join("spawns.txt");
        let p = cd.join("s.py");
        std::fs::write(
            &p,
            format!(
                r#"import sys, json, os
open({counter:?}, "a").write("spawn\n")
for line in sys.stdin:
    req = json.loads(line)
    t = req.get("transcript", "")
    if "CRASH" in t:
        sys.exit(1)
    print(json.dumps({{"type": "progress", "text": "thinking"}}), flush=True)
    print(json.dumps({{"type": "result", "ok": True, "text": "SUM:" + str(len(t))}}), flush=True)
"#,
                counter = counter.to_str().unwrap()
            ),
        )
        .unwrap();

        assert_eq!(find_plugin_in(&dir), Some(p.clone()));
        let req = |t: &str| serde_json::json!({"session": "s", "transcript": t});
        let to = Duration::from_secs(10);
        assert_eq!(try_compact(&p, &req("hello"), to), Some("SUM:5".into()));
        assert_eq!(try_compact(&p, &req("hello!!"), to), Some("SUM:7".into()));
        // 常驻：两次调用只起一个进程
        let n1 = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(n1, 1);
        // 崩溃 → None，且下次调用会重启
        assert_eq!(try_compact(&p, &req("CRASH"), to), None);
        assert_eq!(try_compact(&p, &req("abc"), to), Some("SUM:3".into()));
        let n2 = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(n2, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
