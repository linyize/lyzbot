//! 远程对话通道（组网链路 chat 帧）：hub 网页 ↔ 节点 agent（纯文本 + markdown，不支持多媒体/文件）
//!
//! 帧协议（复用 link 的 TLS 长连接，不新增端口/认证）：
//!   hub → 节点   {"t":"chat","op":"open","cid":"<对话id>"}
//!                {"t":"chat","op":"send","cid":..,"text":"..."}
//!                {"t":"chat","op":"approve","cid":..,"decision":"allow_once|allow_always|deny"}
//!                {"t":"chat","op":"close","cid":..}
//!   节点 → hub   {"t":"chat_ev","cid":..,"ev":"opened|say|tool|approval|done|error", ...}
//!
//! 权限：节点侧 config `[link] allow_chat = true`（默认关）才受理；未开则回 error。
//! 会话落在节点本地（session = "link:" + cid，会话列表 / `/api/sessions/<sid>/messages` 可查历史）。
//! 工具审批：Approver 的 Prompt 转成 chat_ev `approval`；等 hub 回 `approve` 帧再放行/拒绝，
//! 节点侧经 Agent 的 audit 记录 tool_call（approval 字段标 remote）。

use crate::approve::{Answer, Approver, Decision, Pending, Prompt};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, oneshot};

/// cid 合法性：[A-Za-z0-9_-]{1,64}
pub fn valid_cid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 节点端会话 id 前缀（`link:<cid>`）
pub fn session_id(cid: &str) -> String {
    format!("link:{cid}")
}

// ---------------- hub 侧：网页订阅表 ----------------

struct Sub {
    /// 对应节点连接 id（ctx.links 里的键）
    node_id: String,
    tx: mpsc::UnboundedSender<Value>,
}

fn subs() -> &'static Mutex<HashMap<String, Sub>> {
    static S: OnceLock<Mutex<HashMap<String, Sub>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 已建好订阅、等 SSE 连接来取的接收端（cid → rx）
fn pending_rx() -> &'static Mutex<HashMap<String, mpsc::UnboundedReceiver<Value>>> {
    static P: OnceLock<Mutex<HashMap<String, mpsc::UnboundedReceiver<Value>>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// hub 侧链路回调：把节点发来的 chat_ev 转给对应网页订阅者（无订阅者即丢弃）
pub fn hub_dispatcher() -> crate::link::ChatHandler {
    Arc::new(|_conn: Arc<crate::link::LinkConn>, v: Value| {
        if v["t"].as_str() != Some("chat_ev") {
            return;
        }
        let cid = v["cid"].as_str().unwrap_or("").to_string();
        let mut m = subs().lock().unwrap();
        let dead = match m.get(&cid) {
            Some(s) => s.tx.send(v).is_err(),
            None => false,
        };
        if dead {
            m.remove(&cid);
        }
    })
}

/// hub 侧：为网页对话登记订阅（cid → 事件队列）；返回的 rx 由 SSE 端点取走
pub fn hub_open(cid: &str, node_id: &str) {
    let (tx, rx) = mpsc::unbounded_channel();
    subs().lock().unwrap().insert(cid.to_string(), Sub { node_id: node_id.to_string(), tx });
    pending_rx().lock().unwrap().insert(cid.to_string(), rx);
}

/// SSE 端点取走该 cid 的事件接收端（只能取一次）
pub fn hub_take_stream(cid: &str) -> Option<mpsc::UnboundedReceiver<Value>> {
    pending_rx().lock().unwrap().remove(cid)
}

/// hub 侧：cid 对应的节点连接 id
pub fn hub_node_of(cid: &str) -> Option<String> {
    subs().lock().unwrap().get(cid).map(|s| s.node_id.clone())
}

/// hub 侧：关闭对话（取消订阅）
pub fn hub_close(cid: &str) {
    subs().lock().unwrap().remove(cid);
    pending_rx().lock().unwrap().remove(cid);
}

/// hub 侧：往网页订阅里塞一条本地事件（节点断线等）
pub fn hub_push(cid: &str, v: Value) {
    let mut m = subs().lock().unwrap();
    let dead = match m.get(cid) {
        Some(s) => s.tx.send(v).is_err(),
        None => false,
    };
    if dead {
        m.remove(cid);
    }
}

/// 生成新的对话 id（16 位 hex）
pub fn new_cid() -> String {
    format!("{:016x}", rand::random::<u64>())
}

// ---------------- 本机节点（dashboard 同进程对话；不经组网链路） ----------------

/// 本机节点 id（hub 订阅表 node_id 用；与链路节点 id 不冲突）
pub const LOCAL_NODE_ID: &str = "local";

/// 本机节点会话 id 前缀（`web:<cid>`）
pub fn local_session_id(cid: &str) -> String {
    format!("web:{cid}")
}

/// 本机对话：把一帧 chat 命令（open/send/approve/close）注入 node 侧分派（事件直接回灌 hub 订阅表）
pub fn local_cmd(frame: Value) {
    handle_cmd(Sink::Local, frame);
}

// ---------------- 节点侧：对话登记 + 执行 ----------------

/// 事件回传去处：链路节点发 link 帧；本机节点（dashboard 同进程）直接推 hub 订阅
#[derive(Clone)]
enum Sink {
    Link(Arc<crate::link::LinkConn>),
    Local,
}

impl Sink {
    fn is_local(&self) -> bool {
        matches!(self, Sink::Local)
    }
}

struct Conv {
    /// 节点本地会话 id（link:<cid> / web:<cid>）
    session: String,
    /// 事件回传去处
    sink: Sink,
    /// 待执行的消息队列
    queue: VecDeque<String>,
    /// 是否有 worker 在跑（保证同一对话串行）
    running: bool,
    /// 等待 hub 审批答复的 oneshot
    approval: Option<oneshot::Sender<Decision>>,
}

fn convs() -> &'static Mutex<HashMap<String, Conv>> {
    static C: OnceLock<Mutex<HashMap<String, Conv>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 节点侧链路回调：处理 hub 发来的 chat 命令
pub fn node_dispatcher() -> crate::link::ChatHandler {
    Arc::new(|conn: Arc<crate::link::LinkConn>, v: Value| {
        handle_cmd(Sink::Link(conn), v);
    })
}

/// node 侧 chat 命令处理（链路节点与本机节点共用逻辑）
fn handle_cmd(sink: Sink, v: Value) {
    {
        if v["t"].as_str() != Some("chat") {
            return;
        }
        let cid = v["cid"].as_str().unwrap_or("").to_string();
        if !valid_cid(&cid) {
            return;
        }
        match v["op"].as_str().unwrap_or("") {
            "open" => {
                // 本机节点（dashboard 同进程）不需要 [link] allow_chat：dashboard 已有 token + 可选 MFA
                if !sink.is_local() {
                    if let Err(e) = allow_chat() {
                        emit(&sink, &cid, "error", json!({ "msg": e }));
                        return;
                    }
                }
                let session = if sink.is_local() { local_session_id(&cid) } else { session_id(&cid) };
                {
                    let mut m = convs().lock().unwrap();
                    match m.get_mut(&cid) {
                        Some(c) => c.sink = sink.clone(),
                        None => {
                            m.insert(
                                cid.clone(),
                                Conv {
                                    session: session.clone(),
                                    sink: sink.clone(),
                                    queue: VecDeque::new(),
                                    running: false,
                                    approval: None,
                                },
                            );
                        }
                    }
                }
                emit(&sink, &cid, "opened", json!({ "session": session }));
            }
            "send" => {
                if !sink.is_local() {
                    if let Err(e) = allow_chat() {
                        emit(&sink, &cid, "error", json!({ "msg": e }));
                        return;
                    }
                }
                let text = v["text"].as_str().unwrap_or("").trim().to_string();
                if text.is_empty() {
                    return;
                }
                if text.len() > 200_000 {
                    emit(&sink, &cid, "error", json!({ "msg": "消息过长（上限 200KB）" }));
                    return;
                }
                let mut start = false;
                {
                    let mut m = convs().lock().unwrap();
                    if !m.contains_key(&cid) {
                        emit(&sink, &cid, "error", json!({ "msg": "对话未打开（先发 open）" }));
                        return;
                    }
                    let c = m.get_mut(&cid).unwrap();
                    c.sink = sink.clone();
                    c.queue.push_back(text);
                    if !c.running {
                        c.running = true;
                        start = true;
                    }
                }
                if start {
                    spawn_worker(cid.clone());
                }
            }
            "approve" => {
                let d = match v["decision"].as_str().unwrap_or("") {
                    "allow_once" => Decision::AllowOnce,
                    "allow_always" => Decision::AllowAlways,
                    _ => Decision::Deny,
                };
                let tx = convs().lock().unwrap().get_mut(&cid).and_then(|c| c.approval.take());
                if let Some(tx) = tx {
                    let _ = tx.send(d);
                }
            }
            "close" => {
                convs().lock().unwrap().remove(&cid);
            }
            _ => {}
        }
    }
}

/// 节点侧是否允许远程对话（config `[link] allow_chat = true`）；否则 Err(说明)
fn allow_chat() -> Result<(), String> {
    let cfg = crate::config::Config::load().map_err(|e| format!("节点读配置失败: {e}"))?;
    if cfg.link.as_ref().map(|l| l.allow_chat).unwrap_or(false) {
        Ok(())
    } else {
        Err("节点未开启远程对话（nodes 的 config.toml 加 [link] allow_chat = true）".to_string())
    }
}

fn emit(sink: &Sink, cid: &str, ev: &str, extra: Value) {
    let mut v = extra;
    if let Some(o) = v.as_object_mut() {
        o.insert("t".to_string(), json!("chat_ev"));
        o.insert("cid".to_string(), json!(cid));
        o.insert("ev".to_string(), json!(ev));
    }
    match sink {
        Sink::Link(conn) => conn.send_value(&v),
        Sink::Local => hub_push(cid, v),
    }
}

/// 起一个对话 worker：串行消费该 cid 的排队消息
fn spawn_worker(cid: String) {
    tokio::spawn(async move {
        loop {
            let next = {
                let mut m = convs().lock().unwrap();
                let Some(c) = m.get_mut(&cid) else {
                    return;
                };
                match c.queue.pop_front() {
                    Some(t) => Some((t, c.session.clone(), c.sink.clone())),
                    None => {
                        c.running = false;
                        None
                    }
                }
            };
            let Some((text, session, sink)) = next else {
                return;
            };
            run_turn(&cid, &session, &sink, &text).await;
        }
    });
}

/// 跑一轮：加载配置/存储/工具 → Agent（带审批转发 + 实时事件观察者）→ 回 done/error
async fn run_turn(cid: &str, session: &str, sink: &Sink, text: &str) {
    let cfg = match crate::config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            emit(sink, cid, "error", json!({ "msg": format!("节点读配置失败: {e}") }));
            return;
        }
    };
    let store = match crate::store::Store::open(&cfg.db_path()) {
        Ok(s) => s,
        Err(e) => {
            emit(sink, cid, "error", json!({ "msg": format!("节点打开数据库失败: {e}") }));
            return;
        }
    };
    let reg = match crate::tools::ToolRegistry::discover(&cfg.tools_dir()) {
        Ok(r) => r,
        Err(e) => {
            emit(sink, cid, "error", json!({ "msg": format!("节点加载工具失败: {e}") }));
            return;
        }
    };
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    // 审批/提问转发：Agent 的 Prompt → chat_ev approval → 等 hub 回 approve 帧
    let (ntx, mut nrx) = mpsc::channel::<Prompt>(4);
    let pending: Pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let approver = Approver { session: session.to_string(), pending: pending.clone(), notify: ntx };
    let (fcid, fsink, fsess) = (cid.to_string(), sink.clone(), session.to_string());
    let fwd = tokio::spawn(async move {
        while let Some(p) = nrx.recv().await {
            match p {
                Prompt::Approval { text } => {
                    let (dtx, drx) = oneshot::channel::<Decision>();
                    {
                        let mut m = convs().lock().unwrap();
                        if let Some(c) = m.get_mut(&fcid) {
                            c.approval = Some(dtx);
                        }
                    }
                    emit(&fsink, &fcid, "approval", json!({ "text": text }));
                    let wait = std::time::Duration::from_secs(crate::approve::approval_timeout_secs());
                    let d = match tokio::time::timeout(wait, drx).await {
                        Ok(Ok(d)) => d,
                        _ => Decision::Deny,
                    };
                    {
                        let mut m = convs().lock().unwrap();
                        if let Some(c) = m.get_mut(&fcid) {
                            c.approval = None;
                        }
                    }
                    let mut g = pending.lock().await;
                    if let Some(e) = g.remove(&fsess) {
                        let _ = e.tx.send(Answer::Decision(d));
                    }
                }
                Prompt::Ask { .. } | Prompt::AskMulti { .. } => {
                    // 远程对话只支持文本问答：ask_user 一律跳过（回空文本 → 工具按无答案处理）
                    emit(&fsink, &fcid, "say", json!({ "text": "（节点侧远程对话不支持 ask_user，已跳过）" }));
                    let mut g = pending.lock().await;
                    if let Some(e) = g.remove(&fsess) {
                        let _ = e.tx.send(Answer::Text(String::new()));
                    }
                }
            }
        }
    });
    // 实时事件观察者：中间叙述 → say；本轮工具名 → tool
    let (ocid, osink) = (cid.to_string(), sink.clone());
    let observer = move |kind: &str, v: Value| match kind {
        "say" => emit(&osink, &ocid, "say", json!({ "text": v["text"].as_str().unwrap_or("") })),
        "tool" => emit(&osink, &ocid, "tool", json!({ "names": v["names"].as_str().unwrap_or("") })),
        _ => {}
    };
    let agent = crate::agents::Agent {
        cfg: &cfg,
        store: &store,
        tools: &reg,
        outbox: &outbox,
        bg_jobs: &bg_jobs,
        approve: Some(&approver),
        selfheal: false,
        observer: Some(&observer),
    };
    let res = agent.run(session, text).await;
    fwd.abort();
    match res {
        Ok(reply) => emit(sink, cid, "done", json!({ "text": reply })),
        Err(e) => emit(sink, cid, "error", json!({ "msg": format!("出错: {e}") })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_conn() -> (Arc<crate::link::LinkConn>, mpsc::UnboundedReceiver<String>) {
        crate::link::test_conn("aaaaaaaa11111111", "node", "1.2.3.4:5", "h")
    }

    #[test]
    fn cid_and_session_rules() {
        assert!(valid_cid("abc-DEF_123"));
        assert!(!valid_cid(""));
        assert!(!valid_cid(&"x".repeat(65)));
        assert!(!valid_cid("a/b"));
        assert!(!valid_cid("a b"));
        assert_eq!(session_id("abc"), "link:abc");
        let c = new_cid();
        assert_eq!(c.len(), 16);
        assert!(valid_cid(&c));
    }

    /// hub 侧订阅：chat_ev 按 cid 转发；无订阅/错类型丢弃；close 后不再收到
    #[test]
    fn hub_dispatcher_routes_events() {
        let d = hub_dispatcher();
        let (conn, _rx) = fake_conn();
        let cid = new_cid();
        hub_open(&cid, "node-1");
        let mut rx = hub_take_stream(&cid).expect("open 后应有 rx");
        assert_eq!(hub_node_of(&cid).as_deref(), Some("node-1"));
        d(conn.clone(), json!({"t": "chat_ev", "cid": cid, "ev": "say", "text": "hi"}));
        let got = rx.try_recv().expect("应收到事件");
        assert_eq!(got["ev"], "say");
        assert_eq!(got["text"], "hi");
        // 非 chat_ev 帧不理
        d(conn.clone(), json!({"t": "chat", "cid": cid, "op": "open"}));
        assert!(rx.try_recv().is_err());
        // 未知 cid 不 panic
        d(conn, json!({"t": "chat_ev", "cid": "nope", "ev": "say"}));
        hub_close(&cid);
        assert!(hub_node_of(&cid).is_none());
    }

    /// 节点侧：未开 allow_chat 时 open/send 回 error（测试进程无 config → 读配置失败同样算拒绝）
    #[test]
    fn node_refuses_when_not_allowed() {
        let (conn, mut rx) = fake_conn();
        let d = node_dispatcher();
        d(conn, json!({"t": "chat", "op": "open", "cid": "t1"}));
        let line = rx.try_recv().expect("应有回帧");
        let v: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["t"], "chat_ev");
        assert_eq!(v["cid"], "t1");
        assert_eq!(v["ev"], "error");
        let msg = v["msg"].as_str().unwrap_or("");
        // 有配置但没开 → allow_chat 提示；测试机没有 config.toml → 读配置失败（同样算拒绝）
        assert!(msg.contains("allow_chat") || msg.contains("读配置失败"), "{v}");
        assert!(convs().lock().unwrap().get("t1").is_none(), "被拒时不应登记对话");
    }

    /// 节点侧 approve 帧：把决定交给等着的 oneshot（审批流程的 hub→节点回话这一半）
    #[test]
    fn approve_resolves_pending_decision() {
        let (conn, _rx) = fake_conn();
        let (dtx, mut drx) = oneshot::channel::<Decision>();
        convs().lock().unwrap().insert(
            "ap1".to_string(),
            Conv {
                session: session_id("ap1"),
                sink: Sink::Link(conn.clone()),
                queue: VecDeque::new(),
                running: false,
                approval: Some(dtx),
            },
        );
        let d = node_dispatcher();
        d(conn.clone(), json!({"t": "chat", "op": "approve", "cid": "ap1", "decision": "allow_always"}));
        assert_eq!(drx.try_recv().unwrap(), Decision::AllowAlways);
        assert!(convs().lock().unwrap().get("ap1").unwrap().approval.is_none(), "答复后应清掉 oneshot");
        // deny / 非法值按拒绝；未知 cid 不炸
        let (dtx2, mut drx2) = oneshot::channel::<Decision>();
        convs().lock().unwrap().get_mut("ap1").unwrap().approval = Some(dtx2);
        d(conn.clone(), json!({"t": "chat", "op": "approve", "cid": "ap1", "decision": "whatever"}));
        assert_eq!(drx2.try_recv().unwrap(), Decision::Deny);
        d(conn, json!({"t": "chat", "op": "approve", "cid": "nocid", "decision": "deny"}));
        convs().lock().unwrap().remove("ap1");
    }

    #[test]
    fn node_dispatcher_ignores_bad_frames() {
        let (conn, mut rx) = fake_conn();
        let d = node_dispatcher();
        d(conn.clone(), json!({"t": "chat", "op": "open", "cid": "../evil"}));
        d(conn.clone(), json!({"t": "chat_ev"}));
        d(conn, json!({"t": "chat", "op": "send", "cid": "", "text": "x"}));
        assert!(rx.try_recv().is_err(), "非法帧应无任何输出");
        let m = convs().lock().unwrap();
        assert!(!m.contains_key("../evil") && !m.contains_key(""), "非法帧不应登记对话");
    }

    /// 本机节点：不走链路、不要 allow_chat；open 回 opened（session=web:<cid>），事件经 hub 订阅回灌
    #[tokio::test]
    async fn local_node_open_and_close() {
        let cid = new_cid();
        hub_open(&cid, LOCAL_NODE_ID);
        let mut rx = hub_take_stream(&cid).expect("rx");
        local_cmd(json!({"t": "chat", "op": "open", "cid": cid}));
        let mut opened = None;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            while let Ok(v) = rx.try_recv() {
                if v["ev"] == "opened" {
                    opened = Some(v);
                }
            }
            if opened.is_some() {
                break;
            }
        }
        let v = opened.expect("应收到 opened 事件");
        assert_eq!(v["session"], local_session_id(&cid));
        assert!(v["session"].as_str().unwrap().starts_with("web:"));
        assert!(convs().lock().unwrap().contains_key(&cid));
        local_cmd(json!({"t": "chat", "op": "close", "cid": cid}));
        assert!(convs().lock().unwrap().get(&cid).is_none());
        hub_close(&cid);
    }
}
