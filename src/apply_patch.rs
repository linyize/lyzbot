//! apply_patch：一次补丁应用多个文件的增 / 改 / 删（学 Codex 的 apply-patch 格式）
//!
//! 格式（模型在 `patch` 参数里给整段文本）：
//!
//! ```text
//! *** Begin Patch
//! *** Add File: path/to/new.txt
//! +第一行
//! +第二行
//! *** Update File: path/to/exist.txt
//! @@ 可选锚点（从含该文本的行开始找）
//!  不变的上下文行（行首一个空格）
//! -要删除的行
//! +替换的新行
//! *** Delete File: path/to/old.txt
//! *** End Patch
//! ```
//!
//! - 相对路径按 cwd 解析；同一文件可多次 Update（顺序累加）
//! - 整个补丁先在内存里算完并校验（任何一处失败 → 不落盘，错误信息指明哪个文件/哪个 hunk）
//! - 写盘前经 snapshot 备份（可 /rollback 回滚）

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Hunk {
    pub anchor: Option<String>,
    /// (' ' 上下文, '-' 删除, '+' 新增)
    pub lines: Vec<(char, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Add(PathBuf, Vec<String>),
    Update(PathBuf, Vec<Hunk>),
    Delete(PathBuf),
}

/// 解析补丁文本
pub fn parse(text: &str) -> Result<Vec<Op>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    // 允许前后有说明文字/代码块围栏：找到 Begin 行；没有 Begin 但有 *** 段则按 Beginning 处理
    while i < lines.len() && !lines[i].trim_start().starts_with("*** Begin Patch") {
        // 代码块围栏（```）与空行跳过；其余说明文字也跳过（宽容）
        i += 1;
    }
    if i >= lines.len() {
        bail!("找不到 `*** Begin Patch`（补丁要以它开头）");
    }
    i += 1;
    let mut ops: Vec<Op> = Vec::new();
    loop {
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        if i >= lines.len() {
            break;
        }
        let l = lines[i];
        if l.trim_start().starts_with("*** End Patch") {
            break;
        }
        if let Some(rest) = l.strip_prefix("*** Add File:") {
            let path = PathBuf::from(rest.trim());
            if path.as_os_str().is_empty() {
                bail!("Add File 缺路径");
            }
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !lines[i].trim_start().starts_with("*** ") {
                if let Some(s) = lines[i].strip_prefix('+') {
                    body.push(s.to_string());
                } else if lines[i].is_empty() {
                    body.push(String::new());
                } else {
                    bail!("Add File {}: 行应以 + 开头: {:?}", path.display(), lines[i]);
                }
                i += 1;
            }
            ops.push(Op::Add(path, body));
        } else if let Some(rest) = l.strip_prefix("*** Delete File:") {
            let path = PathBuf::from(rest.trim());
            if path.as_os_str().is_empty() {
                bail!("Delete File 缺路径");
            }
            i += 1;
            // 跳过可能的多余内容直到下一个 ***
            while i < lines.len() && !lines[i].trim_start().starts_with("*** ") {
                i += 1;
            }
            ops.push(Op::Delete(path));
        } else if let Some(rest) = l.strip_prefix("*** Update File:") {
            let path = PathBuf::from(rest.trim());
            if path.as_os_str().is_empty() {
                bail!("Update File 缺路径");
            }
            i += 1;
            let mut hunks: Vec<Hunk> = Vec::new();
            let mut cur: Option<Hunk> = None;
            while i < lines.len() && !lines[i].trim_start().starts_with("*** ") {
                let ln = lines[i];
                if let Some(a) = ln.strip_prefix("@@") {
                    if let Some(h) = cur.take() {
                        hunks.push(h);
                    }
                    let a = a.trim();
                    cur = Some(Hunk { anchor: if a.is_empty() { None } else { Some(a.to_string()) }, lines: Vec::new() });
                } else if ln.is_empty() {
                    // 空行当空上下文
                    cur.get_or_insert_with(|| Hunk { anchor: None, lines: Vec::new() }).lines.push((' ', String::new()));
                } else {
                    let c = ln.chars().next().unwrap();
                    if c != ' ' && c != '+' && c != '-' {
                        bail!("Update File {}: 行首必须是 空格/+/-: {:?}", path.display(), ln);
                    }
                    let rest: String = ln.chars().skip(1).collect();
                    cur.get_or_insert_with(|| Hunk { anchor: None, lines: Vec::new() }).lines.push((c, rest));
                }
                i += 1;
            }
            if let Some(h) = cur.take() {
                hunks.push(h);
            }
            if hunks.is_empty() {
                bail!("Update File {}: 没有任何 hunk（@@ 段）", path.display());
            }
            ops.push(Op::Update(path, hunks));
        } else {
            bail!("看不懂的行: {:?}（应为 *** Add/Update/Delete File: 或 *** End Patch）", l);
        }
    }
    if ops.is_empty() {
        bail!("补丁里没有任何操作");
    }
    Ok(ops)
}

/// 在一份文本上按 hunk 依次替换
fn apply_hunks(base: &str, hunks: &[Hunk], what: &str) -> Result<String> {
    let mut text_lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
    // 记录文件末尾是否有换行（尽量还原；写盘统一补 \n）
    for (hi, hunk) in hunks.iter().enumerate() {
        // 需要匹配的旧块（上下文 + 删除行）与替换块（上下文 + 新增行）
        let old_block: Vec<&String> = hunk.lines.iter().filter(|(c, _)| *c != '+').map(|(_, s)| s).collect();
        let new_block: Vec<String> = hunk.lines.iter().filter(|(c, _)| *c != '-').map(|(_, s)| s.clone()).collect();
        if old_block.is_empty() {
            bail!("{what} 第 {} 个 hunk 没有可匹配的上下文/删除行", hi + 1);
        }
        // 搜索起点：有 anchor 则从含 anchor 的行开始
        let start = match &hunk.anchor {
            Some(a) => text_lines
                .iter()
                .position(|l| l.contains(a.as_str()))
                .ok_or_else(|| anyhow!("{what}: 找不到锚点行「{a}」"))?,
            None => 0,
        };
        let mut found = None;
        if text_lines.len() >= old_block.len() {
            for i in start..=text_lines.len().saturating_sub(old_block.len()) {
                if text_lines[i..i + old_block.len()]
                    .iter()
                    .zip(old_block.iter())
                    .all(|(a, b)| a == *b)
                {
                    found = Some(i);
                    break;
                }
            }
        }
        let Some(pos) = found else {
            bail!(
                "{what} 第 {} 个 hunk 找不到匹配：\n{}",
                hi + 1,
                old_block.iter().map(|s| format!("  {s}")).collect::<Vec<_>>().join("\n")
            );
        };
        text_lines.splice(pos..pos + old_block.len(), new_block);
    }
    let mut out = text_lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

enum Final {
    Write(String),
    Delete,
}

/// 应用补丁：解析 → 内存计算校验 → 快照备份 → 写盘。返回给模型看的摘要。
pub fn apply(text: &str, cwd: &Path) -> Result<String> {
    apply_in(text, cwd, &crate::snapshot::root())
}

/// 同 apply，但快照写到指定的快照根目录（单测用，避免写进真实 ~/.lyzbot）
pub fn apply_in(text: &str, cwd: &Path, snap_base: &Path) -> Result<String> {
    let ops = parse(text)?;
    let resolve = |p: &Path| -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    let mut state: HashMap<PathBuf, Final> = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();
    let mut summary: Vec<String> = Vec::new();
    for op in ops {
        match op {
            Op::Add(p, lines) => {
                let full = resolve(&p);
                // 「已存在且不在本补丁前序状态里」→ 拒绝；本补丁内先删后加允许
                let known_new = matches!(state.get(&full), Some(Final::Delete));
                if full.exists() && !known_new {
                    bail!("Add File {}: 文件已存在（新增要求不存在；要改请用 Update File）", full.display());
                }
                let mut body = lines.join("\n");
                if !body.is_empty() {
                    body.push('\n');
                }
                if !order.contains(&full) {
                    order.push(full.clone());
                }
                state.insert(full.clone(), Final::Write(body));
                summary.push(format!("✅ 新增 {}", full.display()));
            }
            Op::Delete(p) => {
                let full = resolve(&p);
                let will_exist = matches!(state.get(&full), Some(Final::Write(_))) || full.exists();
                if !will_exist {
                    bail!("Delete File {}: 文件不存在", full.display());
                }
                if !order.contains(&full) {
                    order.push(full.clone());
                }
                state.insert(full.clone(), Final::Delete);
                summary.push(format!("🗑 删除 {}", full.display()));
            }
            Op::Update(p, hunks) => {
                let full = resolve(&p);
                let base = match state.get(&full) {
                    Some(Final::Write(s)) => s.clone(),
                    Some(Final::Delete) => bail!("Update File {}: 本补丁里刚被删除", full.display()),
                    None => std::fs::read_to_string(&full)
                        .with_context(|| format!("Update File {}: 读不到文件", full.display()))?,
                };
                let new = apply_hunks(&base, &hunks, &format!("Update {}", full.display()))?;
                if !order.contains(&full) {
                    order.push(full.clone());
                }
                state.insert(full.clone(), Final::Write(new));
                summary.push(format!("✏️ 更新 {}（{} 处）", full.display(), hunks.len()));
            }
        }
    }
    // 快照（写盘之前，全部目标一起备份）
    let _ = crate::snapshot::backup_paths_to(snap_base, &order);
    for path in &order {
        match state.get(path) {
            Some(Final::Write(content)) => {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(path, content).with_context(|| format!("写 {} 失败", path.display()))?;
            }
            Some(Final::Delete) => {
                if path.exists() {
                    std::fs::remove_file(path).with_context(|| format!("删 {} 失败", path.display()))?;
                }
            }
            None => {}
        }
    }
    Ok(summary.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_update_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!("lyzbot_ap_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("exist.txt"), "line1\nold line\nline3\n").unwrap();
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n+world\n*** Update File: exist.txt\n@@\n line1\n-old line\n+new line\n line3\n*** Delete File: gone.txt\n*** End Patch\n";
        std::fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        let snap = dir.join("snapshottest");
        let out = apply_in(patch, &dir, &snap).unwrap();
        assert!(out.contains("新增"));
        assert!(out.contains("更新"));
        assert!(out.contains("删除"));
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "hello\nworld\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("exist.txt")).unwrap(),
            "line1\nnew line\nline3\n"
        );
        assert!(!dir.join("gone.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_on_bad_hunk_and_errors() {
        let dir = std::env::temp_dir().join(format!("lyzbot_ap_test2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();
        // 第二个文件 hunk 对不上 → 整体不落盘（a.txt 也不能被改）
        let bad = "*** Begin Patch\n*** Update File: a.txt\n@@\n alpha\n-beta\n+gamma\n*** Update File: b.txt\n@@\n nope\n*** End Patch\n";
        std::fs::write(dir.join("b.txt"), "zzz\n").unwrap();
        let snap2 = dir.join("snapshottest");
        let e = apply_in(bad, &dir, &snap2).unwrap_err().to_string();
        assert!(e.contains("找不到匹配"), "错误信息要指明 hunk 对不上: {e}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "alpha\nbeta\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "zzz\n");
        // Add 已存在的文件 → 拒绝
        let add_exist = "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch\n";
        assert!(apply_in(add_exist, &dir, &snap2).unwrap_err().to_string().contains("已存在"));
        // 锚点生效：同名上下文只从锚点后开始找
        std::fs::write(dir.join("m.txt"), "dup\nX\nmid\ndup\nY\n").unwrap();
        let p = "*** Begin Patch\n*** Update File: m.txt\n@@ mid\n dup\n-Y\n+Z\n*** End Patch\n";
        apply_in(p, &dir, &snap2).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("m.txt")).unwrap(), "dup\nX\nmid\ndup\nZ\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
