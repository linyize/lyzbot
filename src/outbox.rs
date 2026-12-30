//! 持久化待投递队列（回复发送失败 / 进程重启 / 断线时不丢）
//!
//! 文件：`<data_dir>/outbox.json`（JSON 数组；条目少，整文件原子写 tmp+rename）
//! 状态机（学 Hermes `gateway/delivery_ledger` 的最小版）：
//!   pending（还没成功发出）→ attempting（正在发 / 上次发到一半）
//!   → 成功即删除；失败退回 pending；达到 MAX_ATTEMPTS → failed
//! 语义：at-least-once。attempting 重发可能重复，调用方应加可见「可能重复」标记。
//! 过期：failed / sent 超过 RETENTION_SECS 清理（failed 本表直接删）。
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MAX_ATTEMPTS: u32 = 3;
/// 同一 item 两次尝试的最小间隔（秒）
pub const RETRY_SECS: i64 = 8;
/// failed 保留时间（秒）
pub const RETENTION_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: u64,
    pub platform: String,
    pub target: String,
    pub content: String,
    /// pending | attempting | sent | failed
    pub state: String,
    pub attempts: u32,
    pub created: i64,
    pub updated: i64,
    #[serde(default)]
    pub last_error: String,
}

static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("outbox.json")
}

/// 读队列（损坏/不存在 → 空；不 panic）
pub fn load(dir: &Path) -> Vec<Item> {
    let p = path(dir);
    let Ok(s) = std::fs::read_to_string(&p) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<Item>>(&s).unwrap_or_else(|e| {
        tracing::warn!("outbox.json 解析失败（当空处理）: {e}");
        Vec::new()
    })
}

fn save_locked(dir: &Path, items: &[Item]) -> std::io::Result<()> {
    let _ = std::fs::create_dir_all(dir);
    let p = path(dir);
    let tmp = p.with_extension("json.tmp");
    let s = serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".to_string());
    std::fs::write(&tmp, s)?;
    std::fs::rename(&tmp, &p)
}

/// 清理过期的 failed 条目（保留 RETENTION_SECS）
fn prune(items: &mut Vec<Item>, now: i64) {
    items.retain(|it| {
        !(it.state == "failed" && now - it.updated > RETENTION_SECS)
            && !(it.state == "sent" && now - it.updated > RETENTION_SECS)
    });
}

/// 入队一条待投递消息，返回 id
pub fn enqueue(dir: &Path, platform: &str, target: &str, content: &str) -> std::io::Result<u64> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = load(dir);
    let t = now();
    prune(&mut items, t);
    let id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
    items.push(Item {
        id,
        platform: platform.to_string(),
        target: target.to_string(),
        content: content.to_string(),
        state: "pending".to_string(),
        attempts: 0,
        created: t,
        updated: t,
        last_error: String::new(),
    });
    save_locked(dir, &items)?;
    Ok(id)
}

/// 取到期的待投递条目（标记为 attempting、attempts+1、updated=now 并落盘）。
/// 返回 (item, 是否重发)：重发 = 之前已经尝试过（attempts>0 或上次状态是 attempting）
/// → 调用方应加「可能重复」可见标记。
pub fn take_due(dir: &Path, platform: &str) -> Vec<(Item, bool)> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = load(dir);
    let t = now();
    let before_len = items.len();
    prune(&mut items, t);
    let mut due = Vec::new();
    for it in items.iter_mut() {
        if it.platform != platform || it.attempts >= MAX_ATTEMPTS {
            continue;
        }
        let live = it.state == "pending" || it.state == "attempting";
        if !live || t - it.updated < RETRY_SECS {
            continue;
        }
        let repeat = it.attempts > 0 || it.state == "attempting";
        it.state = "attempting".to_string();
        it.attempts += 1;
        it.updated = t;
        due.push((it.clone(), repeat));
    }
    if !due.is_empty() || items.len() != before_len {
        let _ = save_locked(dir, &items);
    }
    due
}

/// 结束一次尝试：ok=true 删除该条；ok=false 退回 pending（达到 MAX_ATTEMPTS → failed）
pub fn finish(dir: &Path, id: u64, ok: bool, err: &str) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = load(dir);
    let t = now();
    if ok {
        items.retain(|it| it.id != id);
    } else {
        for it in items.iter_mut() {
            if it.id == id {
                it.last_error = err.chars().take(300).collect();
                it.updated = t;
                it.state = if it.attempts >= MAX_ATTEMPTS {
                    "failed".to_string()
                } else {
                    "pending".to_string()
                };
            }
        }
    }
    let _ = save_locked(dir, &items);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot_outbox_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn enqueue_take_and_finish_removes_on_success() {
        let d = tmp("ok");
        let id = enqueue(&d, "wecom", "wecom:single:u1", "你好").unwrap();
        let items = load(&d);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, "pending");
        // 刚入队 8s 内不重复取
        assert!(take_due(&d, "wecom").is_empty());
        // 把 updated 拨回过期 → 可取，且第一次不算「重发」
        let mut items = load(&d);
        items[0].updated -= RETRY_SECS + 1;
        save_locked(&d, &items).unwrap();
        let due = take_due(&d, "wecom");
        assert_eq!(due.len(), 1);
        assert!(!due[0].1, "首次尝试不加重复标记");
        assert_eq!(due[0].0.state, "attempting");
        assert_eq!(due[0].0.attempts, 1);
        // 别的平台不取
        assert!(take_due(&d, "qq").is_empty());
        finish(&d, id, true, "");
        assert!(load(&d).is_empty(), "成功即删除");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn retry_marks_repeat_and_fails_after_max_attempts() {
        let d = tmp("fail");
        let id = enqueue(&d, "wecom", "wecom:single:u1", "x").unwrap();
        let mut repeats = Vec::new();
        for _ in 0..MAX_ATTEMPTS {
            let mut items = load(&d);
            for it in items.iter_mut() {
                if it.id == id {
                    it.updated -= RETRY_SECS + 1;
                }
            }
            save_locked(&d, &items).unwrap();
            let due = take_due(&d, "wecom");
            assert_eq!(due.len(), 1);
            repeats.push(due[0].1);
            finish(&d, id, false, "send error");
        }
        assert_eq!(repeats, vec![false, true, true], "首次不标，后续重发加标记");
        let items = load(&d);
        assert_eq!(items[0].state, "failed");
        assert_eq!(items[0].attempts, MAX_ATTEMPTS);
        // 达到上限后不再取
        let mut items = load(&d);
        items[0].updated -= RETRY_SECS + 1;
        save_locked(&d, &items).unwrap();
        assert!(take_due(&d, "wecom").is_empty());
        // 过期 failed 被清理
        let mut items = load(&d);
        items[0].updated -= RETENTION_SECS + 1;
        save_locked(&d, &items).unwrap();
        let _ = enqueue(&d, "wecom", "wecom:single:u2", "y").unwrap(); // 触发 prune
        let items = load(&d);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].target, "wecom:single:u2");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_file_is_tolerated() {
        let d = tmp("corrupt");
        std::fs::write(path(&d), "not json").unwrap();
        assert!(load(&d).is_empty());
        let id = enqueue(&d, "wecom", "wecom:single:u1", "hello").unwrap();
        assert_eq!(id, 1);
        assert_eq!(load(&d).len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
