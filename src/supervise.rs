//! `lyzbot supervise`：多角色进程监督器（跨平台，无需管理员权限）。
//!
//! 拉起并守护一组 lyzbot 子命令角色（`[supervise] roles = ["serve --bind ...", "wecom"]`，
//! 缺省按配置里已启用的通道推导：qq / wecom / weixin）：
//! - 子进程 stdout/stderr 落 `<data_dir>/logs/<role>.log`（追加）；
//! - 异常退出按退避重启（1/5/15/30/60 秒；稳定运行 ≥60 秒后重置）；
//! - 每次 start/exit/restart/stop 以 JSON 行写 `<data_dir>/logs/supervise.events.jsonl`；
//! - 状态写 `<data_dir>/supervise.json`（supervisor pid + 各角色 pid/重启次数/最近退出），
//!   每 ≤2 秒刷新一次 updated_at 作为存活心跳（Windows 上无法 kill(pid,0)，靠心跳判活）；
//! - 控制文件 `<data_dir>/supervise.ctrl`：`restart` = 重启全部子进程（升级换 exe 后生效，
//!   不用杀 supervisor 自身）；`stop` = 停子进程并退出。
//!
//! 子命令：run（默认，前台）/ start（分离启动，升级脚本/任务计划用）/ stop / restart / status。

use crate::config::Config;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const POLL_MS: u64 = 500;
/// 连续快速失败（运行 < QUICK_RUN_SECS 就退出）的退避序列（秒）
pub const BACKOFFS: &[u64] = &[1, 5, 15, 30, 60];
/// 运行超过这个秒数视为稳定，重置快速失败计数
pub const QUICK_RUN_SECS: u64 = 60;
/// 心跳阈值：supervise.json 多久没刷新视为监督器已死
pub const ALIVE_WINDOW_SECS: u64 = 30;

// ───────────────────────── 路径 ─────────────────────────

pub fn logs_dir(base: &Path) -> PathBuf {
    base.join("logs")
}
pub fn state_path(base: &Path) -> PathBuf {
    base.join("supervise.json")
}
pub fn ctrl_path(base: &Path) -> PathBuf {
    base.join("supervise.ctrl")
}
pub fn events_path(base: &Path) -> PathBuf {
    logs_dir(base).join("supervise.events.jsonl")
}

// ───────────────────────── 角色解析（纯函数） ─────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct RoleSpec {
    /// 角色名（第一个 token，用于日志/状态/事件）
    pub name: String,
    /// 传给 `lyzbot` 的参数（即整条角色命令的 split_whitespace）
    pub args: Vec<String>,
}

/// 把一条角色命令（如 `"serve --bind 127.0.0.1:8820"` 或 `"wecom"`）解析成 RoleSpec。
/// 角色名取子命令（跳过前置 `--profile <名>` / `-p <名>`）——否则 `--profile wecom wecom`
/// 这类角色的日志全挤到 `--profile.log`、`logs/wecom.log` 反而不再更新
pub fn parse_role(raw: &str) -> Option<RoleSpec> {
    let args: Vec<String> = raw.split_whitespace().map(|s| s.to_string()).collect();
    let mut i = 0;
    while i + 1 < args.len() && (args[i] == "--profile" || args[i] == "-p") {
        i += 2;
    }
    let name = args.get(i).cloned().or_else(|| args.first().cloned())?;
    Some(RoleSpec { name, args })
}

/// 日志文件名安全化（角色名/参数里可能有冒号斜杠）
fn sanitize(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

/// 从配置推导角色列表：[supervise].roles 优先；否则按已配置的通道（qq/wecom/weixin）
pub fn roles_from_cfg(cfg: &Config) -> Vec<RoleSpec> {
    if let Some(sv) = &cfg.supervise {
        if let Some(rs) = &sv.roles {
            let v: Vec<RoleSpec> = rs.iter().filter_map(|s| parse_role(s)).collect();
            if !v.is_empty() {
                return v;
            }
        }
    }
    let mut v = Vec::new();
    if cfg.qq.is_some() {
        v.push("qq".to_string());
    }
    if cfg.wecom.is_some() {
        v.push("wecom".to_string());
    }
    if cfg.weixin.is_some() {
        v.push("weixin".to_string());
    }
    v.iter().filter_map(|s| parse_role(s)).collect()
}

/// 第 n 次连续快速失败后的重启延迟（秒）：1,5,15,30,60,60...
pub fn backoff_delay(quick_failures: usize) -> u64 {
    let i = quick_failures.saturating_sub(1).min(BACKOFFS.len() - 1);
    BACKOFFS[i]
}

// ───────────────────────── 状态 / 事件 / 控制文件 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RoleInfo {
    pub name: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub restarts: u32,
    #[serde(default)]
    pub last_exit_at: Option<u64>,
    #[serde(default)]
    pub last_exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SuperviseState {
    #[serde(default)]
    pub supervisor_pid: u32,
    #[serde(default)]
    pub started_at: u64,
    /// 心跳：监督器每 ≤2 秒刷新
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub roles: Vec<RoleInfo>,
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_state(base: &Path) -> Option<SuperviseState> {
    std::fs::read_to_string(state_path(base))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_state(base: &Path, st: &SuperviseState) -> Result<()> {
    std::fs::create_dir_all(base)?;
    let tmp = base.join(format!(".supervise.json.tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
    std::fs::rename(&tmp, state_path(base))?;
    Ok(())
}

/// 监督器是否在运行：状态文件心跳新鲜（≤30s）+（unix）pid 存活
pub fn supervisor_alive(base: &Path) -> bool {
    let Some(st) = load_state(base) else {
        return false;
    };
    if now_unix().saturating_sub(st.updated_at) > ALIVE_WINDOW_SECS {
        return false;
    }
    #[cfg(unix)]
    {
        return st.supervisor_pid > 0 && unsafe { libc::kill(st.supervisor_pid as i32, 0) } == 0;
    }
    #[cfg(not(unix))]
    {
        st.supervisor_pid > 0
    }
}

/// 写控制文件（restart / stop）
pub fn write_ctrl(base: &Path, cmd: &str) -> Result<()> {
    std::fs::create_dir_all(base)?;
    let tmp = base.join(format!(".supervise.ctrl.tmp{}", std::process::id()));
    std::fs::write(&tmp, format!("{cmd}\n"))?;
    std::fs::rename(&tmp, ctrl_path(base))?;
    Ok(())
}

fn append_event(base: &Path, role: &str, event: &str, pid: Option<u32>, code: Option<i32>, note: &str) {
    let p = events_path(base);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut e = serde_json::json!({
        "ts": now_unix(),
        "event": event,
        "role": role,
    });
    if let Some(pid) = pid {
        e["pid"] = serde_json::json!(pid);
    }
    if let Some(code) = code {
        e["code"] = serde_json::json!(code);
    }
    if !note.is_empty() {
        e["note"] = serde_json::json!(note);
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .and_then(|mut f| writeln!(f, "{e}"));
}

// ───────────────────────── 监督循环 ─────────────────────────

struct RoleRt {
    spec: RoleSpec,
    child: Option<Child>,
    started_at: u64,
    started_instant: Option<Instant>,
    restarts: u32,
    quick_failures: usize,
    last_exit_at: Option<u64>,
    last_exit_code: Option<i32>,
    next_spawn_at: Option<Instant>,
}

impl RoleRt {
    fn info(&self) -> RoleInfo {
        RoleInfo {
            name: self.spec.name.clone(),
            pid: self.child.as_ref().map(|c| c.id()),
            started_at: self.started_at,
            restarts: self.restarts,
            last_exit_at: self.last_exit_at,
            last_exit_code: self.last_exit_code,
        }
    }
}

/// 把监督器所处 profile / 数据目录传给子进程。
/// `lyzbot --profile suptest supervise start` 的子进程若不继承 `LYZBOT_PROFILE`，
/// 会回落到 sticky/default profile —— 等于拿默认 profile 的**真实通道凭据**起 qq/wecom
/// （两个进程抢同一企微长连接）。角色 args 里自带的 `--profile <名>` 优先级更高（CLI > env）。
fn apply_profile_env(cmd: &mut Command, prof: &str, base: &Path) {
    // 数据目录锚定到监督器解析出的 base（不让子进程自己推断/粘性回落到别处）
    cmd.env("LYZBOT_HOME", base);
    if let Some(p) = crate::config::valid_profile_name(prof) {
        cmd.env("LYZBOT_PROFILE", p);
    } else {
        cmd.env_remove("LYZBOT_PROFILE");
        cmd.env_remove("LYZBOT_PROFILE_NAME");
    }
}

fn spawn_role(base: &Path, exe: &Path, r: &mut RoleRt) {
    let logp = logs_dir(base).join(format!("{}.log", sanitize(&r.spec.name)));
    let _ = std::fs::create_dir_all(logs_dir(base));
    let mut cmd = Command::new(exe);
    cmd.args(&r.spec.args).stdin(Stdio::null());
    apply_profile_env(&mut cmd, &crate::config::profile(), base);
    match std::fs::OpenOptions::new().create(true).append(true).open(&logp) {
        Ok(f) => {
            match f.try_clone() {
                Ok(f2) => {
                    cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
                }
                Err(_) => {
                    cmd.stdout(Stdio::from(f));
                }
            }
        }
        Err(e) => {
            append_event(base, &r.spec.name, "log-open-fail", None, None, &e.to_string());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.spawn() {
        Ok(ch) => {
            let pid = ch.id();
            r.child = Some(ch);
            r.started_at = now_unix();
            r.started_instant = Some(Instant::now());
            r.next_spawn_at = None;
            append_event(base, &r.spec.name, "start", Some(pid), None, "");
        }
        Err(e) => {
            r.child = None;
            r.last_exit_at = Some(now_unix());
            r.last_exit_code = None;
            r.quick_failures += 1;
            let d = backoff_delay(r.quick_failures);
            r.next_spawn_at = Some(Instant::now() + Duration::from_secs(d));
            append_event(base, &r.spec.name, "spawn-fail", None, None, &format!("{e}（{d}s 后重试）"));
            crate::incidents::record_spawn_fail(base, &r.spec.name, &format!("{e}"));
        }
    }
}

fn kill_all(base: &Path, rs: &mut [RoleRt], why: &str) {
    for r in rs.iter_mut() {
        if let Some(mut ch) = r.child.take() {
            let pid = ch.id();
            let _ = ch.kill();
            let _ = ch.wait();
            append_event(base, &r.spec.name, "killed", Some(pid), None, why);
            r.last_exit_at = Some(now_unix());
        }
    }
}

async fn stop_or_sig() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// 前台运行监督循环
async fn run_loop(base: &Path, roles: Vec<RoleSpec>) -> Result<()> {
    std::fs::create_dir_all(logs_dir(base))?;
    if supervisor_alive(base) {
        bail!("已有 supervise 在运行（pid {}），先 `lyzbot supervise stop`", load_state(base).map(|s| s.supervisor_pid).unwrap_or(0));
    }
    let exe = std::env::current_exe().context("取当前 exe 路径失败")?;
    let _ = std::fs::remove_file(ctrl_path(base));
    let sup_started = now_unix();
    crate::incidents::spawn_hang_watchdog("supervise");
    let mut rt: Vec<RoleRt> = roles
        .into_iter()
        .map(|spec| RoleRt {
            spec,
            child: None,
            started_at: 0,
            started_instant: None,
            restarts: 0,
            quick_failures: 0,
            last_exit_at: None,
            last_exit_code: None,
            next_spawn_at: None,
        })
        .collect();
    for r in rt.iter_mut() {
        spawn_role(base, &exe, r);
    }
    let beat = |rs: &[RoleRt]| -> SuperviseState {
        SuperviseState {
            supervisor_pid: std::process::id(),
            started_at: sup_started,
            updated_at: now_unix(),
            roles: rs.iter().map(|r| r.info()).collect(),
        }
    };
    let _ = save_state(base, &beat(&rt));
    tracing::info!("supervise 启动 pid={} 角色: {}", std::process::id(), rt.iter().map(|r| r.spec.name.clone()).collect::<Vec<_>>().join(", "));
    let mut last_beat = Instant::now();
    loop {
        tokio::select! {
            _ = stop_or_sig() => {
                kill_all(base, &mut rt, "supervisor-signal");
                append_event(base, "-", "supervisor-stop", Some(std::process::id()), None, "signal");
                let _ = std::fs::remove_file(state_path(base));
                let _ = std::fs::remove_file(ctrl_path(base));
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(POLL_MS)) => {}
        }
        // 控制文件
        if let Ok(c) = std::fs::read_to_string(ctrl_path(base)) {
            let _ = std::fs::remove_file(ctrl_path(base));
            match c.trim() {
                "stop" => {
                    kill_all(base, &mut rt, "supervisor-stop");
                    append_event(base, "-", "supervisor-stop", Some(std::process::id()), None, "ctrl");
                    let _ = std::fs::remove_file(state_path(base));
                    return Ok(());
                }
                "restart" => {
                    kill_all(base, &mut rt, "supervisor-restart");
                    append_event(base, "-", "supervisor-restart", Some(std::process::id()), None, "ctrl");
                    for r in rt.iter_mut() {
                        r.quick_failures = 0;
                        r.next_spawn_at = None;
                        r.restarts += 1;
                        spawn_role(base, &exe, r);
                    }
                    let _ = save_state(base, &beat(&rt));
                    last_beat = Instant::now();
                }
                other => {
                    append_event(base, "-", "ctrl-unknown", None, None, other);
                }
            }
        }
        let mut changed = false;
        for r in rt.iter_mut() {
            if let Some(ch) = r.child.as_mut() {
                match ch.try_wait() {
                    Ok(Some(status)) => {
                        let pid = ch.id();
                        let uptime = r.started_instant.map(|i| i.elapsed().as_secs()).unwrap_or(0);
                        let code = status.code();
                        r.child = None;
                        r.last_exit_at = Some(now_unix());
                        r.last_exit_code = code;
                        r.restarts += 1;
                        if uptime >= QUICK_RUN_SECS {
                            r.quick_failures = 0;
                        } else {
                            r.quick_failures += 1;
                        }
                        let d = backoff_delay(r.quick_failures);
                        r.next_spawn_at = Some(Instant::now() + Duration::from_secs(d));
                        append_event(base, &r.spec.name, "exit", Some(pid), code, &format!("uptime={uptime}s 将于 {d}s 后重启"));
                        if uptime < QUICK_RUN_SECS {
                            // 快速退出 = 疑似 crash-loop，记 incident（聚合去重后不会刷屏）
                            crate::incidents::record_crash_loop(base, &r.spec.name, code, uptime, r.quick_failures);
                        }
                        changed = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        append_event(base, &r.spec.name, "wait-err", None, None, &e.to_string());
                    }
                }
            }
            if r.child.is_none() {
                let due = r.next_spawn_at.map(|t| Instant::now() >= t).unwrap_or(true);
                if due {
                    spawn_role(base, &exe, r);
                    changed = true;
                }
            }
        }
        if changed || last_beat.elapsed().as_secs() >= 1 {
            let _ = save_state(base, &beat(&rt));
            last_beat = Instant::now();
        }
    }
}

// ───────────────────────── CLI 入口 ─────────────────────────

fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().context("取当前 exe 路径失败")
}

/// `lyzbot supervise`（默认）：前台运行
pub async fn cli_run() -> Result<()> {
    let base = crate::config::home_dir_default();
    let cfg = crate::config::Config::load()?;
    let roles = roles_from_cfg(&cfg);
    if roles.is_empty() {
        bail!("没有可守护的角色：在 config.toml 加 [supervise] roles = [\"serve --bind 127.0.0.1:8820\", \"wecom\"]（或配置 [qq]/[wecom]/[weixin] 通道）");
    }
    run_loop(&base, roles).await
}

/// `lyzbot supervise start`：分离启动（后台无窗口；升级脚本/任务计划/开机项用）
pub async fn cli_start() -> Result<()> {
    let base = crate::config::home_dir_default();
    let cfg = crate::config::Config::load()?;
    let roles = roles_from_cfg(&cfg);
    if roles.is_empty() {
        bail!("没有可守护的角色：在 config.toml 加 [supervise] roles = [...]（或配置通道）");
    }
    if supervisor_alive(&base) {
        println!("supervise 已在运行（pid {}）", load_state(&base).map(|s| s.supervisor_pid).unwrap_or(0));
        return print_status(&base);
    }
    std::fs::create_dir_all(logs_dir(&base))?;
    let logp = logs_dir(&base).join("supervise.log");
    let f = std::fs::OpenOptions::new().create(true).append(true).open(&logp)?;
    let f2 = f.try_clone()?;
    let mut cmd = Command::new(current_exe()?);
    cmd.arg("supervise").stdin(Stdio::null()).stdout(Stdio::from(f)).stderr(Stdio::from(f2));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    let ch = cmd.spawn().context("启动 supervise 失败")?;
    println!("已启动 supervise（分离进程 pid {}），等待状态文件…", ch.id());
    // 等状态文件出现且心跳新鲜
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if supervisor_alive(&base) {
            println!("✅ supervise 已就绪");
            return print_status(&base);
        }
    }
    bail!("supervise 启动后 15s 内没有写出状态（看 {}）", logp.display())
}

/// `lyzbot supervise stop`：让监督器停掉子进程并退出
pub async fn cli_stop() -> Result<()> {
    let base = crate::config::home_dir_default();
    if !supervisor_alive(&base) {
        println!("supervise 没在运行");
        return Ok(());
    }
    write_ctrl(&base, "stop")?;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !supervisor_alive(&base) {
            println!("⛔ supervise 已停止");
            return Ok(());
        }
    }
    bail!("supervise 15s 内没有退出（看 {}）", events_path(&base).display())
}

/// `lyzbot supervise restart`：让监督器重启全部子进程（不动 supervisor 自身）
pub async fn cli_restart() -> Result<()> {
    let base = crate::config::home_dir_default();
    if !supervisor_alive(&base) {
        bail!("supervise 没在运行：先 `lyzbot supervise start`（或任务计划拉起）");
    }
    let old: Vec<Option<u32>> = load_state(&base).map(|s| s.roles.iter().map(|r| r.pid).collect()).unwrap_or_default();
    write_ctrl(&base, "restart")?;
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Some(st) = load_state(&base) {
            let fresh = st.updated_at >= now_unix().saturating_sub(2);
            let newpids: Vec<Option<u32>> = st.roles.iter().map(|r| r.pid).collect();
            let all_up = st.roles.iter().all(|r| r.pid.is_some());
            if fresh && all_up && newpids != old {
                println!("♻️ 已重启角色: {}", st.roles.iter().map(|r| format!("{}(pid {})", r.name, r.pid.unwrap_or(0))).collect::<Vec<_>>().join(" "));
                return Ok(());
            }
        }
    }
    bail!("20s 内没看到角色重启（看 {}）", events_path(&base).display())
}

/// `lyzbot supervise status`
pub fn cli_status() -> Result<()> {
    let base = crate::config::home_dir_default();
    print_status(&base)
}

fn print_status(base: &Path) -> Result<()> {
    let alive = supervisor_alive(base);
    match load_state(base) {
        Some(st) => {
            let age = now_unix().saturating_sub(st.updated_at);
            println!(
                "supervise: {}（pid {}，启动 {}，心跳 {}s 前）",
                if alive { "运行中" } else { "状态过期/已停" },
                st.supervisor_pid,
                fmt_ts(st.started_at),
                age
            );
            for r in &st.roles {
                println!(
                    "  {:<10} pid={:<7} 启动 {}  重启 {} 次  最近退出 {}",
                    r.name,
                    r.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
                    fmt_ts(r.started_at),
                    r.restarts,
                    r.last_exit_at
                        .map(|t| format!("{} (code {})", fmt_ts(t), r.last_exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())))
                        .unwrap_or_else(|| "-".into())
                );
                println!("  日志: {}", logs_dir(base).join(format!("{}.log", sanitize(&r.name))).display());
            }
        }
        None => println!("supervise: 未运行（无 {}）", state_path(base).display()),
    }
    // 最近事件
    if let Ok(txt) = std::fs::read_to_string(events_path(base)) {
        let lines: Vec<&str> = txt.lines().collect();
        if !lines.is_empty() {
            println!("最近事件:");
            for l in lines.iter().rev().take(8).rev() {
                println!("  {l}");
            }
        }
    }
    Ok(())
}

/// 简易本地时间显示（unix 秒 → "YYYY-MM-DD HH:MM:SS 本地/UTC"——这里直接给 UTC 避免时区依赖）
fn fmt_ts(ts: u64) -> String {
    if ts == 0 {
        return "-".into();
    }
    let secs = ts;
    // 简化 UTC → 日期（不引入 chrono；够 status 读）
    let days = secs / 86400;
    let rem = secs % 86400;
    // civil_from_days (Howard Hinnant)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

// ───────────────────────── 测试 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyzbot-supervise-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parse_role_basic() {
        let r = parse_role("serve --bind 127.0.0.1:8820 --nodes").unwrap();
        assert_eq!(r.name, "serve");
        assert_eq!(r.args, vec!["serve", "--bind", "127.0.0.1:8820", "--nodes"]);
        // --profile <名> <子命令>：角色名应取子命令，日志文件才是 <子命令>.log
        let r = parse_role("--profile wecom wecom").unwrap();
        assert_eq!(r.name, "wecom");
        assert_eq!(r.args, vec!["--profile", "wecom", "wecom"]);
        let r2 = parse_role("-p work qq").unwrap();
        assert_eq!(r2.name, "qq");
        let r = parse_role("  wecom  ").unwrap();
        assert_eq!(r.name, "wecom");
        assert_eq!(r.args, vec!["wecom"]);
        assert!(parse_role("   ").is_none());
    }

    #[test]
    fn apply_profile_env_propagates_profile_and_home() {
        let base = Path::new("/tmp/lyzbot-root/profiles/suptest");
        let get = |c: &mut Command| -> std::collections::HashMap<String, Option<String>> {
            c.get_envs()
                .map(|(k, v)| (k.to_string_lossy().to_string(), v.map(|v| v.to_string_lossy().to_string())))
                .collect()
        };
        // 具名 profile：子进程拿到 LYZBOT_PROFILE + LYZBOT_HOME
        let mut cmd = Command::new("true");
        apply_profile_env(&mut cmd, "suptest", base);
        let e = get(&mut cmd);
        assert_eq!(e.get("LYZBOT_PROFILE").and_then(|v| v.clone()).as_deref(), Some("suptest"));
        assert_eq!(
            e.get("LYZBOT_HOME").and_then(|v| v.clone()).as_deref(),
            Some("/tmp/lyzbot-root/profiles/suptest")
        );
        // default profile：不设 LYZBOT_PROFILE，只锚定 HOME
        let mut cmd2 = Command::new("true");
        apply_profile_env(&mut cmd2, "", base);
        let e2 = get(&mut cmd2);
        // env_remove 后 get_envs 仍可能列出 key（值为 None），只要求“没有值”
        assert!(!e2.get("LYZBOT_PROFILE").map(|v| v.is_some()).unwrap_or(false));
        assert_eq!(
            e2.get("LYZBOT_HOME").and_then(|v| v.clone()).as_deref(),
            Some("/tmp/lyzbot-root/profiles/suptest")
        );
        // 显式 default：继承来的 LYZBOT_PROFILE 要清掉（不能漏给子进程）
        let mut cmd3 = Command::new("true");
        cmd3.env("LYZBOT_PROFILE", "leak");
        apply_profile_env(&mut cmd3, "", base);
        let e3 = get(&mut cmd3);
        assert!(!e3.get("LYZBOT_PROFILE").map(|v| v.is_some()).unwrap_or(false));
    }

    #[test]
    fn roles_from_cfg_explicit_and_derived() {
        let mk = |toml_s: &str| -> Config { toml::from_str(toml_s).unwrap() };
        // 显式 [supervise] roles 优先
        let c = mk("[model]\napi_base='x'\napi_key='k'\nmodel='m'\n[qq]\napp_id='a'\nclient_secret='s'\n[supervise]\nroles = [\"serve --bind 127.0.0.1:8820\", \"wecom\"]\n");
        let rs = roles_from_cfg(&c);
        assert_eq!(rs.len(), 2);
        assert_eq!(rs[0].name, "serve");
        assert_eq!(rs[1].name, "wecom");
        // 没写 roles → 按通道推导（qq 已配 + wecom 配了也算）
        let c2 = mk("[model]\napi_base='x'\napi_key='k'\nmodel='m'\n[qq]\napp_id='a'\nclient_secret='s'\n");
        let rs2 = roles_from_cfg(&c2);
        assert_eq!(rs2.iter().map(|r| r.name.clone()).collect::<Vec<_>>(), vec!["qq"]);
        // 都没有 → 空
        let c3 = mk("[model]\napi_base='x'\napi_key='k'\nmodel='m'\n");
        assert!(roles_from_cfg(&c3).is_empty());
    }

    #[test]
    fn backoff_sequence() {
        assert_eq!(backoff_delay(1), 1);
        assert_eq!(backoff_delay(2), 5);
        assert_eq!(backoff_delay(3), 15);
        assert_eq!(backoff_delay(4), 30);
        assert_eq!(backoff_delay(5), 60);
        assert_eq!(backoff_delay(9), 60);
        assert_eq!(backoff_delay(0), 1);
    }

    #[test]
    fn state_roundtrip_and_alive() {
        let d = tmpdir("state");
        let st = SuperviseState {
            supervisor_pid: 4242,
            started_at: 100,
            updated_at: 200,
            roles: vec![RoleInfo { name: "wecom".into(), pid: Some(9), started_at: 100, restarts: 2, last_exit_at: Some(150), last_exit_code: Some(0) }],
        };
        save_state(&d, &st).unwrap();
        assert_eq!(load_state(&d).unwrap(), st);
        // 心跳新鲜但 pid 明显无效（unix kill(0) 失败）→ 判死
        assert!(!supervisor_alive(&d));
        // 心跳过期 → 判死
        let mut st2 = st.clone();
        st2.updated_at = now_unix().saturating_sub(ALIVE_WINDOW_SECS + 5);
        save_state(&d, &st2).unwrap();
        assert!(!supervisor_alive(&d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ctrl_write_and_consume() {
        let d = tmpdir("ctrl");
        write_ctrl(&d, "restart").unwrap();
        assert_eq!(std::fs::read_to_string(ctrl_path(&d)).unwrap().trim(), "restart");
        assert!(supervisor_alive(&d) == false);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn event_jsonl_appends() {
        let d = tmpdir("events");
        append_event(&d, "wecom", "start", Some(123), None, "");
        append_event(&d, "wecom", "exit", Some(123), Some(1), "uptime=2s");
        let txt = std::fs::read_to_string(events_path(&d)).unwrap();
        let lines: Vec<&str> = txt.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v["event"], "exit");
        assert_eq!(v["code"], 1);
        assert_eq!(v["role"], "wecom");
        let _ = std::fs::remove_dir_all(&d);
    }
}
