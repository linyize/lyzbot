//! 内置技能：按操作系统预置的运维要点 / 脚本模板，随二进制分发。
//!
//! 目的：新节点（尤其 Windows 无 systemd 的机器）不再逐台手抄踩过的坑——
//! 启动时自动播种到 `<skills_dir>/<category>/<name>.md`（skill_view 正常加载）。
//!
//! 幂等与升级规则（与内置内容 sha256 比对，清单存 `<skills_dir>/.builtin-skills.json`）：
//! - 文件不存在 → 写入，记清单；
//! - 存在且内容仍等于上次我们写入的哈希（用户/agent 没改过）→ 内置内容变了就更新；
//! - 存在但被改过（哈希不符）或清单里没有（同名技能不是内置的）→ 保留用户版本，跳过；
//! - 环境变量 `LYZBOT_NO_BUILTIN_SKILLS=1` → 整体关闭。

use std::path::Path;

pub struct BuiltinSkill {
    /// 适用 OS（`std::env::consts::OS` 的值：windows / linux / macos）
    pub os: &'static str,
    /// 写入 skills 的分类目录
    pub category: &'static str,
    pub name: &'static str,
    /// SKILL.md 全文（YAML frontmatter + 正文）
    pub main: &'static str,
}

pub const BUILTIN: &[BuiltinSkill] = &[BuiltinSkill {
    os: "windows",
    category: "lyzbot",
    name: "lyzbot-windows-ops",
    main: include_str!("../builtin-skills/windows/lyzbot-windows-ops.md"),
}, BuiltinSkill {
    os: "linux",
    category: "lyzbot",
    name: "lyzbot-linux-ops",
    main: include_str!("../builtin-skills/linux/lyzbot-linux-ops.md"),
}, BuiltinSkill {
    os: "macos",
    category: "lyzbot",
    name: "lyzbot-macos-ops",
    main: include_str!("../builtin-skills/macos/lyzbot-macos-ops.md"),
}];

const MANIFEST: &str = ".builtin-skills.json";

fn sha256_hex(b: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, b)
        .as_ref()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn load_manifest(dir: &Path) -> serde_json::Map<String, serde_json::Value> {
    let p = dir.join(MANIFEST);
    let txt = std::fs::read_to_string(&p).unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&txt)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// 播种（启动时调用）：对 `std::env::consts::OS` 适用的内置技能执行一次幂等安装。
/// 有写/更新时返回报告文本（调用方打日志）；无事发生返回 None。
pub fn ensure(skills_dir: &Path) -> Option<String> {
    if std::env::var_os("LYZBOT_NO_BUILTIN_SKILLS").is_some() {
        return None;
    }
    ensure_for(skills_dir, std::env::consts::OS)
}

/// 同 ensure，但 OS 可指定（测试用）。
pub fn ensure_for(skills_dir: &Path, os: &str) -> Option<String> {
    let want: Vec<&BuiltinSkill> = BUILTIN.iter().filter(|s| s.os == os).collect();
    if want.is_empty() {
        return None;
    }
    let mut manifest = load_manifest(skills_dir);
    let mut changes: Vec<String> = Vec::new();
    let mut dirty = false;
    for s in want {
        let key = format!("{}/{}", s.os, s.name);
        let dir = skills_dir.join(s.category);
        let path = dir.join(format!("{}.md", s.name));
        let new_hash = sha256_hex(s.main.as_bytes());
        let prev_hash = manifest
            .get(&key)
            .and_then(|v| v.get("main"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if path.exists() {
            let cur = std::fs::read_to_string(&path).unwrap_or_default();
            let cur_hash = sha256_hex(cur.as_bytes());
            if cur == s.main {
                // 已是最新：只补清单记录
                if prev_hash.as_deref() != Some(new_hash.as_str()) {
                    manifest.insert(key.clone(), serde_json::json!({"main": new_hash}));
                    dirty = true;
                }
                continue;
            }
            match prev_hash {
                // 我们上次写的、用户没动过 → 升级到新内置内容
                Some(h) if h == cur_hash => {
                    if std::fs::write(&path, s.main).is_ok() {
                        manifest.insert(key.clone(), serde_json::json!({"main": new_hash}));
                        dirty = true;
                        changes.push(format!("更新 {}", s.name));
                    }
                }
                // 被改过 → 保留用户版本
                Some(_) => changes.push(format!("保留本地已修改的 {}（未覆盖）", s.name)),
                // 同名技能不是内置的
                None => changes.push(format!("跳过 {}（已存在同名非内置技能）", s.name)),
            }
        } else {
            if std::fs::create_dir_all(&dir).is_err() {
                continue;
            }
            if std::fs::write(&path, s.main).is_ok() {
                manifest.insert(key.clone(), serde_json::json!({"main": new_hash}));
                dirty = true;
                changes.push(format!("安装 {}", s.name));
            }
        }
    }
    if dirty {
        let _ = std::fs::write(
            skills_dir.join(MANIFEST),
            serde_json::to_string_pretty(&serde_json::Value::Object(manifest)).unwrap_or_default(),
        );
    }
    if changes.is_empty() {
        None
    } else {
        Some(changes.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "lyzbot_builtin_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn installs_only_current_os_and_is_idempotent() {
        let d = tmp("os");
        let rep = ensure_for(&d, "linux").unwrap();
        assert!(rep.contains("安装 lyzbot-linux-ops"), "{rep}");
        assert!(d.join("lyzbot").join("lyzbot-linux-ops.md").is_file());
        assert!(!d.join("lyzbot").join("lyzbot-windows-ops.md").exists());
        // 技能索引能扫到（name/description 正确）
        let idx = crate::skills::index(&d);
        assert!(idx.iter().any(|i| i.name == "lyzbot-linux-ops"
            && i.category == "lyzbot"
            && i.description.contains("systemd")));
        // 第二次：无事发生
        assert!(ensure_for(&d, "linux").is_none());
        // macOS 只装 macos 那条
        let d2 = tmp("osmac");
        ensure_for(&d2, "macos").unwrap();
        assert!(d2.join("lyzbot").join("lyzbot-macos-ops.md").is_file());
        assert!(!d2.join("lyzbot").join("lyzbot-linux-ops.md").exists());
        let _ = std::fs::remove_dir_all(&d2);
        // 未知 OS：什么都不装
        assert!(ensure_for(&d, "plan9").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn keeps_user_modified_and_skips_foreign_names() {
        let d = tmp("keep");
        ensure_for(&d, "windows").unwrap();
        let p = d.join("lyzbot").join("lyzbot-windows-ops.md");
        std::fs::write(&p, "用户改过的内容").unwrap();
        // 内容改了且与内置不同 → 不覆盖
        let rep = ensure_for(&d, "windows").unwrap();
        assert!(rep.contains("保留本地已修改"), "{rep}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "用户改过的内容");
        // 从没被内置安装过的同名文件 → 跳过
        let d2 = tmp("foreign");
        std::fs::create_dir_all(d2.join("lyzbot")).unwrap();
        let p2 = d2.join("lyzbot").join("lyzbot-windows-ops.md");
        std::fs::write(&p2, "别人的同名技能").unwrap();
        let rep2 = ensure_for(&d2, "windows").unwrap();
        assert!(rep2.contains("跳过"), "{rep2}");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "别人的同名技能");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }

    #[test]
    fn manifest_records_hash_and_upgrade_only_when_unmodified() {
        let d = tmp("man");
        ensure_for(&d, "linux").unwrap();
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(MANIFEST)).unwrap()).unwrap();
        let h = m["linux/lyzbot-linux-ops"]["main"].as_str().unwrap().to_string();
        assert_eq!(h.len(), 64);
        // 模拟「内置内容升级」：清单里旧哈希与文件当前哈希一致 → 应允许覆盖更新
        let p = d.join("lyzbot").join("lyzbot-linux-ops.md");
        std::fs::write(&p, "v1 旧内置内容").unwrap();
        let mh = sha256_hex("v1 旧内置内容".as_bytes());
        let mut man = serde_json::json!({"linux/lyzbot-linux-ops": {"main": mh}});
        std::fs::write(d.join(MANIFEST), man.to_string()).unwrap();
        let rep = ensure_for(&d, "linux").unwrap();
        assert!(rep.contains("更新"), "{rep}");
        assert!(std::fs::read_to_string(&p).unwrap().contains("systemd"));
        man["linux/lyzbot-linux-ops"]["main"] = serde_json::json!(h);
        let _ = std::fs::remove_dir_all(&d);
    }
}
