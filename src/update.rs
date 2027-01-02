//! 版本自检 + 自升级：消费 GitHub Release（linyize/lyzbot）。只做「消费」，不碰版本号/tag/发布。
//!
//! 设计要点：
//! - 查新走 api.github.com（直连优先；reqwest 有 env 代理就自动用，不写死任何代理）。可用 env
//!   `LYZBOT_UPDATE_API_BASE` 覆盖（e2e / 自建 API 测试用）；
//! - 资产下载：直连（连接超时 5s）→ mirrors 列表逐个回退（`{url}` / `{filename}` 占位；env
//!   `LYZBOT_UPDATE_MIRRORS` 逗号分隔 > config [update] mirrors > 内置默认）；
//! - 校验：sha256 取自 API JSON 的 `asset.digest`（不经过镜像），不符直接拒装；解包后新二进制
//!   还要干跑 `--version` 确认版本；
//! - 替换：备份 `.prev` → 写同目录 `.new` → rename（换 inode，运行中进程无感，绕开 ETXTBSY）；
//! - 每天检查：进程内 ticker + `<base>/.update_check.json` 的 checked_at（间隔制）+ O_EXCL 锁，
//!   四个 unit 共享 base 目录，一天合计最多 1 次 API 请求；通知按 notified_version 去重。

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const REPO: &str = "linyize/lyzbot";
pub const API_LATEST: &str = "https://api.github.com/repos/linyize/lyzbot/releases/latest";
pub const API_TAGS: &str = "https://api.github.com/repos/linyize/lyzbot/releases/tags";
pub const DEFAULT_MIRRORS: &[&str] = &["https://gh-proxy.com/{url}", "https://ghfast.top/{url}"];
/// 自动检查间隔默认 24h；锁陈旧阈值 10 分钟
pub const DEFAULT_CHECK_HOURS: u64 = 24;
const LOCK_STALE_SECS: u64 = 600;

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 当前编译进二进制的版本（Cargo.toml）
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// ───────────────────────── semver ─────────────────────────

/// 解析 `v1.2.3` / `1.2.3-x` → (1,2,3)；预发布/构建后缀部分忽略（比较只看数字三段）
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let t = s.trim().trim_start_matches('v');
    let core = t.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let a: u64 = it.next()?.parse().ok()?;
    let b: u64 = it.next()?.parse().ok()?;
    let c: u64 = it.next().unwrap_or("0").parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

// ───────────────────────── asset 命名 ─────────────────────────

/// 平台 → release 资产名。os: linux|macos|windows；arch: x64|arm64（macOS 恒 universal）
pub fn asset_name_for(os: &str, arch: &str, version: &str) -> String {
    let v = version.trim_start_matches('v');
    match os {
        "linux" => format!("lyzbot-linux-{arch}-{v}.tar.gz"),
        "macos" => format!("lyzbot-macos-universal-{v}.zip"),
        "windows" => format!("lyzbot-windows-{arch}-{v}.zip"),
        _ => format!("lyzbot-{os}-{arch}-{v}.tar.gz"),
    }
}

/// 编译期 CPU 架构名（x64 / arm64；其它原样小写）
pub fn arch_here() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else if cfg!(target_arch = "riscv64") {
        "riscv64"
    } else if cfg!(target_arch = "loongarch64") {
        "loongarch64"
    } else {
        "unknown"
    }
}

pub fn asset_name_here(version: &str) -> String {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    asset_name_for(os, arch_here(), version)
}

/// 可执行文件名（解包后找它）
pub fn exe_file_name() -> &'static str {
    if cfg!(windows) {
        "lyzbot.exe"
    } else {
        "lyzbot"
    }
}

// ───────────────────────── Release 模型 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Asset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    /// GitHub Releases API 的 `digest` 字段（如 `sha256:…`），老 release 可能没有
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Release {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

/// 把 GitHub `releases/latest`（或 `releases/tags/<tag>`）JSON 解析成 Release
pub fn parse_release(v: &serde_json::Value) -> Result<Release> {
    let tag = v["tag_name"]
        .as_str()
        .context("API 返回缺 tag_name")?
        .to_string();
    let version = tag.trim_start_matches('v').to_string();
    let mut assets = Vec::new();
    if let Some(arr) = v["assets"].as_array() {
        for a in arr {
            let name = a["name"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            assets.push(Asset {
                name,
                url: a["browser_download_url"].as_str().unwrap_or("").to_string(),
                size: a["size"].as_u64().unwrap_or(0),
                digest: a["digest"].as_str().map(|s| s.to_string()),
            });
        }
    }
    Ok(Release {
        tag,
        version,
        body: v["body"].as_str().unwrap_or("").to_string(),
        assets,
    })
}

// ───────────────────────── 查新（HTTP） ─────────────────────────

fn api_url() -> String {
    match std::env::var("LYZBOT_UPDATE_API_BASE") {
        Ok(v) if !v.trim().is_empty() => {
            // 允许只给基础 URL（测试 mock）：{base}/releases/latest
            let b = v.trim().trim_end_matches('/').to_string();
            if b.contains("/releases") {
                b
            } else {
                format!("{b}/releases/latest")
            }
        }
        _ => API_LATEST.to_string(),
    }
}

fn api_tag_url(tag: &str) -> String {
    let base = api_url();
    match base.rfind("/releases/") {
        Some(i) => format!("{}/releases/tags/{tag}", &base[..i]),
        None => format!("{API_TAGS}/{tag}"),
    }
}

fn http_client(total: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(total)
        .user_agent(format!("lyzbot/{}", current_version()))
        .build()
        .context("构建 HTTP client 失败")
}

async fn fetch_release_json(url: &str) -> Result<Release> {
    let c = http_client(Duration::from_secs(10))?;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..2 {
        let r = c
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await;
        match r {
            Ok(resp) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.context("解析 releases JSON 失败")?;
                return parse_release(&v);
            }
            Ok(resp) => last_err = Some(anyhow::anyhow!("GitHub API 状态 {}", resp.status())),
            Err(e) => last_err = Some(anyhow::anyhow!("请求 GitHub API 失败: {e}")),
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未知错误")))
}

/// 查最新 release（api.github.com 直连优先）
pub async fn fetch_latest() -> Result<Release> {
    fetch_release_json(&api_url()).await
}

/// 查指定 tag 的 release（`--version X.Y.Z` 或降级）
pub async fn fetch_by_tag(version: &str) -> Result<Release> {
    let tag = if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{version}")
    };
    fetch_release_json(&api_tag_url(&tag)).await
}

// ───────────────────────── 检查状态文件 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CheckState {
    /// 上次「成功」检查的时间戳（失败不写，下个 tick 自然重试）
    #[serde(default)]
    pub checked_at: u64,
    #[serde(default)]
    pub latest: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
    /// 已通知过的新版本号（同版本只通知一次）
    #[serde(default)]
    pub notified_version: String,
}

pub fn state_path(base: &Path) -> PathBuf {
    base.join(".update_check.json")
}
pub fn lock_path(base: &Path) -> PathBuf {
    base.join(".update_check.lock")
}
pub fn install_state_path(base: &Path) -> PathBuf {
    base.join("update_state.json")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstallState {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub ts: u64,
    /// 某个存活进程以新版本启动的时间（`mark_started` 写入）；None = 还没人确认启动
    #[serde(default)]
    pub acked_at: Option<u64>,
    /// 是否已就“没确认启动”提醒过一次
    #[serde(default)]
    pub notified: bool,
}

pub fn load_install_state(base: &Path) -> InstallState {
    std::fs::read_to_string(install_state_path(base))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_install_state(base: &Path, st: &InstallState) -> Result<()> {
    std::fs::create_dir_all(base)?;
    let tmp = base.join(format!(".update_state.json.tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
    std::fs::rename(&tmp, install_state_path(base))?;
    Ok(())
}

/// 长驻进程（serve/qq/wecom/weixin）启动时调用：若刚装的新版本 == 当前运行版本，记一条“已确认启动”。
pub fn mark_started(base: &Path) {
    let mut st = load_install_state(base);
    if st.to.is_empty() || st.acked_at.is_some() {
        return;
    }
    if st.to != current_version() {
        return;
    }
    st.acked_at = Some(now_unix());
    let _ = save_install_state(base, &st);
    tracing::info!("升级回执: v{} 已确认启动（{}）", st.to, base.display());
}

pub fn load_state(base: &Path) -> CheckState {
    std::fs::read_to_string(state_path(base))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(base: &Path, st: &CheckState) -> Result<()> {
    std::fs::create_dir_all(base)?;
    let tmp = base.join(format!(".update_check.json.tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
    std::fs::rename(&tmp, state_path(base))?;
    Ok(())
}

// ───────────────────────── 间隔判断 + O_EXCL 锁 ─────────────────────────

/// 检查间隔（小时）：env LYZBOT_UPDATE_CHECK_HOURS > config [update].check_interval_hours > 24；0=关
pub fn check_interval_hours(cfg: &crate::config::Config) -> u64 {
    if let Ok(v) = std::env::var("LYZBOT_UPDATE_CHECK_HOURS") {
        if let Ok(n) = v.trim().parse::<u64>() {
            return n;
        }
    }
    cfg.update
        .as_ref()
        .and_then(|u| u.check_interval_hours)
        .unwrap_or(DEFAULT_CHECK_HOURS)
}

pub fn auto_apply(cfg: &crate::config::Config) -> bool {
    cfg.update.as_ref().and_then(|u| u.auto_apply).unwrap_or(false)
}

pub fn is_due(checked_at: u64, interval_hours: u64, now: u64) -> bool {
    if interval_hours == 0 {
        return false;
    }
    checked_at == 0 || now < checked_at || now.saturating_sub(checked_at) >= interval_hours * 3600
}

struct LockGuard(PathBuf);
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 抢检查锁（O_EXCL；陈旧 >10 分钟可破）
fn acquire_lock(base: &Path) -> Option<LockGuard> {
    let p = lock_path(base);
    let _ = std::fs::create_dir_all(base);
    for attempt in 0..2 {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(mut f) => {
                use std::io::Write;
                let _ = write!(f, "pid={} ts={}", std::process::id(), now_unix());
                return Some(LockGuard(p));
            }
            Err(_) if attempt == 0 => {
                // 已有锁：看是否陈旧
                let stale = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| now_unix().saturating_sub(d.as_secs()) > LOCK_STALE_SECS)
                    .unwrap_or(false);
                if stale {
                    let _ = std::fs::remove_file(&p);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

pub struct CheckOutcome {
    pub current: String,
    pub latest: String,
    pub newer: bool,
    pub body: String,
    pub assets: Vec<Asset>,
}

/// 执行一次检查（force=true 忽略间隔与 notify 去重）。成功会写 checked_at。
pub async fn run_check(base: &Path, force: bool) -> Result<CheckOutcome> {
    let mut st = load_state(base);
    // force=false 且间隔未到：直接用缓存（缓存为空=从未查过 → 照常查）
    if !force && !st.latest.is_empty() && !is_due(st.checked_at, DEFAULT_CHECK_HOURS, now_unix()) {
        return Ok(CheckOutcome {
            current: current_version().to_string(),
            latest: st.latest.clone(),
            newer: is_newer(&st.latest, current_version()),
            body: st.body.clone(),
            assets: st.assets.clone(),
        });
    }
    let _guard = match acquire_lock(base) {
        Some(g) => g,
        None => bail!("已有另一次版本检查在进行（{}）", lock_path(base).display()),
    };
    let rel = fetch_latest().await?;
    st.checked_at = now_unix();
    st.latest = rel.version.clone();
    st.body = rel.body.clone();
    st.assets = rel.assets.clone();
    save_state(base, &st).ok();
    Ok(CheckOutcome {
        current: current_version().to_string(),
        latest: rel.version.clone(),
        newer: is_newer(&rel.version, current_version()),
        body: rel.body,
        assets: rel.assets,
    })
}

// ───────────────────────── 镜像 & 下载 ─────────────────────────

/// 镜像列表：env LYZBOT_UPDATE_MIRRORS（逗号）> config [update].mirrors > 内置默认
pub fn mirrors(cfg: &crate::config::Config) -> Vec<String> {
    if let Ok(v) = std::env::var("LYZBOT_UPDATE_MIRRORS") {
        let list: Vec<String> = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    if let Some(m) = cfg.update.as_ref().and_then(|u| u.mirrors.as_ref()) {
        if !m.is_empty() {
            return m.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
    }
    DEFAULT_MIRRORS.iter().map(|s| s.to_string()).collect()
}

/// 镜像模板 → 实际 URL：支持 `{url}` 与 `{filename}`；都没写则当纯前缀 `前缀/原URL`
pub fn mirror_url(tpl: &str, url: &str, filename: &str) -> String {
    if tpl.contains("{url}") {
        tpl.replace("{url}", url)
    } else if tpl.contains("{filename}") {
        tpl.replace("{filename}", filename)
    } else {
        format!("{}/{}", tpl.trim_end_matches('/'), url)
    }
}

/// 下载资产：直连（连接 5s 超时）→ mirrors 逐个回退。返回成功的来源标签（"直连" / "镜像N"）
pub async fn download_asset(a: &Asset, mirrors: &[String], dest: &Path) -> Result<String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(30))
        .user_agent(format!("lyzbot/{}", current_version()))
        .build()
        .context("构建下载 client 失败")?;
    let mut sources: Vec<(String, String)> = vec![("直连".to_string(), a.url.clone())];
    for (i, m) in mirrors.iter().enumerate() {
        sources.push((format!("镜像{}", i + 1), mirror_url(m, &a.url, &a.name)));
    }
    let mut errs: Vec<String> = Vec::new();
    for (tag, u) in sources {
        match client.get(&u).send().await {
            Ok(r) if r.status().is_success() => match r.bytes().await {
                Ok(b) => {
                    if let Some(par) = dest.parent() {
                        std::fs::create_dir_all(par).ok();
                    }
                    std::fs::write(dest, &b).with_context(|| format!("写入 {} 失败", dest.display()))?;
                    tracing::info!("下载 {} 成功（{tag}，{} 字节）", a.name, b.len());
                    return Ok(tag);
                }
                Err(e) => {
                    tracing::warn!("下载源 {tag} 读取失败: {e}");
                    errs.push(format!("{tag} 读取失败: {e}"));
                }
            },
            Ok(r) => {
                tracing::warn!("下载源 {tag} HTTP {}", r.status());
                errs.push(format!("{tag} HTTP {}", r.status()));
            }
            Err(e) => {
                tracing::warn!("下载源 {tag} 失败: {e}");
                errs.push(format!("{tag} 失败: {e}"));
            }
        }
    }
    bail!("所有下载源失败: {}", errs.join("; "))
}

// ───────────────────────── 校验 ─────────────────────────

pub fn sha256_file(p: &Path) -> Result<String> {
    let data = std::fs::read(p).with_context(|| format!("读 {} 失败", p.display()))?;
    let d = ring::digest::digest(&ring::digest::SHA256, &data);
    Ok(d.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// digest 形如 `sha256:<hex>`；空/None → 跳过（老 release），有则必须匹配
pub fn verify_digest(file: &Path, digest: Option<&str>) -> Result<()> {
    let Some(d) = digest else { return Ok(()) };
    let want = d.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    if want.is_empty() {
        return Ok(());
    }
    let got = sha256_file(file)?;
    if got != want {
        bail!("sha256 校验失败（期望 {want}，实际 {got}）");
    }
    Ok(())
}

/// 解包（tar 支持 gz/zip：Linux 资产 tar.gz；mac/win 的 zip 用 bsdtar——macOS 自带、Win10+ 自带 tar.exe）
pub fn extract_archive(archive: &Path, out_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let out = std::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(out_dir)
        .output()
        .context("运行 tar 失败（系统需自带 tar）")?;
    if !out.status.success() {
        bail!(
            "解包 {} 失败: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// 在解包目录里找可执行文件（递归 ≤3 层）
pub fn find_binary(dir: &Path, name: &str) -> Option<PathBuf> {
    fn walk(d: &Path, name: &str, depth: u32) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let rd = std::fs::read_dir(d).ok()?;
        let mut subdirs = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && e.file_name().to_string_lossy() == name {
                return Some(p);
            }
            if p.is_dir() {
                subdirs.push(p);
            }
        }
        for d in subdirs {
            if let Some(f) = walk(&d, name, depth + 1) {
                return Some(f);
            }
        }
        None
    }
    walk(dir, name, 0)
}

/// 在解包目录里递归找名为 `name` 的子目录（≤3 层）
fn find_subdir(dir: &Path, name: &str) -> Option<PathBuf> {
    fn walk(d: &Path, name: &str, depth: u32) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let rd = std::fs::read_dir(d).ok()?;
        let mut subdirs = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if e.file_name().to_string_lossy() == name {
                    return Some(p);
                }
                subdirs.push(p);
            }
        }
        for d in subdirs {
            if let Some(f) = walk(&d, name, depth + 1) {
                return Some(f);
            }
        }
        None
    }
    walk(dir, name, 0)
}

/// 把解包目录里的 `tools/*.py` 同步到 `<data_dir>/tools/`（覆盖旧脚本），
/// `templates/tools/*.json` 只在目标缺失时补（不覆盖用户改过的 JSON）。
/// 返回 `(复制的 .py 数, 新增的 .json 数)`；老版本资产没有 tools 目录时返回 (0, 0)。
pub fn sync_tools_from_extract(extract_dir: &Path, dest: &Path) -> Result<(usize, usize)> {
    let (mut py, mut js) = (0usize, 0usize);
    if let Some(src_tools) = find_subdir(extract_dir, "tools") {
        let rd = std::fs::read_dir(&src_tools).with_context(|| format!("读 {} 失败", src_tools.display()))?;
        std::fs::create_dir_all(dest).with_context(|| format!("建 {} 失败", dest.display()))?;
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_file() && name.ends_with(".py") {
                std::fs::copy(&p, dest.join(&name))
                    .with_context(|| format!("复制工具脚本 {name} 失败"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dest.join(&name), std::fs::Permissions::from_mode(0o644));
                }
                py += 1;
            }
        }
    }
    if let Some(src_tpl) = find_subdir(extract_dir, "templates") {
        let tpl_tools = src_tpl.join("tools");
        if tpl_tools.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&tpl_tools) {
                std::fs::create_dir_all(dest).ok();
                for e in rd.flatten() {
                    let p = e.path();
                    let name = e.file_name().to_string_lossy().to_string();
                    let target = dest.join(&name);
                    if p.is_file() && name.ends_with(".json") && !target.exists() {
                        if std::fs::copy(&p, &target).is_ok() {
                            js += 1;
                        }
                    }
                }
            }
        }
    }
    Ok((py, js))
}

/// macOS 上给二进制做 ad-hoc 签名（与 scripts/upgrade-macos.sh 一致）。
/// 非 macOS 或找不到 codesign 时静默返回 None。
pub fn adhoc_sign_macos(bin: &Path) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(bin)
            .output();
        let ok_runtime = std::process::Command::new("codesign")
            .args(["--force", "--options", "runtime", "--timestamp=none", "--sign", "-"])
            .arg(bin)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok_runtime {
            return Some("adhoc");
        }
        let ok_plain = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(bin)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok_plain {
            return Some("adhoc-no-runtime");
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bin;
        None
    }
}

/// 干跑新二进制 `--version`，必须成功且输出含目标版本号
pub fn verify_binary_version(bin: &Path, want_version: &str) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755));
    }
    let out = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| format!("执行 {} --version 失败", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        bail!("新二进制 --version 退出码 {:?}: {} {}", out.status.code(), stdout, stderr);
    }
    if !stdout.contains(want_version) {
        bail!("新二进制版本不符: 输出「{stdout}」，期望含 {want_version}");
    }
    Ok(stdout)
}

// ───────────────────────── 替换 & 回滚 ─────────────────────────

fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let name = exe
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "lyzbot".to_string());
    exe.parent()
        .map(|d| d.join(format!("{name}{suffix}")))
        .unwrap_or_else(|| PathBuf::from(format!("{name}{suffix}")))
}

/// Windows 备份旧版 exe 的目标名：优先 `<exe>.prev`；
/// 若 `.prev` 仍被占用（上次升级后没重启的进程映像锁着它，删不掉也覆盖不了）→
/// 退到带时间戳的 `<exe>.prev-<unix秒>[-n]`，不让整个升级卡死在「备份旧版」这步。
/// `exists` 由调用方给（便于单测注入，纯函数无副作用）。
#[allow(dead_code)]
fn pick_windows_backup(exe: &Path, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let prev = sibling(exe, ".prev");
    if !exists(&prev) {
        return prev;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut p = sibling(exe, &format!(".prev-{ts}"));
    let mut n = 1u32;
    while exists(&p) && n < 50 {
        n += 1;
        p = sibling(exe, &format!(".prev-{ts}-{n}"));
    }
    p
}

/// 清理 exe 同目录下可删的旧备份（`.prev*` 里除 keep 之外的；被占用的删不掉就留着，best-effort）
#[allow(dead_code)]
fn cleanup_old_prev_backups(exe: &Path, keep: &Path) {
    let Some(dir) = exe.parent() else { return };
    let Some(base) = exe.file_name().map(|s| s.to_string_lossy().to_string()) else { return };
    let prefix = format!("{base}.prev");
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p != keep && name.starts_with(&prefix) && p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// 备份当前 exe 为 `<exe>.prev`、写同目录 `<exe>.new` 再 rename（同 fs 换 inode，运行中无感）
pub fn install_binary(newbin: &Path, exe: &Path) -> Result<()> {
    let prev = sibling(exe, ".prev");
    let tmp = sibling(exe, ".new");
    #[cfg(not(windows))]
    {
        if exe.exists() {
            std::fs::copy(exe, &prev).with_context(|| format!("备份 {} 失败", exe.display()))?;
        }
        std::fs::copy(newbin, &tmp).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
        std::fs::rename(&tmp, exe).with_context(|| format!("替换 {} 失败", exe.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Windows：运行中的 exe 不能被覆盖，但可以改名挪走（正在跑的进程映像不受影响），
        // 再把新 exe 放到原路径；旧版备份 = .prev（改名即备份，无需复制）。
        std::fs::copy(newbin, &tmp).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        let mut backup = prev.clone();
        if exe.exists() {
            // .prev 若被还锁着旧映像的进程占用（删不掉/不能覆盖）→ 换带时间戳的备份名，
            // 不再因为「上一次升级后没重启」把这一次升级卡死在备份步骤
            let _ = std::fs::remove_file(&prev);
            backup = pick_windows_backup(exe, &|p| p.exists());
            if backup != prev {
                tracing::warn!(
                    "旧备份 {} 被占用（多半是上次升级后没重启的旧进程锁着），这次备份改名为 {}",
                    prev.display(),
                    backup.display()
                );
            }
            std::fs::rename(exe, &backup)
                .with_context(|| format!("备份旧版(改名 {} → {}) 失败", exe.display(), backup.display()))?;
            cleanup_old_prev_backups(exe, &backup);
        }
        if let Err(e) = std::fs::rename(&tmp, exe) {
            // 尽量回滚
            let _ = std::fs::rename(&backup, exe);
            return Err(e).with_context(|| format!("替换 {} 失败", exe.display()));
        }
        Ok(())
    }
}

/// 用 `<exe>.prev` 回滚
pub fn rollback_exe(exe: &Path) -> Result<()> {
    let mut prev = sibling(exe, ".prev");
    if !prev.exists() {
        // Windows 上 .prev 被占用时会退成 .prev-<ts>[-n]；回滚取最新的一份
        let prefix = format!(
            "{}.prev-",
            exe.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "lyzbot".into())
        );
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        if let Some(dir) = exe.parent() {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(&prefix) && e.path().is_file() {
                        if let Ok(md) = e.metadata() {
                            let t = md.modified().unwrap_or(std::time::UNIX_EPOCH);
                            if best.as_ref().map(|(bt, _)| t > *bt).unwrap_or(true) {
                                best = Some((t, e.path()));
                            }
                        }
                    }
                }
            }
        }
        match best {
            Some((_, p)) => prev = p,
            None => bail!("没有备份 {}（先成功升级过一次才有）", prev.display()),
        }
    }
    let tmp = sibling(exe, ".new");
    std::fs::copy(&prev, &tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, exe).with_context(|| format!("回滚 {} 失败", exe.display()))?;
    Ok(())
}

// ───────────────────────── 安装一个 release ─────────────────────────

/// 下载 → 校验（digest）→ 解包 → 找二进制 → --version 干跑 → 替换。返回人类可读说明。
pub async fn apply_release(
    cfg: &crate::config::Config,
    rel: &Release,
    exe: &Path,
    base: &Path,
) -> Result<String> {
    let want = asset_name_here(&rel.version);
    let Some(asset) = rel.assets.iter().find(|a| a.name == want) else {
        bail!(
            "release {} 里没有本平台资产 {}（有: {}）",
            rel.tag,
            want,
            rel.assets.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    };
    let work = base.join(".update_tmp").join(format!("{}-{}", rel.version, std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let archive = work.join(&asset.name);
    let source = download_asset(asset, &mirrors(cfg), &archive).await?;
    verify_digest(&archive, asset.digest.as_deref())?;
    let extract_dir = work.join("extract");
    extract_archive(&archive, &extract_dir)?;
    let Some(newbin) = find_binary(&extract_dir, exe_file_name()) else {
        bail!("解包后找不到 {}（资产 {}）", exe_file_name(), asset.name);
    };
    let ver_out = verify_binary_version(&newbin, &rel.version)?;
    // macOS: 替换前先 ad-hoc 签名（与 scripts/upgrade-macos.sh 一致，否则 TCC/Gatekeeper 会提示未签名）
    let signed = adhoc_sign_macos(&newbin);
    install_binary(&newbin, exe)?;
    // 同步 Python 工具脚本（tools/*.py 覆盖；templates/tools/*.json 只补缺失）
    let dest_tools = cfg.tools_dir();
    let (py_n, js_n) = sync_tools_from_extract(&extract_dir, &dest_tools).unwrap_or((0, 0));
    // 记录安装状态（回滚/审计用）
    let st = InstallState {
        from: current_version().to_string(),
        to: rel.version.clone(),
        ts: now_unix(),
        ..Default::default()
    };
    let _ = save_install_state(base, &st);
    let _ = std::fs::remove_dir_all(&work);
    // 装完即视为已告知该版本
    let mut ck = load_state(base);
    ck.notified_version = rel.version.clone();
    let _ = save_state(base, &ck);
    let mut extra = String::new();
    if py_n > 0 || js_n > 0 {
        extra.push_str(&format!(
            "\n已同步工具脚本 → {}（{} 个 .py{}）",
            dest_tools.display(),
            py_n,
            if js_n > 0 { format!("，新增 {js_n} 个 .json 模板") } else { String::new() }
        ));
    }
    match signed {
        Some(kind) => extra.push_str(&format!("\n已做 ad-hoc 签名（{kind}）")),
        None => {
            if cfg!(target_os = "macos") {
                extra.push_str("\n⚠️ ad-hoc 签名失败（未找到 codesign？可手动: codesign --force --sign - <二进制>）");
            }
        }
    }
    Ok(format!(
        "已升级 lyzbot {} → {}（sha256 校验通过，来源: {source}）\n新二进制: {ver_out}\n已安装到 {}（旧版备份 {}.prev）{}",
        current_version(),
        rel.version,
        exe.display(),
        exe.display(),
        extra
    ))
}

// ───────────────────────── 重启全部已装 unit ─────────────────────────

/// 重启所有已安装的 lyzbot 服务（Linux: systemd user units；macOS: launchd）。
pub fn trigger_restart_all() -> Result<Vec<String>> {
    #[cfg(target_os = "linux")]
    {
        let agents = crate::service::installed_agents();
        let units: Vec<String> = agents
            .iter()
            .filter(|(_, _, running, _)| *running)
            .map(|(name, _, _, _)| name.clone())
            .collect();
        if units.is_empty() {
            // 没有在跑的 unit → 看看有没有 supervise 监督器
            let base = crate::config::home_dir_default();
            if crate::supervise::supervisor_alive(&base) {
                crate::supervise::write_ctrl(&base, "restart")?;
                return Ok(vec!["supervise".into()]);
            }
            // 都没有（比如本机是裸进程）→ 不自动重启，交给用户
            bail!("没有正在运行的 lyzbot systemd 服务或 supervise 监督器（裸进程请手动重启）");
        }
        let script = format!("sleep 2; systemctl --user try-restart {}", units.join(" "));
        let ts = now_unix();
        let unit = format!("lyzbot-selfrestart-{ts}");
        let out = std::process::Command::new("systemd-run")
            .args(["--user", "--collect", "--no-block", &format!("--unit={unit}"), "bash", "-c", &script])
            .output();
        match out {
            Ok(o) if o.status.success() => Ok(units),
            Ok(o) => bail!("systemd-run 失败: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => bail!("systemd-run 不可用: {e}"),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let agents = crate::service::installed_agents();
        let labels: Vec<String> = agents.into_iter().filter(|(_, _, running, _)| *running).map(|(l, _, _, _)| l).collect();
        if labels.is_empty() {
            let base = crate::config::home_dir_default();
            if crate::supervise::supervisor_alive(&base) {
                crate::supervise::write_ctrl(&base, "restart")?;
                return Ok(vec!["supervise".into()]);
            }
            bail!("没有正在运行的 lyzbot LaunchAgent 或 supervise 监督器");
        }
        let uid = unsafe { libc::getuid() };
        for l in &labels {
            let _ = std::process::Command::new("launchctl")
                .args(["kickstart", "-k", &format!("gui/{uid}/{l}")])
                .status();
        }
        Ok(labels)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        // Windows 等：有 supervise 监督器 → 让它重启全部子进程（不动 supervisor 自身）
        let base = crate::config::home_dir_default();
        if crate::supervise::supervisor_alive(&base) {
            crate::supervise::write_ctrl(&base, "restart")?;
            return Ok(vec!["supervise".into()]);
        }
        bail!("未发现运行中的 `lyzbot supervise` 监督器：自升级无法自动重启。请用任务计划/启动文件夹常驻 `lyzbot supervise`，或手动重启（参考 scripts/upgrade-windows.ps1）");
    }
}

// ───────────────────────── 后台 ticker 逻辑 ─────────────────────────

pub enum TickAction {
    /// 什么都不做
    None,
    /// 有新版本：发这条通知给 owner
    Notify(String),
    /// auto_apply：已装好新版，发这条然后重启
    AppliedRestart(String),
}

/// 进程内 ticker 调用：间隔到了才查；有新版且没通知过 → Notify（auto_apply 则直接装 + 重启）。
/// 失败了静默（下次 tick 重试），不干扰正常对话。
pub async fn tick(cfg: &crate::config::Config, base: &Path) -> TickAction {
    // 升级回执检查（每次 tick 都查，不受检查间隔限制）：装完新版本但没有任何进程确认以新版本启动
    // → 可能重启/拉起失败（老进程还在跑），提醒一次
    {
        let mut ist = load_install_state(base);
        if !ist.to.is_empty() && ist.acked_at.is_none() && !ist.notified {
            let now = now_unix();
            let stale = now.saturating_sub(ist.ts) > 600 || current_version() != ist.to;
            if stale {
                ist.notified = true;
                let _ = save_install_state(base, &ist);
                return TickAction::Notify(format!(
                    "⚠️ 已安装 lyzbot {}（{} 秒前），但没有进程确认以新版本启动（当前运行 {}）——可能重启/拉起失败。检查 `lyzbot supervise status` 或手动重启。",
                    ist.to,
                    now.saturating_sub(ist.ts),
                    current_version()
                ));
            }
        }
    }
    let iv = check_interval_hours(cfg);
    if iv == 0 {
        return TickAction::None;
    }
    let st = load_state(base);
    if !is_due(st.checked_at, iv, now_unix()) {
        return TickAction::None;
    }
    let Some(_guard) = acquire_lock(base) else {
        return TickAction::None;
    };
    let rel = match fetch_latest().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("版本检查失败（下次重试）: {e}");
            return TickAction::None;
        }
    };
    let mut st = load_state(base);
    st.checked_at = now_unix();
    st.latest = rel.version.clone();
    st.body = rel.body.clone();
    st.assets = rel.assets.clone();
    let _ = save_state(base, &st);
    tracing::info!("版本检查: 当前 {} 最新 {}", current_version(), rel.version);
    if !is_newer(&rel.version, current_version()) {
        return TickAction::None;
    }
    let summary: String = rel.body.lines().take(6).collect::<Vec<_>>().join("\n");
    if auto_apply(cfg) {
        if crate::progress::any_running() {
            tracing::info!("auto_apply: 有在途回合，跳过本轮安装");
            return TickAction::None;
        }
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("auto_apply: 取 current_exe 失败: {e}");
                return TickAction::None;
            }
        };
        // 锁已在手，直接调内部流程（避免 apply_release 内部重复拿锁不需要——它不拿锁）
        match apply_release(cfg, &rel, &exe, base).await {
            Ok(_msg) => {
                tracing::info!("auto_apply: 已安装 {}", rel.version);
                return TickAction::AppliedRestart(format!(
                    "🆕 lyzbot 已自动升级到 {}（原 {}），正在重启服务生效…",
                    rel.version,
                    current_version()
                ));
            }
            Err(e) => {
                tracing::warn!("auto_apply 失败: {e}");
            }
        }
    }
    if st.notified_version == rel.version {
        return TickAction::None;
    }
    st.notified_version = rel.version.clone();
    let _ = save_state(base, &st);
    let mut text = format!(
        "🆕 lyzbot 有新版本 {}（当前 {}），回复 /update 升级（或终端 `lyzbot update`）。",
        rel.version,
        current_version()
    );
    if !summary.trim().is_empty() {
        text.push_str("\n更新说明:\n");
        text.push_str(&summary);
    }
    TickAction::Notify(text)
}

// ───────────────────────── CLI 入口 ─────────────────────────

/// `lyzbot update ...` 子命令。返回进程退出码（--check 有新版 = 3）。
pub async fn cli_update(
    check_only: bool,
    yes: bool,
    version: Option<&str>,
    rollback: bool,
) -> Result<i32> {
    let base = crate::config::home_dir_default();
    let exe = std::env::current_exe().context("取当前 exe 路径失败")?;
    if rollback {
        rollback_exe(&exe)?;
        println!("↩️ 已回滚到备份版本 {}（重启服务后生效：lyzbot update 提示或 systemctl --user restart）", sibling(&exe, ".prev").display());
        return Ok(0);
    }
    let cfg = crate::config::Config::load().unwrap_or_else(|_| empty_cfg());
    let rel = match version {
        Some(v) => fetch_by_tag(v).await.with_context(|| format!("查 release {v} 失败"))?,
        None => fetch_latest().await.context("查最新 release 失败（GitHub API 不通？可设 LYZBOT_UPDATE_API_BASE 或走代理）")?,
    };
    let newer = is_newer(&rel.version, current_version());
    if check_only {
        println!(
            "当前 {} → 最新 {}{}",
            current_version(),
            rel.version,
            if newer { "（有新版）" } else { "（已是最新）" }
        );
        if newer && !rel.body.trim().is_empty() {
            println!("\n更新说明:\n{}", rel.body.lines().take(12).collect::<Vec<_>>().join("\n"));
        }
        // 更新缓存状态
        let mut st = load_state(&base);
        st.checked_at = now_unix();
        st.latest = rel.version.clone();
        st.body = rel.body.clone();
        st.assets = rel.assets.clone();
        let _ = save_state(&base, &st);
        return Ok(if newer && version.is_none() { 3 } else { 0 });
    }
    if version.is_none() && !newer {
        println!("已是最新版本 {}（最新 {})", current_version(), rel.version);
        return Ok(0);
    }
    if !yes {
        println!(
            "将 {} 从 {} 升级到 {}。确认？[y/N]",
            exe.display(),
            current_version(),
            rel.version
        );
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok();
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("已取消。");
            return Ok(0);
        }
    }
    let msg = apply_release(&cfg, &rel, &exe, &base).await?;
    println!("✅ {msg}");
    // 在 agent 回合里被调起（企微/QQ/微信对话让 lyzbot 自己升级）：不能立刻重启——重启会杀掉正在跑的那轮对话
    // （用户消息无回复）。改写 <data_dir>/.restart_pending，由通道进程在本轮回复发出后触发重启
    if in_agent_turn() {
        match request_restart_after_turn(&base) {
            Ok(()) => println!(
                "♻️ 已在 agent 回合中：不立即重启（避免打断本轮对话）；本轮回复发出后通道进程会自动重启服务生效。回复里请告诉用户「升级完成，回复发出后自动重启生效」。"
            ),
            Err(e) => println!("（写回合后重启标记失败: {e}，请手动重启服务）"),
        }
        return Ok(0);
    }
    // 触发重启（有已装服务时）
    match trigger_restart_all() {
        Ok(units) => println!("♻️ 正在重启服务: {}", units.join(" ")),
        Err(e) => println!("（未自动重启服务: {e}。手动重启后生效）"),
    }
    Ok(0)
}

/// 「本轮回复发出后再重启」标记文件名（<data_dir>/.restart_pending）
pub const RESTART_PENDING_FILE: &str = ".restart_pending";

/// 当前进程/工具子进程是否运行在 agent 回合里（tools.rs 给工具子进程注的 LYZBOT_IN_AGENT_TURN=1）
pub fn in_agent_turn() -> bool {
    std::env::var("LYZBOT_IN_AGENT_TURN").map(|v| v.trim() == "1").unwrap_or(false)
}

/// 写「回合后重启」标记：由通道进程在回复发出后消费（take_restart_after_turn → trigger_restart_all）
pub fn request_restart_after_turn(data_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(
        data_dir.join(RESTART_PENDING_FILE),
        serde_json::json!({"ts": now_unix()}).to_string(),
    )?;
    Ok(())
}

/// 取走「回合后重启」标记（存在 → 删除并返回 true）
pub fn take_restart_after_turn(data_dir: &Path) -> bool {
    let p = data_dir.join(RESTART_PENDING_FILE);
    if p.exists() {
        let _ = std::fs::remove_file(&p);
        true
    } else {
        false
    }
}

fn empty_cfg() -> crate::config::Config {
    crate::config::Config {
        model: crate::config::ModelCfg {
            api_base: String::new(),
            api_key: String::new(),
            model: String::new(),
            reasoning_effort: None,
            web_tools: false,
            fallback: vec![],
            providers: vec![],
            name: None,
            tier: None,
        },
        qq: None,
        wecom: None,
        weixin: None,
        supervise: None,
        db_path: None,
        tools_dir: None,
        skills_dir: None,
        context_budget: None,
        context_tokens: None,
        context_window: None,
        context_cap_tokens: None,
        context_auto: None,
        keep_recent: None,
        memory_budget: None,
        user_budget: None,
        mcp_servers: vec![],
        owners: vec![],
        max_steps: None,
        goal_max_rounds: None,
        turn_max_seconds: None,
        max_verify_nudges: None,
        curator: None,
        sandbox: None,
        selfheal: None,
        link: None,
        dashboard: None,
        approvals_mode: None,
        approve_deny: None,
        denial_breaker_threshold: None,
        approve_ttl_days: None,
        retain_tool_outputs: None,
        idle_tool_clear_minutes: None,
        away_summary_hours: None,
        extract_memories: None,
        auto_dream: None,
        auto_dream_hours: None,
        skill_review: None,
        skill_review_iters: None,
        memory_write_approval: None,
        skills_write_approval: None,
        review_max_input_tokens: None,
        review_defer: None,
        review_defer_settle_secs: None,
        review_defer_max_age_secs: None,
        update: None,
    }
}

// ───────────────────────── 单测 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyz-upd-{tag}-{:?}-{}", std::process::id(), now_unix()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn windows_backup_name_falls_back_when_prev_locked() {
        let exe = PathBuf::from("lyzbot.exe");
        // .prev 不在 → 直接用 .prev
        let b1 = pick_windows_backup(&exe, &|_| false);
        assert_eq!(b1.file_name().unwrap().to_string_lossy(), "lyzbot.exe.prev");
        // .prev 被占用（模拟：恰好 .prev 存在）→ 退到带时间戳的 .prev-<ts>
        let b2 = pick_windows_backup(&exe, &|p| p.to_string_lossy().ends_with(".prev"));
        let n2 = b2.file_name().unwrap().to_string_lossy().to_string();
        assert!(n2.starts_with("lyzbot.exe.prev-"), "{n2}");
        assert_ne!(n2, "lyzbot.exe.prev");
        // 时间戳名也“存在”时继续 -n 递增，保证拿到一个不存在的目标
        let b3 = pick_windows_backup(&exe, &|p| p.to_string_lossy().contains(".prev") && !p.to_string_lossy().ends_with("-3"));
        assert!(b3.to_string_lossy().ends_with("-3"), "{}", b3.display());
    }

    #[test]
    fn cleanup_old_prev_backups_keeps_newest_only() {
        let d = tmpdir("prevclean");
        let exe = d.join("lyzbot.exe");
        std::fs::write(&exe, b"cur").unwrap();
        std::fs::write(d.join("lyzbot.exe.prev"), b"old1").unwrap();
        std::fs::write(d.join("lyzbot.exe.prev-100"), b"old2").unwrap();
        std::fs::write(d.join("lyzbot.exe.new"), b"new").unwrap();
        let keep = d.join("lyzbot.exe.prev-200");
        std::fs::write(&keep, b"newest").unwrap();
        cleanup_old_prev_backups(&exe, &keep);
        assert!(keep.exists(), "keep 不能被清");
        assert!(!d.join("lyzbot.exe.prev").exists());
        assert!(!d.join("lyzbot.exe.prev-100").exists());
        assert!(d.join("lyzbot.exe.new").exists(), "非 .prev* 文件不能动");
        assert!(exe.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn semver_parse_and_compare() {
        assert_eq!(parse_semver("v0.5.10"), Some((0, 5, 10)));
        assert_eq!(parse_semver("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_semver("1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_semver("abc"), None);
        assert!(is_newer("0.5.11", "0.5.10"));
        assert!(!is_newer("0.5.10", "0.5.10"));
        assert!(!is_newer("0.5.9", "0.5.10"));
        assert!(!is_newer("garbage", "0.5.10"));
    }

    #[test]
    fn asset_names_per_platform() {
        assert_eq!(asset_name_for("linux", "x64", "0.5.11"), "lyzbot-linux-x64-0.5.11.tar.gz");
        assert_eq!(asset_name_for("linux", "arm64", "0.5.11"), "lyzbot-linux-arm64-0.5.11.tar.gz");
        assert_eq!(asset_name_for("linux", "x64", "v0.5.11"), "lyzbot-linux-x64-0.5.11.tar.gz");
        assert_eq!(asset_name_for("macos", "x64", "0.5.11"), "lyzbot-macos-universal-0.5.11.zip");
        assert_eq!(asset_name_for("macos", "arm64", "0.5.11"), "lyzbot-macos-universal-0.5.11.zip");
        assert_eq!(asset_name_for("windows", "x64", "0.5.11"), "lyzbot-windows-x64-0.5.11.zip");
        assert_eq!(asset_name_for("windows", "arm64", "0.5.11"), "lyzbot-windows-arm64-0.5.11.zip");
        // 当前编译目标必须是 x64 或 arm64（CI 只出这两种）
        assert!(matches!(arch_here(), "x64" | "arm64"));
    }

    #[test]
    fn mirror_templates() {
        assert_eq!(
            mirror_url("https://gh-proxy.com/{url}", "https://github.com/x/y", "f.tgz"),
            "https://gh-proxy.com/https://github.com/x/y"
        );
        assert_eq!(
            mirror_url("https://m.example.com/files/{filename}", "https://github.com/x/y", "f.tgz"),
            "https://m.example.com/files/f.tgz"
        );
        assert_eq!(
            mirror_url("https://m.example.com/", "https://github.com/x/y", "f.tgz"),
            "https://m.example.com/https://github.com/x/y"
        );
    }

    #[test]
    fn parse_release_json_with_digest() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
              "tag_name": "v0.5.11",
              "body": "notes",
              "assets": [
                {"name":"lyzbot-linux-x64-0.5.11.tar.gz","browser_download_url":"https://github.com/a/b/releases/download/v0.5.11/lyzbot-linux-x64-0.5.11.tar.gz","size":123,"digest":"sha256:abcd"},
                {"name":""}
              ]
            }"#,
        )
        .unwrap();
        let r = parse_release(&v).unwrap();
        assert_eq!(r.version, "0.5.11");
        assert_eq!(r.assets.len(), 1);
        assert_eq!(r.assets[0].digest.as_deref(), Some("sha256:abcd"));
        assert!(r.body.contains("notes"));
    }

    #[test]
    fn sha256_and_digest_verify() {
        let d = tmpdir("sha");
        let f = d.join("a.bin");
        std::fs::write(&f, b"hello").unwrap();
        let hex = sha256_file(&f).unwrap();
        assert_eq!(
            hex,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        verify_digest(&f, Some(&format!("sha256:{hex}"))).unwrap();
        verify_digest(&f, None).unwrap();
        assert!(verify_digest(&f, Some("sha256:deadbeef")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_binary_swap_and_rollback() {
        let d = tmpdir("swap");
        let exe = d.join("lyzbot");
        let newb = d.join("newbin");
        std::fs::write(&exe, b"OLD").unwrap();
        std::fs::write(&newb, b"NEW").unwrap();
        install_binary(&newb, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW");
        assert_eq!(std::fs::read(d.join("lyzbot.prev")).unwrap(), b"OLD");
        assert!(!d.join("lyzbot.new").exists());
        rollback_exe(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"OLD");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn due_and_lock_and_state() {
        assert!(is_due(0, 24, 1000));
        assert!(!is_due(1000, 24, 1000 + 3600));
        assert!(is_due(1000, 24, 1000 + 24 * 3600));
        assert!(is_due(2000, 24, 1000)); // 时钟回拨当过期
        assert!(!is_due(0, 0, 99999)); // 0 = 关

        let d = tmpdir("lock");
        let g = acquire_lock(&d).unwrap();
        assert!(acquire_lock(&d).is_none(), "二次加锁必须失败");
        drop(g);
        assert!(acquire_lock(&d).is_some(), "释放后可再拿");

        let mut st = CheckState::default();
        st.checked_at = 42;
        st.latest = "0.5.11".into();
        save_state(&d, &st).unwrap();
        let got = load_state(&d);
        assert_eq!(got.checked_at, 42);
        assert_eq!(got.latest, "0.5.11");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_binary_nested() {
        let d = tmpdir("find");
        let sub = d.join("lyzbot-linux-x64/bin");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("lyzbot"), b"X").unwrap();
        assert_eq!(find_binary(&d, "lyzbot"), Some(sub.join("lyzbot")));
        assert_eq!(find_binary(&d, "nope"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_tools_copies_py_and_fills_missing_json_only() {
        let d = tmpdir("synctools");
        let ext = d.join("extract").join("lyzbot-linux-x64");
        std::fs::create_dir_all(ext.join("tools")).unwrap();
        std::fs::create_dir_all(ext.join("templates").join("tools")).unwrap();
        std::fs::write(ext.join("tools").join("a.py"), b"NEW_A").unwrap();
        std::fs::write(ext.join("tools").join("readme.txt"), b"skip").unwrap();
        std::fs::write(ext.join("templates").join("tools").join("t1.json"), b"{\"t\":1}").unwrap();
        std::fs::write(ext.join("templates").join("tools").join("t2.json"), b"{\"t\":2}").unwrap();
        let dest = d.join("tools");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("a.py"), b"OLD_A").unwrap();
        std::fs::write(dest.join("t1.json"), b"MINE").unwrap();
        let (py, js) = sync_tools_from_extract(&d.join("extract"), &dest).unwrap();
        assert_eq!((py, js), (1, 1), "只复制 .py、只补缺失 json");
        assert_eq!(std::fs::read(dest.join("a.py")).unwrap(), b"NEW_A");
        assert_eq!(std::fs::read(dest.join("t1.json")).unwrap(), b"MINE", "已有 json 不覆盖");
        assert_eq!(std::fs::read(dest.join("t2.json")).unwrap(), b"{\"t\":2}");
        assert!(!dest.join("readme.txt").exists(), "非 .py 不复制");
        // 老资产没有 tools 目录 → (0, 0)
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(sync_tools_from_extract(&empty, &dest).unwrap(), (0, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_state_ack_roundtrip() {
        let d = tmpdir("ackstate");
        // 模拟 apply_release 写下的状态：to=当前版本，未确认
        let st = InstallState { from: "0.5.0".into(), to: current_version().into(), ts: now_unix(), ..Default::default() };
        save_install_state(&d, &st).unwrap();
        let got = load_install_state(&d);
        assert_eq!((got.to.as_str(), got.acked_at, got.notified), (current_version(), None, false));
        // mark_started → 记 ack
        mark_started(&d);
        let got = load_install_state(&d);
        assert!(got.acked_at.is_some(), "应写入 acked_at");
        // 再调用不覆盖
        let first = got.acked_at;
        mark_started(&d);
        assert_eq!(load_install_state(&d).acked_at, first);
        // 版本不匹配（rollback 场景）不 ack
        let st2 = InstallState { from: "x".into(), to: "9.9.9".into(), ts: now_unix(), ..Default::default() };
        save_install_state(&d, &st2).unwrap();
        mark_started(&d);
        assert!(load_install_state(&d).acked_at.is_none());
        // 旧格式（无 acked_at/notified 字段）也能读
        std::fs::write(install_state_path(&d), r#"{"from":"0.5.0","to":"0.6.0","ts":1}"#).unwrap();
        let got = load_install_state(&d);
        assert_eq!(got.to, "0.6.0");
        assert!(got.acked_at.is_none());
        assert!(!got.notified);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn tick_warns_once_when_upgrade_unacked_and_version_mismatch() {
        std::env::set_var("LYZBOT_UPDATE_CHECK_HOURS", "0");
        let d = tmpdir("tickack");
        // install_state：装的是 9.9.9（≠ 当前运行版本）且未确认、刚装（<600s）→ 版本不匹配即视为 stale
        let st = InstallState { from: current_version().into(), to: "9.9.9".into(), ts: now_unix(), ..Default::default() };
        save_install_state(&d, &st).unwrap();
        let cfg = empty_cfg();
        let a = tick(&cfg, &d).await;
        match a {
            TickAction::Notify(t) => {
                assert!(t.contains("9.9.9"), "{t}");
                assert!(t.contains("没有进程确认"), "{t}");
            }
            _ => panic!("应返回 Notify"),
        }
        // 只提醒一次
        match tick(&cfg, &d).await {
            TickAction::None => {}
            _ => panic!("第二次不该再提醒"),
        }
        std::env::remove_var("LYZBOT_UPDATE_CHECK_HOURS");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn tick_no_warn_when_acked_or_recent() {
        std::env::set_var("LYZBOT_UPDATE_CHECK_HOURS", "0");
        let d = tmpdir("tickack2");
        let cfg = empty_cfg();
        // 未确认但刚装（to=当前版本，<600s）→ 不提醒
        let st = InstallState { from: "0.5.0".into(), to: current_version().into(), ts: now_unix(), ..Default::default() };
        save_install_state(&d, &st).unwrap();
        assert!(matches!(tick(&cfg, &d).await, TickAction::None));
        // 已确认 → 不提醒
        mark_started(&d);
        assert!(load_install_state(&d).acked_at.is_some());
        assert!(matches!(tick(&cfg, &d).await, TickAction::None));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 回合后重启标记：写→读到→取一次就没了（幂等/一次性）；in_agent_turn 按 env 判定
    #[test]
    fn restart_after_turn_marker_roundtrip() {
        let d = tmpdir("rtmark");
        assert!(!take_restart_after_turn(&d), "没标记时不触发");
        request_restart_after_turn(&d).unwrap();
        assert!(d.join(RESTART_PENDING_FILE).exists());
        assert!(take_restart_after_turn(&d), "标记在 → 触发一次");
        assert!(!take_restart_after_turn(&d), "取走后再问就没有了");
        // env 判定
        std::env::remove_var("LYZBOT_IN_AGENT_TURN");
        assert!(!in_agent_turn());
        std::env::set_var("LYZBOT_IN_AGENT_TURN", "1");
        assert!(in_agent_turn());
        std::env::remove_var("LYZBOT_IN_AGENT_TURN");
        let _ = std::fs::remove_dir_all(&d);
    }
}
