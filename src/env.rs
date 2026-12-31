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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 快照缓存 TTL（秒）：TTL 内直接回缓存，过期后先回旧快照并后台重采（stale-while-revalidate）
pub const ENV_TTL_SECS: u64 = 60;

/// 进程内快照缓存：`slot` = (采集时间, 快照)；`refreshing` = 后台重采进行中标志（防重入堆叠）
pub struct CacheState {
    slot: Mutex<Option<(u64, Value)>>,
    refreshing: AtomicBool,
}

impl CacheState {
    fn new() -> Self {
        Self { slot: Mutex::new(None), refreshing: AtomicBool::new(false) }
    }
}

static CACHE: OnceLock<Arc<CacheState>> = OnceLock::new();

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 取环境快照；`refresh=true` 忽略 TTL 立即同步重采（缓存同时更新）。
/// 否则：TTL 内回缓存；TTL 过期但已有旧快照 → 立刻回旧快照（带 `stale: true`）并后台线程重采
/// （Windows 冷采集 ~6s，不能让远程 /api/env 请求同步等）；从未采过才同步采。
pub fn snapshot(refresh: bool) -> Value {
    let c = CACHE.get_or_init(|| Arc::new(CacheState::new()));
    snapshot_in(c, refresh, now_unix(), |now| collect_all(now, true), &|f| {
        std::thread::spawn(f);
    })
}

/// 缓存逻辑本体（可注入时钟/采集器/后台执行器，便于测试）
fn snapshot_in<F, S>(c: &Arc<CacheState>, refresh: bool, now: u64, collect: F, spawn: &S) -> Value
where
    F: Fn(u64) -> Value + Send + Sync + 'static,
    S: Fn(Box<dyn FnOnce() + Send>),
{
    let collect = Arc::new(collect);
    if !refresh {
        let cached = c.slot.lock().ok().and_then(|g| g.clone());
        if let Some((ts, v)) = cached {
            let age = now.saturating_sub(ts);
            if age < ENV_TTL_SECS {
                let mut v = v;
                if let Some(o) = v.as_object_mut() {
                    o.insert("cached_age_secs".into(), json!(age));
                }
                return v;
            }
            // stale-while-revalidate：先回旧快照，后台重采（已有重采在跑则不重复起）
            if !c.refreshing.swap(true, Ordering::SeqCst) {
                let c2 = Arc::clone(c);
                let f2 = Arc::clone(&collect);
                spawn(Box::new(move || {
                    let v = f2(now);
                    if let Ok(mut g) = c2.slot.lock() {
                        *g = Some((now, v));
                    }
                    c2.refreshing.store(false, Ordering::SeqCst);
                }));
            }
            let mut v = v;
            if let Some(o) = v.as_object_mut() {
                o.insert("cached_age_secs".into(), json!(age));
                o.insert("stale".into(), json!(true));
            }
            return v;
        }
    }
    let v = collect(now);
    if let Ok(mut g) = c.slot.lock() {
        *g = Some((now, v.clone()));
    }
    v
}

fn lyzbot_version() -> String {
    let sha = option_env!("LYZBOT_GIT_SHA").unwrap_or("nogit");
    format!("{} (git {})", env!("CARGO_PKG_VERSION"), sha)
}

/// 本机内网 IPv4：UDP socket `connect` 到公网地址（不发包，只让内核选路由），取本地端地址；
/// 跨平台、零子进程；无默认路由时 None
fn local_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // 不会真的发包，仅触发路由选择；被防火墙挡住也无所谓
    s.connect("223.5.5.5:53").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() => Some(ip.to_string()),
        _ => None,
    }
}

/// 从探测服务的响应里抠出第一个 IPv4（"当前 IP：1.2.3.4 来自于…" / "1.2.3.4\n" 都行）
fn first_ipv4(s: &str) -> Option<String> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|t| t.parse::<std::net::Ipv4Addr>().is_ok())
        .map(|t| t.to_string())
}

/// 外网出口 IP：直连（`.no_proxy()`——本机 HTTP(S)_PROXY 的出口不是本机出口）轮询探测服务；
/// 全部失败 = None。返回 (ip, 命中的服务 URL)。
fn public_ip_direct() -> Option<(String, String)> {
    const SERVICES: &[&str] = &[
        "https://myip.ipip.net",
        "https://ip.sb",
        "https://ifconfig.me/ip",
        "https://ipinfo.io/ip",
    ];
    // 单独线程 + 独立 runtime：collect 可能在 tokio 上下文里同步调用，不能直接 block_on
    let h = std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        rt.block_on(async {
            let c = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .ok()?;
            for u in SERVICES {
                if let Ok(r) = c.get(*u).send().await {
                    if r.status().is_success() {
                        if let Ok(t) = r.text().await {
                            if let Some(ip) = first_ipv4(&t) {
                                return Some((ip, u.to_string()));
                            }
                        }
                    }
                }
            }
            None
        })
    });
    h.join().ok().flatten()
}

fn collect_all(now: u64, fetch_public: bool) -> Value {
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
        "network": { "local_ip": null, "public_ip": null, "public_ip_source": null },
        "gpu": null,
    });
    #[cfg(target_os = "linux")]
    linux::fill(&mut v);
    #[cfg(target_os = "macos")]
    macos::fill(&mut v);
    #[cfg(target_os = "windows")]
    windows::fill(&mut v);
    // 网络只留两项：内网 IP（路由出口网卡）+ 外网出口 IP（直连探测，可 None）
    let pub_ip = if fetch_public { public_ip_direct() } else { None };
    v["network"] = json!({
        "local_ip": local_ip(),
        "public_ip": pub_ip.as_ref().map(|(ip, _)| ip.clone()),
        "public_ip_source": pub_ip.as_ref().map(|(_, src)| src.clone()),
    });
    v
}

// ---------------- Linux：纯文件读取，零子进程 ----------------

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::{HashMap, HashSet};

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
    }

    // （网络明细已裁剪：network 块由顶层 collect_all 统一填 local_ip/public_ip）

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
        // （网络明细已裁剪：network 块由顶层 collect_all 统一填 local_ip/public_ip）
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
        // （网络明细已裁剪：network 块由顶层 collect_all 统一填 local_ip/public_ip；顺带省掉一条 PowerShell，冷采集更快）
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// TTL 缓存语义：TTL 内命中(带 cached_age_secs)、过期先回旧快照(stale:true)+后台重采、refresh 强制同步重采
    #[test]
    fn ttl_cache_semantics() {
        let cache = Arc::new(CacheState::new());
        let calls = Arc::new(AtomicU64::new(0));
        let mk = {
            let calls = Arc::clone(&calls);
            move |now: u64| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                json!({"platform": "test", "collected_at": now, "seq": n})
            }
        };
        // 测试里后台重采先入队、手动执行
        let jobs: std::cell::RefCell<Vec<Box<dyn FnOnce() + Send>>> = std::cell::RefCell::new(Vec::new());
        let run_jobs = |jobs: &std::cell::RefCell<Vec<Box<dyn FnOnce() + Send>>>| {
            let mut js = jobs.borrow_mut();
            for j in js.drain(..) {
                j();
            }
        };
        let spawn = |f: Box<dyn FnOnce() + Send>| jobs.borrow_mut().push(f);
        let a = snapshot_in(&cache, false, 1000, mk.clone(), &spawn);
        assert_eq!(a["seq"], 1, "冷启动应同步采集");
        let b = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS - 1, mk.clone(), &spawn);
        assert_eq!(b["seq"], 1, "TTL 内应命中缓存");
        assert_eq!(b["cached_age_secs"], ENV_TTL_SECS - 1);
        assert!(b.get("stale").is_none());
        // TTL 过期：立即回旧快照(stale:true)，不阻塞在采集上；重采入队
        let c = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS, mk.clone(), &spawn);
        assert_eq!(c["seq"], 1, "过期应立刻回旧快照（stale-while-revalidate）");
        assert_eq!(c["stale"], true);
        assert_eq!(c["cached_age_secs"], ENV_TTL_SECS);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "过期那次不应同步采集");
        assert_eq!(jobs.borrow().len(), 1, "应排入一个后台重采任务");
        // 重采进行中再来请求：不再重复排后台任务
        let c2 = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS + 1, mk.clone(), &spawn);
        assert_eq!(c2["seq"], 1);
        assert_eq!(jobs.borrow().len(), 1, "重采进行中不重复起");
        // 执行后台重采 → 缓存更新
        run_jobs(&jobs);
        assert!(!cache.refreshing.load(Ordering::SeqCst), "重采完成应清 refreshing 标志");
        let e = snapshot_in(&cache, false, 1000 + ENV_TTL_SECS + 2, mk.clone(), &spawn);
        assert_eq!(e["seq"], 2, "后台重采后应读到新快照");
        assert!(e.get("stale").is_none());
        assert_eq!(e["cached_age_secs"], 2, "后台重采用的采集时间戳=触发时刻(1000+TTL)");
        // refresh 强制同步重采
        let d = snapshot_in(&cache, true, 1000 + ENV_TTL_SECS + 2, mk.clone(), &spawn);
        assert_eq!(d["seq"], 3, "refresh 应强制重采");
        assert!(d.get("cached_age_secs").is_none());
    }

    /// 真实采集：必有 hostname/platform/版本；Linux 下 cpu/mem/disks 应非空
    #[test]
    fn collect_real_snapshot() {
        // fetch_public=false：单测不发外网请求；public_ip 校验放在专门测试
        let a = collect_all(now_unix(), false);
        assert_eq!(a["platform"], std::env::consts::OS);
        assert_eq!(a["ttl_secs"], ENV_TTL_SECS);
        assert!(!a["host"]["hostname"].as_str().unwrap_or("").is_empty());
        assert!(a["lyzbot_version"].as_str().unwrap_or("").contains("git"));
        // 网络：只留 local_ip/public_ip/public_ip_source 三项（其余明细已裁）
        let net = a["network"].as_object().expect("network 应为对象");
        let keys: Vec<&String> = net.keys().collect();
        assert_eq!(keys.len(), 3, "{net:?}");
        assert!(net.contains_key("local_ip") && net.contains_key("public_ip") && net.contains_key("public_ip_source"));
        assert!(a["network"]["public_ip"].is_null(), "fetch_public=false 时不应探测外网: {a}");
        #[cfg(target_os = "linux")]
        {
            assert!(a["mem"]["total_mb"].as_u64().unwrap_or(0) > 0, "{a}");
            assert!(a["cpu"]["cores"].as_u64().unwrap_or(0) > 0, "{a}");
            assert!(!a["cpu"]["model"].as_str().unwrap_or("").is_empty(), "{a}");
            assert!(a["disks"].as_array().map(|d| !d.is_empty()).unwrap_or(false), "{a}");
            assert!(a["cpu"]["load"].as_array().map(|l| l.len() == 3).unwrap_or(false), "{a}");
            // 本机有默认路由 → local_ip 应是私网 IPv4
            let lip = a["network"]["local_ip"].as_str().unwrap_or("");
            assert!(lip.parse::<std::net::Ipv4Addr>().is_ok(), "{a}");
        }
    }

    /// first_ipv4：从不同探测服务响应里抠 IP（ipip.net 中文/纯文本/带 HTML）
    #[test]
    fn first_ipv4_parsing() {
        assert_eq!(first_ipv4("当前 IP：36.251.238.234  来自于：中国 福建 厦门  联通").as_deref(), Some("36.251.238.234"));
        assert_eq!(first_ipv4("36.251.238.234\n").as_deref(), Some("36.251.238.234"));
        assert_eq!(first_ipv4("<html>ip=1.2.3.4</html>").as_deref(), Some("1.2.3.4"));
        assert_eq!(first_ipv4("no address here"), None);
        assert_eq!(first_ipv4("version 1.2.3.4.5"), None, "非法 IPv4 不认");
    }

    /// 外网 IP 探测（真实网络；失败 = 跳过断言，只断言格式正确）
    #[test]
    fn public_ip_direct_smoke() {
        match public_ip_direct() {
            Some((ip, src)) => {
                assert!(ip.parse::<std::net::Ipv4Addr>().is_ok(), "{ip} via {src}");
                assert!(src.starts_with("https://"), "{src}");
            }
            None => eprintln!("public_ip_direct: 探测全失败（离线环境跳过）"),
        }
    }
}
