use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 一个技能：<name>.md 或 <category>/<name>.md，可选 YAML frontmatter（取 name/description 字段）
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// 分类目录名（"" = 根目录平铺）
    pub category: String,
}

/// 技能名/分类名只允许字母数字下划线横线（防路径穿越）
fn sanitize(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 拆分 frontmatter：返回 (字段表, 正文)
fn split_frontmatter(txt: &str) -> (HashMap<String, String>, &str) {
    let mut map = HashMap::new();
    if let Some(rest) = txt.strip_prefix("---") {
        let rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
        if let Some(end) = rest.find("\n---") {
            let fm = &rest[..end];
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    map.insert(k.trim().to_lowercase(), v.to_string());
                }
            }
            let after = &rest[end + 4..];
            let after = after
                .strip_prefix("\r\n")
                .or_else(|| after.strip_prefix('\n'))
                .unwrap_or(after);
            return (map, after);
        }
    }
    (map, txt)
}

/// 目录 d 下的分类子目录（一层）：合法名字、是目录、且根目录没有同名技能（那是附属文件目录）
fn category_dirs(d: &Path) -> Vec<(String, PathBuf)> {
    let mut cats: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if !sanitize(&name) {
                continue;
            }
            if d.join(format!("{name}.md")).is_file() {
                continue; // 根目录存在同名技能 → 这是它的附属文件目录
            }
            cats.push((name, p));
        }
    }
    cats.sort_by(|a, b| a.0.cmp(&b.0));
    cats
}

/// 定位技能主文件：根目录 <name>.md 优先，其次 <category>/<name>.md（一层）；返回 (文件路径, 分类)
pub fn locate(dir: &Path, name: &str) -> Option<(PathBuf, String)> {
    if !sanitize(name) {
        return None;
    }
    let flat = dir.join(format!("{name}.md"));
    if flat.is_file() {
        return Some((flat, String::new()));
    }
    for (c, p) in category_dirs(dir) {
        let f = p.join(format!("{name}.md"));
        if f.is_file() {
            return Some((f, c));
        }
    }
    None
}

fn describe_of(p: &Path, name: &str) -> SkillInfo {
    let txt = std::fs::read_to_string(p).unwrap_or_default();
    let (fm, body) = split_frontmatter(&txt);
    let desc = fm.get("description").cloned().unwrap_or_else(|| {
        body.lines()
            .map(|l| l.trim())
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("")
            .chars()
            .take(200)
            .collect()
    });
    SkillInfo { name: name.to_string(), description: desc, category: String::new() }
}

fn scan_dir(d: &Path, out: &mut Vec<SkillInfo>) {
    // 1) 根目录平铺
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            if !sanitize(&stem) || out.iter().any(|x| x.name == stem) {
                continue;
            }
            out.push(describe_of(&p, &stem));
        }
    }
    // 2) 分类子目录（一层）
    for (cat, cp) in category_dirs(d) {
        let Ok(rd) = std::fs::read_dir(&cp) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            if !sanitize(&stem) || out.iter().any(|x| x.name == stem) {
                continue;
            }
            let mut si = describe_of(&p, &stem);
            si.category = cat.clone();
            out.push(si);
        }
    }
}

/// 列出技能目录下的技能名+描述（按名称排序）；同时扫描 <data_dir>/plugins/*/skills
pub fn index(dir: &Path) -> Vec<SkillInfo> {
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = vec![dir.to_path_buf()];
    if let Some(parent) = dir.parent() {
        dirs.extend(crate::plugins::plugin_subdirs(parent, "skills"));
    }
    for d in dirs {
        scan_dir(&d, &mut out);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 读取技能全文（按需加载）；核心目录优先，其次插件 skills
pub fn load(dir: &Path, name: &str) -> Option<String> {
    if let Some((p, _)) = locate(dir, name) {
        if let Ok(s) = std::fs::read_to_string(&p) {
            return Some(s);
        }
    }
    if let Some(parent) = dir.parent() {
        for d in crate::plugins::plugin_subdirs(parent, "skills") {
            if let Some((p, _)) = locate(&d, name) {
                if let Ok(s) = std::fs::read_to_string(&p) {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// 读取技能的附属文件（file_path 相对技能目录，如 references/api.md；防路径穿越）
pub fn load_attached(dir: &Path, name: &str, rel: &str) -> Result<String, String> {
    let p = attached_path(dir, name, rel)?;
    if let Ok(s) = std::fs::read_to_string(&p) {
        return Ok(s);
    }
    if let Some(parent) = dir.parent() {
        let rel_n = rel.trim().trim_start_matches('/');
        for d in crate::plugins::plugin_subdirs(parent, "skills") {
            if let Ok(s) = std::fs::read_to_string(d.join(name).join(rel_n)) {
                return Ok(s);
            }
        }
    }
    Err(format!("读取失败: 没有这个技能文件 {name}/{rel}（先 skill_view 看技能里引用的相对路径）"))
}

// ---------- 技能管理（skill_manage 工具用） ----------

/// 创建/覆写技能主文件（<name>.md，完整 markdown，可含 frontmatter）。
/// category: Some("x") = 放进 <x>/ 分类目录（Some("") = 根目录）；None = 已有技能保持原位置，新技能放根目录
pub fn save(dir: &Path, name: &str, content: &str, category: Option<&str>) -> Result<(), String> {
    if !sanitize(name) {
        return Err(format!("技能名不合法（只允许字母数字-_，≤64 字符）: {name}"));
    }
    let cat: Option<String> = match category {
        Some(c) if !c.trim().is_empty() => {
            let c = c.trim();
            if !sanitize(c) {
                return Err(format!("分类名不合法（只允许字母数字-_，≤64 字符）: {c}"));
            }
            Some(c.to_string())
        }
        Some(_) => None, // 显式空串 = 放根目录
        None => locate(dir, name).map(|(_, c)| c).filter(|c| !c.is_empty()),
    };
    let target_dir = match &cat {
        Some(c) => dir.join(c),
        None => dir.to_path_buf(),
    };
    let old_loc = locate(dir, name).map(|(p, _)| p);
    std::fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
    let tmp = target_dir.join(format!(".{name}.md.tmp"));
    let dst = target_dir.join(format!("{name}.md"));
    std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
    // 若技能原来在别处（根目录 ↔ 分类），移走旧文件避免重名
    if let Some(old) = old_loc {
        if old != dst {
            let _ = std::fs::remove_file(&old);
        }
    }
    Ok(())
}

/// 删除技能主文件，返回是否存在过
pub fn delete(dir: &Path, name: &str) -> Result<bool, String> {
    if !sanitize(name) {
        return Err(format!("技能名不合法: {name}"));
    }
    match locate(dir, name) {
        Some((p, _)) => {
            let _ = std::fs::remove_file(&p);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 附属文件路径：<base>/<name>/<rel>，base = 技能所在目录（分类目录或根目录）；rel 相对且不含 .. /绝对路径
fn attached_path(dir: &Path, name: &str, rel: &str) -> Result<PathBuf, String> {
    if !sanitize(name) {
        return Err(format!("技能名不合法: {name}"));
    }
    let rel = rel.trim().trim_start_matches('/');
    if rel.is_empty() || rel.split('/').any(|seg| seg.is_empty() || seg == ".." || seg == ".") {
        return Err(format!("文件路径不合法（需为技能内相对路径）: {rel}"));
    }
    let base = match locate(dir, name) {
        Some((_, c)) if !c.is_empty() => dir.join(c),
        _ => dir.to_path_buf(),
    };
    Ok(base.join(name).join(rel))
}

pub fn write_attached(dir: &Path, name: &str, rel: &str, content: &str) -> Result<String, String> {
    let p = attached_path(dir, name, rel)?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&p, content).map_err(|e| e.to_string())?;
    Ok(p.to_string_lossy().to_string())
}

pub fn remove_attached(dir: &Path, name: &str, rel: &str) -> Result<bool, String> {
    let p = attached_path(dir, name, rel)?;
    let had = p.exists();
    let _ = std::fs::remove_file(&p);
    Ok(had)
}

/// 文本替换（唯一命中，模拟 patch）：找不到或多次命中则报错
pub fn patch_text(cur: &str, old: &str, new: &str) -> Result<String, String> {
    if old.is_empty() {
        return Err("old_string 不能为空".into());
    }
    let n = cur.matches(old).count();
    if n == 0 {
        return Err("old_string 没找到（没匹配上当前内容）".into());
    }
    if n > 1 {
        return Err(format!("old_string 命中了 {n} 处，请给更长的唯一片段"));
    }
    Ok(cur.replacen(old, new, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_and_fallback() {
        let dir = std::env::temp_dir().join(format!("lyzbot_skills_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("deploy.md"),
            "---\nname: deploy\ndescription: 部署服务到线上\n---\n# 正文\n步骤1",
        )
        .unwrap();
        std::fs::write(dir.join("plain.md"), "# 标题\n第一行描述文字\n更多内容").unwrap();
        std::fs::write(dir.join("../evil.md"), "x").unwrap();
        let idx = index(&dir);
        assert_eq!(idx.len(), 2);
        let dep = idx.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(dep.description, "部署服务到线上");
        assert_eq!(dep.category, "");
        let plain = idx.iter().find(|s| s.name == "plain").unwrap();
        assert_eq!(plain.description, "第一行描述文字");
        assert!(load(&dir, "deploy").unwrap().contains("步骤1"));
        assert!(load(&dir, "../evil").is_none());
        assert!(load(&dir, "nope").is_none());
        // 附属文件
        write_attached(&dir, "deploy", "references/a.md", "参考内容").unwrap();
        assert!(load_attached(&dir, "deploy", "references/a.md").unwrap().contains("参考内容"));
        assert!(load_attached(&dir, "deploy", "../escape.md").is_err());
        assert!(load_attached(&dir, "deploy", "nope.md").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn categories_layout() {
        let dir = std::env::temp_dir().join(format!("lyzbot_skills_cat_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bioinfo")).unwrap();
        std::fs::create_dir_all(dir.join("deploy")).unwrap(); // 附属于 deploy.md 的目录，不是分类
        std::fs::write(dir.join("deploy.md"), "---\ndescription: 部署\n---\n正").unwrap();
        std::fs::write(dir.join("deploy/references.md"), "x").unwrap();
        std::fs::write(dir.join("bioinfo/qc.md"), "---\ndescription: 质控\n---\n正文").unwrap();
        let idx = index(&dir);
        assert_eq!(idx.len(), 2, "只有 deploy + qc（deploy/ 目录不被当分类）");
        let qc = idx.iter().find(|s| s.name == "qc").unwrap();
        assert_eq!(qc.category, "bioinfo");
        assert_eq!(qc.description, "质控");
        assert!(load(&dir, "qc").unwrap().contains("正文"));
        assert_eq!(locate(&dir, "qc").unwrap().1, "bioinfo");
        assert_eq!(locate(&dir, "deploy").unwrap().1, "");

        // save 到分类 + 附属文件跟随分类
        save(&dir, "newskill", "---\ndescription: 新\n---\n内容", Some("demo")).unwrap();
        assert!(dir.join("demo/newskill.md").is_file());
        assert_eq!(locate(&dir, "newskill").unwrap().1, "demo");
        write_attached(&dir, "newskill", "references/b.md", "B").unwrap();
        assert!(dir.join("demo/newskill/references/b.md").is_file());
        assert!(load_attached(&dir, "newskill", "references/b.md").unwrap().contains('B'));

        // update（category=None）保持原分类
        save(&dir, "newskill", "---\ndescription: 新2\n---\n内容2", None).unwrap();
        assert!(dir.join("demo/newskill.md").is_file());
        assert!(!dir.join("newskill.md").exists());
        assert!(load(&dir, "newskill").unwrap().contains("内容2"));

        // 搬到另一分类：旧文件被移走
        save(&dir, "newskill", "---\ndescription: 新3\n---\n内容3", Some("bioinfo")).unwrap();
        assert!(dir.join("bioinfo/newskill.md").is_file());
        assert!(!dir.join("demo/newskill.md").exists());

        // 非法分类名拒绝
        assert!(save(&dir, "bad", "x", Some("../evil")).is_err());

        // delete 按名字找到分类里的
        assert!(delete(&dir, "qc").unwrap());
        assert!(!dir.join("bioinfo/qc.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
