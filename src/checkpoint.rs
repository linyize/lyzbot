//! 整树检查点（shadow-style checkpoint）的列目录 + 恢复（写入在 tools/shadow_checkpoint.py）。
//!
//! 存储（`<data_dir>/checkpoints/`）：
//! - `objects/<sha[:2]>/<sha256hex>` — 内容寻址 blob
//! - `ck/<ts>/manifest.json` — `{"ts","workdir","created","truncated","files":[{"p","h","s"}]}`
//! - `state/<sha1(workdir)[:16]>.json` — Python 侧 stat 缓存（本文件不碰）
//!
//! 恢复语义（对齐 Hermes checkpoints undo）：
//! - 清单里的每个文件：内容与对象一致则跳过，否则从对象库拷回（缺对象 → 报缺失，继续）
//! - `truncated == false` 时，工作区里「清单外」的文件（检查点之后新建的）被删除；
//!   `truncated == true` 只补文件、不删多余（可能漏记了受上限影响的老文件）
//! - 排除目录（EXCLUDED_DIRS / 二进制后缀）不动
//! - 检查点保留不删（可重复回滚到同一时间点）

use std::path::{Path, PathBuf};

/// 与 tools/shadow_checkpoint.py 的 EXCLUDED_DIRS / EXCLUDED_FILE_SUFFIXES 保持一致
const EXCLUDED_DIRS: &[&str] = &[
    "node_modules", "dist", "build", "target", "out", ".next", ".nuxt", "__pycache__",
    ".cache", ".pytest_cache", ".mypy_cache", ".ruff_cache", "coverage", ".venv", "venv",
    "env", ".git", ".hg", ".svn", ".worktrees", ".lyzbot", ".hermes", ".tox",
    "snapshots", "checkpoints",
];
const EXCLUDED_SUFFIXES: &[&str] = &[
    ".pyc", ".pyo", ".so", ".dylib", ".dll", ".o", ".a", ".jar", ".class", ".exe", ".obj",
    ".mp4", ".mov", ".mkv", ".avi", ".webm", ".mp3", ".wav", ".flac",
    ".zip", ".tar", ".gz", ".bz2", ".xz", ".7z", ".rar", ".iso", ".img",
    ".bam", ".bai", ".cram", ".vcf", ".bcf", ".fastq", ".fq", ".fasta", ".fa", ".sra",
];

pub fn root() -> PathBuf {
    crate::config::data_dir().join("checkpoints")
}

fn excluded_file(name: &str) -> bool {
    if name == ".coverage" {
        return true;
    }
    let low = name.to_ascii_lowercase();
    EXCLUDED_SUFFIXES.iter().any(|s| low.ends_with(s))
}

#[derive(serde::Deserialize)]
struct Manifest {
    #[serde(default)]
    ts: String,
    #[serde(default)]
    workdir: String,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    files: Vec<FileEntry>,
}

#[derive(serde::Deserialize, Clone)]
struct FileEntry {
    p: String,
    h: String,
    #[serde(default)]
    s: u64,
}

fn ck_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(root().join("ck"))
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

fn read_manifest(dir: &Path) -> Option<Manifest> {
    let s = std::fs::read_to_string(dir.join("manifest.json")).ok()?;
    serde_json::from_str(&s).ok()
}

fn human_size(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.1}GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024 * 1024 {
        format!("{:.1}MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.0}KB", n as f64 / 1024.0)
    } else {
        format!("{n}B")
    }
}

/// 列出整树检查点（新 → 旧）
pub fn list_text() -> String {
    let dirs = ck_dirs();
    if dirs.is_empty() {
        return "（还没有整树检查点；删除类 terminal 命令执行前会自动生成）".to_string();
    }
    let mut out = String::new();
    for d in dirs.iter().rev() {
        let name = d.file_name().unwrap_or_default().to_string_lossy().to_string();
        match read_manifest(d) {
            Some(m) => {
                let total: u64 = m.files.iter().map(|f| f.s).sum();
                out.push_str(&format!(
                    "{name}  {} 个文件 {} {}{}\n",
                    m.files.len(),
                    human_size(total),
                    m.workdir,
                    if m.truncated { "（截断）" } else { "" }
                ));
            }
            None => out.push_str(&format!("{name}  (manifest 损坏)\n")),
        }
    }
    out.trim_end().to_string()
}

pub fn exists(ts: &str) -> bool {
    root().join("ck").join(ts).is_dir()
}

/// 恢复指定检查点
pub fn restore_ts(ts: &str) -> anyhow::Result<String> {
    restore_in(&root(), ts)
}

/// 在指定 checkpoint 根目录下恢复 ts（单测可注入临时根）
pub fn restore_in(root: &Path, ts: &str) -> anyhow::Result<String> {
    let dir = root.join("ck").join(ts);
    if !dir.is_dir() {
        anyhow::bail!("没有这个检查点: {ts}");
    }
    let m = read_manifest(&dir)
        .ok_or_else(|| anyhow::anyhow!("检查点 {ts} 的 manifest 读取失败"))?;
    let workdir = PathBuf::from(&m.workdir);
    if !workdir.is_dir() {
        anyhow::bail!("检查点 {ts} 的工作区已不存在: {}", m.workdir);
    }
    let obj_root = root.join("objects");
    let mut restored = 0usize;
    let mut skipped = 0usize;
    let mut missing_obj = 0usize;
    let mut manifest_set = std::collections::HashSet::new();
    for e in &m.files {
        manifest_set.insert(e.p.clone());
        let target = workdir.join(&e.p);
        let obj = obj_root.join(&e.h[..2.min(e.h.len())]).join(&e.h);
        let want = match std::fs::read(&obj) {
            Ok(b) => b,
            Err(_) => {
                missing_obj += 1;
                continue;
            }
        };
        // 内容一致 → 跳过
        if let Ok(cur) = std::fs::read(&target) {
            if cur == want {
                skipped += 1;
                continue;
            }
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&target, &want)
            .map_err(|err| anyhow::anyhow!("写回 {} 失败: {err}", target.display()))?;
        restored += 1;
    }
    // 删掉检查点之后新建的文件（仅未截断时）
    let mut removed = 0usize;
    if !m.truncated {
        let mut stack = vec![(workdir.clone(), String::new())];
        let mut extra_files: Vec<PathBuf> = Vec::new();
        let mut empty_dirs: Vec<PathBuf> = Vec::new();
        while let Some((d, rel)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            let mut had_entry = false;
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                let path = ent.path();
                let Ok(ft) = ent.file_type() else { continue };
                if ft.is_symlink() {
                    had_entry = true;
                    continue;
                }
                if ft.is_dir() {
                    if EXCLUDED_DIRS.contains(&name.as_str()) {
                        had_entry = true;
                        continue;
                    }
                    stack.push((path.clone(), r));
                    empty_dirs.push(path);
                    had_entry = true;
                    continue;
                }
                if ft.is_file() {
                    had_entry = true;
                    if !manifest_set.contains(&r) {
                        extra_files.push(path);
                    }
                }
            }
            let _ = had_entry;
        }
        for f in &extra_files {
            if std::fs::remove_file(f).is_ok() {
                removed += 1;
            }
        }
        // 删空的目录（自底向上：push 顺序已保证子在前? 不保证 → 按路径深度倒序）
        empty_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for d in empty_dirs {
            let _ = std::fs::remove_dir(&d);
        }
    }
    let mut lines = vec![format!(
        "↩️ 检查点 {ts}（{}）：恢复 {restored} / 已一致 {skipped} / 缺对象 {missing_obj}{}",
        m.workdir,
        if m.truncated { String::new() } else { format!(" / 删除新建 {removed}") }
    )];
    if m.truncated {
        lines.push("（该检查点因上限被截断：只恢复清单内文件，不删清单外文件）".to_string());
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_hash(s: &str) -> String {
        // 只要求十六进制、长度≥2；对象路径按前两位分桶
        let mut h = sha1::Sha1::default();
        use sha1::Digest as _;
        h.update(s.as_bytes());
        format!("{:x}", h.finalize())
    }

    #[test]
    fn restore_cycle_with_temp_store() {
        let tmp = std::env::temp_dir().join(format!("lyzbot_ck_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let wd = tmp.join("work");
        std::fs::create_dir_all(wd.join("sub")).unwrap();
        std::fs::write(wd.join("a.txt"), "旧内容").unwrap();
        std::fs::write(wd.join("sub/b.txt"), "b 旧").unwrap();
        let root = tmp.join("checkpoints");
        std::fs::create_dir_all(root.join("ck/1000")).unwrap();
        for s in ["旧内容", "b 旧"] {
            let h = fake_hash(s);
            let d = root.join("objects").join(&h[..2]);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(&h), s).unwrap();
        }
        let h1 = fake_hash("旧内容");
        let h2 = fake_hash("b 旧");
        let manifest = serde_json::json!({
            "ts": "1000", "workdir": wd.to_string_lossy(), "truncated": false,
            "files": [
                {"p": "a.txt", "h": h1, "s": 9},
                {"p": "sub/b.txt", "h": h2, "s": 7},
            ]
        });
        std::fs::write(root.join("ck/1000/manifest.json"), manifest.to_string()).unwrap();
        // 检查点之后的变化：a 被改、b 被删、新建 c，另一个 excluded 目录里的文件不受影响
        std::fs::write(wd.join("a.txt"), "新内容").unwrap();
        std::fs::remove_file(wd.join("sub/b.txt")).unwrap();
        std::fs::write(wd.join("c.txt"), "新建").unwrap();
        std::fs::create_dir_all(wd.join("node_modules")).unwrap();
        std::fs::write(wd.join("node_modules/x.js"), "keep").unwrap();
        let msg = restore_in(&root, "1000").unwrap();
        assert!(msg.contains("恢复 2"), "{msg}");
        assert_eq!(std::fs::read_to_string(wd.join("a.txt")).unwrap(), "旧内容");
        assert_eq!(std::fs::read_to_string(wd.join("sub/b.txt")).unwrap(), "b 旧");
        assert!(!wd.join("c.txt").exists(), "新建文件应被删除");
        assert!(wd.join("node_modules/x.js").exists(), "排除目录不动");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn truncated_checkpoint_only_restores() {
        let tmp = std::env::temp_dir().join(format!("lyzbot_ck_test_tr_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let wd = tmp.join("work");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::write(wd.join("a.txt"), "改前").unwrap();
        let root = tmp.join("checkpoints");
        std::fs::create_dir_all(root.join("ck/1")).unwrap();
        let h = fake_hash("改前");
        let d = root.join("objects").join(&h[..2]);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(&h), "改前").unwrap();
        let manifest = serde_json::json!({
            "ts": "1", "workdir": wd.to_string_lossy(), "truncated": true,
            "files": [{"p": "a.txt", "h": h, "s": 6}]
        });
        std::fs::write(root.join("ck/1/manifest.json"), manifest.to_string()).unwrap();
        std::fs::write(wd.join("a.txt"), "改后").unwrap();
        std::fs::write(wd.join("other.txt"), "不在清单里").unwrap();
        let msg = restore_in(&root, "1").unwrap();
        assert!(msg.contains("截断"), "{msg}");
        assert_eq!(std::fs::read_to_string(wd.join("a.txt")).unwrap(), "改前");
        assert!(wd.join("other.txt").exists(), "截断检查点不删清单外文件");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
