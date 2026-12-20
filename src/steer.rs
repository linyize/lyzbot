//! 中途插话（mid-turn steering）：会话忙时用户新发的消息不排队，直接注入正在运行的 agent。
//! 主流程：通道层 try_lock 会话锁失败 → steer::push(session, text) 并回复提示；
//! agent 在每轮工具结果之后 / 收尾前调用 steer::take(session)，把文本并入上下文继续跑。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn q() -> &'static Mutex<HashMap<String, Vec<String>>> {
    static Q: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 挂一条用户消息到该会话的注入队列（多条会合并）
pub fn push(session: &str, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    q().lock()
        .unwrap()
        .entry(session.to_string())
        .or_default()
        .push(text.to_string());
}

/// 取走该会话所有待注入消息（合并为一段；没有则 None）
pub fn take(session: &str) -> Option<String> {
    let mut m = q().lock().unwrap();
    let t = m.get(session).map(|v| v.join("\n")).filter(|s| !s.is_empty());
    m.remove(session);
    t
}

/// 丢弃该会话的陈旧队列（新任务拿锁后调用：此时无任务在跑，残留必是过期消息）
pub fn clear(session: &str) -> usize {
    q().lock().unwrap().remove(session).map(|v| v.len()).unwrap_or(0)
}

/// 待注入条数
pub fn pending(session: &str) -> usize {
    q().lock()
        .unwrap()
        .get(session)
        .map(|v| v.len())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_take_merge() {
        let s = format!("test:steer:{}", std::process::id());
        assert_eq!(take(&s), None);
        push(&s, "第一条补充");
        push(&s, "  第二条补充  ");
        assert_eq!(pending(&s), 2);
        assert_eq!(take(&s).as_deref(), Some("第一条补充\n第二条补充"));
        assert_eq!(take(&s), None);
        assert_eq!(pending(&s), 0);
        push(&s, "   "); // 空白不记
        assert_eq!(pending(&s), 0);
        // clear 等价于丢弃
        push(&s, "x");
        assert_eq!(clear(&s), 1);
        assert_eq!(pending(&s), 0);
    }
}
