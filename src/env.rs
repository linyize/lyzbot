//! 本机环境采集（硬件配置 / 操作系统 / 硬件状态）——供 dashboard `GET /api/env` 与组网节点查看
//!
//! 低负载设计：
//! - **按需 + 进程内 TTL 缓存**（`ENV_TTL_SECS`）：没人打开 dashboard 就没有任何采集；多人同时看只采一次
//! - Linux 后端纯读 `/proc`、`/sys`、`statvfs`（微秒级，**零子进程**）
//! - macOS / Windows 后端用一次性短子进程（`sysctl`/`vm_stat`/`df`、PowerShell CIM）取齐，
//!   仅在 TTL 过期或 `?refresh=1` 时运行，不在热路径
//! - 字段全部尽力而为：单项缺/失败 = `null` 或空数组，不影响其余字段（UI 显示「不可用」）
//! - 快照结构平台无关：`GET /api/env?node=<名>` 经 nodes.toml / link 链路代理即可看远程节点

use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 快照缓存 TTL（秒）：TTL 内直接回缓存，过期才重新采集
pub const ENV_TTL_SECS: u64 = 60;

static CACHE: OnceLock<Mutex<Option<(u64, Value)>>> = OnceLock::new();

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 取环境快照；`refresh=true` 忽略 TTL 立即重采（缓存同时更新）
pub fn snapshot(refresh: bool) -> Value {
    let m = CACHE.get_or_init(|| Mutex::new(None));
    snapshot_in(m, refresh, now_unix(), collect_all)
}

/// 缓存逻辑本体（可注入时钟/采集器，便于测试）
fn snapshot_in<F: Fn(u64) -> Value>(
    m: &Mutex<Option<(u64, Value)>>,
    refresh: bool,
    now: u64,
    collect: F,
) -> Value {
    if !refresh {
        if let Ok(g) = m.lock() {
            if let Some((ts, v)) = g.as_ref() {
                if now.saturating_sub(*ts) < ENV_TTL_SECS {
                    let mut v = v.clone();
                    if let Some(o) = v.as_object_mut() {
                        o.insert("cached_age_secs".into(), json!(now.saturating_sub(*ts)));
                    }
                    return v;
                }
            }
        }
    }
    let v = collect(now);
    if let Ok(mut g) = m.lock() {
        *g = Some((now, v.clone()));
    }
    v
}

fn lyzbot_version() -> String {
    let sha = option_env!("LYZBOT_GIT_SHA").unwrap_or("nogit");
    format!("{} (git {})", env!("CARGO_PKG_VERSION"), sha)
}

fn collect_all(now: u64) -> Value {
    let mut v = json!({
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "collected_at": now,
        "ttl_secs": ENV_TTL_SECS,
        "lyzbot_version": lyzbot_version(),
        "host": {},
        "cpu": null,
        "mem": null,
        "disks": [],
        "temps": [],
        "net": [],
        "network": {
            "interfaces": [],
            "gateway": null,
            "dns": [],
            "listen": [],
            "connections": null,
            "firewall": null,
        },
        "gpu": null,
    });
    #[cfg(target_os = "linux")]
    linux::fill(&mut v);
    #[cfg(target_os = "macos")]
    macos::fill(&mut v);
    #[cfg(target_os = "windows")]
    windows::fill(&mut v);
    v
}

// ---------------- Linux：纯文件读取，零子进程 ----------------

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    fn slurp(p: &str) -> Option<String> {
        std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
    }

    fn os_pretty() -> String {
        let txt = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        for line in txt.lines() {
            if let Some(r) = line.strip_prefix("PRETTY_NAME=") {
                return r.trim().trim_matches('"').to_string();
            }
        }
        String::new()
    }

    pub fn fill(v: &mut Value) {
        let uptime = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()))
            .map(|f| f as u64);
        v["host"] = json!({
            "hostname": slurp("/proc/sys/kernel/hostname").unwrap_or_default(),
            "os": os_pretty(),
            "kernel": slurp("/proc/sys/kernel/osrelease").unwrap_or_default(),
            "arch": std::env::consts::ARCH,
            "uptime_secs": uptime,
        });
        v["cpu"] = cpu_info();
        v["mem"] = mem_info();
        v["disks"] = json!(disks());
        v["temps"] = json!(temps());
        v["net"] = json!(net());
        v["network"] = network_info();
    }

    // ---------------- 网络：接口/IP/MAC（getifaddrs）、网关、DNS、监听端口、当前连接、防火墙 ----------------

    fn network_info() -> Value {
        json!({
            "interfaces": interfaces(),
            "gateway": gateway(),
            "dns": dns(),
            "listen": listen_ports(),
            "connections": conn_summary(),
            "firewall": firewall(),
        })
    }

    /// 接口 + MAC + 状态 + IP（/sys/class/net + libc getifaddrs；零子进程）
    fn interfaces() -> Vec<Value> {
        use std::collections::HashMap;
        // getifaddrs → name → (v4[], v6[])
        let mut v4: HashMap<String, Vec<String>> = HashMap::new();
        let mut v6: HashMap<String, Vec<String>> = HashMap::new();
        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
                let mut cur = ifap;
                while !cur.is_null() {
                    let ifa = &*cur;
                    cur = ifa.ifa_next;
                    if ifa.ifa_addr.is_null() {
                        continue;
                    }
                    let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().to_string();
                    let fam = (*ifa.ifa_addr).sa_family as i32;
                    if fam == libc::AF_INET {
                        let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                        let prefix = if ifa.ifa_netmask.is_null() {
                            0
                        } else {
                            let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                            u32::from_be(m.sin_addr.s_addr).count_ones()
                        };
                        v4.entry(name.clone()).or_default().push(format!("{ip}/{prefix}"));
                    } else if fam == libc::AF_INET6 {
                        let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                        let ip = std::net::Ipv6Addr::from(sa.sin6_addr.s6_addr);
                        let prefix = if ifa.ifa_netmask.is_null() {
                            0
                        } else {
                            let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in6);
                            m.sin6_addr.s6_addr.iter().map(|b| b.count_ones()).sum::<u32>()
                        };
                        // 链路本地 fe80:: 不算信息量高的地址也照样列出（前端自己截断）
                        v6.entry(name.clone()).or_default().push(format!("{ip}/{prefix}"));
                    }
                }
                libc::freeifaddrs(ifap);
            }
        }
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir("/sys/class/net") {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let base = e.path();
                let mac = slurp(base.join("address").to_str().unwrap_or("")).unwrap_or_default();
                let state = slurp(base.join("operstate").to_str().unwrap_or("")).unwrap_or_default();
                let mut a4 = v4.get(&name).cloned().unwrap_or_default();
                let mut a6 = v6.get(&name).cloned().unwrap_or_default();
                a4.sort();
                a6.sort();
                a4.dedup();
                a6.dedup();
                out.push(json!({
                    "name": name,
                    "mac": mac,
                    "state": state,
                    "ipv4": a4,
                    "ipv6": a6.into_iter().take(4).collect::<Vec<_>>(),
                }));
            }
        }
        out.sort_by(|a, b| {
            let ua = a["state"].as_str() == Some("up");
            let ub = b["state"].as_str() == Some("up");
            ub.cmp(&ua)
                .then(a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")))
        });
        out.truncate(16);
        out
    }

    /// 默认网关（/proc/net/route 里 Destination=0 那行，Gateway 是小端 hex）
    fn gateway() -> Option<String> {
        let txt = std::fs::read_to_string("/proc/net/route").ok()?;
        for line in txt.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 8 || f[1] != "00000000" {
                continue;
            }
            let g = u32::from_str_radix(f[2], 16).ok()?;
            // /proc/net/route 的地址是 LE 字节序的十六进制（0101A8C0 = 192.168.1.1）→ 取 LE 字节
            let ip = std::net::Ipv4Addr::from(g.to_le_bytes());
            if !ip.is_unspecified() {
                return Some(ip.to_string());
            }
        }
        None
    }

    fn dns() -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(txt) = std::fs::read_to_string("/etc/resolv.conf") {
            for line in txt.lines() {
                let l = line.trim();
                if let Some(r) = l.strip_prefix("nameserver") {
                    let ip = r.trim();
                    if !ip.is_empty() && !out.iter().any(|x| x == ip) {
                        out.push(ip.to_string());
                    }
                }
            }
        }
        out.truncate(8);
        out
    }

    /// 解码 /proc/net/tcp{,6} 的地址字段（小端 hex IP + 大端 hex 端口）
    pub(crate) fn decode_proc_addr(s: &str, v6: bool) -> Option<String> {
        let (ip_hex, port_hex) = s.split_once(':')?;
        let port = u16::from_str_radix(port_hex, 16).ok()?;
        if v6 {
            if ip_hex.len() != 32 {
                return None;
            }
            let mut bytes = [0u8; 16];
            // /proc 里按 32 位小端字写：每 8 个 hex 是一个 LE u32
            for g in 0..4 {
                let w = u32::from_str_radix(&ip_hex[g * 8..g * 8 + 8], 16).ok()?;
                bytes[g * 4..g * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            Some(format!("{}/{}", std::net::Ipv6Addr::from(bytes), port))
        } else {
            if ip_hex.len() != 8 {
                return None;
            }
            let w = u32::from_str_radix(ip_hex, 16).ok()?;
            Some(format!("{}/{}", std::net::Ipv4Addr::from(w.to_le_bytes()), port))
        }
    }

    /// inode → 进程名（扫 /proc/*/fd 软链；仅对监听 socket 做，best-effort，失败忽略）
    fn sock_inode_owner(inodes: &[String]) -> HashMap<String, String> {
        let mut want: std::collections::HashSet<&str> = inodes.iter().map(|s| s.as_str()).collect();
        let mut out: HashMap<String, String> = HashMap::new();
        if want.is_empty() {
            return out;
        }
        if let Ok(rd) = std::fs::read_dir("/proc") {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let fd_dir = e.path().join("fd");
                let Ok(fds) = std::fs::read_dir(&fd_dir) else {
                    continue;
                };
                for f in fds.flatten() {
                    if let Ok(target) = std::fs::read_link(f.path()) {
                        let t = target.to_string_lossy();
                        if let Some(rest) = t.strip_prefix("socket:[") {
                            if let Some(ino) = rest.strip_suffix(']') {
                                if want.contains(ino) {
                                    let comm = slurp(format!("/proc/{name}/comm").as_str()).unwrap_or_default();
                                    out.entry(ino.to_string()).or_insert(comm);
                                    want.remove(ino);
                                    if want.is_empty() {
                                        return out;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn listen_ports() -> Vec<Value> {
        let mut entries: Vec<(String, String, String)> = Vec::new(); // (proto, addr, inode)
        for (file, v6, proto, listen_states) in [
            ("/proc/net/tcp", false, "tcp", &["0A"][..]),
            ("/proc/net/tcp6", true, "tcp6", &["0A"][..]),
            ("/proc/net/udp", false, "udp", &["07"][..]),
            ("/proc/net/udp6", true, "udp6", &["07"][..]),
        ] {
            let Ok(txt) = std::fs::read_to_string(file) else {
                continue;
            };
            for line in txt.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 10 {
                    continue;
                }
                if !listen_states.contains(&f[3]) {
                    continue;
                }
                if let Some(addr) = decode_proc_addr(f[1], v6) {
                    let addr = addr.replacen('/', ":", 1);
                    let ino = f[9].to_string();
                    entries.push((proto.to_string(), addr, ino));
                }
            }
        }
        let inodes: Vec<String> = entries.iter().map(|e| e.2.clone()).filter(|s| s != "0").collect();
        let owners = sock_inode_owner(&inodes);
        let mut out: Vec<Value> = Vec::new();
        for (proto, addr, ino) in entries {
            let proc_name = owners.get(&ino).cloned().unwrap_or_default();
            out.push(json!({"proto": proto, "addr": addr, "proc": proc_name}));
        }
        out.sort_by(|a, b| {
            (a["addr"].as_str().unwrap_or(""), a["proto"].as_str().unwrap_or(""))
                .cmp(&(b["addr"].as_str().unwrap_or(""), b["proto"].as_str().unwrap_or("")))
        });
        out.dedup_by(|a, b| a["addr"] == b["addr"] && a["proto"] == b["proto"]);
        out.truncate(48);
        out
    }

    fn conn_summary() -> Value {
        let mut established = 0u32;
        let mut by_remote: HashMap<String, u32> = HashMap::new();
        for (file, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
            let Ok(txt) = std::fs::read_to_string(file) else {
                continue;
            };
            for line in txt.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 4 || f[3] != "01" {
                    continue;
                }
                established += 1;
                if let Some(addr) = decode_proc_addr(f[2], v6) {
                    // 只保留 ip:port（去掉 /port 的 / 换成 :）
                    let key = addr.replacen('/', ":", 1);
                    *by_remote.entry(key).or_insert(0) += 1;
                }
            }
        }
        let mut top: Vec<(String, u32)> = by_remote.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        top.truncate(8);
        json!({
            "established": established,
            "top_remote": top.into_iter().map(|(a, n)| json!({"addr": a, "count": n})).collect::<Vec<_>>(),
        })
    }

    /// 防火墙（非 root 只能看"装了没/配置开关/是否有规则文件"，规则明细要求 root）
    fn firewall() -> Value {
        let ufw_dir = Path::new("/etc/ufw");
        let ufw_installed = ufw_dir.is_dir();
        let ufw_conf_enabled = if ufw_installed {
            slurp("/etc/ufw/ufw.conf")
                .and_then(|t| {
                    t.lines()
                        .find_map(|l| l.strip_prefix("ENABLED=").map(|x| x.trim().to_string()))
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        let ufw_rules_bytes = std::fs::metadata("/etc/ufw/user.rules").map(|m| m.len()).ok();
        let nft_conf = Path::new("/etc/nftables.conf").is_file();
        let iptables_names = match std::fs::read_to_string("/proc/net/ip_tables_names") {
            Ok(t) => Some(t.lines().filter(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()).collect::<Vec<_>>()),
            Err(_) => None,
        };
        json!({
            "ufw_installed": ufw_installed,
            "ufw_conf_enabled": if ufw_conf_enabled.is_empty() { Value::Null } else { json!(ufw_conf_enabled) },
            "ufw_user_rules_bytes": ufw_rules_bytes,
            "nftables_conf": nft_conf,
            "iptables_tables": iptables_names,
            "note": "非 root 只能看配置开关与规则文件是否存在；规则明细需 root（ufw status / nft list ruleset / iptables -S）",
        })
    }

    fn cpu_info() -> Value {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let mut model = String::new();
        let mut cores = 0usize;
        for line in cpuinfo.lines() {
            if let Some(r) = line.strip_prefix("model name") {
                if model.is_empty() {
                    if let Some(x) = r.split(':').nth(1) {
                        model = x.trim().to_string();
                    }
                }
            } else if line.starts_with("processor") {
                cores += 1;
            }
        }
        let load: Vec<f64> = std::fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .split_whitespace()
            .take(3)
            .filter_map(|x| x.parse().ok())
            .collect();
        json!({ "model": model, "cores": cores, "load": load, "usage_pct": cpu_usage() })
    }

    /// 两次采集之间的平均 CPU 占用（单=上次 /proc/stat 样本）
    static PREV_CPU: Mutex<Option<(u64, u64)>> = Mutex::new(None);

    fn cpu_usage() -> Option<f64> {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let line = stat.lines().find(|l| l.starts_with("cpu "))?;
        let vals: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        if vals.len() < 4 {
            return None;
        }
        let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
        let total: u64 = vals.iter().sum();
        let mut g = PREV_CPU.lock().ok()?;
        let prev = *g;
        *g = Some((total, idle));
        let (pt, pi) = prev?;
        let dt = total.saturating_sub(pt);
        if dt == 0 {
            return None;
        }
        let di = idle.saturating_sub(pi);
        Some(((dt.saturating_sub(di)) as f64) * 100.0 / dt as f64)
    }

    fn meminfo() -> HashMap<String, u64> {
        let mut out = HashMap::new();
        if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
            for line in s.lines() {
                let mut it = line.split_whitespace();
                if let (Some(k), Some(v)) = (it.next(), it.next()) {
                    if let Ok(n) = v.parse::<u64>() {
                        out.insert(k.trim_end_matches(':').to_string(), n);
                    }
                }
            }
        }
        out
    }

    fn mem_info() -> Value {
        let m = meminfo();
        let g = |k: &str| m.get(k).copied().unwrap_or(0);
        json!({
            "total_mb": g("MemTotal") / 1024,
            "avail_mb": g("MemAvailable") / 1024,
            "swap_total_mb": g("SwapTotal") / 1024,
            "swap_free_mb": g("SwapFree") / 1024,
        })
    }

    fn disks() -> Vec<Value> {
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for line in mounts.lines() {
            let mut it = line.split_whitespace();
            let (Some(dev), Some(mount), Some(fs)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let ok_fs = matches!(
                fs,
                "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "f2fs" | "zfs" | "vfat" | "exfat" | "ntfs" | "ntfs3"
            ) || (fs == "overlay" && mount == "/");
            if !ok_fs {
                continue;
            }
            if !dev.starts_with("/dev/") && fs != "overlay" {
                continue;
            }
            if !seen.insert(dev.to_string()) {
                continue;
            }
            if let Some(d) = statvfs_info(mount, dev, fs) {
                out.push(d);
            }
            if out.len() >= 12 {
                break;
            }
        }
        out
    }

    fn statvfs_info(mount: &str, dev: &str, fs: &str) -> Option<Value> {
        use std::ffi::CString;
        let c = CString::new(mount.as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
        if rc != 0 {
            return None;
        }
        let bs = st.f_frsize as u64;
        if bs == 0 {
            return None;
        }
        let total = st.f_blocks as u64 * bs / (1024 * 1024);
        let avail = st.f_bavail as u64 * bs / (1024 * 1024);
        let used = total.saturating_sub(avail);
        let pct = if total > 0 { used as f64 * 100.0 / total as f64 } else { 0.0 };
        Some(json!({
            "mount": mount,
            "dev": dev,
            "fs": fs,
            "total_mb": total,
            "used_mb": used,
            "avail_mb": avail,
            "used_pct": (pct * 10.0).round() / 10.0,
        }))
    }

    fn temps() -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        // 优先 hwmon（有 name/label，可读性好）
        if let Ok(rd) = std::fs::read_dir("/sys/class/hwmon") {
            for e in rd.flatten() {
                let base = e.path();
                let chip = base.join("name");
                let chip = slurp(chip.to_str().unwrap_or("")).unwrap_or_default();
                let Ok(rd2) = std::fs::read_dir(&base) else {
                    continue;
                };
                for f in rd2.flatten() {
                    let fname = f.file_name().to_string_lossy().to_string();
                    let Some(rest) = fname.strip_prefix("temp").and_then(|r| r.strip_suffix("_input")) else {
                        continue;
                    };
                    let Ok(t) = std::fs::read_to_string(f.path()) else {
                        continue;
                    };
                    let Ok(milli) = t.trim().parse::<i64>() else {
                        continue;
                    };
                    let label = slurp(base.join(format!("temp{rest}_label")).to_str().unwrap_or(""))
                        .filter(|s| !s.is_empty());
                    let name = match (chip.as_str(), label) {
                        (c, Some(l)) if !c.is_empty() => format!("{c}/{l}"),
                        (c, None) if !c.is_empty() => c.to_string(),
                        (_, Some(l)) => l,
                        _ => format!("temp{rest}"),
                    };
                    out.push(json!({ "name": name, "temp_c": (milli as f64) / 1000.0 }));
                }
            }
        }
        // 兜底：thermal zones
        if out.is_empty() {
            if let Ok(rd) = std::fs::read_dir("/sys/class/thermal") {
                for e in rd.flatten() {
                    let base = e.path();
                    let ty = slurp(base.join("type").to_str().unwrap_or("")).unwrap_or_default();
                    if !ty.starts_with("thermal_zone") && !ty.is_empty() {
                        if let Some(milli) = slurp(base.join("temp").to_str().unwrap_or(""))
                            .and_then(|x| x.parse::<i64>().ok())
                        {
                            out.push(json!({ "name": ty, "temp_c": (milli as f64) / 1000.0 }));
                        }
                    }
                }
            }
        }
        out.truncate(12);
        out
    }

    fn net() -> Vec<Value> {
        let mut out = Vec::new();
        if let Ok(s) = std::fs::read_to_string("/proc/net/dev") {
            for line in s.lines().skip(2) {
                let Some((name, rest)) = line.split_once(':') else {
                    continue;
                };
                let name = name.trim();
                if name == "lo" {
                    continue;
                }
                let f: Vec<&str> = rest.split_whitespace().collect();
                if f.len() < 9 {
                    continue;
                }
                let rx: u64 = f[0].parse().unwrap_or(0);
                let tx: u64 = f[8].parse().unwrap_or(0);
                out.push(json!({ "iface": name, "rx_bytes": rx, "tx_bytes": tx }));
            }
        }
        out.truncate(8);
        out
    }
}

// ---------------- macOS：一次性短子进程（sysctl / vm_stat / df） ----------------

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    fn cmd(prog: &str, args: &[&str]) -> Option<String> {
        let o = std::process::Command::new(prog).args(args).output().ok()?;
        // 多键 sysctl 遇某个键缺失会 exit 非 0 但其余键仍输出 → 只要 stdout 非空就收
        let s = String::from_utf8_lossy(&o.stdout).to_string();
        if s.trim().is_empty() {
            return None;
        }
        Some(s)
    }

    pub fn fill(v: &mut Value) {
        // 一次 sysctl 取多个键（每行一个）
        let sys = cmd(
            "/usr/sbin/sysctl",
            &[
                "-n",
                "kern.hostname",
                "hw.model",
                "hw.ncpu",
                "hw.memsize",
                "hw.pagesize",
                "machdep.cpu.brand_string",
                "kern.osrelease",
                "kern.boottime",
            ],
        )
        .or_else(|| cmd("sysctl", &["-n", "hw.ncpu"]))
        .unwrap_or_default();
        let lines: Vec<&str> = sys.lines().collect();
        let g = |i: usize| lines.get(i).map(|s| s.trim().to_string()).unwrap_or_default();

        let boot = g(8);
        let uptime = boot
            .split("sec =")
            .nth(1)
            .and_then(|r| r.trim().split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|x| x.parse::<u64>().ok())
            .and_then(|b| now_unix().checked_sub(b));
        let product = cmd("sw_vers", &["-productName"]).unwrap_or_default().trim().to_string();
        let version = cmd("sw_vers", &["-productVersion"]).unwrap_or_default().trim().to_string();
        let os = if product.is_empty() { version.clone() } else { format!("{product} {version}").trim().to_string() };

        v["host"] = json!({
            "hostname": g(0),
            "os": os,
            "kernel": g(7),
            "arch": std::env::consts::ARCH,
            "uptime_secs": uptime,
        });
        let cores: usize = g(2).parse().unwrap_or(0);
        let load: Vec<f64> = cmd("/usr/sbin/sysctl", &["-n", "vm.loadavg"])
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .take(3)
            .collect();
        v["cpu"] = json!({ "model": g(5), "cores": cores, "load": load, "usage_pct": null });

        let pagesize: u64 = g(4).parse().unwrap_or(16384);
        let total_mb = g(3).parse::<u64>().unwrap_or(0) / (1024 * 1024);
        let mut avail_pages: u64 = 0;
        if let Some(vm) = cmd("vm_stat", &[]) {
            for line in vm.lines() {
                if line.starts_with("Pages free:") {
                    avail_pages += line
                        .split(':')
                        .nth(1)
                        .and_then(|x| x.trim().trim_end_matches('.').parse::<u64>().ok())
                        .unwrap_or(0);
                } else if line.starts_with("Pages inactive:") {
                    avail_pages += line
                        .split(':')
                        .nth(1)
                        .and_then(|x| x.trim().trim_end_matches('.').parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
        }
        let avail_mb = avail_pages * pagesize / (1024 * 1024);
        v["mem"] = json!({ "total_mb": total_mb, "avail_mb": avail_mb, "swap_total_mb": null, "swap_free_mb": null });

        // df -kP -l：仅本地已挂载卷
        let mut disks = Vec::new();
        if let Some(df) = cmd("df", &["-kP", "-l"]) {
            for line in df.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 6 || !f[0].starts_with("/dev/") {
                    continue;
                }
                let total: u64 = f[1].parse().unwrap_or(0) / 1024;
                let used: u64 = f[2].parse().unwrap_or(0) / 1024;
                let avail: u64 = f[3].parse().unwrap_or(0) / 1024;
                let pct: f64 = f[4].trim_end_matches('%').parse().unwrap_or(0.0);
                disks.push(json!({
                    "mount": f[5..].join(" "), "dev": f[0], "fs": "",
                    "total_mb": total, "used_mb": used, "avail_mb": avail, "used_pct": pct,
                }));
                if disks.len() >= 12 {
                    break;
                }
            }
        }
        v["disks"] = json!(disks);
        // 网络（子进程 best-effort）：ifconfig 解析接口/MAC/IPv4；netstat -rn 网关；/etc/resolv.conf DNS
        let mut ifaces: Vec<Value> = Vec::new();
        if let Some(ifc) = cmd("/sbin/ifconfig", &["-a"]).or_else(|| cmd("ifconfig", &["-a"])) {
            let mut cur: Option<(String, String, String, Vec<String>)> = None;
            for line in ifc.lines() {
                if !line.starts_with(' ') && !line.starts_with('\t') {
                    if let Some((n, m, st, ips)) = cur.take() {
                        ifaces.push(json!({"name": n, "mac": m, "state": st, "ipv4": ips, "ipv6": Vec::<String>::new()}));
                    }
                    let name = line.split(':').next().unwrap_or("").trim().to_string();
                    let st = if line.contains("UP") { "up" } else { "down" };
                    cur = Some((name, String::new(), st.to_string(), Vec::new()));
                } else if let Some(c) = cur.as_mut() {
                    let t = line.trim();
                    if let Some(r) = t.strip_prefix("ether ") {
                        c.1 = r.split_whitespace().next().unwrap_or("").to_string();
                    } else if let Some(r) = t.strip_prefix("inet ") {
                        let ip = r.split_whitespace().next().unwrap_or("").to_string();
                        if !ip.is_empty() {
                            c.3.push(ip);
                        }
                    }
                }
            }
            if let Some((n, m, st, ips)) = cur.take() {
                ifaces.push(json!({"name": n, "mac": m, "state": st, "ipv4": ips, "ipv6": Vec::<String>::new()}));
            }
        }
        let mut gw: Option<String> = None;
        if let Some(rn) = cmd("/usr/sbin/netstat", &["-rn"]).or_else(|| cmd("netstat", &["-rn"])) {
            for line in rn.lines() {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() >= 2 && f[0] == "default" && f[1].parse::<std::net::Ipv4Addr>().is_ok() {
                    gw = Some(f[1].to_string());
                    break;
                }
            }
        }
        let dns_list: Vec<String> = std::fs::read_to_string("/etc/resolv.conf")
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver").map(|r| r.trim().to_string()))
            .filter(|x| !x.is_empty())
            .take(8)
            .collect();
        v["network"] = json!({
            "interfaces": ifaces,
            "gateway": gw,
            "dns": dns_list,
            "listen": [],
            "connections": null,
            "firewall": null,
        });
    }
}

// ---------------- Windows：一次性 PowerShell（CIM）短子进程 ----------------

#[cfg(target_os = "windows")]
mod windows {
    use super::*;

    fn ps(script: &str) -> Option<String> {
        let o = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .ok()?;
        if !o.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&o.stdout).to_string())
    }

    pub fn fill(v: &mut Value) {
        let script = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;\
$os=Get-CimInstance Win32_OperatingSystem; $cs=Get-CimInstance Win32_ComputerSystem; $cpu=Get-CimInstance Win32_Processor | Select-Object -First 1;\
\"hostname=$($cs.Name)\";\
\"os=$($os.Caption)\";\
\"kernel=$($os.Version) build $($os.BuildNumber)\";\
\"uptime_secs=$([int]((Get-Date)-$os.LastBootUpTime).TotalSeconds)\";\
\"cpu_model=$($cpu.Name)\";\
\"cpu_cores=$($cpu.NumberOfLogicalProcessors)\";\
\"cpu_load=$($cpu.LoadPercentage)\";\
\"mem_total_kb=$($os.TotalVisibleMemorySize)\";\
\"mem_avail_kb=$($os.FreePhysicalMemory)\";\
\"swap_total_kb=$($os.TotalVirtualMemorySize - $os.TotalVisibleMemorySize)\";\
foreach ($d in Get-CimInstance Win32_LogicalDisk -Filter \"DriveType=3\") { \"disk=$($d.DeviceID)|$($d.Size)|$($d.FreeSpace)\" }";
        let out = ps(script).unwrap_or_default();
        let mut hostname = String::new();
        let mut os = String::new();
        let mut kernel = String::new();
        let mut uptime: Option<u64> = None;
        let mut cpu_model = String::new();
        let mut cpu_cores = 0usize;
        let mut cpu_load: Option<f64> = None;
        let mut mem_total = 0u64;
        let mut mem_avail = 0u64;
        let mut swap_total = 0u64;
        let mut disks = Vec::new();
        for line in out.lines() {
            let Some((k, val)) = line.split_once('=') else {
                continue;
            };
            let val = val.trim();
            match k.trim() {
                "hostname" => hostname = val.to_string(),
                "os" => os = val.to_string(),
                "kernel" => kernel = val.to_string(),
                "uptime_secs" => uptime = val.parse().ok(),
                "cpu_model" => cpu_model = val.to_string(),
                "cpu_cores" => cpu_cores = val.parse().unwrap_or(0),
                "cpu_load" => cpu_load = val.parse().ok(),
                "mem_total_kb" => mem_total = val.parse().unwrap_or(0),
                "mem_avail_kb" => mem_avail = val.parse().unwrap_or(0),
                "swap_total_kb" => swap_total = val.parse().unwrap_or(0),
                "disk" => {
                    let f: Vec<&str> = val.split('|').collect();
                    if f.len() == 3 {
                        let total: u64 = f[1].parse().unwrap_or(0) / (1024 * 1024);
                        let free: u64 = f[2].parse().unwrap_or(0) / (1024 * 1024);
                        let used = total.saturating_sub(free);
                        let pct = if total > 0 { used as f64 * 100.0 / total as f64 } else { 0.0 };
                        disks.push(json!({
                            "mount": f[0], "dev": f[0], "fs": "",
                            "total_mb": total, "used_mb": used, "avail_mb": free,
                            "used_pct": (pct * 10.0).round() / 10.0,
                        }));
                    }
                }
                _ => {}
            }
        }
        v["host"] = json!({
            "hostname": hostname,
            "os": os,
            "kernel": kernel,
            "arch": std::env::consts::ARCH,
            "uptime_secs": uptime,
        });
        v["cpu"] = json!({ "model": cpu_model, "cores": cpu_cores, "load": [], "usage_pct": cpu_load });
        v["mem"] = json!({
            "total_mb": mem_total / 1024,
            "avail_mb": mem_avail / 1024,
            "swap_total_mb": swap_total / 1024,
            "swap_free_mb": null,
        });
        v["disks"] = json!(disks);
        // 网络（best-effort）：网卡/MAC/状态、IPv4、默认网关、DNS（一条 PowerShell）
        let nscript = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;\
foreach ($a in (Get-NetAdapter | Where-Object {$_.Status -eq 'Up'})) { \"net=$($a.Name)|$($a.MacAddress)|$($a.Status)\" };\
foreach ($c in (Get-NetIPConfiguration | Where-Object {$_.IPv4Address -ne $null})) { \"ipv4=$($c.InterfaceAlias)|$($c.IPv4Address.IPAddress)\" };\
$gw=(Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | Select-Object -First 1).NextHop;\
\"gw=$gw\";\
foreach ($d in (Get-DnsClientServerAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue)) { \"dns=$($d.ServerAddresses -join ',')\" }";
        let nout = ps(nscript).unwrap_or_default();
        let mut ifaces: Vec<Value> = Vec::new();
        let mut ips: Vec<(String, String)> = Vec::new();
        let mut gw2: Option<String> = None;
        let mut dns2: Vec<String> = Vec::new();
        for line in nout.lines() {
            let Some((k, val)) = line.split_once('=') else { continue };
            match k.trim() {
                "net" => {
                    let f: Vec<&str> = val.trim().split('|').collect();
                    if f.len() == 3 {
                        ifaces.push(json!({"name": f[0], "mac": f[1].to_lowercase(), "state": f[2].to_lowercase(), "ipv4": Vec::<String>::new(), "ipv6": Vec::<String>::new()}));
                    }
                }
                "ipv4" => {
                    if let Some((n, ip)) = val.trim().split_once('|') {
                        ips.push((n.to_string(), ip.to_string()));
                    }
                }
                "gw" => {
                    let g = val.trim();
                    if !g.is_empty() {
                        gw2 = Some(g.to_string());
                    }
                }
                "dns" => {
                    for d in val.trim().split(',') {
                        let d = d.trim();
                        if !d.is_empty() && !dns2.iter().any(|x| x == d) {
                            dns2.push(d.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        for (ni, ip) in &ips {
            for vobj in ifaces.iter_mut() {
                if vobj["name"].as_str() == Some(ni.as_str()) {
                    if let Some(arr) = vobj["ipv4"].as_array_mut() {
                        arr.push(json!(ip.clone()));
                    }
                }
            }
        }
        v["network"] = json!({
            "interfaces": ifaces,
            "gateway": gw2,
            "dns": dns2,
            "listen": [],
            "connections": null,
            "firewall": null,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// TTL 缓存语义：TTL 内命中(带 cached_age_secs)、过期重采、refresh 强制重采
    #[test]
    fn ttl_cache_semantics() {
        let cache: Mutex<Option<(u64, Value)>> = Mutex::new(None);
        let calls = AtomicU64::new(0);
        let mk = |now: u64| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            json!({"platform": "test", "collected_at": now, "seq": n})
        };
        let a = snapshot_in(&cache, false, 1000, mk);
        assert_eq!(a["seq"], 1);
        let b = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS - 1, mk);
        assert_eq!(b["seq"], 1, "TTL 内应命中缓存");
        assert_eq!(b["cached_age_secs"], ENV_TTL_SECS - 1);
        let c = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS, mk);
        assert_eq!(c["seq"], 2, "TTL 过期应重采");
        assert!(c.get("cached_age_secs").is_none());
        let d = snapshot_in(&cache, true, 1000 + ENV_TTL_SECS, mk);
        assert_eq!(d["seq"], 3, "refresh 应强制重采");
        assert!(d.get("cached_age_secs").is_none());
    }

    /// 真实采集：必有 hostname/platform/版本；Linux 下 cpu/mem/disks 应非空
    #[test]
    fn collect_real_snapshot() {
        let a = collect_all(now_unix());
        assert_eq!(a["platform"], std::env::consts::OS);
        assert_eq!(a["ttl_secs"], ENV_TTL_SECS);
        assert!(!a["host"]["hostname"].as_str().unwrap_or("").is_empty());
        assert!(a["lyzbot_version"].as_str().unwrap_or("").contains("git"));
        #[cfg(target_os = "linux")]
        {
            assert!(a["mem"]["total_mb"].as_u64().unwrap_or(0) > 0, "{a}");
            assert!(a["cpu"]["cores"].as_u64().unwrap_or(0) > 0, "{a}");
            assert!(!a["cpu"]["model"].as_str().unwrap_or("").is_empty(), "{a}");
            assert!(a["disks"].as_array().map(|d| !d.is_empty()).unwrap_or(false), "{a}");
            assert!(a["cpu"]["load"].as_array().map(|l| l.len() == 3).unwrap_or(false), "{a}");
            // 网络：接口/MAC/IPv4/监听端口/连接/防火墙
            let net = &a["network"];
            let ifs = net["interfaces"].as_array().cloned().unwrap_or_default();
            assert!(!ifs.is_empty(), "{net}");
            assert!(
                ifs.iter().any(|i| i["mac"].as_str().map(|m| m.len() == 17).unwrap_or(false)),
                "{net}"
            );
            assert!(
                ifs.iter().any(|i| i["ipv4"].as_array().map(|v| !v.is_empty()).unwrap_or(false)),
                "{net}"
            );
            assert!(!net["listen"].as_array().cloned().unwrap_or_default().is_empty(), "{net}");
            assert!(net["connections"]["established"].is_u64(), "{net}");
            assert!(net["firewall"].is_object(), "{net}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_net_addr_decoding() {
        use super::linux::decode_proc_addr;
        assert_eq!(decode_proc_addr("0100007F:1F90", false).as_deref(), Some("127.0.0.1/8080"));
        assert_eq!(decode_proc_addr("00000000000000000000000001000000:01BB", true).as_deref(), Some("::1/443"));
        let m = decode_proc_addr("0000000000000000FFFF00000100007F:0A0A", true).unwrap();
        assert!(m.contains("::ffff:127.0.0.1") && m.ends_with("/2570"), "{m}");
        assert!(decode_proc_addr("zz:01", false).is_none());
        assert!(decode_proc_addr("1234:01", false).is_none());
    }
}
