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

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from).with_context(|| format!("读目录 {}", from.display()))? {
        let e = e?;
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
    lines.push("提示：若有常驻服务引用旧名（systemd unit/Environment=LYZBOT_PROFILE 或 --profile），需手动更新".to_string());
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
