//! profile 管理（学 Hermes multi-profile）：profile = 一个独立数据目录（~/.lyzbot/profiles/<name>）。
//!
//! 设计口径（对照 Hermes hermes_cli/profiles.py）：
//! - 目录里有 `config.toml` 才算一个 profile（身份文件判定；杂目录自动忽略）
//! - `profile create` 会生成 `~/.local/bin/<name>` 包装脚本 → `<name> chat` 即 `lyzbot --profile <name> chat`
//! - 新建默认「空白」：继承当前 profile 的模型与 API key，**绝不复制通道凭据**（qq/wecom/weixin 段 + owners），
//!   因为一个 bot 只能属于一个 profile（两个进程抢同一 token 的 long-poll 会互相踢）
//! - `--clone` 额外复制 soul.md、skills/、plugins/（人设与知识）；会话/记忆/cron（都在 lyzbot.db）不复制
//! - 克隆先在隐藏 staging 目录做完再一次 rename 原子发布
//! - 同名通道 token 检测：`profile list` / `create` 对多个 profile 共用同一凭据打警告
//! - 粘性默认：`profile use <name>` 写 <base>/active_profile（等同 kubectl use-context）

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// 不能当 profile 名的 hermes 子命令（与 clap 子命令/别名冲突）
const RESERVED: &[&str] = &[
    "qq", "wecom", "weixin", "chat", "init", "tools", "plugins", "memory", "remember", "balance",
    "models", "export", "snapshot", "checkpoint", "usage", "sessions", "doctor", "optimize", "cron",
    "approve", "totp", "token", "service", "supervise", "incidents", "lessons", "pause", "resume",
    "status", "update", "curator", "dashboard", "serve", "profile", "help", "version",
];

/// 顶部要剥离的「通道凭据」段：克隆/空白新建都不继承
const CHANNEL_SECTIONS: &[&str] = &["qq", "wecom", "weixin", "owners"];

/// 校验「新建」profile 名（合法字符 + 非 default + 非保留子命令——保留表只在创建时挡）
pub fn check_new_name(name: &str) -> Result<String> {
    let p = check_existing_name(name)?;
    if RESERVED.contains(&p.as_str()) {
        bail!("profile 名「{p}」与 lyzbot 子命令冲突，换一个名字");
    }
    Ok(p)
}

/// 校验已存在的 profile 名（合法字符 + 非 default；历史 profile 可能叫 wecom/weixin，不拦）
pub fn check_existing_name(name: &str) -> Result<String> {
    match crate::config::valid_profile_name(name.trim()) {
        Some(p) => Ok(p),
        None => bail!(
            "profile 名非法：仅 [A-Za-z0-9_-]{{1,64}}，且不能叫 default（default = 基础目录 ~/.lyzbot 本身）"
        ),
    }
}

/// profile 数据目录：default → base；其余 → base/profiles/<name>
pub fn dir_in(base: &Path, name: &str) -> PathBuf {
    crate::config::data_dir_in(base, name)
}

/// 该目录是否算一个 profile（身份文件：config.toml）
fn is_profile_dir(dir: &Path) -> bool {
    dir.join("config.toml").is_file()
}

/// 列出现有 profile 名（"default" 恒在首；跳过无 config.toml 的杂目录）
pub fn list_names(base: &Path) -> Vec<String> {
    let mut names = vec!["default".to_string()];
    if let Ok(rd) = std::fs::read_dir(base.join("profiles")) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with('.') {
                continue; // .staging-* 等隐藏目录
            }
            if crate::config::valid_profile_name(&n).is_some()
                && n != "default"
                && is_profile_dir(&e.path())
            {
                names.push(n);
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// 读 config.toml 的轻量信息：model / 已配通道段 / 通道凭据（供冲突检测）
struct LightCfg {
    model: Option<String>,
    channels: Vec<String>,
    tokens: Vec<(String, String)>, // ("qq.client_secret", "<value>") —— 值不外打印
}

fn read_light(dir: &Path) -> Option<LightCfg> {
    let txt = std::fs::read_to_string(dir.join("config.toml")).ok()?;
    let v: toml::Value = txt.parse().ok()?;
    let model = v
        .get("model")
        .and_then(|m| m.get("model"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let mut channels = Vec::new();
    for sec in ["qq", "wecom", "weixin"] {
        if v.get(sec).and_then(|x| x.as_table()).is_some() {
            channels.push(sec.to_string());
        }
    }
    let mut tokens = Vec::new();
    for (sec, keys) in [
        ("qq", &["app_id", "client_secret"][..]),
        ("wecom", &["bot_id", "secret"][..]),
    ] {
        if let Some(t) = v.get(sec).and_then(|x| x.as_table()) {
            for k in keys {
                if let Some(s) = t.get(*k).and_then(|x| x.as_str()) {
                    if !s.trim().is_empty() {
                        tokens.push((format!("{sec}.{k}"), s.trim().to_string()));
                    }
                }
            }
        }
    }
    Some(LightCfg {
        model,
        channels,
        tokens,
    })
}

/// 同名通道凭据检测：同一凭据值出现在 >1 个 profile → 返回警告行（只打 profile 名与字段，不打值）
pub fn token_conflicts(base: &Path) -> Vec<String> {
    use std::collections::HashMap;
    let mut seen: HashMap<String, Vec<(String, String)>> = HashMap::new(); // value → [(profile, field)]
    for name in list_names(base) {
        let dir = dir_in(base, &name);
        if let Some(l) = read_light(&dir) {
            for (field, val) in l.tokens {
                seen.entry(val).or_default().push((name.clone(), field));
            }
        }
    }
    let mut out = Vec::new();
    for (_val, users) in seen {
        let profs: std::collections::BTreeSet<&str> = users.iter().map(|(p, _)| p.as_str()).collect();
        if profs.len() > 1 {
            let who: Vec<String> = users
                .iter()
                .map(|(p, f)| format!("{p}（{f}）"))
                .collect();
            out.push(format!(
                "⚠️ 同一通道凭据被多个 profile 使用：{} —— 一个 bot 只能属于一个 profile，两个进程抢同一 token 会互相踢",
                who.join("、")
            ));
        }
    }
    out.sort();
    out
}

/// 剥离通道凭据后的 config.toml 文本。返回 (新文本, 被剥掉的段名列表)
pub fn strip_channel_creds(txt: &str) -> Result<(String, Vec<String>)> {
    let mut doc: toml_edit::DocumentMut = txt.parse().context("源 config.toml 解析失败")?;
    let mut removed = Vec::new();
    for sec in CHANNEL_SECTIONS {
        if doc.remove(sec).is_some() {
            removed.push(sec.to_string());
        }
    }
    Ok((doc.to_string(), removed))
}

/// export 白名单：profile 的「可携带数据」（配置/人设/技能/插件/钩子/脚本/工具/教训）。
/// 不在名单 = 不导出：lyzbot.db（会话/记忆/cron）、weixin_session.json、dashboard_token、
/// browser_profile*、media、snapshots、checkpoints、*_backups、*.bak*、terminal_state.json*、
/// machines.json 等运行时状态与登录态
const EXPORT_ITEMS: &[&str] = &["config.toml", "soul.md", "skills", "plugins", "hooks", "scripts", "tools", "lessons"];

/// config.toml 里按字段名 scrub 的机密键（导出时清空值，保留键与结构）
const SECRET_KEYS: &[&str] = &[
    "api_key", "api_keys", "client_secret", "secret", "secrets", "token", "tokens",
    "app_secret", "access_token", "refresh_token", "secret_key", "api_secret",
    "bot_token", "webhook_secret", "password", "passwd",
];

fn is_secret_key(k: &str) -> bool {
    let kl = k.to_ascii_lowercase();
    SECRET_KEYS.contains(&kl.as_str())
        || kl.ends_with("_secret")
        || kl.ends_with("_password")
        || kl.ends_with("_token")
}

fn scrub_table(tbl: &mut toml_edit::Table, prefix: &str, scrubbed: &mut Vec<String>) {
    let keys: Vec<String> = tbl.iter().map(|(k, _)| k.to_string()).collect();
    for k in keys {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        if is_secret_key(&k) {
            tbl.insert(&k, toml_edit::value(""));
            scrubbed.push(path);
            continue;
        }
        let Some(item) = tbl.get_mut(&k) else { continue };
        if let Some(t) = item.as_table_mut() {
            scrub_table(t, &path, scrubbed);
        } else if let Some(aot) = item.as_array_of_tables_mut() {
            for (i, t) in aot.iter_mut().enumerate() {
                scrub_table(t, &format!("{path}[{i}]"), scrubbed);
            }
        } else if let Some(inline) = item.as_inline_table_mut() {
            let ks: Vec<String> = inline.iter().map(|(ik, _)| ik.to_string()).collect();
            for ik in ks {
                if is_secret_key(&ik) {
                    inline.insert(&ik, toml_edit::Value::from(""));
                    scrubbed.push(format!("{path}.{ik}"));
                }
            }
        }
    }
}

/// 导出用：把 config.toml 里所有机密键的值清空（保留键与结构）。返回 (新文本, 被清空的键路径列表)
pub fn scrub_secrets(txt: &str) -> Result<(String, Vec<String>)> {
    let mut doc: toml_edit::DocumentMut = txt.parse().context("config.toml 解析失败")?;
    let mut scrubbed = Vec::new();
    scrub_table(doc.as_table_mut(), "", &mut scrubbed);
    Ok((doc.to_string(), scrubbed))
}

/// 扫出 config.toml 里值为空的机密键（导入时提示需重新填写哪些）
pub fn empty_secret_keys(txt: &str) -> Vec<String> {
    fn walk(tbl: &toml_edit::Table, prefix: &str, out: &mut Vec<String>) {
        for (k, item) in tbl.iter() {
            let path = if prefix.is_empty() { k.to_string() } else { format!("{prefix}.{k}") };
            if is_secret_key(k) {
                let empty = item.as_str().map(|s| s.is_empty()).unwrap_or(false);
                if empty {
                    out.push(path);
                }
                continue;
            }
            if let Some(t) = item.as_table() {
                walk(t, &path, out);
            } else if let Some(aot) = item.as_array_of_tables() {
                for (i, t) in aot.iter().enumerate() {
                    walk(t, &format!("{path}[{i}]"), out);
                }
            }
        }
    }
    let Ok(doc) = txt.parse::<toml_edit::DocumentMut>() else { return Vec::new() };
    let mut out = Vec::new();
    walk(doc.as_table(), "", &mut out);
    out
}

/// UTC 时间戳 `YYYYmmdd-HHMMSS`（export 默认文件名用）
fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // civil_from_days（Howard Hinnant 算法）
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn count_files(p: &Path) -> (u64, u64) {
    let mut n = 0u64;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let ep = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => {
                    let (cn, cb) = count_files(&ep);
                    n += cn;
                    bytes += cb;
                }
                Ok(t) if t.is_file() => {
                    n += 1;
                    bytes += std::fs::metadata(&ep).map(|m| m.len()).unwrap_or(0);
                }
                _ => {}
            }
        }
    }
    (n, bytes)
}

/// `profile export <name> [-o out.tar.gz]`：把 profile 的可携带数据打成 tar.gz。
/// 凭据清空（config.toml 机密键 → 空串）；会话/记忆/cron/登录态/浏览器缓存一律不进包。
pub fn export(base: &Path, name: &str, out: Option<&str>) -> Result<Vec<String>> {
    let n = if name.trim() == "default" { "default".to_string() } else { check_existing_name(name)? };
    let dir = dir_in(base, &n);
    if !is_profile_dir(&dir) {
        bail!("profile「{n}」不存在或没有 config.toml（{}）", dir.display());
    }
    let out_path: PathBuf = match out {
        Some(o) if !o.trim().is_empty() => PathBuf::from(o),
        _ => base.join("profile-exports").join(format!("{n}-{}.tar.gz", utc_stamp())),
    };
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // staging：把白名单条目拷进 <export 目录>/.staging-*/<n>/（config.toml 现场 scrub）
    let staging_root = out_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".staging-export-{}-{}", n, std::process::id()));
    if staging_root.exists() {
        std::fs::remove_dir_all(&staging_root).ok();
    }
    let staged = staging_root.join(&n);
    std::fs::create_dir_all(&staged)?;
    let result = (|| -> Result<(Vec<String>, Vec<String>)> {
        let mut items: Vec<String> = Vec::new();
        let mut scrubbed: Vec<String> = Vec::new();
        for it in EXPORT_ITEMS {
            let src = dir.join(it);
            if *it == "config.toml" {
                if src.is_file() {
                    let txt = std::fs::read_to_string(&src)?;
                    let (clean, keys) = scrub_secrets(&txt)?;
                    scrubbed = keys;
                    std::fs::write(staged.join(it), clean)?;
                    items.push(it.to_string());
                }
            } else if src.is_dir() {
                copy_tree(&src, &staged.join(it))?;
                items.push(format!("{it}/"));
            } else if src.is_file() {
                std::fs::copy(&src, staged.join(it))?;
                items.push(it.to_string());
            }
        }
        if !staged.join("config.toml").is_file() {
            bail!("{} 没有 config.toml，不是有效 profile", dir.display());
        }
        let f = std::fs::File::create(&out_path)?;
        let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut b = tar::Builder::new(enc);
        b.append_dir_all(&n, &staged)?;
        let enc = b.into_inner()?;
        enc.finish()?;
        Ok((items, scrubbed))
    })();
    std::fs::remove_dir_all(&staging_root).ok();
    let (items, scrubbed) = result?;

    let size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let mut lines = vec![
        format!("✅ 已导出 profile「{n}」→ {}（{:.1} KB）", out_path.display(), size as f64 / 1024.0),
        format!("   打包内容：{}", items.join("、")),
        "   未打包：lyzbot.db（会话/记忆/cron）、weixin_session.json、dashboard_token、browser_profile*、media、snapshots、backups 等运行时状态/登录态".to_string(),
    ];
    if scrubbed.is_empty() {
        lines.push("   config.toml：未发现机密键".to_string());
    } else {
        lines.push(format!(
            "   config.toml：已清空机密键 {}（导入后需重新填写）",
            scrubbed.join("、")
        ));
    }
    lines.push(format!("   导入：lyzbot profile import {} --name <新名>", out_path.display()));
    Ok(lines)
}

/// `profile import <archive> [--name N]`：从 tar.gz 导入为一个新 profile。
/// 顶层必须恰好一个目录（名字=profile 名，除非 --name 覆盖）；拒绝越界路径/符号链接/导入成 default。
pub fn import_profile(
    base: &Path,
    archive: &str,
    name: Option<&str>,
    local_bin: Option<&Path>,
) -> Result<Vec<String>> {
    let apath = PathBuf::from(archive);
    if !apath.is_file() {
        bail!("档案不存在：{}", apath.display());
    }
    // 先扫一遍：顶层目录名 + 条目类型校验（路径穿越/链接直接拒绝）
    let mut top: Option<String> = None;
    {
        let f = std::fs::File::open(&apath)?;
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
        for e in ar.entries().context("不是有效的 tar.gz 档案")? {
            let e = e.context("读取档案条目失败")?;
            let p = e.path().context("档案条目路径非法")?;
            let comps: Vec<_> = p.components().collect();
            if comps.is_empty() {
                continue;
            }
            let first = match comps[0] {
                std::path::Component::Normal(c) => c.to_string_lossy().to_string(),
                _ => bail!("档案含非法路径：{}", p.display()),
            };
            if comps.iter().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_))) {
                bail!("档案含越界路径（拒绝导入）：{}", p.display());
            }
            let et = e.header().entry_type();
            if et.is_symlink() || et.is_hard_link() {
                bail!("档案含符号链接/硬链接（拒绝导入）：{}", p.display());
            }
            if !(et.is_dir() || et.is_file()) {
                bail!("档案含特殊文件（拒绝导入）：{}", p.display());
            }
            match &top {
                None => top = Some(first),
                Some(t) if t != &first => bail!("档案顶层必须只有一个目录（发现「{t}」和「{first}」）"),
                _ => {}
            }
        }
    }
    let top = top.context("档案为空")?;
    let want = match name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => top.clone(),
    };
    if want == top && want == "default" {
        bail!("不能导入成 default（~/.lyzbot 本身）；用 --name 指定另一个名字");
    }
    let n = check_new_name(&want)?;
    let dest = base.join("profiles").join(&n);
    if dest.exists() {
        bail!("profile「{n}」已存在：{}", dest.display());
    }
    std::fs::create_dir_all(base.join("profiles"))?;
    let staging_root = base
        .join("profiles")
        .join(format!(".staging-import-{n}-{}", std::process::id()));
    if staging_root.exists() {
        std::fs::remove_dir_all(&staging_root).ok();
    }
    std::fs::create_dir_all(&staging_root)?;
    let result = (|| -> Result<PathBuf> {
        let f = std::fs::File::open(&apath)?;
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
        for e in ar.entries()? {
            let mut e = e?;
            if !e.unpack_in(&staging_root)? {
                bail!("档案条目逃逸出解包目录（拒绝导入）");
            }
        }
        let extracted = staging_root.join(&top);
        if !extracted.is_dir() || !extracted.join("config.toml").is_file() {
            bail!("档案不是 lyzbot profile（顶层目录「{top}」里没有 config.toml）");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cfg = extracted.join("config.toml");
            let _ = std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&extracted, &dest)?;
        Ok(dest.clone())
    })();
    let _ = std::fs::remove_dir_all(&staging_root);
    let dest = result?;

    let mut lines = vec![format!("✅ 已导入 profile「{n}」→ {}", dest.display())];
    let cfg_txt = std::fs::read_to_string(dest.join("config.toml")).unwrap_or_default();
    let empties = empty_secret_keys(&cfg_txt);
    if !empties.is_empty() {
        lines.push(format!("   ⚠️ 以下凭据导出时已脱敏，请填回 {}：{}", dest.join("config.toml").display(), empties.join("、")));
    }
    lines.push("   通道需重新配置（一个 bot 只能属于一个 profile）；再装服务：`lyzbot service install --channel <qq|wecom|weixin> --profile <名>`".to_string());
    #[cfg(unix)]
    if let Some(lb) = local_bin {
        let exe = wrapper_exe();
        match write_wrapper(lb, &n, &exe) {
            Ok(p) => lines.push(format!("   已生成命令别名：{}（`{n} ...` = `lyzbot --profile {n} ...`）", p.display())),
            Err(e) => lines.push(format!("   ⚠️ 命令别名写入失败：{e}")),
        }
    }
    let _ = &local_bin;
    Ok(lines)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from).with_context(|| format!("读目录 {}", from.display()))? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        // 跳字节码/临时/套接字等不可移植条目（对齐 Hermes _non_exportable_entries）
        if name == "__pycache__" || name.ends_with(".pyc") || name.ends_with(".pyo")
            || name.ends_with(".sock") || name.ends_with(".tmp")
        {
            continue;
        }
        let p = e.path();
        let q = to.join(e.file_name());
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_tree(&p, &q)?;
        } else if ty.is_file() {
            std::fs::copy(&p, &q).with_context(|| format!("复制 {}", p.display()))?;
        }
        // 符号链接跳过（不跟随，避免把外部目录带进来）
    }
    Ok(())
}

/// wrapper 脚本所在目录（~/.local/bin）
pub fn local_bin_dir() -> PathBuf {
    crate::config::home().join(".local").join("bin")
}

/// 写 `~/.local/bin/<name>` 包装脚本：`exec <exe> --profile <name> "$@"`
pub fn write_wrapper(local_bin: &Path, name: &str, exe: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(local_bin)?;
    let p = local_bin.join(name);
    let body = format!(
        "#!/bin/sh\n# lyzbot profile wrapper (managed by `lyzbot profile`): `{name} <args>` = `lyzbot --profile {name} <args>`\nexec \"{}\" --profile {name} \"$@\"\n",
        exe.display()
    );
    std::fs::write(&p, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&p)?.permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&p, perm)?;
    }
    Ok(p)
}

/// 该 wrapper 是否由本工具生成（内容含我们的标记与 --profile <name>）
fn is_our_wrapper(p: &Path, name: &str) -> bool {
    match std::fs::read_to_string(p) {
        Ok(s) => s.contains("managed by `lyzbot profile`") && s.contains(&format!("--profile {name} ")),
        Err(_) => false,
    }
}

/// 当前可执行文件位置（wrapper 里指向它）；优先 ~/.local/bin/lyzbot（若存在且就是标准安装）
fn wrapper_exe() -> PathBuf {
    let std_path = local_bin_dir().join("lyzbot");
    if std_path.is_file() {
        return std_path;
    }
    std::env::current_exe().unwrap_or_else(|_| std_path)
}

/// `profile create`：空白 / --clone（额外 soul.md + skills/ + plugins/）
/// 返回要给用户看的输出行。
pub fn create(
    base: &Path,
    name: &str,
    clone: bool,
    clone_from: &str,
    local_bin: Option<&Path>,
) -> Result<Vec<String>> {
    let name = check_new_name(name)?;
    let dest = base.join("profiles").join(&name);
    if dest.exists() {
        bail!("profile「{name}」已存在：{}", dest.display());
    }
    let want_clone = clone || !clone_from.trim().is_empty();
    // 源目录：--clone-from 指定 > 当前生效 profile
    let src_name = if clone_from.trim().is_empty() {
        let cur = crate::config::profile();
        if cur.is_empty() { "default".to_string() } else { cur }
    } else {
        let cf = clone_from.trim();
        if cf == "default" { cf.to_string() } else { check_existing_name(cf)? }
    };
    let src_dir = dir_in(base, &src_name);
    if !src_dir.is_dir() || !src_dir.join("config.toml").is_file() {
        bail!(
            "源 profile「{src_name}」没有 config.toml（{}）；先 `lyzbot init` 或换 --clone-from",
            src_dir.display()
        );
    }
    let src_cfg = std::fs::read_to_string(src_dir.join("config.toml"))?;
    let (stripped, removed) = strip_channel_creds(&src_cfg)?;
    // 校验剥离后的配置仍可解析（model 段必须完整）
    toml::from_str::<crate::config::Config>(&stripped)
        .context("剥离通道凭据后的 config.toml 解析失败（源配置不完整？）")?;

    // staging → rename 原子发布（running 进程/列表不会看到半成品）
    let staging = base
        .join("profiles")
        .join(format!(".staging-{name}-{}", std::process::id()));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).ok();
    }
    std::fs::create_dir_all(&staging)?;
    let result = (|| -> Result<Vec<String>> {
        std::fs::write(staging.join("config.toml"), &stripped)?;
        let mut copied: Vec<String> = Vec::new();
        if want_clone {
            let soul = src_dir.join("soul.md");
            if soul.is_file() {
                std::fs::copy(&soul, staging.join("soul.md"))?;
                copied.push("soul.md".to_string());
            }
            for d in ["skills", "plugins"] {
                let sd = src_dir.join(d);
                if sd.is_dir() {
                    copy_tree(&sd, &staging.join(d))?;
                    copied.push(if d == "skills" { "skills/".to_string() } else { "plugins/".to_string() });
                }
            }
        }
        std::fs::create_dir_all(base.join("profiles"))?;
        std::fs::rename(&staging, &dest)?;
        Ok(copied)
    })();
    let copied = match result {
        Ok(c) => c,
        Err(e) => {
            std::fs::remove_dir_all(&staging).ok();
            return Err(e);
        }
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "✅ 已创建 profile「{name}」{}（源: {src_name}，{}）",
        dest.display(),
        if want_clone { "克隆" } else { "空白" }
    ));
    if removed.is_empty() {
        lines.push("   config.toml：源里没有通道段，直接继承模型与 API key".to_string());
    } else {
        lines.push(format!(
            "   config.toml：继承模型与 API key；已剥离通道凭据段 [{}]（一个 bot 只能属于一个 profile）",
            removed.join("]、[")
        ));
    }
    if !copied.is_empty() {
        lines.push(format!("   已复制：{}", copied.join("、")));
    } else if want_clone {
        lines.push("   源里没有 soul.md / skills / plugins，未复制".to_string());
    }
    lines.push("   未复制：lyzbot.db（会话/记忆/cron）、lessons/ —— 新 profile 从零开始".to_string());

    #[cfg(unix)]
    if let Some(lb) = local_bin {
        let exe = wrapper_exe();
        match write_wrapper(lb, &name, &exe) {
            Ok(p) => lines.push(format!("   已生成命令别名：{}（`{name} ...` = `lyzbot --profile {name} ...`）", p.display())),
            Err(e) => lines.push(format!("   ⚠️ 命令别名写入失败：{e}")),
        }
    }
    let _ = &local_bin; // 非 unix / None 时已忽略
    lines.push(format!(
        "   下一步：{name} --profile {name} init 或编辑配置 {} 配通道，再 `lyzbot service install --channel <qq|wecom|weixin> --profile {name}`",
        dest.join("config.toml").display()
    ));
    Ok(lines)
}

/// `profile list` 输出行
pub fn list_lines(base: &Path) -> Vec<String> {
    let cur = {
        let c = crate::config::profile();
        if c.is_empty() { "default".to_string() } else { c }
    };
    let sticky_raw = std::fs::read_to_string(base.join(crate::config::ACTIVE_PROFILE_FILE))
        .ok()
        .map(|s| s.trim().to_string());
    let sticky = crate::config::sticky_profile(base);
    let names = list_names(base);
    let mut lines = Vec::new();
    lines.push(format!("{:<12} {:<7} {:<7} {:<22} {:<18} {}", "NAME", "当前", "粘性", "MODEL", "通道", "目录"));
    for n in &names {
        let dir = dir_in(base, n);
        let l = read_light(&dir);
        let model = l.as_ref().and_then(|x| x.model.clone()).unwrap_or_else(|| "-".into());
        let chans = l
            .as_ref()
            .map(|x| if x.channels.is_empty() { "-".to_string() } else { x.channels.join(",") })
            .unwrap_or_else(|| "（无配置）".into());
        let db = dir.join("lyzbot.db");
        let db_s = if db.is_file() {
            format!(
                "{:.1}MB{}",
                std::fs::metadata(&db).map(|m| m.len() as f64 / 1048576.0).unwrap_or(0.0),
                if dir.join("PAUSED").exists() { " ⏸" } else { "" }
            )
        } else {
            "-".to_string()
        };
        lines.push(format!(
            "{:<12} {:<7} {:<7} {:<22} {:<18} {}  {}",
            n,
            if n == &cur { "→" } else { "" },
            if sticky.as_deref() == Some(n.as_str()) { "✓" } else { "" },
            model,
            chans,
            dir.display(),
            db_s
        ));
    }
    if let Some(raw) = sticky_raw {
        if crate::config::sticky_profile(base).is_none() && raw != "default" && !raw.is_empty() {
            lines.push(format!(
                "⚠️ 粘性默认文件 active_profile 指向「{raw}」，但该 profile 已不存在或无配置 → 已忽略（回到 default）"
            ));
        }
    }
    lines.extend(token_conflicts(base));
    lines
}

/// `profile show <name>`
pub fn show_lines(base: &Path, name: &str) -> Result<Vec<String>> {
    let n = if name.trim() == "default" { "default".to_string() } else { check_existing_name(name)? };
    let dir = dir_in(base, &n);
    let mut lines = vec![format!("profile: {n}"), format!("目录: {}", dir.display())];
    if !is_profile_dir(&dir) {
        lines.push("❌ 没有 config.toml（不是一个有效 profile）".to_string());
        return Ok(lines);
    }
    let l = read_light(&dir);
    lines.push(format!(
        "模型: {}",
        l.as_ref().and_then(|x| x.model.clone()).unwrap_or_else(|| "?".into())
    ));
    let chans = l.as_ref().map(|x| x.channels.clone()).unwrap_or_default();
    lines.push(format!(
        "通道: {}",
        if chans.is_empty() { "（无）".to_string() } else { chans.join(", ") }
    ));
    let cur = crate::config::profile();
    let cur = if cur.is_empty() { "default" } else { cur.as_str() };
    lines.push(format!("当前生效: {}", if cur == n { "是（→）" } else { "否" }));
    if crate::config::sticky_profile(base).as_deref() == Some(n.as_str()) {
        lines.push("粘性默认: 是（`lyzbot profile use default` 取消）".to_string());
    }
    if dir.join("weixin_session.json").is_file() {
        lines.push("weixin_session.json: 有".to_string());
    }
    let soul = dir.join("soul.md");
    if soul.is_file() {
        lines.push(format!(
            "soul.md: {} 字节",
            std::fs::metadata(&soul).map(|m| m.len()).unwrap_or(0)
        ));
    }
    let db = dir.join("lyzbot.db");
    if db.is_file() {
        lines.push(format!(
            "lyzbot.db: {:.1} MB{}",
            std::fs::metadata(&db).map(|m| m.len() as f64 / 1048576.0).unwrap_or(0.0),
            if dir.join("PAUSED").exists() { "（⏸ 已暂停）" } else { "" }
        ));
    }
    let wrapper = local_bin_dir().join(&n);
    if n != "default" {
        lines.push(format!(
            "命令别名: {}（{}）",
            wrapper.display(),
            if wrapper.is_file() { "存在" } else { "无" }
        ));
    }
    Ok(lines)
}

/// `profile use <name>`：写/清粘性默认
pub fn use_profile(base: &Path, name: &str) -> Result<Vec<String>> {
    let t = name.trim();
    if t == "default" {
        crate::config::clear_sticky_profile(base)?;
        return Ok(vec!["✅ 已取消粘性默认（不带 --profile 的命令回到 default）".to_string()]);
    }
    let n = check_existing_name(t)?;
    let dir = dir_in(base, &n);
    if !is_profile_dir(&dir) {
        bail!("profile「{n}」不存在（{}）——先 `lyzbot profile list` 看看，或 `profile create {n}`", dir.display());
    }
    crate::config::set_sticky_profile(base, &n)?;
    Ok(vec![
        format!("✅ 粘性默认 → {n}：之后不带 --profile 的 lyzbot 命令都作用于它（LYZBOT_PROFILE/--profile 仍优先）"),
        "   取消：`lyzbot profile use default`".to_string(),
    ])
}

/// `profile rename <old> <new>`
pub fn rename(base: &Path, old: &str, new: &str, local_bin: Option<&Path>) -> Result<Vec<String>> {
    if old.trim() == "default" {
        bail!("default 是基础目录本身，不能改名");
    }
    let old = check_existing_name(old)?;
    let new = check_new_name(new)?;
    if old == new {
        bail!("新旧名字相同");
    }
    let old_dir = dir_in(base, &old);
    let new_dir = dir_in(base, &new);
    if !is_profile_dir(&old_dir) {
        bail!("profile「{old}」不存在（{}）", old_dir.display());
    }
    if new_dir.exists() {
        bail!("目标已存在：{}", new_dir.display());
    }
    let units = referencing_units(&old);
    if !units.is_empty() {
        bail!(
            "profile「{old}」被常驻服务引用：{} —— 先 `lyzbot service uninstall --name <服务名>`（或改成引用新名）再改名",
            units.join("、")
        );
    }
    std::fs::rename(&old_dir, &new_dir).with_context(|| {
        format!("改名失败（有进程占用？先在用它的服务停下）：{} → {}", old_dir.display(), new_dir.display())
    })?;
    let mut lines = vec![format!("✅ 目录已改名：{} → {}", old_dir.display(), new_dir.display())];
    #[cfg(unix)]
    if let Some(lb) = local_bin {
        let oldw = lb.join(&old);
        if is_our_wrapper(&oldw, &old) {
            std::fs::remove_file(&oldw).ok();
            let exe = wrapper_exe();
            match write_wrapper(lb, &new, &exe) {
                Ok(p) => lines.push(format!("别名：{} → {}", oldw.display(), p.display())),
                Err(e) => lines.push(format!("⚠️ 新别名写入失败：{e}")),
            }
        }
    }
    let _ = &local_bin;
    let sticky_raw = std::fs::read_to_string(base.join(crate::config::ACTIVE_PROFILE_FILE))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if sticky_raw == old {
        crate::config::set_sticky_profile(base, &new)?;
        lines.push(format!("粘性默认同步改为 {new}"));
    }
    lines.push("提示：dashboard/nodes 等其它引用旧名之处需手动检查".to_string());
    Ok(lines)
}

/// `profile delete <name> [--yes]`：删数据目录 + wrapper；被常驻服务引用时拒绝
pub fn delete(base: &Path, name: &str, yes: bool, local_bin: Option<&Path>) -> Result<Vec<String>> {
    if name.trim() == "default" {
        bail!("default 是基础目录本身，不能删除（要清空整个 lyzbot 用卸载流程）");
    }
    let n = check_existing_name(name)?;
    let dir = dir_in(base, &n);
    if !is_profile_dir(&dir) {
        bail!("profile「{n}」不存在（{}）", dir.display());
    }
    // 常驻服务引用检查（systemd user 目录）
    let units = referencing_units(&n);
    if !units.is_empty() {
        bail!(
            "profile「{n}」被常驻服务引用：{} —— 先 `lyzbot service uninstall --name <服务名>` 再删",
            units.join("、")
        );
    }
    let size_mb = dir_size(&dir) as f64 / 1048576.0;
    if !yes {
        bail!(
            "将删除 {}（{:.1} MB，含会话数据库/记忆/cron/技能）和命令别名 ~/.local/bin/{n}。确认请加 --yes",
            dir.display(),
            size_mb
        );
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("删除 {} 失败", dir.display()))?;
    let mut lines = vec![format!("✅ 已删除 {}（{:.1} MB）", dir.display(), size_mb)];
    #[cfg(unix)]
    if let Some(lb) = local_bin {
        let w = lb.join(&n);
        if is_our_wrapper(&w, &n) {
            std::fs::remove_file(&w).ok();
            lines.push(format!("已删除命令别名 {}", w.display()));
        }
    }
    let _ = &local_bin;
    if crate::config::sticky_profile(base).as_deref() == Some(n.as_str())
        || std::fs::read_to_string(base.join(crate::config::ACTIVE_PROFILE_FILE))
            .map(|s| s.trim() == n)
            .unwrap_or(false)
    {
        crate::config::clear_sticky_profile(base)?;
        lines.push("已清除指向它的粘性默认".to_string());
    }
    Ok(lines)
}

/// 扫描 systemd user unit / launchd plist 里引用了该 profile 的文件名
fn referencing_units(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let home = crate::config::home();
    let pat_env = format!("LYZBOT_PROFILE={name}");
    let pat_arg = format!("--profile {name}");
    #[cfg(target_os = "macos")]
    let dirs = vec![
        home.join(".config/systemd/user"),
        home.join("Library/LaunchAgents"),
    ];
    #[cfg(not(target_os = "macos"))]
    let dirs = vec![home.join(".config/systemd/user")];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let fname = e.file_name().to_string_lossy().to_string();
            if !(fname.ends_with(".service") || fname.ends_with(".plist")) {
                continue;
            }
            if let Ok(txt) = std::fs::read_to_string(&p) {
                if txt.contains(&pat_env) || txt.contains(&pat_arg) {
                    out.push(fname);
                }
            }
        }
    }
    out.sort();
    out
}

fn dir_size(p: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let ep = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => total += dir_size(&ep),
                Ok(t) if t.is_file() => total += std::fs::metadata(&ep).map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot-prof-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const CFG: &str = r#"
owners = ["u1"]

[model]
api_base = "https://api.deepseek.com/v1"
api_key = "sk-test-key-123"
model = "deepseek-flash"

[qq]
app_id = "app-1"
client_secret = "sec-qq-1"

[wecom]
bot_id = "bot-1"
secret = "sec-wc-1"
"#;

    fn seed_default(base: &Path) {
        std::fs::create_dir_all(base.join("skills/my-skill")).unwrap();
        std::fs::write(base.join("skills/my-skill/SKILL.md"), "x").unwrap();
        std::fs::write(base.join("soul.md"), "hello").unwrap();
        std::fs::write(base.join("config.toml"), CFG).unwrap();
    }

    #[test]
    fn check_new_name_rules() {
        assert!(check_new_name("work").is_ok());
        assert!(check_new_name("dev-2_x").is_ok());
        assert!(check_new_name("default").is_err());
        assert!(check_new_name("../etc").is_err());
        assert!(check_new_name("profile").is_err()); // 保留子命令
        assert!(check_new_name("wecom").is_err());
        assert!(check_new_name("").is_err());
        // 历史 profile 可能就叫 wecom/weixin：操作已有 profile 不能被保留表拦
        assert_eq!(check_existing_name("wecom").unwrap(), "wecom");
        assert!(check_existing_name("default").is_err());
    }

    #[test]
    fn strip_removes_channel_sections_only() {
        let (out, removed) = strip_channel_creds(CFG).unwrap();
        assert_eq!(removed, vec!["qq".to_string(), "wecom".to_string(), "owners".to_string()]);
        assert!(!out.contains("client_secret"));
        assert!(!out.contains("sec-wc-1"));
        assert!(!out.contains("owners"));
        assert!(out.contains("sk-test-key-123"), "API key 保留");
        assert!(out.contains("deepseek-flash"));
        // 剥离后仍能按 Config 解析
        toml::from_str::<crate::config::Config>(&out).unwrap();
    }

    #[test]
    fn create_blank_strips_clone_copies() {
        let base = tmpdir("create");
        seed_default(&base);
        // 空白
        let _ = create(&base, "blank1", false, "", None).unwrap();
        let c = std::fs::read_to_string(base.join("profiles/blank1/config.toml")).unwrap();
        assert!(c.contains("sk-test-key-123"));
        assert!(!c.contains("sec-qq-1"));
        assert!(!base.join("profiles/blank1/soul.md").exists());
        assert!(!base.join("profiles/blank1/skills").exists());
        // 克隆
        let _ = create(&base, "clone1", true, "", None).unwrap();
        let dir = base.join("profiles/clone1");
        assert!(dir.join("config.toml").is_file());
        assert!(dir.join("soul.md").is_file());
        assert!(dir.join("skills/my-skill/SKILL.md").is_file());
        assert!(!dir.join("lyzbot.db").exists());
        // 已存在拒绝
        assert!(create(&base, "clone1", false, "", None).is_err());
        // 无 staging 残留
        let leftovers: Vec<_> = std::fs::read_dir(base.join("profiles"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".staging-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn list_ignores_non_profile_dirs_and_detects_conflicts() {
        let base = tmpdir("list");
        seed_default(&base);
        std::fs::create_dir_all(base.join("profiles/junk")).unwrap(); // 无 config.toml
        std::fs::create_dir_all(base.join("profiles/dup")).unwrap();
        std::fs::write(base.join("profiles/dup/config.toml"), CFG).unwrap(); // 同凭据
        let names = list_names(&base);
        assert_eq!(names, vec!["default".to_string(), "dup".to_string()]);
        let warns = token_conflicts(&base);
        assert!(!warns.is_empty(), "应检测到 default 与 dup 共用凭据");
        assert!(warns[0].contains("default") && warns[0].contains("dup"));
        assert!(!warns[0].contains("sec-qq-1"), "警告不得打印密钥值");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rename_moves_dir_and_sticky() {
        let base = tmpdir("rename");
        seed_default(&base);
        let _ = create(&base, "old1", false, "", None).unwrap();
        crate::config::set_sticky_profile(&base, "old1").unwrap();
        let _ = rename(&base, "old1", "new1", None).unwrap();
        assert!(!base.join("profiles/old1").exists());
        assert!(base.join("profiles/new1/config.toml").is_file());
        assert_eq!(crate::config::sticky_profile(&base).as_deref(), Some("new1"));
        // 目标已存在 → 拒绝
        let _ = create(&base, "other", false, "", None).unwrap();
        assert!(rename(&base, "new1", "other", None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_script_and_rename_alias() {
        let base = tmpdir("wrap");
        seed_default(&base);
        let lb = base.join("localbin");
        let _ = create(&base, "bota", false, "", Some(&lb)).unwrap();
        let w = lb.join("bota");
        let txt = std::fs::read_to_string(&w).unwrap();
        assert!(txt.contains("--profile bota \"$@\""), "{txt}");
        assert!(txt.contains("managed by `lyzbot profile`"));
        assert!(is_our_wrapper(&w, "bota"));
        assert!(!is_our_wrapper(&w, "other"));
        let _ = rename(&base, "bota", "botb", Some(&lb)).unwrap();
        assert!(!w.exists());
        assert!(lb.join("botb").is_file());
        // 非本工具生成的同名文件不会当 wrapper 删
        std::fs::write(lb.join("userfile"), "#!/bin/sh\necho hi\n").unwrap();
        assert!(!is_our_wrapper(&lb.join("userfile"), "userfile"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn scrub_secrets_blanks_values_keeps_structure() {
        let (out, keys) = scrub_secrets(CFG).unwrap();
        assert!(keys.contains(&"model.api_key".to_string()), "{keys:?}");
        assert!(keys.contains(&"qq.client_secret".to_string()), "{keys:?}");
        assert!(keys.contains(&"wecom.secret".to_string()), "{keys:?}");
        assert!(!out.contains("«redacted"), "{out}");
        assert!(!out.contains("sec-qq-1") && !out.contains("sec-wc-1"), "{out}");
        assert!(out.contains("deepseek-flash") && out.contains("app-1") && out.contains("bot-1"), "非机密保留：{out}");
        // 结构还在、凭据是空串
        let c: crate::config::Config = toml::from_str(&out).unwrap();
        assert!(c.model.api_key.is_empty());
        assert_eq!(c.qq.unwrap().client_secret, "");
        // empty_secret_keys 能找出待填的键
        let empties = empty_secret_keys(&out);
        assert!(empties.contains(&"model.api_key".to_string()), "{empties:?}");
        assert!(empties.contains(&"wecom.secret".to_string()));
        assert!(!empties.contains(&"qq.app_id".to_string()));
    }

    #[test]
    fn export_import_roundtrip_and_whitelist() {
        let base = tmpdir("export");
        seed_default(&base);
        // 放一些运行态/登录态文件，必须不被导出
        std::fs::write(base.join("lyzbot.db"), b"sqlite").unwrap();
        std::fs::write(base.join("weixin_session.json"), b"{}").unwrap();
        std::fs::write(base.join("dashboard_token"), b"tok").unwrap();
        std::fs::create_dir_all(base.join("backups")).unwrap();
        std::fs::write(base.join("backups/x.bak"), b"x").unwrap();
        std::fs::write(base.join("config.toml.bak.1"), b"old").unwrap();

        let lines = export(&base, "default", None).unwrap();
        assert!(lines[0].contains("已导出"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("model.api_key")), "报告应列出被清空的键：{lines:?}");
        // 默认输出位置
        let exp_dir = base.join("profile-exports");
        let archives: Vec<_> = std::fs::read_dir(&exp_dir).unwrap().flatten().collect();
        assert_eq!(archives.len(), 1);
        let apath = archives[0].path();
        assert!(apath.to_string_lossy().ends_with(".tar.gz"));

        // 包内容检查：白名单内且无凭据/运行态
        let f = std::fs::File::open(&apath).unwrap();
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
        let mut names = Vec::new();
        for e in ar.entries().unwrap().flatten() {
            names.push(e.path().unwrap().to_string_lossy().to_string());
        }
        assert!(names.iter().any(|n| n.ends_with("config.toml")), "{names:?}");
        assert!(names.iter().any(|n| n.ends_with("soul.md")), "{names:?}");
        assert!(names.iter().any(|n| n.ends_with("skills/my-skill/SKILL.md")), "{names:?}");
        for banned in ["lyzbot.db", "weixin_session.json", "dashboard_token", "backups", "config.toml.bak"] {
            assert!(!names.iter().any(|n| n.contains(banned)), "不应打包 {banned}: {names:?}");
        }

        // 导入成新 profile
        let lb = base.join("localbin");
        let lines = import_profile(&base, &apath.to_string_lossy(), Some("imp1"), Some(&lb)).unwrap();
        assert!(lines[0].contains("已导入"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("model.api_key") && l.contains("已脱敏")), "{lines:?}");
        let dir = base.join("profiles/imp1");
        assert!(dir.join("config.toml").is_file());
        assert!(dir.join("soul.md").is_file());
        assert!(dir.join("skills/my-skill/SKILL.md").is_file());
        assert!(!dir.join("lyzbot.db").exists());
        let cfg = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!cfg.contains("sec-qq-1"), "导入后也不含凭据");
        // 名字默认取档案顶层目录名（default 会被拒）
        assert!(import_profile(&base, &apath.to_string_lossy(), None, None).is_err());
        // 已存在拒绝
        assert!(import_profile(&base, &apath.to_string_lossy(), Some("imp1"), None).is_err());
        // 无 staging 残留
        let leftovers: Vec<_> = std::fs::read_dir(base.join("profiles"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".staging-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&base).ok();
    }

    fn write_archive(tag: &str, mut build: impl FnMut(&mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>)) -> PathBuf {
        let d = tmpdir(&format!("arch-{tag}"));
        let apath = d.join("a.tar.gz");
        let f = std::fs::File::create(&apath).unwrap();
        let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut b = tar::Builder::new(enc);
        build(&mut b);
        let enc = b.into_inner().unwrap();
        enc.finish().unwrap();
        apath
    }

    fn add_file(b: &mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>, name: &str, body: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, name, body).unwrap();
    }

    #[test]
    fn import_rejects_unsafe_archives() {
        let base = tmpdir("imp");
        seed_default(&base);
        // 越界路径（tar crate 的 append_data 会拒绝设置 ".."，这里手写原始 header 模拟恶意档案）
        let a = write_archive("trav", |b| {
            add_file(b, "x/config.toml", b"[model]\napi_key=\"\"\n");
            let mut h = tar::Header::new_gnu();
            let raw = b"x/../../evil";
            h.as_gnu_mut().unwrap().name[..raw.len()].copy_from_slice(raw);
            h.set_size(4);
            h.set_mode(0o644);
            h.set_cksum();
            b.append(&h, &b"boom"[..]).unwrap();
        });
        let err = import_profile(&base, &a.to_string_lossy(), Some("evil1"), None).unwrap_err();
        assert!(err.to_string().contains("越界"), "{err}");
        assert!(!base.join("profiles/evil1").exists());
        // 符号链接
        let a2 = write_archive("link", |b| {
            add_file(b, "y/config.toml", b"[model]\napi_key=\"\"\n");
            let mut h = tar::Header::new_gnu();
            h.set_size(0);
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_mode(0o777);
            h.set_link_name("/etc/passwd").unwrap();
            h.set_cksum();
            b.append_data(&mut h, "y/passwd", &[][..]).unwrap();
        });
        let err = import_profile(&base, &a2.to_string_lossy(), Some("evil2"), None).unwrap_err();
        assert!(err.to_string().contains("符号链接"), "{err}");
        // 多顶层目录
        let a3 = write_archive("multi", |b| {
            add_file(b, "m1/config.toml", b"[model]\napi_key=\"\"\n");
            add_file(b, "m2/config.toml", b"[model]\napi_key=\"\"\n");
        });
        assert!(import_profile(&base, &a3.to_string_lossy(), Some("m"), None).is_err());
        // 不是 profile（缺 config.toml）
        let a4 = write_archive("nocfg", |b| add_file(b, "z/soul.md", b"hi"));
        let err = import_profile(&base, &a4.to_string_lossy(), Some("z1"), None).unwrap_err();
        assert!(err.to_string().contains("config.toml"), "{err}");
        // 不是 tar.gz
        let bad = base.join("bad.tar.gz");
        std::fs::write(&bad, b"not a gzip").unwrap();
        assert!(import_profile(&base, &bad.to_string_lossy(), Some("z2"), None).is_err());
        assert!(!base.join("profiles/z1").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn delete_requires_yes_and_clears_sticky() {
        let base = tmpdir("delete");
        seed_default(&base);
        let _ = create(&base, "gone1", false, "", None).unwrap();
        crate::config::set_sticky_profile(&base, "gone1").unwrap();
        assert!(delete(&base, "gone1", false, None).is_err(), "无 --yes 应拒绝");
        assert!(base.join("profiles/gone1").is_dir());
        let _ = delete(&base, "gone1", true, None).unwrap();
        assert!(!base.join("profiles/gone1").exists());
        assert_eq!(crate::config::sticky_profile(&base), None);
        assert!(delete(&base, "default", true, None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }
}
