//! `lyzbot service ...`：管理 macOS LaunchAgent（用户级常驻，无需 sudo）。
//!
//! 生成的 plist 放 ~/Library/LaunchAgents/com.lyzbot.<name>.plist，
//! 日志写 ~/Library/Logs/lyzbot/<name>.{out,err}.log。
//! 关键点（macOS 踩坑）：
//! - launchd 不读 .zshrc → PATH 必须写进 plist（否则 python3/node/git 找不到）
//! - ProcessType=Background 降 CPU/IO 优先级，适合常驻 agent
//! - KeepAlive 用 SuccessfulExit=false：正常退出不复活，异常崩溃才重启；
//!   ThrottleInterval=10 防配置错误时死循环
//! - 换二进制后要 launchctl kickstart -k 或重新 bootstrap 才生效
//!
//! 非 macOS 平台：install/uninstall 直接报错提示；status/logs 只读文件也给出提示。

use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;

use crate::config;

/// 支持的常驻通道（service install 的 --channel 取值）
pub const CHANNELS: &[&str] = &["qq", "wecom", "weixin"];

pub fn is_macos() -> bool {
    cfg!(target_os = "macos")
}

pub fn is_linux() -> bool {
    cfg!(target_os = "linux")
}

/// Linux: ~/.config/systemd/user
pub fn systemd_user_dir() -> PathBuf {
    config::home().join(".config").join("systemd").join("user")
}

/// Linux 文件日志目录（journald 之外也落文件）：~/.local/state/lyzbot/logs
pub fn linux_logs_dir() -> PathBuf {
    config::home().join(".local").join("state").join("lyzbot").join("logs")
}

/// systemd user unit 名：lyzbot-<name>.service
pub fn unit_for(name: &str) -> String {
    format!("lyzbot-{name}.service")
}

pub fn unit_path(name: &str) -> PathBuf {
    systemd_user_dir().join(unit_for(name))
}

/// systemd ExecStart 参数转义：安全字符直出，含空格/引号等用双引号包裹
fn systemd_escape(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+=".contains(c)) {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 生成 systemd user unit 文本（纯函数，可单测）
pub fn unit_text(name: &str, exe: &str, args: &[String], out_log: &str, err_log: &str, path_env: &str, extra_env: &[(String, String)]) -> String {
    let mut exec = systemd_escape(exe);
    for a in args {
        exec.push(' ');
        exec.push_str(&systemd_escape(a));
    }
    let mut extra = String::new();
    for (k, v) in extra_env {
        extra.push_str(&format!("Environment=\"{}={}\"\n", k, v.replace('"', "\\\"")));
    }
    format!(
        r#"[Unit]
Description=lyzbot {name}
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec}
Restart=on-failure
RestartSec=10
Environment="PATH={path}"
Environment="LANG=en_US.UTF-8"
{extra}StandardOutput=append:{out}
StandardError=append:{err}
LimitNOFILE=4096

[Install]
WantedBy=default.target
"#,
        name = name,
        exec = exec,
        path = path_env,
        out = out_log,
        err = err_log,
        extra = extra,
    )
}

/// 安装时当前 shell 的 LYZBOT_HOME（非默认路径才写进 plist/unit）：
/// launchd/systemd 不继承调用者的 shell 环境，沙盒/自定义数据目录安装的服务会静默落回默认 ~/.lyzbot
fn install_extra_env() -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Ok(h) = std::env::var("LYZBOT_HOME") {
        let h = h.trim();
        if !h.is_empty() {
            let def = config::home().join(".lyzbot");
            if std::path::PathBuf::from(h) != def {
                v.push(("LYZBOT_HOME".to_string(), h.to_string()));
            }
        }
    }
    v
}

/// ~/Library/LaunchAgents
pub fn launch_agents_dir() -> PathBuf {
    config::home().join("Library").join("LaunchAgents")
}

/// ~/Library/Logs/lyzbot
pub fn logs_dir() -> PathBuf {
    config::home().join("Library").join("Logs").join("lyzbot")
}

/// label：com.lyzbot.<name>
pub fn label_for(name: &str) -> String {
    format!("com.lyzbot.{name}")
}

/// 默认 name：channel；带非 default profile 时 <channel>-<profile>
pub fn default_name(channel: &str, profile: &str) -> String {
    if profile.is_empty() {
        channel.to_string()
    } else {
        format!("{channel}-{profile}")
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 生成 LaunchAgent plist（纯函数，可单测）
pub fn plist_xml(label: &str, exe: &str, args: &[String], out_log: &str, err_log: &str, path_env: &str, extra_env: &[(String, String)]) -> String {
    let mut arg_lines = String::new();
    arg_lines.push_str(&format!("    <string>{}</string>\n", xml_escape(exe)));
    for a in args {
        arg_lines.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
    }
    let mut extra_xml = String::new();
    for (k, v) in extra_env {
        extra_xml.push_str(&format!("    <key>{}</key>\n    <string>{}</string>\n", xml_escape(k), xml_escape(v)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{out_log}</string>
  <key>StandardErrorPath</key>
  <string>{err_log}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
    <key>LANG</key>
    <string>en_US.UTF-8</string>
{extra}  </dict>
  <key>SoftResourceLimits</key>
  <dict>
    <key>NumberOfFiles</key>
    <integer>4096</integer>
  </dict>
</dict>
</plist>
"#,
        label = xml_escape(label),
        args = arg_lines,
        out_log = xml_escape(out_log),
        err_log = xml_escape(err_log),
        path = xml_escape(path_env),
        extra = extra_xml,
    )
}

/// launchd 环境的 PATH：当前 PATH + 常见 Homebrew/系统目录去重
pub fn launchd_path() -> String {
    let mut segs: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !segs.iter().any(|x| x == s) {
            segs.push(s.to_string());
        }
    };
    for p in std::env::var("PATH").unwrap_or_default().split(':') {
        push(p);
    }
    for p in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin", "/usr/local/sbin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        push(p);
    }
    segs.join(":")
}

fn uid() -> Result<String> {
    let out = std::process::Command::new("id").arg("-u").output().context("跑 id -u")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run(cmd: &str, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("执行 {cmd} 失败"))
}

pub fn plist_path(name: &str) -> PathBuf {
    launch_agents_dir().join(format!("{}.plist", label_for(name)))
}

pub fn install(channel: &str, profile: &str, name: Option<&str>) -> Result<()> {
    if !CHANNELS.contains(&channel) {
        return Err(anyhow!("--channel 只支持 {:?}", CHANNELS));
    }
    if !is_macos() && !is_linux() {
        return Err(anyhow!(
            "`lyzbot service` 支持 macOS(LaunchAgent) 与 Linux(systemd --user)；Windows 用 WinSW/任务计划（见 INSTALL-windows.md）"
        ));
    }
    let name = match name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => default_name(channel, profile),
    };
    if name.contains('/') || name.contains(' ') {
        return Err(anyhow!("--name 不能含空格或 /"));
    }
    let label = label_for(&name);
    let exe = std::env::current_exe()
        .context("取当前 exe 路径")?
        .canonicalize()
        .unwrap_or_else(|_| std::env::current_exe().unwrap());
    let mut args: Vec<String> = Vec::new();
    if !profile.is_empty() {
        args.push("--profile".into());
        args.push(profile.to_string());
    }
    args.push(channel.to_string());

    if is_linux() {
        return install_systemd(&name, &exe, &args, channel);
    }

    std::fs::create_dir_all(launch_agents_dir())?;
    std::fs::create_dir_all(logs_dir())?;
    let out_log = logs_dir().join(format!("{name}.out.log"));
    let err_log = logs_dir().join(format!("{name}.err.log"));
    let xml = plist_xml(
        &label,
        &exe.to_string_lossy(),
        &args,
        &out_log.to_string_lossy(),
        &err_log.to_string_lossy(),
        &launchd_path(),
        &install_extra_env(),
    );
    let plist = plist_path(&name);
    std::fs::write(&plist, xml).with_context(|| format!("写 {}", plist.display()))?;
    println!("已写 {}", plist.display());

    let u = uid()?;
    let dom = format!("gui/{u}");
    // 先卸载旧的（不存在会失败，忽略）
    let _ = run("launchctl", &["bootout", &dom, &plist.to_string_lossy()]);
    let _ = run("launchctl", &["bootout", &format!("{dom}/{label}")]);
    let boot = run("launchctl", &["bootstrap", &dom, &plist.to_string_lossy()])?;
    if !boot.status.success() {
        let e = String::from_utf8_lossy(&boot.stderr);
        return Err(anyhow!(
            "launchctl bootstrap 失败: {}\n提示：若提示 already loaded / 5: Input/output error，先 `lyzbot service uninstall --name {name}` 后重试",
            e.trim()
        ));
    }
    let _ = run("launchctl", &["enable", &format!("{dom}/{label}")]);
    println!("✅ 已安装并启动 LaunchAgent: {label}");
    println!("  日志: {} / {}", out_log.display(), err_log.display());
    println!("  查看状态: lyzbot service status --name {name}");
    println!("  改了 config.toml 或换了二进制后: launchctl kickstart -k {dom}/{label}");
    Ok(())
}

/// Linux：写 ~/.config/systemd/user/lyzbot-<name>.service，enable --now，并检查 linger
fn install_systemd(name: &str, exe: &std::path::Path, args: &[String], channel: &str) -> Result<()> {
    if !std::path::Path::new("/run/systemd/system").exists() {
        return Err(anyhow!(
            "本机没有运行 systemd（容器/精简系统？），无法安装 user unit；可直接 `nohup lyzbot {channel} &` 或换 supervisor"
        ));
    }
    let unit = unit_for(name);
    std::fs::create_dir_all(systemd_user_dir())?;
    std::fs::create_dir_all(linux_logs_dir())?;
    let out_log = linux_logs_dir().join(format!("{name}.out.log"));
    let err_log = linux_logs_dir().join(format!("{name}.err.log"));
    let text = unit_text(
        name,
        &exe.to_string_lossy(),
        args,
        &out_log.to_string_lossy(),
        &err_log.to_string_lossy(),
        &launchd_path(),
        &install_extra_env(),
    );
    let p = unit_path(name);
    std::fs::write(&p, text).with_context(|| format!("写 {}", p.display()))?;
    println!("已写 {}", p.display());
    let _ = run("systemctl", &["--user", "daemon-reload"]);
    let en = run("systemctl", &["--user", "enable", "--now", &unit])?;
    if !en.status.success() {
        let e = String::from_utf8_lossy(&en.stderr);
        return Err(anyhow!(
            "systemctl --user enable --now {unit} 失败: {}\n提示：确认 user bus 可用（systemctl --user status）；已安装的可用 `lyzbot service uninstall --name {name}` 清理后重试",
            e.trim()
        ));
    }
    println!("✅ 已安装并启动 systemd user unit: {unit}");
    println!("  日志: journalctl --user -u {unit} -f  （文件日志 {}）", err_log.display());
    println!("  查看状态: lyzbot service status --name {name}");
    println!("  改了 config.toml 或换了二进制后: systemctl --user restart {unit}");
    // linger：未开启时退出登录/user manager 停止后 unit 跟着停
    if let Ok(user) = std::env::var("USER") {
        if let Ok(o) = run("loginctl", &["show-user", &user, "-p", "Linger"]) {
            let t = String::from_utf8_lossy(&o.stdout);
            if t.contains("Linger=yes") {
                println!("  linger: ✅ 已开启（退出登录后服务仍跑）");
            } else {
                println!("  linger: ⚠️ 未开启 —— 退出登录/ssh 断开后 user manager 会停、unit 跟着停");
                println!("         开启: sudo loginctl enable-linger {user}");
            }
        }
    }
    Ok(())
}

pub fn uninstall(name: &str) -> Result<()> {
    if is_linux() {
        let unit = unit_for(name);
        let p = unit_path(name);
        let _ = run("systemctl", &["--user", "disable", "--now", &unit]);
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("删 {}", p.display()))?;
            let _ = run("systemctl", &["--user", "daemon-reload"]);
            println!("✅ 已停用并删除 {}", p.display());
        } else {
            println!("未找到 {}（可能未安装）", p.display());
        }
        return Ok(());
    }
    if !is_macos() {
        return Err(anyhow!("`lyzbot service` 仅支持 macOS 与 Linux"));
    }
    let label = label_for(name);
    let plist = plist_path(name);
    if is_macos() {
        if let Ok(u) = uid() {
            let dom = format!("gui/{u}");
            let _ = run("launchctl", &["bootout", &dom, &plist.to_string_lossy()]);
            let _ = run("launchctl", &["bootout", &format!("{dom}/{label}")]);
        }
    }
    if plist.exists() {
        std::fs::remove_file(&plist).with_context(|| format!("删 {}", plist.display()))?;
        println!("✅ 已卸载并删除 {}", plist.display());
    } else {
        println!("未找到 {}（可能未安装）", plist.display());
    }
    Ok(())
}

/// 查一个服务状态，返回 (是否在跑, pid 或空, 原始状态摘要)
/// macOS: label 是 com.lyzbot.<name>（launchd）；Linux: label 是 unit 名或 name（systemd --user）
pub fn probe_status(label: &str) -> (bool, String, String) {
    if is_linux() {
        let unit = match label.strip_prefix("com.lyzbot.") {
            Some(n) => unit_for(n),
            None => {
                if label.ends_with(".service") {
                    label.to_string()
                } else {
                    unit_for(label)
                }
            }
        };
        return match run(
            "systemctl",
            &["--user", "show", &unit, "-p", "ActiveState", "-p", "SubState", "-p", "MainPID"],
        ) {
            Ok(o) if o.status.success() => {
                let txt = String::from_utf8_lossy(&o.stdout).to_string();
                let get = |k: &str| {
                    txt.lines()
                        .find_map(|l| l.strip_prefix(k))
                        .map(|v| v.trim().to_string())
                        .unwrap_or_default()
                };
                let active = get("ActiveState=");
                let sub = get("SubState=");
                let pid_raw = get("MainPID=");
                let pid = if pid_raw.is_empty() || pid_raw == "0" { String::new() } else { pid_raw };
                let running = active == "active";
                (running, pid, format!("{active}/{sub}"))
            }
            Ok(o) => {
                let e = String::from_utf8_lossy(&o.stderr);
                (false, String::new(), format!("systemctl 失败（{}）", e.trim().chars().take(120).collect::<String>()))
            }
            Err(e) => (false, String::new(), format!("systemctl 失败: {e}")),
        };
    }
    if !is_macos() {
        return (false, String::new(), "非 macOS/Linux".into());
    }
    let u = match uid() {
        Ok(u) => u,
        Err(_) => return (false, String::new(), "取 uid 失败".into()),
    };
    let target = format!("gui/{u}/{label}");
    match run("launchctl", &["print", &target]) {
        Ok(o) if o.status.success() => {
            let txt = String::from_utf8_lossy(&o.stdout).to_string();
            let state = txt
                .lines()
                .find(|l| l.trim_start().starts_with("state ="))
                .map(|l| l.trim().trim_start_matches("state =").trim().to_string())
                .unwrap_or_else(|| "loaded".into());
            let pid = txt
                .lines()
                .find(|l| l.trim_start().starts_with("pid ="))
                .map(|l| l.trim().trim_start_matches("pid =").trim().to_string())
                .unwrap_or_default();
            let running = state == "running" || !pid.is_empty();
            (running, pid, state)
        }
        Ok(o) => {
            let e = String::from_utf8_lossy(&o.stderr);
            (false, String::new(), format!("未加载（{}）", e.trim().chars().take(120).collect::<String>()))
        }
        Err(e) => (false, String::new(), format!("launchctl 失败: {e}")),
    }
}

pub fn status(name: Option<&str>) -> Result<()> {
    if is_linux() {
        return status_linux(name);
    }
    if !is_macos() {
        return Err(anyhow!("`lyzbot service status` 支持 macOS 与 Linux"));
    }
    let dir = launch_agents_dir();
    let mut names: Vec<String> = Vec::new();
    if let Some(n) = name {
        names.push(n.to_string());
    } else if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = f.strip_prefix("com.lyzbot.") {
                if let Some(n) = rest.strip_suffix(".plist") {
                    names.push(n.to_string());
                }
            }
        }
        names.sort();
    }
    if names.is_empty() {
        println!("没有已安装的 LaunchAgent（{} 下无 com.lyzbot.*.plist）", dir.display());
        return Ok(());
    }
    for n in names {
        let label = label_for(&n);
        let plist = plist_path(&n);
        let installed = plist.exists();
        if !installed && name.is_some() {
            println!("❌ {label}: 未安装（缺 {}）", plist.display());
            continue;
        }
        let (running, pid, state) = probe_status(&label);
        let mark = if running { "✅ running" } else { "⚠️" };
        println!(
            "{mark} {label}{}  state={state}{}",
            if installed { "" } else { "（无 plist）" },
            if pid.is_empty() { String::new() } else { format!(" pid={pid}") }
        );
        println!("   日志: {}", logs_dir().join(format!("{n}.err.log")).display());
    }
    Ok(())
}

/// Linux：列出 ~/.config/systemd/user/lyzbot-*.service 及 systemd --user 状态
fn status_linux(name: Option<&str>) -> Result<()> {
    let dir = systemd_user_dir();
    let mut names: Vec<String> = Vec::new();
    if let Some(n) = name {
        names.push(n.to_string());
    } else if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = f.strip_prefix("lyzbot-") {
                if let Some(n) = rest.strip_suffix(".service") {
                    names.push(n.to_string());
                }
            }
        }
        names.sort();
    }
    if names.is_empty() {
        println!("没有已安装的 systemd user unit（{} 下无 lyzbot-*.service）", dir.display());
        return Ok(());
    }
    for n in names {
        let unit = unit_for(&n);
        let p = unit_path(&n);
        let installed = p.exists();
        if !installed && name.is_some() {
            println!("❌ {unit}: 未安装（缺 {}）", p.display());
            continue;
        }
        let (running, pid, state) = probe_status(&unit);
        let mark = if running { "✅ running" } else { "⚠️" };
        println!(
            "{mark} {unit}{}  state={state}{}",
            if installed { "" } else { "（无 unit 文件）" },
            if pid.is_empty() { String::new() } else { format!(" pid={pid}") }
        );
        println!("   日志: journalctl --user -u {unit} -n 50 --no-pager");
    }
    Ok(())
}

/// 按 unit 名找日志文件并取最后 n 行（Windows 无 journalctl，日志由启动器重定向到
/// `<data_dir>/logs/<unit>.log`，也可能 `.out.log` / `.err.log` / 轮转的 `.log.1`）。
/// 返回 (文件路径, 末尾文本)；找不到文件返回 None。
pub fn tail_unit_log(data_dir: &std::path::Path, unit: &str, lines: usize) -> Option<(PathBuf, String)> {
    let mut cands: Vec<PathBuf> = Vec::new();
    let ldir = data_dir.join("logs");
    for n in [format!("{unit}.log"), format!("{unit}.out.log"), format!("{unit}.err.log"), format!("{unit}.log.1"), format!("{unit}.out.log.1"), format!("{unit}.err.log.1")] {
        cands.push(ldir.join(n));
    }
    cands.push(data_dir.join(format!("{unit}.log")));
    // 兜底：logs/ 下任意文件名含 unit 且 .log 结尾的（取最新修改的）
    if let Ok(rd) = std::fs::read_dir(&ldir) {
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.to_lowercase().contains(&unit.to_lowercase()) && name.to_lowercase().ends_with(".log") {
                let mt = e.metadata().and_then(|m| m.modified()).ok();
                if let Some(mt) = mt {
                    if best.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) {
                        best = Some((mt, e.path()));
                    }
                }
            }
        }
        if let Some((_, p)) = best {
            cands.push(p);
        }
    }
    let f = cands.into_iter().find(|p| p.is_file())?;
    let txt = read_tail(&f, lines)?;
    Some((f, txt))
}

fn read_tail(p: &std::path::Path, lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    // 只读文件尾（最多 256KB），避免大日志整读
    const CAP: u64 = 256 * 1024;
    let start = len.saturating_sub(CAP);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    let s = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = s.lines().collect();
    let skip = all.len().saturating_sub(lines);
    let mut out = all[skip..].join("\n");
    if start > 0 {
        out = format!("…[日志过长，仅显示末尾 {lines} 行]\n{out}");
    }
    Some(out)
}

pub fn logs(name: &str, lines: usize) -> Result<()> {
    if is_linux() {
        let unit = unit_for(name);
        let out = std::process::Command::new("journalctl")
            .args(["--user", "-u", &unit, "-n", &lines.to_string(), "--no-pager"])
            .output();
        match out {
            Ok(o) if o.status.success() => print!("{}", String::from_utf8_lossy(&o.stdout)),
            Ok(o) => println!("（journalctl 失败: {}）", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => println!("（journalctl 不可用: {e}）"),
        }
        let f = linux_logs_dir().join(format!("{name}.err.log"));
        if f.exists() {
            println!("== 文件日志: {} ==", f.display());
        }
        return Ok(());
    }
    if !is_macos() {
        return Err(anyhow!("`lyzbot service logs` 支持 macOS 与 Linux"));
    }
    let dir = logs_dir();
    for (label, p) in [
        ("stdout", dir.join(format!("{name}.out.log"))),
        ("stderr", dir.join(format!("{name}.err.log"))),
    ] {
        println!("== {label}: {} ==", p.display());
        if !p.exists() {
            println!("（无文件）");
            continue;
        }
        let out = std::process::Command::new("tail")
            .args(["-n", &lines.to_string(), &p.to_string_lossy()])
            .output();
        match out {
            Ok(o) => print!("{}", String::from_utf8_lossy(&o.stdout)),
            Err(e) => println!("（读取失败: {e}）"),
        }
    }
    Ok(())
}

/// doctor 用：列出已安装的 com.lyzbot.* LaunchAgent 及状态
/// Linux 版：列出 ~/.config/systemd/user/lyzbot-*.service；元素 (unit 名, unit 路径, 是否在跑, 状态)
/// 重启一个已安装的 unit/agent（dashboard 的「重启服务」用；调用方负责确认 unit 来自 installed_agents）
pub fn restart_unit(unit: &str) -> Result<String> {
    if is_linux() {
        let out = run("systemctl", &["--user", "restart", unit])?;
        if out.status.success() {
            Ok(format!("已重启 {unit}"))
        } else {
            Err(anyhow::anyhow!(
                "systemctl --user restart {unit} 失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    } else if is_macos() {
        let u = uid()?;
        let target = format!("gui/{u}/{unit}");
        let out = run("launchctl", &["kickstart", "-k", &target])?;
        if out.status.success() {
            Ok(format!("已重启 {unit}"))
        } else {
            Err(anyhow::anyhow!(
                "launchctl kickstart -k {target} 失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    } else {
        Err(anyhow::anyhow!("当前系统不支持（仅 systemd user / launchd）"))
    }
}

pub fn installed_agents() -> Vec<(String, PathBuf, bool, String)> {
    let mut v = Vec::new();
    if is_linux() {
        if let Ok(rd) = std::fs::read_dir(systemd_user_dir()) {
            for e in rd.flatten() {
                let f = e.file_name().to_string_lossy().to_string();
                if let Some(rest) = f.strip_prefix("lyzbot-") {
                    if let Some(n) = rest.strip_suffix(".service") {
                        let unit = unit_for(n);
                        let (running, _pid, state) = probe_status(&unit);
                        v.push((unit, unit_path(n), running, state));
                    }
                }
            }
        }
        // 默认 profile 的 QQ 通道 unit 叫 lyzbot.service（无短横线后缀）——旧逻辑只认 lyzbot-*.service，
        // 自升级后的重启/服务列表会漏掉它（QQ 通道一直跑旧二进制）
        let def = systemd_user_dir().join("lyzbot.service");
        if def.exists() {
            let (running, _pid, state) = probe_status("lyzbot.service");
            v.push(("lyzbot.service".to_string(), def, running, state));
        }
        v.sort_by(|a, b| a.0.cmp(&b.0));
        return v;
    }
    if let Ok(rd) = std::fs::read_dir(launch_agents_dir()) {
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = f.strip_prefix("com.lyzbot.") {
                if let Some(n) = rest.strip_suffix(".plist") {
                    let label = label_for(n);
                    let (running, pid, state) = probe_status(&label);
                    v.push((label, e.path(), running, if pid.is_empty() { state } else { format!("{state} pid={pid}") }));
                }
            }
        }
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_essentials() {
        let xml = plist_xml(
            "com.lyzbot.wecom",
            "/Users/x/.local/bin/lyzbot",
            &["--profile".to_string(), "wecom".to_string(), "wecom".to_string()],
            "/Users/x/Library/Logs/lyzbot/wecom.out.log",
            "/Users/x/Library/Logs/lyzbot/wecom.err.log",
            "/opt/homebrew/bin:/usr/bin:/bin",
            &[("LYZBOT_HOME".to_string(), "/Users/x/lz-mac-test/home".to_string())],
        );
        assert!(xml.contains("<string>com.lyzbot.wecom</string>"));
        assert!(xml.contains("<key>LYZBOT_HOME</key>\n    <string>/Users/x/lz-mac-test/home</string>"), "{xml}");
        assert!(xml.contains("<string>/Users/x/.local/bin/lyzbot</string>"));
        assert!(xml.contains("<string>--profile</string>"));
        assert!(xml.contains("<string>wecom</string>"));
        assert!(xml.contains("<false/>")); // KeepAlive/SuccessfulExit=false
        assert!(xml.contains("<key>ProcessType</key>\n  <string>Background</string>"));
        assert!(xml.contains("<string>/opt/homebrew/bin:/usr/bin:/bin</string>"));
        assert!(xml.contains("apple.com/DTDs")); // DOCTYPE
        // XML 转义
        let x2 = plist_xml("l", "/a&b/<c>", &[], "o", "e", "p", &[]);
        assert!(x2.contains("/a&amp;b/&lt;c&gt;"));
    }

    #[test]
    fn default_names_and_labels() {
        assert_eq!(label_for("wecom"), "com.lyzbot.wecom");
        assert_eq!(default_name("wecom", ""), "wecom");
        assert_eq!(default_name("wecom", "work"), "wecom-work");
        assert_eq!(unit_for("qq"), "lyzbot-qq.service");
    }

    #[test]
    fn systemd_unit_text_essentials() {
        let u = unit_text(
            "qq",
            "/home/x/.local/bin/lyzbot",
            &["--profile".to_string(), "work".to_string(), "qq".to_string()],
            "/home/x/.local/state/lyzbot/logs/qq.out.log",
            "/home/x/.local/state/lyzbot/logs/qq.err.log",
            "/usr/local/bin:/usr/bin:/bin",
            &[("LYZBOT_HOME".to_string(), "/home/x/lz-home".to_string())],
        );
        assert!(u.contains("Environment=\"LYZBOT_HOME=/home/x/lz-home\""), "{u}");
        assert!(u.contains("Description=lyzbot qq"));
        assert!(u.contains("ExecStart=/home/x/.local/bin/lyzbot --profile work qq"));
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("RestartSec=10"));
        assert!(u.contains("Environment=\"PATH=/usr/local/bin:/usr/bin:/bin\""));
        assert!(u.contains("StandardOutput=append:/home/x/.local/state/lyzbot/logs/qq.out.log"));
        assert!(u.contains("StandardError=append:/home/x/.local/state/lyzbot/logs/qq.err.log"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(u.contains("After=network-online.target"));
        // 含空格/引号的参数要加引号
        assert_eq!(systemd_escape("--profile"), "--profile");
        assert_eq!(systemd_escape("/a b/c"), "\"/a b/c\"");
        assert_eq!(systemd_escape("a\"b"), "\"a\\\"b\"");
        let u2 = unit_text("n", "/bin/x", &["/a b".to_string()], "o", "e", "p", &[]);
        assert!(u2.contains("ExecStart=/bin/x \"/a b\""));
    }

    #[test]
    fn launchd_path_includes_homebrew_and_system() {
        let p = launchd_path();
        assert!(p.contains("/opt/homebrew/bin"));
        assert!(p.contains("/usr/bin"));
        assert!(p.contains("/bin"));
        // 无重复段
        let segs: Vec<&str> = p.split(':').collect();
        let mut uniq = segs.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(segs.len(), uniq.len());
    }
    #[test]
    fn tail_unit_log_reads_windows_style_log_file() {
        let d = std::env::temp_dir().join(format!("lyzbot_tailtest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("logs")).unwrap();
        // 无日志 → None
        assert!(tail_unit_log(&d, "wecom", 10).is_none());
        // logs/wecom.log 存在 → 取最后 n 行
        let lines: Vec<String> = (1..=200).map(|i| format!("line {i}")).collect();
        std::fs::write(d.join("logs").join("wecom.log"), lines.join("\n")).unwrap();
        let (p, t) = tail_unit_log(&d, "wecom", 5).unwrap();
        assert!(p.ends_with("wecom.log"), "{}", p.display());
        assert_eq!(t, "line 196\nline 197\nline 198\nline 199\nline 200");
        // 兜底：文件名含 unit 的其他 .log
        std::fs::write(d.join("logs").join("wecom-extra.log"), "hello-extra\n").unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}
