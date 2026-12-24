//! 文件写前快照 + 恢复（学 opencode 的 snapshot/revert 简化版）
//!
//! - 快照目录：`<data_dir>/snapshots/<ts_millis>/{manifest.json, files/<n>.bin}`，保留最近 20 份
//! - 触发点：写文件类工具（write_text_file / patch_file 经 tools.rs 统一入口；apply_patch 内置）
//!   修改前把目标文件旧内容备份；文件当时不存在则记 `existed=false`（恢复时删除新建的文件）
//! - 恢复：`/rollback`（会话里）或 `lyzbot snapshot restore [--ts <ts>]`；恢复过的快照移到
//!   `snapshots/.done/` 防止重复回滚
//! - 局限：只覆盖上述写文件工具；terminal 里的 `rm`/重定向不算

use std::path::{Path, PathBuf};

const KEEP: usize = 20;

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct Entry {
    pub path: String,
    pub existed: bool,
    #[serde(default)]
    pub backup: String,
}

pub fn root() -> PathBuf {
    crate::config::data_dir().join("snapshots")
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 备份一批目标文件（改之前调用）。返回快照目录；空路径列表 → None。
pub fn backup_paths(paths: &[PathBuf]) -> Option<PathBuf> {
    backup_paths_in(&root(), paths)
}

/// 备份到指定快照根目录（apply_patch 等需要显式 base 的调用/单测）
pub fn backup_paths_to(base: &Path, paths: &[PathBuf]) -> Option<PathBuf> {
    backup_paths_in(base, paths)
}

fn backup_paths_in(base: &Path, paths: &[PathBuf]) -> Option<PathBuf> {
    let paths: Vec<&PathBuf> = paths.iter().filter(|p| !p.as_os_str().is_empty()).collect();
    if paths.is_empty() {
        return None;
    }
    let base = base.to_path_buf();
    std::fs::create_dir_all(&base).ok()?;
    let mut dir = base.join(now_millis().to_string());
    let mut i = 0u32;
    while dir.exists() {
        i += 1;
        if i > 100 {
            return None;
        }
        dir = base.join(format!("{}-{i}", now_millis()));
    }
    std::fs::create_dir_all(dir.join("files")).ok()?;
    let mut entries = Vec::new();
    for (n, p) in paths.iter().enumerate() {
        let existed = p.is_file();
        let mut backup = String::new();
        if existed {
            backup = format!("files/{n}.bin");
            let bytes = std::fs::read(p).ok()?;
            std::fs::write(dir.join(&backup), bytes).ok()?;
        }
        entries.push(Entry {
            path: p.to_string_lossy().to_string(),
            existed,
            backup,
        });
    }
    std::fs::write(dir.join("manifest.json"), serde_json::to_string(&entries).ok()?).ok()?;
    prune_in(&base);
    Some(dir)
}

/// tools.rs 统一入口的钩子：对 write_text_file / patch_file 备份目标文件
pub fn backup_for_tool(tool: &str, args_json: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return;
    };
    let p = match tool {
        "write_text_file" | "patch_file" => v.get("path").and_then(|x| x.as_str()).map(PathBuf::from),
        _ => None,
    };
    if let Some(p) = p {
        if !p.as_os_str().is_empty() {
            let _ = backup_paths(&[p]);
        }
    }
}

fn list_dirs() -> Vec<PathBuf> {
    list_dirs_in(&root())
}

fn list_dirs_in(base: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(base)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && !p
                            .file_name()
                            .map(|n| n.to_string_lossy().starts_with('.'))
                            .unwrap_or(true)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn prune_in(base: &Path) {
    let dirs = list_dirs_in(base);
    if dirs.len() > KEEP {
        for d in &dirs[..dirs.len() - KEEP] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn restore_dir(dir: &Path) -> anyhow::Result<String> {
    let m = std::fs::read_to_string(dir.join("manifest.json"))?;
    let entries: Vec<Entry> = serde_json::from_str(&m)?;
    let mut lines = Vec::new();
    for e in &entries {
        let p = Path::new(&e.path);
        if e.existed {
            let bytes = std::fs::read(dir.join(&e.backup))
                .map_err(|err| anyhow::anyhow!("读备份失败 {}: {err}", e.backup))?;
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(p, bytes)?;
            lines.push(format!("↩️ 已恢复 {}", e.path));
        } else if p.exists() {
            std::fs::remove_file(p)?;
            lines.push(format!("🗑 已删除（快照时不存在，属于新建）{}", e.path));
        } else {
            lines.push(format!("（已不存在，跳过）{}", e.path));
        }
    }
    // 挪到 .done，防重复回滚
    let done = dir.parent().unwrap_or(Path::new(".")).join(".done");
    let _ = std::fs::create_dir_all(&done);
    let name = dir.file_name().unwrap_or_default().to_string_lossy().to_string();
    let _ = std::fs::rename(dir, done.join(name));
    Ok(lines.join("\n"))
}

/// 恢复最新一份快照；没有快照 → Ok(None)
pub fn restore_latest() -> anyhow::Result<Option<String>> {
    let dirs = list_dirs();
    match dirs.last() {
        None => Ok(None),
        Some(d) => Ok(Some(restore_dir(d)?)),
    }
}

/// 恢复指定 ts 的快照
pub fn restore_ts(ts: &str) -> anyhow::Result<String> {
    let d = root().join(ts);
    if !d.is_dir() {
        anyhow::bail!("没有这个快照: {ts}（lyzbot snapshot list 看已有快照）");
    }
    restore_dir(&d)
}

/// 列出快照（新 → 旧）
pub fn list_text() -> String {
    let dirs = list_dirs();
    if dirs.is_empty() {
        return "（还没有文件快照；写文件工具写入前会自动生成）".to_string();
    }
    let mut out = String::new();
    for d in dirs.iter().rev() {
        let ts = d.file_name().unwrap_or_default().to_string_lossy().to_string();
        let names: Vec<String> = std::fs::read_to_string(d.join("manifest.json"))
            .ok()
            .and_then(|m| serde_json::from_str::<Vec<Entry>>(&m).ok())
            .map(|es| {
                es.iter()
                    .map(|e| {
                        Path::new(&e.path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| e.path.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push_str(&format!("{ts}  {} 个文件: {}\n", names.len(), names.join(", ")));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_restore_cycle() {
        let home = std::env::temp_dir().join(format!("lyzbot_snap_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let base = home.join("snapshots");
        let wd = home.join("work");
        std::fs::create_dir_all(&wd).unwrap();
        let f_exist = wd.join("a.txt");
        let f_new = wd.join("b.txt");
        std::fs::write(&f_exist, "旧内容").unwrap();
        // 快照：a 已存在 + b 不存在（新建）
        let snap = backup_paths_in(&base, &[f_exist.clone(), f_new.clone()]).unwrap();
        // 改 a、建 b
        std::fs::write(&f_exist, "新内容").unwrap();
        std::fs::write(&f_new, "新建的").unwrap();
        // 恢复
        let msg = restore_dir(&snap).unwrap();
        assert!(msg.contains("已恢复"));
        assert_eq!(std::fs::read_to_string(&f_exist).unwrap(), "旧内容");
        assert!(!f_new.exists(), "新建的文件应被删除");
        // 快照目录进了 .done
        assert!(base.join(".done").is_dir());
        // list_dirs 不再列出它
        assert!(list_dirs_in(&base).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }
}
