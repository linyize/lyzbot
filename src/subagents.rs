//! 子代理注册表（delegate_task 后台/可控制模式）：
//! - 每个子代理一个 id（sub-N），记录 session/goal/状态/steer 队列/abort handle
//! - 父 agent 的 delegate_task 支持 action=list/steer/stop
//! - 子代理循环用 take_steer(id) 取中途补充；完成结果用 take_finished(session)/take_one(id) 取走

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug)]
pub enum State {
    Running,
    Done(String),
    Failed(String),
    Stopped,
}

impl State {
    pub fn label(&self) -> String {
        match self {
            State::Running => "运行中".into(),
            State::Done(_) => "完成".into(),
            State::Failed(_) => "失败".into(),
            State::Stopped => "已停止".into(),
        }
    }
}

pub struct Sub {
    pub id: String,
    pub session: String,
    pub goal: String,
    pub state: State,
    pub steer: Vec<String>,
    pub abort: Option<tokio::task::AbortHandle>,
}

fn map() -> &'static Mutex<HashMap<String, Sub>> {
    static M: OnceLock<Mutex<HashMap<String, Sub>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    // 跳过内存表里已存在的 id（重启后恢复的 sub-N 不能被新登记的撞掉）
    loop {
        let id = format!("sub-{}", N.fetch_add(1, Ordering::SeqCst) + 1);
        if !map().lock().unwrap().contains_key(&id) {
            return id;
        }
    }
}

fn insert_sub(id: &str, session: &str, goal: &str, state: State) {
    map().lock().unwrap().insert(
        id.to_string(),
        Sub {
            id: id.to_string(),
            session: session.to_string(),
            goal: goal.chars().take(80).collect(),
            state,
            steer: Vec::new(),
            abort: None,
        },
    );
}

/// 登记一个运行中的子代理，返回 id
pub fn register(session: &str, goal: &str) -> String {
    let id = next_id();
    insert_sub(&id, session, goal, State::Running);
    id
}

/// 按持久化记录恢复一个仍在运行的子代理（重启续跑，沿用原 id）
pub fn register_with_id(id: &str, session: &str, goal: &str) {
    insert_sub(id, session, goal, State::Running);
}

/// 重启恢复：把持久化记录里已结束的子代理回填成终态（等 followup 取走送达用户）
pub fn restore_finished(id: &str, session: &str, goal: &str, state: &str, result: &str) {
    let st = match state {
        "done" => State::Done(result.to_string()),
        "stopped" => State::Stopped,
        _ => State::Failed(result.to_string()),
    };
    insert_sub(id, session, goal, st);
}

pub fn set_abort(id: &str, handle: tokio::task::AbortHandle) {
    if let Some(s) = map().lock().unwrap().get_mut(id) {
        s.abort = Some(handle);
    }
}

/// 子代理结束：登记结果（Ok=Done，Err=Failed）
pub fn finish(id: &str, res: Result<String, String>) {
    if let Some(s) = map().lock().unwrap().get_mut(id) {
        s.state = match res {
            Ok(t) => State::Done(t),
            Err(e) => State::Failed(e),
        };
    }
}

/// 给运行中的子代理投递中途补充（不在运行则无效果，返回 false）
pub fn push_steer(id: &str, text: &str) -> bool {
    let mut m = map().lock().unwrap();
    match m.get_mut(id) {
        Some(s) if matches!(s.state, State::Running) => {
            s.steer.push(text.trim().to_string());
            true
        }
        _ => false,
    }
}

/// 子代理循环取走自己的中途补充
pub fn take_steer(id: &str) -> Option<String> {
    let mut m = map().lock().unwrap();
    let s = m.get_mut(id)?;
    if s.steer.is_empty() {
        return None;
    }
    let t = s.steer.join("\n");
    s.steer.clear();
    Some(t)
}

/// 该会话所有子代理的状态摘要（list 用）
pub fn list(session: &str) -> Vec<String> {
    let m = map().lock().unwrap();
    let mut v: Vec<&Sub> = m.values().filter(|s| s.session == session).collect();
    v.sort_by_key(|s| s.id.clone());
    v.iter()
        .map(|s| {
            let detail = match &s.state {
                State::Done(t) => format!("：{}", t.trim().chars().take(120).collect::<String>()),
                State::Failed(e) => format!("：{}", e.chars().take(120).collect::<String>()),
                _ => String::new(),
            };
            format!("{} [{}] 「{}」{}", s.id, s.state.label(), s.goal, detail)
        })
        .collect()
}

/// 该会话运行中的子代理数量
pub fn running(session: &str) -> usize {
    map().lock()
        .unwrap()
        .values()
        .filter(|s| s.session == session && matches!(s.state, State::Running))
        .count()
}

/// 取走该会话所有已结束（完成/失败）的子代理结果，并从表里移除。返回 (id, goal, 文本)
pub fn take_finished(session: &str) -> Vec<(String, String, String)> {
    let mut m = map().lock().unwrap();
    let keys: Vec<String> = m
        .values()
        .filter(|s| s.session == session && !matches!(s.state, State::Running))
        .map(|s| s.id.clone())
        .collect();
    let mut out = Vec::new();
    for k in keys {
        if let Some(s) = m.remove(&k) {
            let txt = match s.state {
                State::Done(t) => t,
                State::Failed(e) => format!("ERROR: {e}"),
                State::Stopped => "（已取消）".to_string(),
                State::Running => String::new(),
            };
            out.push((s.id, s.goal, txt));
        }
    }
    out
}

/// 取走单个指定 id 的子代理结果（阻塞模式用），返回 (goal, 文本)
pub fn take_one(id: &str) -> Option<(String, String)> {
    let s = map().lock().unwrap().remove(id)?;
    let txt = match s.state {
        State::Done(t) => t,
        State::Failed(e) => format!("ERROR: {e}"),
        State::Stopped => "（已取消）".to_string(),
        State::Running => "ERROR: 子代理未结束".to_string(),
    };
    Some((s.goal, txt))
}

/// 停止子代理（id=None 停止该会话全部运行中的）。返回停止的数量
pub fn stop(session: &str, id: Option<&str>) -> usize {
    let mut m = map().lock().unwrap();
    let mut n = 0;
    let mut to_stop: Vec<String> = Vec::new();
    for s in m.values() {
        if s.session != session || !matches!(s.state, State::Running) {
            continue;
        }
        if let Some(want) = id {
            if s.id != want {
                continue;
            }
        }
        to_stop.push(s.id.clone());
    }
    for k in to_stop {
        if let Some(s) = m.get_mut(&k) {
            if let Some(h) = &s.abort {
                h.abort();
            }
            s.state = State::Stopped;
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_and_steer() {
        let ses = format!("test:sub:{}", std::process::id());
        let id = register(&ses, "任务A");
        assert_eq!(running(&ses), 1);
        assert!(push_steer(&id, "改方向"));
        assert_eq!(take_steer(&id).as_deref(), Some("改方向"));
        assert_eq!(take_steer(&id), None);
        // 未结束不会出现在 take_finished
        assert!(take_finished(&ses).is_empty());
        finish(&id, Ok("结果A".into()));
        assert_eq!(running(&ses), 0);
        let fin = take_finished(&ses);
        assert_eq!(fin.len(), 1);
        assert_eq!(fin[0].0, id);
        assert!(fin[0].2.contains("结果A"));
        // 已取走：列表空
        assert!(list(&ses).is_empty());

        // take_one 路径
        let id2 = register(&ses, "任务B");
        assert!(list(&ses)[0].contains("运行中"));
        finish(&id2, Err("炸了".into()));
        let (goal, txt) = take_one(&id2).unwrap();
        assert_eq!(goal, "任务B");
        assert!(txt.contains("炸了"));

        // stop
        let id3 = register(&ses, "任务C");
        let id4 = register(&ses, "任务D");
        assert_eq!(stop(&ses, Some(&id3)), 1);
        assert_eq!(stop(&ses, None), 1);
        assert_eq!(running(&ses), 0);
        assert_eq!(take_finished(&ses).len(), 2);
        let _ = id4;
    }

    #[test]
    fn restore_paths_keep_ids() {
        let ses = format!("test:subrestore:{}", std::process::id());
        // 恢复运行中的（沿用原 id）
        register_with_id("sub-900", &ses, "续跑任务");
        assert_eq!(running(&ses), 1);
        let l = list(&ses);
        assert!(l[0].contains("sub-900") && l[0].contains("运行中"), "{:?}", l);
        finish("sub-900", Ok("续跑结果".into()));
        assert_eq!(take_finished(&ses).len(), 1);
        // 恢复已结束的（直接终态，等 followup 取走）
        restore_finished("sub-901", &ses, "已完成的", "done", "上次的结果");
        restore_finished("sub-902", &ses, "已取消的", "stopped", "");
        assert_eq!(running(&ses), 0);
        let fin = take_finished(&ses);
        assert_eq!(fin.len(), 2);
        assert!(fin.iter().any(|(id, _, t)| id == "sub-901" && t.contains("上次的结果")));
        assert!(fin.iter().any(|(id, _, t)| id == "sub-902" && t.contains("已取消")));
        // 新登记不会撞上恢复的 id
        register_with_id("sub-991", &ses, "占位");
        let newid = register(&ses, "新任务");
        assert_ne!(newid, "sub-991");
    }
}
