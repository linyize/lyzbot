use anyhow::Result;
use crate::store::Store;

/// 两个记忆库：memory=助手笔记/任务经验；user=用户画像/偏好（Hermes 同款双库）
pub const STORES: [&str; 2] = ["memory", "user"];

/// 规范化 store 名：空→memory；非法→Err
pub fn norm_store(s: &str) -> std::result::Result<&'static str, String> {
    let s = s.trim();
    if s.is_empty() || s == "memory" {
        Ok("memory")
    } else if s == "user" {
        Ok("user")
    } else {
        Err(format!("store 只能是 memory 或 user: {s}"))
    }
}

/// 单条记忆的预算成本（字符数 + id 前缀开销 8）
pub fn cost(m: &str) -> usize {
    m.chars().count() + 8
}

/// 某库的已用字符数（与预算口径一致）
pub fn used(store: &Store, which: &str) -> Result<usize> {
    Ok(store.memories(which)?.iter().map(|m| cost(m)).sum())
}

pub fn all(store: &Store, which: &str) -> Result<Vec<String>> {
    store.memories(which)
}

pub fn add(store: &Store, which: &str, content: &str) -> Result<i64> {
    store.add_memory(content, which)
}

/// 去重添加（同库内）：已有相同内容（trim 后）则不重复入库，返回是否新增
pub fn add_dedup(store: &Store, which: &str, content: &str) -> Result<bool> {
    let c = content.trim();
    if c.is_empty() {
        return Ok(false);
    }
    if store.memories(which)?.iter().any(|m| m.trim() == c) {
        return Ok(false);
    }
    store.add_memory(c, which)?;
    Ok(true)
}

/// 按字符预算裁剪的记忆（带 id）：从最新往回装，装不下的旧条目舍弃
pub fn with_budget(store: &Store, which: &str, budget: usize) -> Result<Vec<(i64, String)>> {
    let rows = store.memories_with_ids(which)?;
    let mut used = 0usize;
    let mut keep = Vec::new();
    for (id, m) in rows.into_iter().rev() {
        let c = cost(&m);
        if used + c > budget && !keep.is_empty() {
            break;
        }
        used += c;
        keep.push((id, m));
    }
    keep.reverse();
    Ok(keep)
}

/// 删除记忆：spec 纯数字按 id（不区分库），否则按子串匹配（which=None 搜全部库）。返回被删内容列表
pub fn forget(store: &Store, which: Option<&str>, spec: &str) -> Result<Vec<String>> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(vec![]);
    }
    if let Ok(id) = spec.parse::<i64>() {
        if let Some(c) = store.delete_memory_id(id)? {
            return Ok(vec![c]);
        }
        // 按数字 id 没删到就退回子串匹配（内容里可能就含这个数字）
    }
    let rows = store.delete_memories_like(which, spec)?;
    Ok(rows.into_iter().map(|(_, c)| c).collect())
}

/// 替换记忆：在 which 库内按子串找旧条目，恰好命中 1 条则整条替换成 new_text。
/// 替换后超出 budget 拒绝（返回 Err）。返回被替换的旧内容；命中 0/多条返回 Err（附引导信息）
pub fn replace(
    store: &Store,
    which: &str,
    old_text: &str,
    new_text: &str,
    budget: usize,
) -> std::result::Result<String, String> {
    let old_text = old_text.trim();
    let new_text = new_text.trim();
    if old_text.is_empty() || new_text.is_empty() {
        return Err("old_text 和 new_text 都不能为空".to_string());
    }
    let rows = store.memories_with_ids(which).map_err(|e| e.to_string())?;
    let hits: Vec<(i64, String)> = rows
        .into_iter()
        .filter(|(_, m)| m.contains(old_text))
        .collect();
    match hits.len() {
        0 => Err(format!("[{which}] 库中没有包含「{old_text}」的记忆")),
        1 => {
            let (id, old) = &hits[0];
            let cur = used(store, which).map_err(|e| e.to_string())?;
            let after = cur - cost(old) + cost(new_text);
            if after > budget {
                return Err(format!(
                    "替换后超出预算（{}→{} > {budget} 字符），请把 new_text 压缩得更短，或先 forget_memory 删掉不用的条目",
                    cur, after
                ));
            }
            store
                .update_memory_content(*id, new_text)
                .map_err(|e| e.to_string())?;
            Ok(old.clone())
        }
        n => {
            let list: Vec<String> = hits
                .iter()
                .map(|(id, m)| format!("[{id}] {}", m.chars().take(40).collect::<String>()))
                .collect();
            Err(format!(
                "old_text 命中 {n} 条，请用更长的唯一子串或改用 id 删除：{}",
                list.join("；")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let p = std::env::temp_dir()
            .join(format!("lyzbot_memory_test_{tag}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        (Store::open(&p).unwrap(), p)
    }

    #[test]
    fn dual_store_isolated_and_budget() {
        let (s, p) = tmp_store("dual");
        assert!(add_dedup(&s, "memory", "笔记A").unwrap());
        assert!(add_dedup(&s, "user", "画像A").unwrap());
        // 同内容不同库不算重复
        assert!(add_dedup(&s, "user", "笔记A").unwrap());
        // 同库重复拒绝
        assert!(!add_dedup(&s, "memory", "笔记A").unwrap());
        assert_eq!(all(&s, "memory").unwrap().len(), 1);
        assert_eq!(all(&s, "user").unwrap().len(), 2);
        // 预算按库独立
        let u_mem = used(&s, "memory").unwrap();
        let u_user = used(&s, "user").unwrap();
        assert!(u_user > u_mem);
        let keep = with_budget(&s, "user", u_mem).unwrap();
        assert_eq!(keep.len(), 1); // 预算只装得下 1 条
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn replace_by_substring() {
        let (s, p) = tmp_store("replace");
        add(&s, "memory", "用户喜欢简洁回复并且不要废话").unwrap();
        add(&s, "memory", "别的条目").unwrap();
        let old = replace(&s, "memory", "简洁回复", "用户偏好：回复要极简", 4500).unwrap();
        assert!(old.contains("简洁回复"));
        let rows = all(&s, "memory").unwrap();
        assert!(rows.iter().any(|m| m == "用户偏好：回复要极简"));
        assert!(!rows.iter().any(|m| m.contains("简洁回复")));
        // 0 命中
        assert!(replace(&s, "memory", "不存在的串", "x", 4500).is_err());
        // 命中多条
        add(&s, "memory", "重复的尾巴A").unwrap();
        add(&s, "memory", "重复的尾巴B").unwrap();
        let e = replace(&s, "memory", "重复的尾巴", "x", 4500).unwrap_err();
        assert!(e.contains("命中 2 条"));
        // 按库隔离：user 库找不到 memory 的条目
        assert!(replace(&s, "user", "别的条目", "x", 4500).is_err());
        // 替换后超预算被拒
        let e2 = replace(&s, "memory", "用户偏好", &"超长".repeat(2000), 100).unwrap_err();
        assert!(e2.contains("超出预算"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn forget_with_store_scope() {
        let (s, p) = tmp_store("forget");
        add(&s, "memory", "共同子串X").unwrap();
        add(&s, "user", "共同子串X").unwrap();
        let v = forget(&s, Some("user"), "共同子串").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(all(&s, "memory").unwrap().len(), 1);
        assert_eq!(all(&s, "user").unwrap().len(), 0);
        let _ = std::fs::remove_file(&p);
    }
}
