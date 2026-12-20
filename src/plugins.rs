use std::path::{Path, PathBuf};

/// 插件包：<data_dir>/plugins/<name>/
/// 可包含：tools/*.json（工具定义）、hooks/<挂载点>/*（钩子脚本）、skills/*.md（技能）、prompts/*.md（提示词覆盖）
/// 放一个名为 disabled 的文件即停用该插件（全部扩展点同时失效）。
pub fn scan(data_dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let root = data_dir.join("plugins");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let enabled = !p.join("disabled").exists();
            out.push((name, p, enabled));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 启用中的插件（按名排序）
pub fn active_plugins(data_dir: &Path) -> Vec<(String, PathBuf)> {
    scan(data_dir)
        .into_iter()
        .filter(|x| x.2)
        .map(|(n, p, _)| (n, p))
        .collect()
}

/// 各启用插件下指定子目录（如 "tools"、"skills"、"hooks/before_prompt"、"prompts"），只返回存在的
pub fn plugin_subdirs(data_dir: &Path, rel: &str) -> Vec<PathBuf> {
    active_plugins(data_dir)
        .into_iter()
        .map(|(_, p)| p.join(rel))
        .filter(|d| d.is_dir())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_scan_and_disable() {
        let dir = std::env::temp_dir().join(format!("lyzbot_plugins_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins/p1/tools")).unwrap();
        std::fs::create_dir_all(dir.join("plugins/p2")).unwrap();
        std::fs::write(dir.join("plugins/p2/disabled"), "").unwrap();
        std::fs::write(dir.join("plugins/p1/tools/t.json"), "{}").unwrap();
        let all = scan(&dir);
        assert_eq!(all.len(), 2);
        let act = active_plugins(&dir);
        assert_eq!(act.len(), 1);
        assert_eq!(act[0].0, "p1");
        assert_eq!(plugin_subdirs(&dir, "tools").len(), 1);
        assert!(plugin_subdirs(&dir, "skills").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
