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

/// 规范化用户输入的名字（学 Hermes normalize_profile_name + 建议名）：
/// trim → 小写 → 非法字符折成 '-' → 去首尾 -/_ → 截 64。`My Work` → `my-work`；
/// 大小写不敏感匹配 default → `default`。
pub fn normalize_name(raw: &str) -> String {
    let s = raw.trim().to_lowercase();
    if s == "default" {
        return "default".to_string();
    }
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_dash = ch == '-';
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches(|c| c == '-' || c == '_').chars().take(64).collect()
}

/// 校验「新建」profile 名（先规范化 + 非 default + 非保留子命令——保留表只在创建时挡）
pub fn check_new_name(name: &str) -> Result<String> {
    let p = check_existing_name(name)?;
    if RESERVED.contains(&p.as_str()) {
        bail!("profile 名「{p}」与 lyzbot 子命令冲突，换一个名字");
    }
    Ok(p)
}

/// 校验已存在的 profile 名（先规范化；非 default；历史 profile 可能叫 wecom/weixin，不拦）
pub fn check_existing_name(name: &str) -> Result<String> {
    let norm = normalize_name(name);
    match crate::config::valid_profile_name(&norm) {
        Some(p) => Ok(p),
        None => bail!(
            "profile 名非法：「{}」规范后为空/过长，或就是 default（default = 基础目录 ~/.lyzbot 本身）",
            name.trim()
        ),
    }
}

/// profile 数据目录：default → base；其余 → base/profiles/<name>
pub fn dir_in(base: &Path, name: &str) -> PathBuf {
    crate::config::data_dir_in(base, name)
}

/// 删除墓碑（学 Hermes tombstone）：delete 在 rmtree 前写 .deleted；
/// 有墓碑的目录一律视为「不是活 profile」（不列出/不可用），可被 create 安全替换或 delete 重试清理
const TOMBSTONE_FILE: &str = ".deleted";

fn is_tombstoned(dir: &Path) -> bool {
    dir.join(TOMBSTONE_FILE).exists()
}

/// 该目录是否算一个 profile（身份文件：config.toml，且没有删除墓碑）
fn is_profile_dir(dir: &Path) -> bool {
    !is_tombstoned(dir) && dir.join("config.toml").is_file()
}

/// 进程是否存活（锁的陈旧检测用）
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 每个 profile 名的互斥锁（学 Hermes _create_lock）：<base>/profiles/.lock-<name>
/// create/import/delete/rename 期间持有；持有者进程死了（陈旧锁）自动清掉；Drop 释放
struct ProfileLock {
    path: PathBuf,
}

impl ProfileLock {
    fn acquire(base: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(base.join("profiles"))?;
        let path = base.join("profiles").join(format!(".lock-{name}"));
        for attempt in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let pid: Option<u32> = std::fs::read_to_string(&path).ok().and_then(|s| s.trim().parse().ok());
                    // 读不出 pid（刚建还没写完）也按活着算，不抢
                    let alive = pid.map(pid_alive).unwrap_or(true);
                    if !alive && attempt == 0 {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    bail!(
                        "profile「{name}」正被另一个 lyzbot 进程操作（锁 {}，pid {}）——稍后重试",
                        path.display(),
                        pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("profile「{name}」加锁失败（{}）", path.display());
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// profile 元数据文件（学 Hermes profile.yaml，lyzbot 用 TOML）：description / display_name / previous_names
const META_FILE: &str = "profile.toml";

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Meta {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) display_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) previous_names: Vec<String>,
}

pub(crate) fn read_meta(dir: &Path) -> Meta {
    std::fs::read_to_string(dir.join(META_FILE))
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_meta(dir: &Path, m: &Meta) -> Result<()> {
    let p = dir.join(META_FILE);
    if m.description.is_empty() && m.display_name.is_empty() && m.previous_names.is_empty() {
        let _ = std::fs::remove_file(&p);
        return Ok(());
    }
    let s = toml::to_string(m).context("profile.toml 序列化失败")?;
    std::fs::write(&p, s)?;
    Ok(())
}

/// 列表展示名：`display_name (name)` 或裸名
fn label(name: &str, m: &Meta) -> String {
    if m.display_name.is_empty() || m.display_name == name {
        name.to_string()
    } else {
        format!("{} ({name})", m.display_name)
    }
}

/// `profile describe <name> [text...]`：读/设 profile 描述（给编排器按角色路由用，学 Hermes）
pub fn describe(base: &Path, name: &str, text: &[String]) -> Result<Vec<String>> {
    let n = if normalize_name(name) == "default" { "default".to_string() } else { check_existing_name(name)? };
    let dir = dir_in(base, &n);
    if !is_profile_dir(&dir) {
        bail!("profile「{n}」不存在（{}）", dir.display());
    }
    let mut m = read_meta(&dir);
    if text.is_empty() {
        let d = if m.description.is_empty() { "（无描述）" } else { m.description.as_str() };
        return Ok(vec![format!("profile: {n}"), format!("描述: {d}")]);
    }
    m.description = text.join(" ").trim().to_string();
    write_meta(&dir, &m)?;
    if m.description.is_empty() {
        Ok(vec![format!("✅ 已清除 profile「{n}」的描述")])
    } else {
        Ok(vec![format!("✅ profile「{n}」描述 → {}", m.description)])
    }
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

/// 通道角色名（与 profile 名无关：profile 叫什么都行，角色才是「在用哪条通道凭据」的判据）
const CHANNEL_ROLES: &[&str] = &["qq", "wecom", "weixin"];

/// 从命令行 tokens 里找通道角色（`lyzbot --profile x wecom` 之类）
fn channel_role_of(args: &[String]) -> Option<String> {
    args.iter()
        .find(|a| CHANNEL_ROLES.contains(&a.as_str()))
        .cloned()
}

/// 全机「正在运行的通道角色」：profile 名 → 角色列表（qq/wecom/weixin）。
/// 判据（与 profile 名字无关，只看进程在跑什么角色）：
/// - Linux systemd user unit：ExecStart 的通道子命令 + `systemctl --user is-active`；
///   profile 归属看 unit 里的 `LYZBOT_PROFILE=` / `--profile <名>`，都没有则 default；
/// - supervise.json（Windows/macOS/手动 supervise）：心跳新鲜（≤30s）且角色 pid 有值。
fn running_roles_map(base: &Path) -> std::collections::HashMap<String, Vec<String>> {
    use std::collections::HashMap;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut add = |p: &str, r: &str| {
        let e = map.entry(p.to_string()).or_default();
        if !e.iter().any(|x| x == r) {
            e.push(r.to_string());
        }
    };
    // 1) systemd user units（Linux）
    for d in service_unit_dirs() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            let Some(svc) = fname.strip_suffix(".service") else { continue };
            let Ok(txt) = std::fs::read_to_string(e.path()) else { continue };
            // ExecStart 行里找通道子命令
            let mut role: Option<String> = None;
            let mut prof: Option<String> = None;
            for line in txt.lines() {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("ExecStart=") {
                    let toks: Vec<String> = rest
                        .split_whitespace()
                        .map(|t| t.trim_matches('"').to_string())
                        .collect();
                    if role.is_none() {
                        role = channel_role_of(&toks);
                    }
                    if prof.is_none() {
                        if let Some(i) = toks.iter().position(|t| t == "--profile") {
                            prof = toks.get(i + 1).cloned();
                        }
                    }
                }
                if let Some(rest) = l.strip_prefix("Environment=") {
                    for kv in rest.split_whitespace() {
                        if let Some(v) = kv.strip_prefix("LYZBOT_PROFILE=") {
                            prof = Some(v.trim_matches('"').to_string());
                        }
                    }
                }
            }
            let Some(role) = role else { continue };
            let prof = prof.filter(|p| !p.is_empty()).unwrap_or_else(|| "default".to_string());
            #[cfg(target_os = "linux")]
            {
                if let Ok(out) = std::process::Command::new("systemctl")
                    .args(["--user", "is-active", svc])
                    .output()
                {
                    if String::from_utf8_lossy(&out.stdout).trim() == "active" {
                        add(&prof, &role);
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (svc, prof, role);
            }
        }
    }
    // 2) supervise.json（心跳新鲜 + 角色 pid 有值）
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for name in list_names(base) {
        let dir = dir_in(base, &name);
        let p = crate::supervise::state_path(&dir);
        let Ok(txt) = std::fs::read_to_string(&p) else { continue };
        let Ok(st) = serde_json::from_str::<crate::supervise::SuperviseState>(&txt) else { continue };
        if now.saturating_sub(st.updated_at) > crate::supervise::ALIVE_WINDOW_SECS {
            continue;
        }
        for r in &st.roles {
            if r.pid.is_some() && CHANNEL_ROLES.contains(&r.name.as_str()) {
                add(&name, &r.name);
            }
        }
    }
    map
}

/// 同名通道凭据检测：同一凭据值被 **≥2 个都有通道角色正在运行的 profile** 使用 → 警告。
/// 只看「真的在跑这个通道的 profile」（与 profile 名字无关）；
/// 仅配置里残留/占位、没有进程在用的不算冲突（避免把 default 基目录里的占位凭据误报）。
/// 返回警告行（只打 profile 名与字段，不打值）
pub fn token_conflicts(base: &Path) -> Vec<String> {
    let map = running_roles_map(base);
    token_conflicts_impl(base, &|n| map.get(n).cloned().unwrap_or_default())
}

fn token_conflicts_impl(base: &Path, roles_of: &dyn Fn(&str) -> Vec<String>) -> Vec<String> {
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
        // 只有「该通道角色正在跑」的 profile 才算凭据的使用者
        let active: Vec<&(String, String)> = users
            .iter()
            .filter(|(p, f)| {
                let chan = f.split('.').next().unwrap_or("");
                roles_of(p).iter().any(|r| r == chan)
            })
            .collect();
        let profs: std::collections::BTreeSet<&str> = active.iter().map(|(p, _)| p.as_str()).collect();
        if profs.len() > 1 {
            let who: Vec<String> = active
                .iter()
                .map(|(p, f)| format!("{p}（{f}）"))
                .collect();
            out.push(format!(
                "⚠️ 同一通道凭据被多个 profile 同时使用（均在运行）：{} —— 一个 bot 只能属于一个 profile，两个进程抢同一 token 会互相踢",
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

/// 文本级机密兜底脱敏：把文本里混进的 `api_key = xxx` / `sk-xxxx` / `ghp_xxxx` 等清成 `***`。
/// 返回 (新文本, 脱敏处数)。保守规则：值长度 >= 16 才算，避免误伤普通文字。
fn scrub_text_secrets(txt: &str) -> (String, usize) {
    const KEYS: &[&str] = &["api_key", "api-key", "apikey", "client_secret", "secret", "token", "password", "passwd", "authorization"];
    const PREFIXES: &[&str] = &["sk-", "sk_", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "AKIA"];
    let is_tok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '+');
    let mut n = 0usize;
    let mut out = String::with_capacity(txt.len());
    for line in txt.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let mut l: Vec<char> = body.chars().collect();
        let lower: Vec<char> = body.to_ascii_lowercase().chars().collect();
        // 1) key = value / key: value
        for k in KEYS {
            let kw: Vec<char> = k.chars().collect();
            let mut i = 0;
            while i + kw.len() <= lower.len() {
                if lower[i..i + kw.len()] == kw[..] {
                    // 找随后的 '=' 或 ':'
                    let mut j = i + kw.len();
                    let stop = (j + 24).min(l.len());
                    let mut sep = None;
                    while j < stop {
                        if l[j] == '=' || l[j] == ':' {
                            sep = Some(j);
                            break;
                        }
                        if !(l[j] == ' ' || l[j] == '\t' || l[j] == '"' || l[j] == '\'') {
                            break;
                        }
                        j += 1;
                    }
                    if let Some(mut v) = sep {
                        v += 1;
                        while v < l.len() && (l[v] == ' ' || l[v] == '\t' || l[v] == '"' || l[v] == '\'' || l[v] == '>' || l[v] == '<') {
                            v += 1;
                        }
                        // 跳过 Bearer/Basic/Token 这类方案词，值在下一个 token
                        let scheme_end = (0..l.len().saturating_sub(v))
                            .take_while(|&d| is_tok(l[v + d]))
                            .count()
                            + v;
                        let w: String = l[v..scheme_end].iter().collect();
                        let wl = w.to_ascii_lowercase();
                        if wl == "bearer" || wl == "basic" || wl == "token" {
                            v = scheme_end;
                            while v < l.len() && (l[v] == ' ' || l[v] == '\t' || l[v] == '"' || l[v] == '\'') {
                                v += 1;
                            }
                        }
                        let start = v;
                        while v < l.len() && is_tok(l[v]) {
                            v += 1;
                        }
                        if v - start >= 16 {
                            for c in &mut l[start..v] {
                                *c = '*';
                            }
                            n += 1;
                        }
                        i = v.max(i + kw.len());
                        continue;
                    }
                }
                i += 1;
            }
        }
        // 2) 独立 token 前缀（sk-… / ghp_… 等）
        for pre in PREFIXES {
            let pw: Vec<char> = pre.chars().collect();
            let mut i = 0;
            while i + pw.len() < l.len() {
                if l[i..i + pw.len()] == pw[..] {
                    let start = i;
                    let mut v = i + pw.len();
                    while v < l.len() && is_tok(l[v]) {
                        v += 1;
                    }
                    if v - start >= 18 {
                        for c in &mut l[start..v] {
                            *c = '*';
                        }
                        n += 1;
                    }
                    i = v;
                } else {
                    i += 1;
                }
            }
        }
        out.extend(l);
        out.push_str(nl);
    }
    (out, n)
}

fn is_text_ext(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|x| x.to_str()).map(|x| x.to_ascii_lowercase()).as_deref(),
        Some("md" | "txt" | "toml" | "json" | "jsonl" | "yaml" | "yml" | "sh" | "py" | "js" | "ts" | "cfg" | "ini" | "conf" | "env")
    )
}

/// 递归对目录内文本文件做兜底脱敏（跳过 config.toml——它已按字段 scrub）。返回改动文件数与处数
fn scrub_tree_text(dir: &Path) -> (usize, usize) {
    let mut files = 0usize;
    let mut hits = 0usize;
    let Ok(rd) = std::fs::read_dir(dir) else { return (0, 0) };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                let (f, h) = scrub_tree_text(&p);
                files += f;
                hits += h;
            }
            Ok(t) if t.is_file() && p.file_name().map(|x| x != "config.toml").unwrap_or(true) && is_text_ext(&p) => {
                let Ok(txt) = std::fs::read_to_string(&p) else { continue };
                let (clean, n) = scrub_text_secrets(&txt);
                if n > 0 {
                    let _ = std::fs::write(&p, clean);
                    files += 1;
                    hits += n;
                }
            }
            _ => {}
        }
    }
    (files, hits)
}

fn inside_git_checkout(p: &Path) -> bool {
    let Ok(resolved) = p.canonicalize() else { return false };
    resolved.ancestors().any(|a| a.join(".git").exists())
}

/// `profile export <name> [-o out.tar.gz]`：把 profile 的可携带数据打成 tar.gz。
/// 凭据清空（config.toml 机密键 → 空串）；会话/记忆/cron/登录态/浏览器缓存一律不进包。
pub fn export(base: &Path, name: &str, out: Option<&str>) -> Result<Vec<String>> {
    let n = if normalize_name(name) == "default" { "default".to_string() } else { check_existing_name(name)? };
    let dir = dir_in(base, &n);
    if !is_profile_dir(&dir) {
        bail!("profile「{n}」不存在或没有 config.toml（{}）", dir.display());
    }
    let explicit_out = matches!(out, Some(o) if !o.trim().is_empty());
    let out_path: PathBuf = if explicit_out {
        PathBuf::from(out.unwrap().trim())
    } else {
        // 默认导出目录：<base>/profile-exports；落进 git 仓库则退到 ~/.lyzbot-profile-exports（学 Hermes），
        // 两处都在仓库里就拒绝（避免把带密钥的档案提交进仓库）
        let d1 = base.join("profile-exports");
        let d2 = crate::config::home().join(".lyzbot-profile-exports");
        let d = if !inside_git_checkout(&d1) || !d1.exists() && !inside_git_checkout(&d1) {
            d1
        } else if !inside_git_checkout(&d2) {
            d2
        } else {
            bail!("默认导出目录落在 git 仓库中；请用 -o 指定仓库外路径");
        };
        d.join(format!("{n}-{}.tar.gz", utc_stamp()))
    };
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            // 输出目录安全：不写进 symlink 目录、属主必须是当前用户（学 Hermes）
            let exists_dir = parent.exists();
            if exists_dir {
                if parent.is_symlink() {
                    bail!("导出目录 {} 是符号链接，拒绝往里面写档案；请用 -o 指定明确路径", parent.display());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if let Ok(md) = std::fs::metadata(parent) {
                        let me = unsafe { libc::getuid() };
                        if md.uid() != me {
                            bail!("导出目录 {} 属于其他用户，拒绝写入；请用 -o 指定明确路径", parent.display());
                        }
                    }
                }
            } else {
                std::fs::create_dir_all(parent)?;
            }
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
    let result = (|| -> Result<(Vec<String>, Vec<String>, usize, usize)> {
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
        // 文本级兜底脱敏（soul.md/skills/plugins 等里混进的密钥也清掉）
        let (text_files, text_hits) = scrub_tree_text(&staged);
        let f = std::fs::File::create(&out_path)?;
        let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut b = tar::Builder::new(enc);
        b.append_dir_all(&n, &staged)?;
        let enc = b.into_inner()?;
        enc.finish()?;
        Ok((items, scrubbed, text_files, text_hits))
    })();
    std::fs::remove_dir_all(&staging_root).ok();
    let (items, scrubbed, text_files, text_hits) = result?;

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
    if text_hits > 0 {
        lines.push(format!(
            "   文本兜底脱敏：{text_files} 个文件共 {text_hits} 处（soul.md/skills 等里的 key/token 已清成 ***）"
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
    let _lock = ProfileLock::acquire(base, &n)?;
    let dest = base.join("profiles").join(&n);
    if dest.exists() {
        if is_tombstoned(&dest) {
            std::fs::remove_dir_all(&dest)
                .with_context(|| format!("清理上次未删净的目录失败：{}", dest.display()))?;
        } else {
            bail!("profile「{n}」已存在：{}", dest.display());
        }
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
    if let Some(lb) = local_bin {
        match write_profile_wrapper(base, lb, &n, &n) {
            Ok(p) => lines.push(format!("   已生成命令别名：{}（`{n} ...` = `lyzbot --profile {n} ...`）", p.display())),
            Err(e) => lines.push(format!("   ⚠️ 命令别名未生成：{e}")),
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

/// dashboard/API 用的别名目录：`LYZBOT_PROFILE_LOCAL_BIN` 可覆盖（测试/隔离用），否则同 local_bin_dir
pub fn local_bin_dir_for_api() -> PathBuf {
    match std::env::var_os("LYZBOT_PROFILE_LOCAL_BIN") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => local_bin_dir(),
    }
}

/// wrapper 文件名：Windows 用 `<alias>.bat`（学 Hermes），其余 `<alias>`
fn wrapper_file_name(alias: &str) -> String {
    if cfg!(windows) {
        format!("{alias}.bat")
    } else {
        alias.to_string()
    }
}

/// 写 `~/.local/bin/<alias>` 包装脚本：`exec <exe> --profile <profile> "$@"`（alias == profile 即默认别名）
/// Windows 写 `<alias>.bat`：`@echo off` + `"<exe>" --profile <profile> %*`
pub fn write_wrapper(local_bin: &Path, alias: &str, profile: &str, exe: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(local_bin)?;
    let p = local_bin.join(wrapper_file_name(alias));
    let body = if cfg!(windows) {
        format!(
            "@echo off\r\nrem lyzbot profile wrapper (managed by `lyzbot profile`): `{alias} <args>` = `lyzbot --profile {profile} <args>`\r\n\"{}\" --profile {profile} %*\r\n",
            exe.display()
        )
    } else {
        format!(
            "#!/bin/sh\n# lyzbot profile wrapper (managed by `lyzbot profile`): `{alias} <args>` = `lyzbot --profile {profile} <args>`\nexec \"{}\" --profile {profile} \"$@\"\n",
            exe.display()
        )
    };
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

/// 是否是本工具生成的任意 wrapper（不管指向哪个 profile）
fn is_any_our_wrapper(p: &Path) -> bool {
    match std::fs::read_to_string(p) {
        Ok(s) => s.contains("managed by `lyzbot profile`") && s.contains("--profile "),
        Err(_) => false,
    }
}

/// 从 wrapper 内容解析它指向的 profile 名
fn wrapper_target(p: &Path) -> Option<String> {
    let s = std::fs::read_to_string(p).ok()?;
    if !s.contains("managed by `lyzbot profile`") {
        return None;
    }
    let idx = s.find("--profile ")?;
    let rest = &s[idx + "--profile ".len()..];
    let tok = rest.split(|c: char| c.is_whitespace() || c == '"').next()?;
    if tok.is_empty() {
        None
    } else {
        Some(tok.to_string())
    }
}

/// 扫 alias 冲突：保留名/子命令/PATH 上有别的同名命令（我们自己的 wrapper 不算）
fn alias_collision(local_bin: &Path, alias: &str) -> Option<String> {
    if RESERVED.contains(&alias) {
        return Some(format!("「{alias}」与 lyzbot 子命令/保留名冲突"));
    }
    let target = local_bin.join(wrapper_file_name(alias));
    if target.exists() && !is_any_our_wrapper(&target) {
        return Some(format!("{} 已存在且不是 lyzbot 生成的别名（拒绝覆盖）", target.display()));
    }
    // PATH 上其它目录若有同名可执行 → 冲突（Hermes 的 which 检查）
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir == local_bin {
                continue;
            }
            let cand = dir.join(alias);
            if cand.is_file() {
                return Some(format!("PATH 上已有同名命令：{}", cand.display()));
            }
        }
    }
    None
}

/// 写给 profile 的别名 wrapper（带冲突检查）；alias 与 profile 可不同（自定义别名）
fn write_profile_wrapper(base: &Path, local_bin: &Path, alias: &str, profile: &str) -> Result<PathBuf> {
    if let Some(c) = alias_collision(local_bin, alias) {
        bail!("无法创建别名「{alias}」：{c}");
    }
    let _ = base;
    write_wrapper(local_bin, alias, profile, &wrapper_exe())
}

/// 扫出指向某 profile 的全部别名（别名文件名列表，含默认别名本身）
fn aliases_for(local_bin: &Path, profile: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(local_bin) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if wrapper_target(&p).as_deref() == Some(profile) {
                out.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    out.sort();
    out
}

/// `profile alias list`：列出本工具生成的全部别名 → profile
pub fn alias_list(local_bin: &Path) -> Vec<String> {
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(local_bin) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if let Some(t) = wrapper_target(&p) {
                rows.push((e.file_name().to_string_lossy().to_string(), t));
            }
        }
    }
    rows.sort();
    if rows.is_empty() {
        return vec![format!("（{} 里没有 lyzbot 别名）", local_bin.display())];
    }
    let mut lines = vec![format!("{:<16} {}", "ALIAS", "PROFILE")];
    for (a, p) in rows {
        lines.push(format!("{:<16} {}", a, p));
    }
    lines
}

/// `profile alias add <alias> <profile>`
pub fn alias_add(base: &Path, local_bin: &Path, alias: &str, profile: &str) -> Result<Vec<String>> {
    let a = normalize_name(alias);
    if a == "default" || crate::config::valid_profile_name(&a).is_none() {
        bail!("别名非法：「{}」", alias.trim());
    }
    let p = if normalize_name(profile) == "default" { "default".to_string() } else { check_existing_name(profile)? };
    let dir = dir_in(base, &p);
    if !is_profile_dir(&dir) {
        bail!("profile「{p}」不存在（{}）", dir.display());
    }
    let w = write_profile_wrapper(base, local_bin, &a, &p)?;
    Ok(vec![format!("✅ 别名：{} → profile {p}（`{a} ...` = `lyzbot --profile {p} ...`）", w.display())])
}

/// `profile alias remove <alias>`
pub fn alias_remove(local_bin: &Path, alias: &str) -> Result<Vec<String>> {
    let a = normalize_name(alias);
    let p = local_bin.join(wrapper_file_name(&a));
    if wrapper_target(&p).is_none() {
        bail!("{} 不是 lyzbot 生成的别名（拒绝删除）", p.display());
    }
    std::fs::remove_file(&p).with_context(|| format!("删除 {} 失败", p.display()))?;
    Ok(vec![format!("✅ 已删除别名 {}", p.display())])
}

/// 该 profile 是否有常驻服务在跑（引用它的 unit 用 systemctl is-active 判定；非 linux 恒 false）
fn service_running(name: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        for u in referencing_units(name) {
            let svc = match u.strip_suffix(".service") {
                Some(s) => s.to_string(),
                None => continue,
            };
            if let Ok(out) = std::process::Command::new("systemctl")
                .args(["--user", "is-active", &svc])
                .output()
            {
                if String::from_utf8_lossy(&out.stdout).trim() == "active" {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = name;
        false
    }
}

/// 数 skills 目录下的技能（lyzbot 布局：skills/<分类>/<名>.md；兼容旧式 skills/<名>/SKILL.md）
fn skill_count(dir: &Path) -> usize {
    fn walk(d: &Path) -> usize {
        let mut n = 0;
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                match e.file_type() {
                    Ok(t) if t.is_dir() => n += walk(&p),
                    Ok(t) if t.is_file() && p.extension().map(|x| x == "md").unwrap_or(false) => n += 1,
                    _ => {}
                }
            }
        }
        n
    }
    walk(&dir.join("skills"))
}

/// 当前可执行文件位置（wrapper 里指向它）；优先 ~/.local/bin/lyzbot（若存在且就是标准安装）
fn wrapper_exe() -> PathBuf {
    let std_path = local_bin_dir().join("lyzbot");
    if std_path.is_file() {
        return std_path;
    }
    std::env::current_exe().unwrap_or_else(|_| std_path)
}

/// `profile create` 选项（学 Hermes：--clone/--clone-all/--clone-channels/--no-credentials/--no-alias/--description）
#[derive(Debug, Default, Clone)]
pub struct CreateOpts {
    /// 复制人设与知识：soul.md + skills/ + plugins/
    pub clone: bool,
    /// 全量复制（排除会话/登录态/浏览器缓存/备份等运行态；通道凭据仍剥离，除非 clone_channels）
    pub clone_all: bool,
    /// 克隆来源（隐含克隆；空 = 当前生效 profile）
    pub clone_from: String,
    /// 克隆时保留源 profile 的通道凭据段（默认剥离；两个进程抢同一 bot token 会互相踢）
    pub clone_channels: bool,
    /// 不继承任何凭据（api_key 等清空；不可与克隆同用）
    pub no_credentials: bool,
    /// 不生成命令别名 wrapper
    pub no_alias: bool,
    /// profile 描述（写 profile.toml，给编排器按角色路由）
    pub description: String,
}

/// --clone-all 不复制的东西：历史/运行态/登录态（学 Hermes _CLONE_ALL_HISTORY_EXCLUDE_ROOT）
const CLONE_ALL_SKIP: &[&str] = &[
    "lyzbot.db", // 会话/记忆/cron（lyzbot.db-wal/-shm 由前缀匹配）
    "weixin_session.json", "dashboard_token", "link_node_id", "machines.json",
    "browser_profile", "media", "snapshots", "checkpoints", "tool_outputs",
    "backups", "memory_backups", "context", "terminal_state.json",
    "audit.jsonl", "model_probe.json", "ctx_auto.json", "auto_dream.json",
    "skill_review.json", "shell_env.json", "PAUSED",
];

fn clone_all_skipped(name: &str) -> bool {
    CLONE_ALL_SKIP.iter().any(|p| name.starts_with(p)) || name.contains(".bak")
}

/// `profile create`：空白 / --clone（soul+skills+plugins）/ --clone-all（全量除历史）
/// 返回要给用户看的输出行。
pub fn create(base: &Path, name: &str, o: &CreateOpts, local_bin: Option<&Path>) -> Result<Vec<String>> {
    let name = check_new_name(name)?;
    let _lock = ProfileLock::acquire(base, &name)?;
    let dest = base.join("profiles").join(&name);
    if dest.exists() {
        if is_tombstoned(&dest) {
            // 上次删除未删净的躯壳（有墓碑）：安全替换（学 Hermes 清 ghost shell）
            std::fs::remove_dir_all(&dest)
                .with_context(|| format!("清理上次未删净的目录失败（有进程占用？）：{}", dest.display()))?;
        } else if !is_profile_dir(&dest) {
            bail!(
                "{} 已存在但没有 config.toml，不像一个 profile（拒绝覆盖）；先手动移走/删除该目录",
                dest.display()
            );
        } else {
            bail!("profile「{name}」已存在：{}", dest.display());
        }
    }
    let want_clone = o.clone || o.clone_all || !o.clone_from.trim().is_empty();
    if o.no_credentials && want_clone {
        bail!("--no-credentials 不能与 --clone/--clone-all/--clone-from 同用（克隆复制的是源凭据）");
    }
    if o.clone_channels && !want_clone {
        bail!("--clone-channels 只能配合 --clone/--clone-all/--clone-from");
    }
    // 源目录：--clone-from 指定 > 当前生效 profile
    let src_name = if o.clone_from.trim().is_empty() {
        let cur = crate::config::profile();
        if cur.is_empty() { "default".to_string() } else { cur }
    } else {
        let cf = o.clone_from.trim();
        if normalize_name(cf) == "default" { "default".to_string() } else { check_existing_name(cf)? }
    };
    let src_dir = dir_in(base, &src_name);
    if !src_dir.is_dir() || !src_dir.join("config.toml").is_file() {
        bail!(
            "源 profile「{src_name}」没有 config.toml（{}）；先 `lyzbot init` 或换 --clone-from",
            src_dir.display()
        );
    }
    let src_cfg = std::fs::read_to_string(src_dir.join("config.toml"))?;
    let (mut cfg_txt, removed) = if o.clone_channels {
        (src_cfg.clone(), Vec::new())
    } else {
        strip_channel_creds(&src_cfg)?
    };
    let mut scrubbed: Vec<String> = Vec::new();
    if o.no_credentials {
        let (c, keys) = scrub_secrets(&cfg_txt)?;
        cfg_txt = c;
        scrubbed = keys;
    }
    // 校验处理后的配置仍可解析（model 段必须完整）
    toml::from_str::<crate::config::Config>(&cfg_txt)
        .context("处理后的 config.toml 解析失败（源配置不完整？）")?;

    // staging → rename 原子发布（running 进程/列表不会看到半成品）
    let staging = base
        .join("profiles")
        .join(format!(".staging-{name}-{}", std::process::id()));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).ok();
    }
    std::fs::create_dir_all(&staging)?;
    let result = (|| -> Result<Vec<String>> {
        std::fs::write(staging.join("config.toml"), &cfg_txt)?;
        let mut copied: Vec<String> = Vec::new();
        if o.clone_all {
            for e in std::fs::read_dir(&src_dir).with_context(|| format!("读目录 {}", src_dir.display()))? {
                let e = e?;
                let fname = e.file_name().to_string_lossy().to_string();
                if fname == "config.toml" || fname == "profiles" || clone_all_skipped(&fname) {
                    continue;
                }
                let sp = e.path();
                let dp = staging.join(&fname);
                match e.file_type() {
                    Ok(t) if t.is_dir() => {
                        copy_tree(&sp, &dp)?;
                        copied.push(format!("{fname}/"));
                    }
                    Ok(t) if t.is_file() => {
                        std::fs::copy(&sp, &dp)?;
                        copied.push(fname);
                    }
                    _ => {}
                }
            }
        } else if want_clone {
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
        if !o.description.trim().is_empty() {
            let mut m = read_meta(&staging);
            m.description = o.description.trim().to_string();
            write_meta(&staging, &m)?;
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
        if o.clone_all { "全量克隆" } else if want_clone { "克隆" } else { "空白" }
    ));
    if removed.is_empty() && o.clone_channels {
        lines.push(format!(
            "   config.toml：⚠️ 保留了源通道凭据段{}（--clone-channels；同一 bot 两个 profile 会互相踢）",
            if referencing_units(&src_name).is_empty() { "" } else { "——注意源 profile 仍有常驻服务在引用" }
        ));
    } else if o.clone_channels {
        lines.push("   config.toml：原样复制".to_string());
    } else if removed.is_empty() {
        lines.push("   config.toml：源里没有通道段，直接继承模型与 API key".to_string());
    } else {
        lines.push(format!(
            "   config.toml：继承模型与 API key；已剥离通道凭据段 [{}]（一个 bot 只能属于一个 profile）",
            removed.join("]、[")
        ));
    }
    if !scrubbed.is_empty() {
        lines.push(format!(
            "   config.toml：已清空凭据 {}（--no-credentials）",
            scrubbed.join("、")
        ));
    }
    if !copied.is_empty() {
        let preview = if copied.len() > 10 {
            format!("{} 等 {} 项", copied[..8].join("、"), copied.len())
        } else {
            copied.join("、")
        };
        lines.push(format!("   已复制：{preview}"));
    } else if want_clone {
        lines.push("   源里没有 soul.md / skills / plugins，未复制".to_string());
    }
    lines.push("   未复制：lyzbot.db（会话/记忆/cron）、登录态等运行时状态 —— 新 profile 从零开始".to_string());

    if let Some(lb) = local_bin {
        if o.no_alias {
            lines.push("   未生成命令别名（--no-alias）".to_string());
        } else {
            match write_profile_wrapper(base, lb, &name, &name) {
                Ok(p) => lines.push(format!("   已生成命令别名：{}（`{name} ...` = `lyzbot --profile {name} ...`）", p.display())),
                Err(e) => lines.push(format!("   ⚠️ 命令别名未生成：{e}")),
            }
        }
    }
    let _ = &local_bin; // 非 unix / None 时已忽略
    lines.push(format!(
        "   下一步：{name} --profile {name} init 或编辑配置 {} 配通道，再 `lyzbot service install --channel <qq|wecom|weixin> --profile {name}`",
        dest.join("config.toml").display()
    ));
    Ok(lines)
}

/// 给 dashboard 的多 profile 清单（对齐 CLI `profile list` 的信息面）：
/// `{profiles:[{name, display_name, description, model, channels, messages, sessions, paused,
///             db_size_mb, skills, running, alias}], current, unfinished:[..], warnings:[..]}`
/// all=false 时只列当前 profile，且不给跨 profile 的 unfinished / warnings（保密边界）
pub fn dashboard_profiles(base: &Path, all: bool, current: &str) -> serde_json::Value {
    use serde_json::json;
    let cur = if current.is_empty() { "default" } else { current };
    let mut names = list_names(base);
    if !all {
        names.retain(|n| n == cur);
    }
    let rmap = running_roles_map(base);
    // dashboard 只展示「配了通道」的 profile（没配 qq/wecom/weixin 的档不出现在选择器/管理表/跨节点列表）：
    // config 里有 [qq]/[wecom]/[weixin] 段，或 weixin 登录态文件在，或该 profile 有通道角色在跑
    names.retain(|n| {
        let dir = dir_in(base, n);
        let has_sec = read_light(&dir).map(|l| !l.channels.is_empty()).unwrap_or(false);
        let has_weixin_session = dir.join("weixin_session.json").is_file();
        let has_role = rmap.get(n).map(|v| !v.is_empty()).unwrap_or(false);
        has_sec || has_weixin_session || has_role
    });
    let lb = local_bin_dir_for_api();
    let mut items: Vec<serde_json::Value> = Vec::new();
    for n in &names {
        let dir = dir_in(base, n);
        let meta = read_meta(&dir);
        let mut it = json!({
            "name": n,
            "base_dir": n == "default", // 隐式 profile：基目录 <base> 本身（无 profiles/<name> 子目录）
            "display_name": meta.display_name,
            "description": meta.description,
            "paused": dir.join("PAUSED").exists(),
            "skills": skill_count(&dir),
            "running": service_running(n)
                || rmap.get(n).map(|v| !v.is_empty()).unwrap_or(false),
            "alias": n != "default" && is_our_wrapper(&lb.join(wrapper_file_name(n)), n),
        });
        if let Some(l) = read_light(&dir) {
            if let Some(m) = l.model {
                it["model"] = json!(m);
            }
            it["channels"] = json!(l.channels);
        }
        let db = dir.join("lyzbot.db");
        if db.is_file() {
            if let Ok(c) = rusqlite::Connection::open_with_flags(
                &db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let one = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
                it["messages"] = json!(one("SELECT COUNT(*) FROM messages"));
                it["sessions"] = json!(one("SELECT COUNT(DISTINCT session) FROM messages"));
                it["db_size_mb"] =
                    json!((std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0) as f64) / 1048576.0);
            }
        }
        items.push(it);
    }
    let mut unfinished: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    if all {
        if let Ok(rd) = std::fs::read_dir(base.join("profiles")) {
            for e in rd.flatten() {
                if e.path().is_dir() && is_tombstoned(&e.path()) {
                    unfinished.push(e.file_name().to_string_lossy().to_string());
                }
            }
        }
        unfinished.sort();
        warnings = token_conflicts(base);
    }
    let sticky = crate::config::sticky_profile(base).unwrap_or_else(|| "default".to_string());
    // 命令别名（~/.local/bin 里的 wrapper → profile）；all=false 时不暴露别的 profile 的别名
    let mut alias_items: Vec<serde_json::Value> = Vec::new();
    if all {
        if let Ok(rd) = std::fs::read_dir(&lb) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_file() {
                    if let Some(t) = wrapper_target(&p) {
                        alias_items.push(json!({"alias": e.file_name().to_string_lossy().to_string(), "profile": t}));
                    }
                }
            }
        }
        alias_items.sort_by(|a, b| a["alias"].as_str().cmp(&b["alias"].as_str()));
    }
    json!({
        "profiles": items,
        "current": cur,
        "sticky": sticky,
        "unfinished": unfinished,
        "warnings": warnings,
        "aliases": alias_items,
    })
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
    let rmap = running_roles_map(base);
    let mut lines = Vec::new();
    lines.push(format!(
        "{:<14} {:<4} {:<4} {:<4} {:<5} {:<20} {:<14} {}",
        "NAME", "当前", "粘性", "运行", "技能", "MODEL", "通道", "目录"
    ));
    for n in &names {
        let dir = dir_in(base, n);
        let l = read_light(&dir);
        let meta = read_meta(&dir);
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
            "{:<14} {:<4} {:<4} {:<4} {:<5} {:<20} {:<14} {}  {}",
            label(n, &meta),
            if n == &cur { "→" } else { "" },
            if sticky.as_deref() == Some(n.as_str()) { "✓" } else { "" },
            if service_running(n) || rmap.get(n).map(|v| !v.is_empty()).unwrap_or(false) { "▶" } else { "-" },
            skill_count(&dir),
            model,
            chans,
            dir.display(),
            db_s
        ));
    }
    lines.push(
        "注：default = 基目录（隐式 profile，无 profiles/<名> 子目录）；其余 profile 在 <base>/profiles/<名>/"
            .to_string(),
    );
    if let Some(raw) = sticky_raw {
        if crate::config::sticky_profile(base).is_none() && raw != "default" && !raw.is_empty() {
            lines.push(format!(
                "⚠️ 粘性默认文件 active_profile 指向「{raw}」，但该 profile 已不存在或无配置 → 已忽略（回到 default）"
            ));
        }
    }
    // 删除未完成的躯壳（有墓碑）：只提示恢复，不当作 profile 列出
    if let Ok(rd) = std::fs::read_dir(base.join("profiles")) {
        let mut tombs: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_dir() && is_tombstoned(&e.path()))
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        tombs.sort();
        for t in tombs {
            lines.push(format!(
                "⚠️ 「{t}」上次删除未完成（有 .deleted 墓碑）——重跑 `lyzbot profile delete {t} --yes` 继续清理，或 `profile create {t}` 覆盖重建"
            ));
        }
    }
    lines.extend(token_conflicts(base));
    lines
}

/// `profile show <name>`
pub fn show_lines(base: &Path, name: &str) -> Result<Vec<String>> {
    let n = if normalize_name(name) == "default" { "default".to_string() } else { check_existing_name(name)? };
    let dir = dir_in(base, &n);
    let mut lines = vec![format!("profile: {n}"), format!("目录: {}", dir.display())];
    if !is_profile_dir(&dir) {
        if is_tombstoned(&dir) {
            lines.push(format!(
                "❌ 上次删除未完成（有 .deleted 墓碑，缺 config.toml）——重跑 `lyzbot profile delete {n} --yes` 继续清理"
            ));
        } else {
            lines.push("❌ 没有 config.toml（不是一个有效 profile）".to_string());
        }
        return Ok(lines);
    }
    let meta = read_meta(&dir);
    if !meta.display_name.is_empty() {
        lines.push(format!("显示名: {}", meta.display_name));
    }
    if !meta.description.is_empty() {
        lines.push(format!("描述: {}", meta.description));
    }
    if !meta.previous_names.is_empty() {
        lines.push(format!("曾用名: {}", meta.previous_names.join("、")));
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
    lines.push(format!("技能: {} 个", skill_count(&dir)));
    lines.push(format!("运行: {}", if service_running(&n) { "▶ 有常驻服务在跑" } else { "无" }));
    let wrapper = local_bin_dir().join(wrapper_file_name(&n));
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
    if normalize_name(t) == "default" {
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
    if normalize_name(old) == "default" {
        // 学 Hermes：default 的 home 就是安装根，不能改 id——rename 变成设置展示名 display_name
        let dn = new.trim();
        if dn.is_empty() {
            bail!("展示名不能为空");
        }
        if dn.chars().count() > 64 {
            bail!("展示名过长（{} 字符，上限 64）", dn.chars().count());
        }
        let d = base.to_path_buf();
        let mut m = read_meta(&d);
        m.display_name = dn.to_string();
        write_meta(&d, &m)?;
        return Ok(vec![format!("✅ 展示名已设置：{dn}（canonical id 仍是 default）")]);
    }
    let old = check_existing_name(old)?;
    let new = check_new_name(new)?;
    if old == new {
        bail!("新旧名字相同");
    }
    let _lock = ProfileLock::acquire(base, &old)?;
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
    // 常驻服务联动：引用旧名的 unit/plist 就地改指向新名并 try-restart（学 Hermes rename 的 service 迁移）
    let svc_lines = retarget_service_units(&old, &new)?;
    for l in &svc_lines {
        lines.push(l.clone());
    }
    if let Some(lb) = local_bin {
        let oldw = lb.join(wrapper_file_name(&old));
        if is_our_wrapper(&oldw, &old) {
            std::fs::remove_file(&oldw).ok();
            match write_profile_wrapper(base, lb, &new, &new) {
                Ok(p) => lines.push(format!("别名：{} → {}", oldw.display(), p.display())),
                Err(e) => lines.push(format!("⚠️ 新别名未生成：{e}")),
            }
        }
        // 指向旧名的其它别名（自定义别名）留提示，不擅动
        for a in aliases_for(lb, &old) {
            if a != old {
                lines.push(format!("⚠️ 自定义别名「{a}」仍指向旧名，改指向请：lyzbot profile alias add {a} {new}"));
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
    // 记录改名历史（previous_names，学 Hermes profile.yaml）
    {
        let mut m = read_meta(&new_dir);
        if !m.previous_names.contains(&old) {
            m.previous_names.push(old.clone());
        }
        write_meta(&new_dir, &m)?;
    }
    lines.push("提示：dashboard/nodes 等其它引用旧名之处需手动检查".to_string());
    Ok(lines)
}

/// `profile delete <name> [--yes]`：删数据目录 + wrapper；被常驻服务引用时拒绝
pub fn delete(base: &Path, name: &str, yes: bool, local_bin: Option<&Path>) -> Result<Vec<String>> {
    if normalize_name(name) == "default" {
        bail!("default 是基础目录本身，不能删除（要清空整个 lyzbot 用卸载流程）");
    }
    let n = check_existing_name(name)?;
    let _lock = ProfileLock::acquire(base, &n)?;
    let dir = dir_in(base, &n);
    let was_tomb = dir.is_dir() && is_tombstoned(&dir);
    if !is_profile_dir(&dir) && !was_tomb {
        bail!("profile「{n}」不存在（{}）", dir.display());
    }
    let units = referencing_units(&n);
    let size_mb = dir_size(&dir) as f64 / 1048576.0;
    if !yes {
        let svc_note = if units.is_empty() {
            String::new()
        } else {
            format!("；将停用并删除常驻服务：{}", units.join("、"))
        };
        let retry = if was_tomb { "（上次删除未完成，重跑本命令继续清理）" } else { "" };
        let summary = format!(
            "{retry}将删除 {}（{:.1} MB，含会话数据库/记忆/cron/技能）和命令别名 ~/.local/bin/{n}{svc_note}",
            dir.display(),
            size_mb
        );
        // 交互式确认（学 Hermes：非 --yes 时要求输入 profile 名；非终端直接报错提示 --yes）
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            use std::io::Write;
            println!("{summary}");
            print!("输入 profile 名「{n}」确认删除: ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok();
            if line.trim() != n {
                return Ok(vec!["已取消（输入不匹配）".to_string()]);
            }
        } else {
            bail!("{summary}。确认请加 --yes");
        }
    }
    // 常驻服务联动：先停并删掉引用它的 unit/plist（学 Hermes delete_profile 的 service cleanup）
    let svc_lines = remove_service_units(&n);
    // 先写删除墓碑再 rmtree：残留进程 mkdir 出来的空壳不会被当成活 profile 复活
    let _ = std::fs::write(dir.join(TOMBSTONE_FILE), format!("deleted_at={}\n", utc_stamp()));
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        bail!(
            "删除未完成：{}（{}）\n   墓碑已写入（.deleted）——排除占用后重跑 `lyzbot profile delete {n} --yes` 清理",
            dir.display(),
            e
        );
    }
    let mut lines = vec![format!("✅ 已删除 {}（{:.1} MB）", dir.display(), size_mb)];
    lines.extend(svc_lines);
    if let Some(lb) = local_bin {
        let w = lb.join(wrapper_file_name(&n));
        if is_our_wrapper(&w, &n) {
            std::fs::remove_file(&w).ok();
            lines.push(format!("已删除命令别名 {}", w.display()));
        }
        for a in aliases_for(lb, &n) {
            if a != n {
                lines.push(format!("⚠️ 自定义别名「{a}」仍指向已删的 profile，清理：lyzbot profile alias remove {a}"));
            }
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

/// 服务定义目录（systemd user unit / launchd plist）；LYZBOT_PROFILE_SERVICE_DIRS（冒号分隔）可覆盖（测试用）
fn service_unit_dirs() -> Vec<PathBuf> {
    if let Some(v) = std::env::var_os("LYZBOT_PROFILE_SERVICE_DIRS") {
        return std::env::split_paths(&v).collect();
    }
    let home = crate::config::home();
    #[cfg(target_os = "macos")]
    {
        vec![
            home.join(".config/systemd/user"),
            home.join("Library/LaunchAgents"),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![home.join(".config/systemd/user")]
    }
}

/// 扫描 systemd user unit / launchd plist 里引用了该 profile 的文件名
fn referencing_units(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let pat_env = format!("LYZBOT_PROFILE={name}");
    let pat_arg = format!("--profile {name}");
    for d in service_unit_dirs() {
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

/// 在 unit/plist 文本里把 `--profile <old>` 改成 `--profile <new>`（两种格式）。返回 (新文本, 改动次数)
fn retarget_unit_text(text: &str, old: &str, new: &str) -> (String, usize) {
    // systemd unit / 单行：`--profile old `
    let pat = format!("--profile {old}");
    let mut out = text.to_string();
    let mut n = 0;
    // 确保后面不是名字的延续字符（old 是完整 token）
    let mut search_from = 0;
    while let Some(i) = out[search_from..].find(&pat) {
        let start = search_from + i;
        let end = start + pat.len();
        let boundary_ok = out[end..]
            .chars()
            .next()
            .map(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(true);
        if boundary_ok {
            out.replace_range(start..end, &format!("--profile {new}"));
            n += 1;
            search_from = start + format!("--profile {new}").len();
        } else {
            search_from = end;
        }
    }
    // launchd plist：<string>--profile</string> 之后的第一个 <string>old</string>
    let tag_old = format!("<string>{old}</string>");
    let mut from = 0;
    while let Some(i) = out[from..].find("<string>--profile</string>") {
        let after = from + i + "<string>--profile</string>".len();
        // 找下一个 <string>...</string>
        if let Some(j) = out[after..].find("<string>") {
            let vstart = after + j;
            if let Some(k) = out[vstart..].find("</string>") {
                let vend = vstart + k + "</string>".len();
                if out[vstart..vend] == tag_old {
                    out.replace_range(vstart..vend, &format!("<string>{new}</string>"));
                    n += 1;
                }
            }
            from = vstart;
        } else {
            break;
        }
    }
    (out, n)
}

fn run_quiet(cmd: &str, args: &[&str]) -> Option<std::process::Output> {
    std::process::Command::new(cmd).args(args).output().ok()
}

/// rename 时把引用旧名 profile 的常驻服务改指向新名：改 unit/plist 文本并 reload/restart
fn retarget_service_units(old: &str, new: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let dirs = service_unit_dirs();
    for dir in &dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let fname = e.file_name().to_string_lossy().to_string();
            let is_unit = fname.ends_with(".service");
            let is_plist = fname.ends_with(".plist");
            if !is_unit && !is_plist {
                continue;
            }
            let Ok(txt) = std::fs::read_to_string(&path) else { continue };
            let (pat_env, pat_arg) = (format!("LYZBOT_PROFILE={old}"), format!("--profile {old}"));
            if !txt.contains(&pat_env) && !txt.contains(&pat_arg) {
                continue;
            }
            let (mut new_txt, n) = retarget_unit_text(&txt, old, new);
            if new_txt.contains(&pat_env) {
                new_txt = new_txt.replace(&pat_env, &format!("LYZBOT_PROFILE={new}"));
            }
            if n == 0 && new_txt == txt {
                continue;
            }
            std::fs::write(&path, &new_txt).with_context(|| format!("改写 {}", path.display()))?;
            if is_unit {
                let unit = fname.clone();
                let _ = run_quiet("systemctl", &["--user", "daemon-reload"]);
                let _ = run_quiet("systemctl", &["--user", "try-restart", &unit]);
                lines.push(format!("   常驻服务已改指向新名：{fname}（try-restart）"));
            } else {
                let svc = fname.trim_end_matches(".plist").to_string();
                let _ = run_quiet("launchctl", &["bootout", &format!("gui/{}", plist_uid_str()), &path.to_string_lossy()]);
                let _ = run_quiet("systemctl", &["--user", "daemon-reload"]);
                lines.push(format!("   常驻服务已改指向新名：{svc}.plist（需 launchctl bootstrap 生效）"));
            }
        }
    }
    Ok(lines)
}

fn plist_uid_str() -> String {
    run_quiet("id", &["-u"])
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// delete 时停掉并移除引用该 profile 的常驻服务（disable --now + 删 unit/plist + daemon-reload）
fn remove_service_units(name: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for fname in referencing_units(name) {
        let d = service_unit_dirs();
        let path = d.iter().map(|x| x.join(&fname)).find(|p| p.is_file());
        let Some(path) = path else { continue };
        if fname.ends_with(".service") {
            let _ = run_quiet("systemctl", &["--user", "disable", "--now", &fname]);
            if std::fs::remove_file(&path).is_ok() {
                let _ = run_quiet("systemctl", &["--user", "daemon-reload"]);
                lines.push(format!("   已停用并删除服务 unit：{}", path.display()));
            }
        } else if fname.ends_with(".plist") {
            let _ = run_quiet("launchctl", &["bootout", &format!("gui/{}/{}", plist_uid_str(), fname.trim_end_matches(".plist"))]);
            if std::fs::remove_file(&path).is_ok() {
                lines.push(format!("   已卸载并删除 LaunchAgent：{}", path.display()));
            }
        }
    }
    lines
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
        assert!(check_new_name("profile").is_err()); // 保留子命令
        assert!(check_new_name("wecom").is_err());
        assert!(check_new_name("").is_err());
        // 历史 profile 可能就叫 wecom/weixin：操作已有 profile 不能被保留表拦
        assert_eq!(check_existing_name("wecom").unwrap(), "wecom");
        assert!(check_existing_name("default").is_err());
        // 名称规范化（学 Hermes）：大小写/空格/符号先规范再校验
        assert_eq!(normalize_name("My Work"), "my-work");
        assert_eq!(normalize_name("  Agent_1  "), "agent_1");
        assert_eq!(normalize_name("Default"), "default");
        assert_eq!(normalize_name("a!!!b"), "a-b");
        assert_eq!(normalize_name("--x--"), "x");
        assert_eq!(normalize_name("../etc"), "etc"); // 路径符号被折掉，无穿越
        assert_eq!(check_new_name("My Work").unwrap(), "my-work");
        assert!(check_new_name("!!!").is_err()); // 规范后为空
        // --clone-channels / --no-credentials 参数规则
        let base = tmpdir("opts");
        seed_default(&base);
        let e = create(&base, "c1", &CreateOpts { clone_channels: true, ..Default::default() }, None).unwrap_err();
        assert!(e.to_string().contains("--clone-channels"), "{e}");
        let e = create(&base, "c2", &CreateOpts { no_credentials: true, clone: true, ..Default::default() }, None).unwrap_err();
        assert!(e.to_string().contains("--no-credentials"), "{e}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_clone_all_and_clone_channels_and_no_credentials() {
        let base = tmpdir("cloneall");
        seed_default(&base);
        // 运行态/登录态/历史文件，clone-all 不得带走
        std::fs::write(base.join("lyzbot.db"), b"db").unwrap();
        std::fs::write(base.join("lyzbot.db-wal"), b"wal").unwrap();
        std::fs::write(base.join("weixin_session.json"), b"{}").unwrap();
        std::fs::write(base.join("dashboard_token"), b"t").unwrap();
        std::fs::write(base.join("config.toml.bak_x"), b"old").unwrap();
        std::fs::create_dir_all(base.join("browser_profile")).unwrap();
        std::fs::write(base.join("browser_profile/Cookies"), b"c").unwrap();
        std::fs::create_dir_all(base.join("hooks")).unwrap();
        std::fs::write(base.join("hooks/pre.sh"), b"echo").unwrap();
        std::fs::create_dir_all(base.join("lessons")).unwrap();
        std::fs::write(base.join("lessons/l1.md"), b"L").unwrap();

        // 全量克隆：带回 hooks/lessons/skills/soul，剥掉通道与运行态
        let _ = create(&base, "all1", &CreateOpts { clone_all: true, ..Default::default() }, None).unwrap();
        let d = base.join("profiles/all1");
        assert!(d.join("hooks/pre.sh").is_file());
        assert!(d.join("lessons/l1.md").is_file());
        assert!(d.join("skills/my-skill/SKILL.md").is_file());
        assert!(d.join("soul.md").is_file());
        assert!(!d.join("lyzbot.db").exists() && !d.join("lyzbot.db-wal").exists());
        assert!(!d.join("weixin_session.json").exists() && !d.join("dashboard_token").exists());
        assert!(!d.join("browser_profile").exists() && !d.join("config.toml.bak_x").exists());
        let c = std::fs::read_to_string(d.join("config.toml")).unwrap();
        assert!(!c.contains("sec-qq-1") && !c.contains("owners"), "{c}");
        let v: toml::Value = toml::from_str(&c).unwrap();
        assert!(!v["model"]["api_key"].as_str().unwrap().is_empty(), "api_key 保留: {c}");

        // --clone-channels：保留通道段
        let _ = create(
            &base,
            "ch1",
            &CreateOpts { clone: true, clone_channels: true, ..Default::default() },
            None,
        )
        .unwrap();
        let c = std::fs::read_to_string(base.join("profiles/ch1/config.toml")).unwrap();
        assert!(c.contains("sec-qq-1") && c.contains("sec-wc-1"), "{c}");

        // --no-credentials：api_key 清空，通道仍剥离
        let _ = create(&base, "nocred", &CreateOpts { no_credentials: true, ..Default::default() }, None).unwrap();
        let c = std::fs::read_to_string(base.join("profiles/nocred/config.toml")).unwrap();
        assert!(!c.contains("sec-qq-1"), "{c}");
        let v: toml::Value = toml::from_str(&c).unwrap();
        assert!(v["model"]["api_key"].as_str().unwrap().is_empty(), "api_key 应清空: {c}");
        toml::from_str::<crate::config::Config>(&c).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn meta_describe_display_and_previous_names() {
        let base = tmpdir("meta");
        seed_default(&base);
        // --description
        let _ = create(
            &base,
            "alpha",
            &CreateOpts { description: "负责 theytree 上传".to_string(), ..Default::default() },
            None,
        )
        .unwrap();
        let lines = describe(&base, "alpha", &[]).unwrap();
        assert!(lines.join("\n").contains("负责 theytree 上传"), "{lines:?}");
        // 改描述
        let _ = describe(&base, "alpha", &["新的".to_string(), "描述".to_string()]).unwrap();
        assert_eq!(read_meta(&dir_in(&base, "alpha")).description, "新的 描述");
        // list 里显示名标签
        let _ = rename(&base, "default", "主机器人", None).unwrap();
        assert_eq!(read_meta(&base).display_name, "主机器人");
        let ll = list_lines(&base).join("\n");
        assert!(ll.contains("主机器人 (default)"), "{ll}");
        // rename 记录 previous_names
        let _ = rename(&base, "alpha", "beta", None).unwrap();
        assert_eq!(read_meta(&dir_in(&base, "beta")).previous_names, vec!["alpha".to_string()]);
        let sl = show_lines(&base, "beta").unwrap().join("\n");
        assert!(sl.contains("曾用名: alpha"), "{sl}");
        // 展示名上限 64
        assert!(rename(&base, "default", &"x".repeat(65), None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn alias_add_list_remove_and_collisions() {
        let base = tmpdir("alias");
        seed_default(&base);
        let lb = base.join("localbin");
        let _ = create(&base, "solo", &CreateOpts { no_alias: true, ..Default::default() }, Some(&lb)).unwrap();
        assert!(!lb.join("solo").exists(), "--no-alias 不应写 wrapper");
        let _ = alias_add(&base, &lb, "s", "solo").unwrap();
        assert!(lb.join("s").is_file());
        assert_eq!(wrapper_target(&lb.join("s")).as_deref(), Some("solo"));
        let l = alias_list(&lb).join("\n");
        assert!(l.contains("s") && l.contains("solo"), "{l}");
        // 保留名/子命令冲突
        assert!(alias_add(&base, &lb, "cron", "solo").is_err());
        // 非本工具文件不覆盖
        std::fs::write(lb.join("user-tool"), "#!/bin/sh\necho hi\n").unwrap();
        assert!(alias_add(&base, &lb, "user-tool", "solo").is_err());
        // 不存在的 profile
        assert!(alias_add(&base, &lb, "s2", "ghost").is_err());
        // remove 只删自己生成的
        assert!(alias_remove(&lb, "user-tool").is_err());
        let _ = alias_remove(&lb, "s").unwrap();
        assert!(!lb.join("s").exists());
        // delete 提示残留自定义别名
        let _ = alias_add(&base, &lb, "s3", "solo").unwrap();
        let lines = delete(&base, "solo", true, Some(&lb)).unwrap();
        assert!(lines.join("\n").contains("s3"), "{lines:?}");
        std::fs::remove_dir_all(&base).ok();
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
        let _ = create(&base, "blank1", &CreateOpts::default(), None).unwrap();
        let c = std::fs::read_to_string(base.join("profiles/blank1/config.toml")).unwrap();
        assert!(c.contains("sk-test-key-123"));
        assert!(!c.contains("sec-qq-1"));
        assert!(!base.join("profiles/blank1/soul.md").exists());
        assert!(!base.join("profiles/blank1/skills").exists());
        // 克隆
        let _ = create(&base, "clone1", &CreateOpts { clone: true, ..Default::default() }, None).unwrap();
        let dir = base.join("profiles/clone1");
        assert!(dir.join("config.toml").is_file());
        assert!(dir.join("soul.md").is_file());
        assert!(dir.join("skills/my-skill/SKILL.md").is_file());
        assert!(!dir.join("lyzbot.db").exists());
        // 已存在拒绝
        assert!(create(&base, "clone1", &CreateOpts::default(), None).is_err());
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
        // 新语义：只有「该通道角色正在跑」的 profile 才算凭据使用者
        let none = |_: &str| Vec::<String>::new();
        assert!(token_conflicts_impl(&base, &none).is_empty(), "无角色在跑 → 不误报");
        let only_default = |n: &str| {
            if n == "default" {
                vec!["qq".to_string()]
            } else {
                vec![]
            }
        };
        assert!(
            token_conflicts_impl(&base, &only_default).is_empty(),
            "只有一边在跑 → 不算冲突"
        );
        let both = |n: &str| {
            if n == "default" || n == "dup" {
                vec!["qq".to_string()]
            } else {
                vec![]
            }
        };
        let warns = token_conflicts_impl(&base, &both);
        assert!(!warns.is_empty(), "两个 profile 都有 qq 角色在跑 → 应报冲突");
        assert!(warns[0].contains("default") && warns[0].contains("dup"));
        assert!(!warns[0].contains("sec-qq-1"), "警告不得打印密钥值");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn dashboard_profiles_hides_profiles_without_channels() {
        let base = tmpdir("dashchan");
        seed_default(&base); // default 有 [qq]/[wecom]
        // 空白 profile（通道凭据被剥离，无任何通道段）→ dashboard 不展示
        let _ = create(&base, "blank1", &CreateOpts::default(), None).unwrap();
        // 配了通道的 profile → 展示
        std::fs::create_dir_all(base.join("profiles/withq")).unwrap();
        std::fs::write(
            base.join("profiles/withq/config.toml"),
            "[model]\napi_base='https://x/v1'\napi_key='k'\nmodel='m'\n[qq]\napp_id='a2'\nclient_secret='s2'\n",
        )
        .unwrap();
        let v = dashboard_profiles(&base, true, "");
        let names: Vec<&str> = v["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        // weixin 通道没有 [weixin] 段，登录态文件 weixin_session.json 在 → 也算配了通道
        std::fs::create_dir_all(base.join("profiles/wxs")).unwrap();
        std::fs::write(base.join("profiles/wxs/config.toml"), "[model]\nmodel='m'\n").unwrap();
        std::fs::write(base.join("profiles/wxs/weixin_session.json"), "{}").unwrap();
        let v = dashboard_profiles(&base, true, "");
        let names: Vec<&str> = v["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"default"), "{names:?}");
        assert!(names.contains(&"withq"), "{names:?}");
        assert!(names.contains(&"wxs"), "weixin 登录态文件在 → 展示: {names:?}");
        assert!(!names.contains(&"blank1"), "无通道的 profile 不应出现在 dashboard: {names:?}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rename_moves_dir_and_sticky() {
        let base = tmpdir("rename");
        seed_default(&base);
        let _ = create(&base, "old1", &CreateOpts::default(), None).unwrap();
        crate::config::set_sticky_profile(&base, "old1").unwrap();
        let _ = rename(&base, "old1", "new1", None).unwrap();
        assert!(!base.join("profiles/old1").exists());
        assert!(base.join("profiles/new1/config.toml").is_file());
        assert_eq!(crate::config::sticky_profile(&base).as_deref(), Some("new1"));
        // 目标已存在 → 拒绝
        let _ = create(&base, "other", &CreateOpts::default(), None).unwrap();
        assert!(rename(&base, "new1", "other", None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_script_and_rename_alias() {
        let base = tmpdir("wrap");
        seed_default(&base);
        let lb = base.join("localbin");
        let _ = create(&base, "bota", &CreateOpts::default(), Some(&lb)).unwrap();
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
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert!(v["model"]["api_key"].as_str().unwrap().is_empty(), "{out}");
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
    fn service_unit_text_retarget_both_formats() {
        // systemd unit
        let unit = "ExecStart=/home/x/.local/bin/lyzbot --profile old1 qq\nEnvironment=LYZBOT_PROFILE=old1\n";
        let (out, n) = retarget_unit_text(unit, "old1", "new1");
        assert_eq!(n, 1);
        assert!(out.contains("--profile new1 qq"), "{out}");
        // 前缀相同不算（old1 vs old10）
        let (_, n) = retarget_unit_text("x --profile old10 qq", "old1", "new1");
        assert_eq!(n, 0, "old10 不应被改名");
        // launchd plist
        let plist = "<array>\n  <string>/bin/lyzbot</string>\n  <string>--profile</string>\n  <string>old1</string>\n  <string>qq</string>\n</array>";
        let (out, n) = retarget_unit_text(plist, "old1", "new1");
        assert_eq!(n, 1);
        assert!(out.contains("<string>--profile</string>\n  <string>new1</string>"), "{out}");
        assert!(!out.contains("<string>old1</string>"));
    }

    #[test]
    fn scrub_text_secrets_redacts_keys_keeps_prose() {
        let txt = "正常文字 hello world 很长但没关系\napi_key = sk-abcdefghijklmnop1234\nAuthorization: Bearer abcdefghijklmnopqrstuvwxyz\nTOKEN=short\n密码提示：不要泄露\nghp_1234567890abcdefghij1234567890\n";
        let (out, n) = scrub_text_secrets(txt);
        assert!(n >= 3, "n={n} out={out}");
        assert!(!out.contains("sk-abcdefghijklmnop1234"), "{out}");
        assert!(!out.contains("ghp_1234567890abcdefghij1234567890"), "{out}");
        assert!(!out.contains("abcdefghijklmnopqrstuvwxyz"), "{out}");
        assert!(out.contains("正常文字 hello world"), "散文不动: {out}");
        assert!(out.contains("TOKEN=short"), "短值不误伤: {out}");
    }

    #[test]
    fn export_scrubs_text_files_and_git_checkout_detection() {
        let base = tmpdir("exptext");
        seed_default(&base);
        std::fs::create_dir_all(base.join("skills/demo")).unwrap();
        std::fs::write(
            base.join("skills/demo/x.md"),
            "# demo\napi_key = sk-live-aaaaaaaaaaaaaaaaaaaa\n",
        )
        .unwrap();
        let lines = export(&base, "default", None).unwrap();
        assert!(lines.iter().any(|l| l.contains("文本兜底脱敏")), "{lines:?}");
        // 包里该文件已被脱敏
        let apath = std::fs::read_dir(base.join("profile-exports")).unwrap().flatten().next().unwrap().path();
        let f = std::fs::File::open(&apath).unwrap();
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
        let mut found = false;
        for e in ar.entries().unwrap().flatten() {
            if e.path().unwrap().to_string_lossy().ends_with("skills/demo/x.md") {
                let mut body = String::new();
                use std::io::Read;
                let mut e2 = e;
                e2.read_to_string(&mut body).unwrap();
                assert!(!body.contains("sk-live-aaaaaaaaaaaaaaaaaaaa"), "{body}");
                assert!(body.contains("# demo"), "{body}");
                found = true;
            }
        }
        assert!(found);
        // inside_git_checkout
        let g = tmpdir("gitrepo");
        std::fs::create_dir_all(g.join(".git")).unwrap();
        std::fs::create_dir_all(g.join("sub/dir")).unwrap();
        assert!(inside_git_checkout(&g.join("sub/dir")));
        assert!(!inside_git_checkout(&base));
        std::fs::remove_dir_all(&base).ok();
        std::fs::remove_dir_all(&g).ok();
    }

    #[test]
    fn tombstone_visibility_recovery_and_replace() {
        let base = tmpdir("tomb");
        seed_default(&base);
        // 模拟「删到一半」：目录里有 .deleted 墓碑 + 残留 config/junk
        let dead = base.join("profiles/dead1");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("config.toml"), CFG).unwrap();
        std::fs::write(dead.join(".deleted"), "deleted_at=x\n").unwrap();
        std::fs::write(dead.join("junk.bin"), b"x").unwrap();
        // 不列入 profile 列表 + list 有恢复提示
        assert_eq!(list_names(&base), vec!["default".to_string()]);
        let ll = list_lines(&base).join("\n");
        assert!(ll.contains("dead1") && ll.contains("删除未完成"), "{ll}");
        // show 给出墓碑提示
        let sl = show_lines(&base, "dead1").unwrap().join("\n");
        assert!(sl.contains("删除未完成"), "{sl}");
        // delete --yes 可继续清理躯壳
        let _ = delete(&base, "dead1", true, None).unwrap();
        assert!(!dead.exists());
        // 再建一个躯壳，用 create 覆盖重建
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join(".deleted"), "x").unwrap();
        let _ = create(&base, "dead1", &CreateOpts::default(), None).unwrap();
        assert!(dead.join("config.toml").is_file());
        assert!(!dead.join(".deleted").exists());
        // 无 config.toml 且无墓碑的杂目录：create 拒绝覆盖（fail closed）
        std::fs::create_dir_all(base.join("profiles/junkdir")).unwrap();
        std::fs::write(base.join("profiles/junkdir/keep.txt"), b"mine").unwrap();
        let e = create(&base, "junkdir", &CreateOpts::default(), None).unwrap_err();
        assert!(e.to_string().contains("拒绝覆盖"), "{e}");
        assert!(base.join("profiles/junkdir/keep.txt").is_file(), "不动用户文件");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn lock_blocks_live_holder_and_steals_stale() {
        let base = tmpdir("lock");
        seed_default(&base);
        std::fs::create_dir_all(base.join("profiles")).unwrap();
        // 活锁（本进程 pid 写入）→ create 被拒
        let lock = base.join("profiles/.lock-busy1");
        std::fs::write(&lock, std::process::id().to_string()).unwrap();
        let e = create(&base, "busy1", &CreateOpts::default(), None).unwrap_err();
        assert!(e.to_string().contains("正被另一个 lyzbot 进程操作"), "{e}");
        assert!(!base.join("profiles/busy1").exists());
        // 同一个锁也挡住 delete
        let _ = create(&base, "busy2", &CreateOpts::default(), None).unwrap();
        std::fs::write(base.join("profiles/.lock-busy2"), std::process::id().to_string()).unwrap();
        assert!(delete(&base, "busy2", true, None).is_err());
        // 陈旧锁（死 pid）→ 自动清掉并成功
        std::fs::write(&lock, "4294967294").unwrap();
        let _ = create(&base, "busy1", &CreateOpts::default(), None).unwrap();
        assert!(!lock.exists(), "成功路径 Drop 释放锁");
        // 读不出 pid 的锁按活着算（不抢）
        let lock3 = base.join("profiles/.lock-busy3");
        std::fs::write(&lock3, "").unwrap();
        assert!(create(&base, "busy3", &CreateOpts::default(), None).is_err());
        std::fs::remove_file(&lock3).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn delete_requires_yes_and_clears_sticky() {
        let base = tmpdir("delete");
        seed_default(&base);
        let _ = create(&base, "gone1", &CreateOpts::default(), None).unwrap();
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
