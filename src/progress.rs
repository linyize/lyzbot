//! 长任务进度登记（供通道层看门狗使用）：agents::run 每步更新（步数/最近工具/开始时间），
//! 通道层每 ~3 分钟无输出时给用户发一条进度，避免长回合看起来"卡死"；
//! 进程退出时也用它判断是否有在途回合（先等收尾再退，别把回复静默杀掉）。
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug)]
pub struct Entry {
    /// 回合编号（每次 run() 自增；通道层看门狗认这个 id 判断回合是否已换）
    pub turn: u64,
    /// 当前第几步（1 起）
    pub step: u32,
    /// 最近一轮工具名（空 = 模型请求/思考中）
    pub tool: String,
    /// 回合开始时间（unix 秒）
    pub started_at: u64,
}

fn map() -> &'static Mutex<HashMap<String, Entry>> {
    static M: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

static NEXT_TURN: AtomicU64 = AtomicU64::new(1);

/// 回合开始：登记并返回 turn id
pub fn start(session: &str) -> u64 {
    let id = NEXT_TURN.fetch_add(1, Ordering::SeqCst);
    map().lock().unwrap().insert(
        session.to_string(),
        Entry { turn: id, step: 0, tool: String::new(), started_at: now_secs() },
    );
    id
}

/// 步进更新（turn 不匹配则忽略——旧回合的迟到更新不能覆盖新回合）
pub fn update(session: &str, turn: u64, step: u32, tool: &str) {
    if let Some(e) = map().lock().unwrap().get_mut(session) {
        if e.turn == turn {
            e.step = step;
            if !tool.is_empty() {
                e.tool = tool.to_string();
            }
        }
    }
}

/// 回合结束：清掉（turn 不匹配则不删）
pub fn clear(session: &str, turn: u64) {
    let mut m = map().lock().unwrap();
    if m.get(session).map(|e| e.turn) == Some(turn) {
        m.remove(session);
    }
}

pub fn get(session: &str) -> Option<Entry> {
    map().lock().unwrap().get(session).cloned()
}

/// 是否还有在途回合（进程退出等收尾用）
pub fn any_running() -> bool {
    !map().lock().unwrap().is_empty()
}

/// 看门狗发给用户的进度文案
pub fn progress_line(e: &Entry) -> String {
    let mins = (now_secs().saturating_sub(e.started_at) / 60).max(1);
    let tool = if e.tool.is_empty() {
        "模型请求/思考中".to_string()
    } else {
        format!("最近在用 {}", e.tool)
    };
    format!(
        "⏳ 仍在执行：已 {mins} 分钟、第 {} 步（{tool}）。不用催，回 /stop 可中断。",
        e.step
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_lifecycle_and_stale_update_ignored() {
        let s = "test:progress:lifecycle";
        let t1 = start(s);
        update(s, t1, 3, "terminal");
        let e = get(s).unwrap();
        assert_eq!(e.step, 3);
        assert_eq!(e.tool, "terminal");
        // 旧回合的迟到更新不覆盖
        update(s, t1 + 999, 9, "x");
        assert_eq!(get(s).unwrap().step, 3);
        // 新回合替换旧回合
        let t2 = start(s);
        assert_ne!(t1, t2);
        clear(s, t1); // 旧回合清理不影响新回合
        assert!(get(s).is_some());
        clear(s, t2);
        assert!(get(s).is_none());
        assert!(!any_running());
        let line = progress_line(&Entry { turn: 1, step: 5, tool: "terminal".into(), started_at: now_secs().saturating_sub(600) });
        assert!(line.contains("已 10 分钟"), "{line}");
        assert!(line.contains("第 5 步"), "{line}");
    }
}
