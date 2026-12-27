//! 写入审批闸（学 Hermes `write_approval`）：
//! memory / skills 的写操作在闸开启时先「暂存」到 `<data_dir>/pending/<kind>/<id>.json`，
//! 用户用 `/memory pending|approve|reject`、`/skills pending|diff|approve|reject` 审核后才真正落盘；
//! 闸开关：config 顶层 `memory_write_approval` / `skills_write_approval`，
//! 或 `/memory approval on|off`、`/skills approval on|off` 写 `<data_dir>/approval_gates.json` 覆盖（即时生效，不用重启）。
//! 记忆的 patch/remove 暂存时记录目标条目（id + 全文）作 pin：批准时条目已变则拒绝（学 Hermes staged patch pin）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};

use crate::config::Config;
use crate::store::Store;

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// 待审批条目
#[derive(Debug, Clone)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub action: String,
    /// 一行摘要（pending 列表里展示）
    pub summary: String,
    pub payload: Value,
    pub created_at: u64,
}

fn pending_dir_in(base: &Path, kind: &str) -> PathBuf {
    base.join("pending").join(kind)
}

// ───────────────────────── 闸开关 ─────────────────────────

pub fn enabled_in(base: &Path, cfg: &Config, kind: &str) -> bool {
    if let Ok(s) = std::fs::read_to_string(base.join("approval_gates.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(b) = v[kind].as_bool() {
                return b;
            }
        }
    }
    match kind {
        "memory" => cfg.memory_write_approval.unwrap_or(false),
        _ => cfg.skills_write_approval.unwrap_or(false),
    }
}

pub fn enabled(cfg: &Config, kind: &str) -> bool {
    enabled_in(&crate::config::data_dir(), cfg, kind)
}

pub fn set_gate_in(base: &Path, kind: &str, on: bool) -> std::io::Result<()> {
    let p = base.join("approval_gates.json");
    let mut v: Value = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    v[kind] = json!(on);
    std::fs::create_dir_all(base)?;
    std::fs::write(&p, v.to_string())
}

pub fn set_gate(kind: &str, on: bool) -> std::io::Result<()> {
    set_gate_in(&crate::config::data_dir(), kind, on)
}

// ───────────────────────── 暂存/读取/删除 ─────────────────────────

fn new_id(kind: &str) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) % 1000;
    let p = if kind == "memory" { "m" } else { "s" };
    format!("{p}{ms}{seq:03}")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

pub fn stage_in(
    base: &Path,
    kind: &str,
    action: &str,
    summary: &str,
    payload: Value,
) -> std::io::Result<Item> {
    let dir = pending_dir_in(base, kind);
    std::fs::create_dir_all(&dir)?;
    let id = new_id(kind);
    let item = Item {
        id: id.clone(),
        kind: kind.to_string(),
        action: action.to_string(),
        summary: summary.to_string(),
        payload,
        created_at: crate::skills::now_unix(),
    };
    let data = json!({
        "id": item.id, "kind": item.kind, "action": item.action,
        "summary": item.summary, "payload": item.payload, "created_at": item.created_at,
    });
    let tmp = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&tmp, data.to_string())?;
    std::fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    Ok(item)
}

pub fn list_in(base: &Path, kind: &str) -> Vec<Item> {
    let dir = pending_dir_in(base, kind);
    let mut items: Vec<Item> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Some(it) = parse_item(&p) {
                items.push(it);
            }
        }
    }
    items.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    items
}

pub fn load_in(base: &Path, kind: &str, id: &str) -> Option<Item> {
    if !valid_id(id) {
        return None;
    }
    parse_item(&pending_dir_in(base, kind).join(format!("{id}.json")))
}

fn parse_item(p: &Path) -> Option<Item> {
    let s = std::fs::read_to_string(p).ok()?;
    let v: Value = serde_json::from_str(&s).ok()?;
    Some(Item {
        id: v["id"].as_str()?.to_string(),
        kind: v["kind"].as_str().unwrap_or("").to_string(),
        action: v["action"].as_str().unwrap_or("").to_string(),
        summary: v["summary"].as_str().unwrap_or("").to_string(),
        payload: v["payload"].clone(),
        created_at: v["created_at"].as_u64().unwrap_or(0),
    })
}

pub fn remove_in(base: &Path, kind: &str, id: &str) -> bool {
    if !valid_id(id) {
        return false;
    }
    std::fs::remove_file(pending_dir_in(base, kind).join(format!("{id}.json"))).is_ok()
}

fn staged_reply(kind: &str, item: &Item) -> String {
    let cmds = if kind == "memory" { "/memory" } else { "/skills" };
    format!(
        "⏳ 已暂存待审批 #{}（写入审批已开启）：{}\n用户用 {} approve {} 应用、{} reject {} 丢弃（{} pending 查看全部）。",
        item.id, item.summary, cmds, item.id, cmds, item.id, cmds
    )
}

// ───────────────────────── 记忆写操作拦截 ─────────────────────────

/// remember 拦截：闸开 → 暂存 add。Ok(Some(文本)) = 已暂存；Ok(None) = 未开闸（照常执行）；Err = 安全检查拒绝
pub fn try_stage_memory_add_in(
    base: &Path,
    cfg: &Config,
    which: &str,
    content: &str,
) -> std::result::Result<Option<String>, String> {
    if !enabled_in(base, cfg, "memory") {
        return Ok(None);
    }
    crate::memory::scan_entry(content)?;
    let short: String = content.chars().take(60).collect();
    let item = stage_in(
        base,
        "memory",
        "add",
        &format!("add [{which}] {short}"),
        json!({"store": which, "content": content}),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(staged_reply("memory", &item)))
}

/// patch_memory 拦截：闸开 → 先解析目标并 pin（id+全文）再暂存
pub fn try_stage_memory_patch_in(
    base: &Path,
    store: &Store,
    cfg: &Config,
    which: &str,
    old_text: &str,
    new_text: &str,
) -> std::result::Result<Option<String>, String> {
    if !enabled_in(base, cfg, "memory") {
        return Ok(None);
    }
    let (id, old, new_entry) = crate::memory::compute_patch(store, which, old_text, new_text)?;
    crate::memory::scan_entry(&new_entry)?;
    let summary = format!(
        "patch [{which}] {} → {}",
        old.chars().take(40).collect::<String>(),
        new_entry.chars().take(40).collect::<String>()
    );
    let item = stage_in(
        base,
        "memory",
        "patch",
        &summary,
        json!({"store": which, "old_text": old_text.trim(), "new_text": new_text.trim(),
               "pin_id": id, "pin_content": old}),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(staged_reply("memory", &item)))
}

/// forget_memory 拦截：闸开 → 现在解析出将被删的条目（id+全文）作 pin 再暂存
pub fn try_stage_memory_forget_in(
    base: &Path,
    store: &Store,
    cfg: &Config,
    scope: Option<&str>,
    spec: &str,
) -> std::result::Result<Option<String>, String> {
    if !enabled_in(base, cfg, "memory") {
        return Ok(None);
    }
    let rows = crate::memory::resolve_forget(store, scope, spec).map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(Some(format!("没有找到匹配「{spec}」的记忆")));
    }
    let targets: Vec<Value> = rows
        .iter()
        .map(|(w, id, c)| json!({"store": w, "id": id, "content": c}))
        .collect();
    let first: String = rows[0].2.chars().take(40).collect();
    let summary = format!("remove {} 条（{first} 等）", rows.len());
    let item = stage_in(
        base,
        "memory",
        "remove",
        &summary,
        json!({"targets": targets}),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(staged_reply("memory", &item)))
}

/// autoDream 整理结果拦截：闸开 → 把整理后的整份清单暂存为一条 dream 项
pub fn try_stage_memory_dream_in(
    base: &Path,
    cfg: &Config,
    items: &[String],
) -> std::result::Result<Option<String>, String> {
    if !enabled_in(base, cfg, "memory") {
        return Ok(None);
    }
    let summary = format!("autoDream 整理合并为 {} 条", items.len());
    let item = stage_in(
        base,
        "memory",
        "dream",
        &summary,
        json!({"items": items}),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(staged_reply("memory", &item)))
}

// ───────────────────────── 技能写操作拦截 ─────────────────────────

pub fn is_skill_write_op(op: &str) -> bool {
    matches!(op, "create" | "update" | "delete" | "write_file" | "remove_file")
}

/// skill_manage 拦截：闸开且是写操作 → 暂存整个 args；读/列操作不拦。Ok(None) = 照常执行
pub fn try_stage_skill_manage_in(
    base: &Path,
    cfg: &Config,
    args: &Value,
) -> std::result::Result<Option<String>, String> {
    let op = args["op"].as_str().unwrap_or("").trim();
    if !enabled_in(base, cfg, "skills") || !is_skill_write_op(op) {
        return Ok(None);
    }
    let name = args["name"].as_str().unwrap_or("").trim();
    let path = args["path"].as_str().unwrap_or("").trim();
    let summary = if path.is_empty() {
        format!("skill {op} {name}")
    } else {
        format!("skill {op} {name}/{path}")
    };
    let item = stage_in(base, "skills", op, &summary, args.clone()).map_err(|e| e.to_string())?;
    Ok(Some(staged_reply("skills", &item)))
}

// ───────────────────────── 审批（approve）─────────────────────────

/// apply 结果：Ok(文本) = 已应用（条目移出 pending）；Err(原因) = 未应用（条目保留）
pub fn apply_memory_item_in(
    base: &Path,
    store: &Store,
    cfg: &Config,
    item: &Item,
) -> std::result::Result<String, String> {
    let p = &item.payload;
    match item.action.as_str() {
        "add" => {
            let which = crate::memory::norm_store(p["store"].as_str().unwrap_or(""))?;
            let content = p["content"].as_str().unwrap_or("").trim().to_string();
            let budget = mem_budget(cfg, which);
            let u = crate::memory::used(store, which).map_err(|e| e.to_string())?;
            if u + crate::memory::cost(&content) > budget {
                return Err(crate::memory::over_budget_error(store, which, u, budget, crate::memory::cost(&content)));
            }
            match crate::memory::add_dedup(store, which, &content).map_err(|e| e.to_string())? {
                true => Ok(format!("✅ 已记住[{which}]: {content}")),
                false => Ok(format!("（已存在相同记忆，未重复添加[{which}]）")),
            }
        }
        "patch" => {
            let which = crate::memory::norm_store(p["store"].as_str().unwrap_or(""))?;
            let old_text = p["old_text"].as_str().unwrap_or("");
            let new_text = p["new_text"].as_str().unwrap_or("");
            let pin_id = p["pin_id"].as_i64().unwrap_or(0);
            let pin_content = p["pin_content"].as_str().unwrap_or("");
            // pin 校验：目标条目必须还在且内容未被改过
            let cur = store.memories_with_ids(which).map_err(|e| e.to_string())?;
            match cur.iter().find(|(id, _)| *id == pin_id) {
                Some((_, c)) if c == pin_content => {}
                _ => return Err("目标条目在暂存后已变化（被改/被删），拒绝应用；请 reject 后重新发起".to_string()),
            }
            let budget = mem_budget(cfg, which);
            let old = crate::memory::patch(store, which, old_text, new_text, budget)?;
            Ok(format!("✅ 已修改记忆: 「{old}」→「{new_text}」"))
        }
        "remove" => {
            let targets = p["targets"].as_array().cloned().unwrap_or_default();
            if targets.is_empty() {
                return Ok("（空的目标列表，忽略）".to_string());
            }
            // 先全部校验 pin，再删
            for t in &targets {
                let which = crate::memory::norm_store(t["store"].as_str().unwrap_or(""))?;
                let id = t["id"].as_i64().unwrap_or(0);
                let content = t["content"].as_str().unwrap_or("");
                let cur = store.memories_with_ids(which).map_err(|e| e.to_string())?;
                match cur.iter().find(|(i, _)| *i == id) {
                    Some((_, c)) if c == content => {}
                    _ => return Err("目标条目在暂存后已变化（被改/被删），拒绝应用；请 reject 后重新发起".to_string()),
                }
            }
            let mut n = 0;
            let mut removed = Vec::new();
            for t in &targets {
                let id = t["id"].as_i64().unwrap_or(0);
                if let Some(c) = store.delete_memory_id(id).map_err(|e| e.to_string())? {
                    n += 1;
                    removed.push(c.chars().take(40).collect::<String>());
                }
            }
            Ok(format!("✅ 已删除 {n} 条记忆: {}", removed.join("；")))
        }
        "dream" => {
            let items: Vec<String> = p["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if items.is_empty() {
                return Err("整理结果为空，拒绝应用".to_string());
            }
            for it in &items {
                crate::memory::scan_entry(it)?;
            }
            let old = crate::memory::all(store, "memory").map_err(|e| e.to_string())?;
            let backup_dir = crate::config::data_dir().join("memory_backups");
            let _ = std::fs::create_dir_all(&backup_dir);
            let _ = std::fs::write(
                backup_dir.join(format!("memory-{}.txt", crate::skills::now_unix())),
                old.join("\n") + "\n",
            );
            store.clear_memories("memory").map_err(|e| e.to_string())?;
            let mut n = 0;
            for it in &items {
                if crate::memory::add_dedup(store, "memory", it).map_err(|e| e.to_string())? {
                    n += 1;
                }
            }
            let _ = base; // base 未用到但保留注入
            Ok(format!("✅ autoDream 整理已应用：{n} 条"))
        }
        other => Err(format!("未知的暂存动作: {other}")),
    }
}

pub fn apply_skill_item_in(base: &Path, cfg: &Config, item: &Item) -> std::result::Result<String, String> {
    let out = crate::agents::skill_manage_exec(&cfg.skills_dir(), &item.payload);
    if out.starts_with("ERROR") {
        return Err(out);
    }
    let _ = base;
    Ok(format!("✅ {out}"))
}

fn mem_budget(cfg: &Config, which: &str) -> usize {
    if which == "user" {
        cfg.user_budget.unwrap_or(1500)
    } else {
        cfg.memory_budget.unwrap_or(2000)
    }
}

fn id_list(base: &Path, kind: &str, arg: &str) -> Vec<String> {
    let a = arg.trim();
    if a == "all" {
        return list_in(base, kind).into_iter().map(|i| i.id).collect();
    }
    vec![a.to_string()]
}

/// `/memory approve <id|all>` 处理：返回面向用户的汇总
pub fn approve_memory_in(base: &Path, store: &Store, cfg: &Config, arg: &str) -> String {
    let ids = id_list(base, "memory", arg);
    if ids.is_empty() || ids[0].is_empty() {
        return "用法：/memory approve <id|all>".to_string();
    }
    let mut lines = Vec::new();
    for id in ids {
        let Some(item) = load_in(base, "memory", &id) else {
            lines.push(format!("❌ #{id}：没有这条待审批记录"));
            continue;
        };
        match apply_memory_item_in(base, store, cfg, &item) {
            Ok(msg) => {
                remove_in(base, "memory", &id);
                lines.push(msg);
            }
            Err(e) => lines.push(format!("⚠️ #{id} 未应用（保留待审）：{e}")),
        }
    }
    lines.join("\n")
}

/// `/memory reject <id|all>`
pub fn reject_memory_in(base: &Path, arg: &str) -> String {
    let ids = id_list(base, "memory", arg);
    if ids.is_empty() {
        return "（没有待审批的记忆写入）".to_string();
    }
    let mut lines = Vec::new();
    for id in ids {
        if remove_in(base, "memory", &id) {
            lines.push(format!("🗑 已丢弃 #{id}"));
        } else {
            lines.push(format!("❌ #{id}：没有这条待审批记录"));
        }
    }
    lines.join("\n")
}

pub fn approve_skills_in(base: &Path, cfg: &Config, arg: &str) -> String {
    let ids = id_list(base, "skills", arg);
    if ids.is_empty() || ids[0].is_empty() {
        return "用法：/skills approve <id|all>".to_string();
    }
    let mut lines = Vec::new();
    for id in ids {
        let Some(item) = load_in(base, "skills", &id) else {
            lines.push(format!("❌ #{id}：没有这条待审批记录"));
            continue;
        };
        match apply_skill_item_in(base, cfg, &item) {
            Ok(msg) => {
                remove_in(base, "skills", &id);
                lines.push(msg);
            }
            Err(e) => lines.push(format!("⚠️ #{id} 未应用（保留待审）：{e}")),
        }
    }
    lines.join("\n")
}

pub fn reject_skills_in(base: &Path, arg: &str) -> String {
    let ids = id_list(base, "skills", arg);
    if ids.is_empty() {
        return "（没有待审批的技能写入）".to_string();
    }
    let mut lines = Vec::new();
    for id in ids {
        if remove_in(base, "skills", &id) {
            lines.push(format!("🗑 已丢弃 #{id}"));
        } else {
            lines.push(format!("❌ #{id}：没有这条待审批记录"));
        }
    }
    lines.join("\n")
}

/// `/skills diff <id>`：展示暂存的技能写入内容（全文/补丁按新旧对）
pub fn skills_diff_in(base: &Path, id: &str) -> String {
    let Some(item) = load_in(base, "skills", id.trim()) else {
        return format!("❌ 没有这条待审批记录: {id}");
    };
    let p = &item.payload;
    let mut s = format!("📄 #{}\n{}（{}）\n", item.id, item.summary, item.action);
    let cut = |x: &str, n: usize| -> String {
        let c: String = x.chars().take(n).collect();
        if x.chars().count() > n {
            c + "…（截断，全文见 pending/skills 文件）"
        } else {
            c
        }
    };
    if item.action == "update" && p["old_string"].is_string() {
        s.push_str(&format!("old_string:\n{}\n\nnew_string:\n{}\n", cut(p["old_string"].as_str().unwrap_or(""), 1500), cut(p["new_string"].as_str().unwrap_or(""), 1500)));
    } else if let Some(c) = p["content"].as_str() {
        s.push_str(&format!("内容：\n{}\n", cut(c, 2000)));
    }
    s
}

/// pending 列表（给命令展示用）
pub fn pending_list_text_in(base: &Path, cfg: &Config, kind: &str) -> String {
    let items = list_in(base, kind);
    let gate_str = if enabled_in(base, cfg, kind) { "开" } else { "关" };
    if items.is_empty() {
        return format!("（没有待审批的{}写入；approval：{gate_str}）", if kind == "memory" { "记忆" } else { "技能" });
    }
    let mut s = format!("待审批{}写入 {} 条（approval：{gate_str}）：\n", if kind == "memory" { "记忆" } else { "技能" }, items.len());
    for it in &items {
        s.push_str(&format!("#{} [{}] {}（{}）\n", it.id, it.action, it.summary, it.created_at));
    }
    let cmds = if kind == "memory" { "/memory" } else { "/skills" };
    if kind == "memory" {
        s.push_str(&format!("{} approve <id|all> 应用｜{} reject <id|all> 丢弃", cmds, cmds));
    } else {
        s.push_str(&format!("{} diff <id> 看内容｜{} approve <id|all> 应用｜{} reject <id|all> 丢弃", cmds, cmds, cmds));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_base(tag: &str) -> (std::path::PathBuf, Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lyzbot_gate_test_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        (dir.clone(), store, db)
    }

    fn cfg(approval: bool) -> Config {
        let s = format!(
            "memory_write_approval = {approval}\nskills_write_approval = {approval}\n[model]\napi_base = \"http://127.0.0.1:1/v1\"\napi_key = \"x\"\nmodel = \"mock\"\n"
        );
        toml::from_str::<Config>(&s).unwrap()
    }

    #[test]
    fn gate_toggle_override() {
        let (base, _store, _db) = tmp_base("toggle");
        let c = cfg(false);
        assert!(!enabled_in(&base, &c, "memory"));
        set_gate_in(&base, "memory", true).unwrap();
        assert!(enabled_in(&base, &c, "memory")); // 覆盖文件优先于 config
        assert!(!enabled_in(&base, &c, "skills"));
        set_gate_in(&base, "memory", false).unwrap();
        assert!(!enabled_in(&base, &c, "memory"));
        let c2 = cfg(true);
        assert!(enabled_in(&base, &c2, "skills"));
    }

    #[test]
    fn stage_and_approve_memory_add_patch_remove() {
        let (base, store, _db) = tmp_base("mem");
        let c = cfg(true);
        // add：闸开 → 暂存，库不变
        let msg = try_stage_memory_add_in(&base, &c, "memory", "条目甲：旧的事实").unwrap().unwrap();
        assert!(msg.contains("已暂存待审批"), "{msg}");
        assert!(crate::memory::all(&store, "memory").unwrap().is_empty());
        let id = list_in(&base, "memory")[0].id.clone();
        // 批准 add → 落库
        let out = approve_memory_in(&base, &store, &c, &id);
        assert!(out.contains("已记住"), "{out}");
        assert_eq!(crate::memory::all(&store, "memory").unwrap().len(), 1);
        assert!(list_in(&base, "memory").is_empty());
        // patch：暂存并 pin
        try_stage_memory_patch_in(&base, &store, &c, "memory", "旧的事实", "新的事实").unwrap().unwrap();
        assert!(crate::memory::all(&store, "memory").unwrap()[0].contains("旧的事实"));
        // 暂存后条目被外部改掉 → 批准被拒且保留待审
        let pid = list_in(&base, "memory")[0].id.clone();
        let rows = store.memories_with_ids("memory").unwrap();
        store.update_memory_content(rows[0].0, "条目甲：被外部改动").unwrap();
        let out = approve_memory_in(&base, &store, &c, &pid);
        assert!(out.contains("已变化"), "{out}");
        assert_eq!(list_in(&base, "memory").len(), 1); // 保留待审
        reject_memory_in(&base, &pid);
        assert!(list_in(&base, "memory").is_empty());
        // remove：pin 校验通过后删除
        try_stage_memory_forget_in(&base, &store, &c, None, "被外部改动").unwrap().unwrap();
        let rid = list_in(&base, "memory")[0].id.clone();
        let out = approve_memory_in(&base, &store, &c, &rid);
        assert!(out.contains("已删除"), "{out}");
        assert!(crate::memory::all(&store, "memory").unwrap().is_empty());
        // 闸关 → 不暂存
        let c_off = cfg(false);
        assert!(try_stage_memory_add_in(&base, &c_off, "memory", "x").unwrap().is_none());
    }

    #[test]
    fn stage_and_approve_dream() {
        let (base, store, _db) = tmp_base("dream");
        let c = cfg(true);
        for i in 0..3 {
            crate::memory::add(&store, "memory", &format!("旧条目{i}")).unwrap();
        }
        try_stage_memory_dream_in(&base, &c, &["合并条目".to_string()]).unwrap().unwrap();
        assert_eq!(crate::memory::all(&store, "memory").unwrap().len(), 3);
        let id = list_in(&base, "memory")[0].id.clone();
        let out = approve_memory_in(&base, &store, &c, &id);
        assert!(out.contains("已应用"), "{out}");
        assert_eq!(crate::memory::all(&store, "memory").unwrap(), vec!["合并条目".to_string()]);
    }

    #[test]
    fn stage_skill_write_and_approve() {
        let (base, _store, _db) = tmp_base("skill");
        let c = cfg(true);
        let sk_dir = base.join("skills");
        std::fs::create_dir_all(&sk_dir).unwrap();
        let mut c2 = c.clone();
        c2.skills_dir = Some(sk_dir.to_string_lossy().to_string());
        // 写操作暂存（文件未创建）
        let args = json!({"op":"create","name":"gate-demo","content":"---\nname: gate-demo\ndescription: x\n---\n正文\n"});
        let msg = try_stage_skill_manage_in(&base, &c2, &args).unwrap().unwrap();
        assert!(msg.contains("已暂存待审批"), "{msg}");
        assert!(crate::skills::load(&sk_dir, "gate-demo").is_none());
        // 读操作不拦
        assert!(try_stage_skill_manage_in(&base, &c2, &json!({"op":"list"})).unwrap().is_none());
        let id = list_in(&base, "skills")[0].id.clone();
        let d = skills_diff_in(&base, &id);
        assert!(d.contains("正文"), "{d}");
        let out = approve_skills_in(&base, &c2, &id);
        assert!(out.contains("已创建技能"), "{out}");
        assert!(crate::skills::load(&sk_dir, "gate-demo").is_some());
        assert!(list_in(&base, "skills").is_empty());
        // reject 不落盘
        try_stage_skill_manage_in(&base, &c2, &json!({"op":"create","name":"gate-demo2","content":"x"})).unwrap().unwrap();
        let id2 = list_in(&base, "skills")[0].id.clone();
        reject_skills_in(&base, &id2);
        assert!(crate::skills::load(&sk_dir, "gate-demo2").is_none());
    }
}
