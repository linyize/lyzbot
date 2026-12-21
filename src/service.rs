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
pub fn plist_xml(label: &str, exe: &str, args: &[String], out_log: &str, err_log: &str, path_env: &str) -> String {
    let mut arg_lines = String::new();
    arg_lines.push_str(&format!("    <string>{}</string>\n", xml_escape(exe)));
    for a in args {
        arg_lines.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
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
  </dict>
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
    if !is_macos() {
        return Err(anyhow!(
            "`lyzbot service` 仅支持 macOS（Linux 用 systemd user unit，Windows 用 WinSW/任务计划，见 INSTALL 文档）"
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

pub fn uninstall(name: &str) -> Result<()> {
    if !is_macos() {
        return Err(anyhow!("`lyzbot service` 仅支持 macOS"));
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

/// 查一个 label 的 launchd 状态，返回 (是否在跑, pid 或空, 原始状态摘要)
pub fn probe_status(label: &str) -> (bool, String, String) {
    if !is_macos() {
        return (false, String::new(), "非 macOS".into());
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
    if !is_macos() {
        return Err(anyhow!("`lyzbot service status` 仅支持 macOS"));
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

pub fn logs(name: &str, lines: usize) -> Result<()> {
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
pub fn installed_agents() -> Vec<(String, PathBuf, bool, String)> {
    let mut v = Vec::new();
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
        );
        assert!(xml.contains("<string>com.lyzbot.wecom</string>"));
        assert!(xml.contains("<string>/Users/x/.local/bin/lyzbot</string>"));
        assert!(xml.contains("<string>--profile</string>"));
        assert!(xml.contains("<string>wecom</string>"));
        assert!(xml.contains("<false/>")); // KeepAlive/SuccessfulExit=false
        assert!(xml.contains("<key>ProcessType</key>\n  <string>Background</string>"));
        assert!(xml.contains("<string>/opt/homebrew/bin:/usr/bin:/bin</string>"));
        assert!(xml.contains("apple.com/DTDs")); // DOCTYPE
        // XML 转义
        let x2 = plist_xml("l", "/a&b/<c>", &[], "o", "e", "p");
        assert!(x2.contains("/a&amp;b/&lt;c&gt;"));
    }

    #[test]
    fn default_names_and_labels() {
        assert_eq!(label_for("wecom"), "com.lyzbot.wecom");
        assert_eq!(default_name("wecom", ""), "wecom");
        assert_eq!(default_name("wecom", "work"), "wecom-work");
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
}
