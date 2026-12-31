//! 虚拟 MFA（TOTP，RFC 6238）：6 位验证码、30s 步长、SHA-1、±1 步时钟偏移容忍。
//! 零新依赖（用已有 sha1 crate 手写 HMAC-SHA1）。密钥以 base32 存在
//! `<data_dir>/dashboard_totp.secret`（0600）；存在即代表启用了「开新远程对话要 MFA」。
//! 验证成功会记下匹配的 step，同一个 step 的验证码不可重复用（防重放）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const TOTP_STEP_SECS: u64 = 30;
pub const TOTP_DIGITS: usize = 6;
/// 允许的步数偏移（±1 步 = ±30s，吸收手机/电脑对时误差）
pub const TOTP_SKEW_STEPS: u64 = 1;

/// 已用过的最新 step（防同一验证码重放；落盘 <dir>/dashboard_totp.laststep，跨进程/重启也生效）
static LAST_STEP: AtomicU64 = AtomicU64::new(0);

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let mut h = Sha1::new();
        h.update(key);
        let d = h.finalize();
        k[..20].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut ih = Sha1::new();
    ih.update(ipad);
    ih.update(msg);
    let inner = ih.finalize();
    let mut oh = Sha1::new();
    oh.update(opad);
    oh.update(inner);
    let out = oh.finalize();
    let mut r = [0u8; 20];
    r.copy_from_slice(&out);
    r
}

/// HOTP（RFC 4226）：HMAC-SHA1 + 动态截断
pub fn hotp(secret: &[u8], counter: u64, digits: usize) -> String {
    let mac = hmac_sha1(secret, &counter.to_be_bytes());
    let off = (mac[19] & 0x0f) as usize;
    let code = ((mac[off] as u32 & 0x7f) << 24)
        | ((mac[off + 1] as u32) << 16)
        | ((mac[off + 2] as u32) << 8)
        | (mac[off + 3] as u32);
    let m = 10u32.pow(digits as u32);
    format!("{:0width$}", code % m, width = digits)
}

/// base32 解码（忽略空白/大小写/`=` 填充）
pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let clean: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=' && *b != b'-')
        .map(|b| b.to_ascii_uppercase())
        .collect();
    let mut out = Vec::new();
    let mut buf: u64 = 0;
    let mut bits = 0u32;
    for c in clean {
        let v = ALPHA.iter().position(|a| *a == c)? as u64;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// base32 编码（大写、无填充）
pub fn base32_encode(data: &[u8]) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let mut buf: u64 = 0;
    let mut bits = 0u32;
    for b in data {
        buf = (buf << 8) | *b as u64;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHA[((buf >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHA[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// 最近一次已用的 step 文件（同目录持久化：`dashboard_totp.laststep`）
pub fn laststep_path(dir: &Path) -> PathBuf {
    dir.join("dashboard_totp.laststep")
}

fn load_last_step(dir: &Path) -> u64 {
    let from_file = std::fs::read_to_string(laststep_path(dir))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    from_file.max(LAST_STEP.load(Ordering::SeqCst))
}

fn store_last_step(dir: &Path, step: u64) {
    LAST_STEP.store(step, Ordering::SeqCst);
    let p = laststep_path(dir);
    let tmp = dir.join("dashboard_totp.laststep.tmp");
    if std::fs::write(&tmp, step.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// 校验验证码（±SKEW 步内任一窗口命中且 step 未被用过）。
/// 返回匹配的 step；失败返回 None。成功时登记 step 防重放（落盘，跨进程也拦重放）。
pub fn verify_step(dir: &Path, secret_b32: &str, code: &str, now_unix: u64) -> Option<u64> {
    let code = code.trim();
    if code.len() != TOTP_DIGITS || !code.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let secret = base32_decode(secret_b32)?;
    if secret.is_empty() {
        return None;
    }
    let cur = now_unix / TOTP_STEP_SECS;
    let mut hit: Option<u64> = None;
    for d in 0..=TOTP_SKEW_STEPS * 2 {
        let step = if d == 0 { cur } else if d % 2 == 1 { cur.wrapping_sub(d.div_ceil(2)) } else { cur + d / 2 };
        if step == 0 {
            continue;
        }
        let expect = hotp(&secret, step, TOTP_DIGITS);
        // 常数时间比较（同长度）
        let ok = expect
            .bytes()
            .zip(code.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
        if ok {
            // 取最接近当前步的命中
            hit = Some(match hit {
                Some(prev) if prev.abs_diff(cur) <= step.abs_diff(cur) => prev,
                _ => step,
            });
        }
    }
    let step = hit?;
    // 防重放：同一 step（或更早的）不认（读盘 + 内存取大）
    let last = load_last_step(dir);
    if step <= last {
        return None;
    }
    store_last_step(dir, step);
    Some(step)
}

/// 测试用：重置防重放状态（内存）
#[cfg(test)]
pub fn reset_replay_state() {
    LAST_STEP.store(0, Ordering::SeqCst);
}

/// 测试用：模拟进程重启（内存清空，落盘 laststep 保留）
#[cfg(test)]
pub fn reset_replay_state_keep_file() {
    LAST_STEP.store(0, Ordering::SeqCst);
}

// ---------------- MFA 猜测限速（6 位码可被暴力枚举，必须限） ----------------

/// 60s 内错这么多次 → 封
pub const MFA_FAIL_MAX: u32 = 5;
const MFA_WINDOW_SECS: u64 = 60;
const MFA_BLOCK_BASE_SECS: u64 = 60;
const MFA_BLOCK_MAX_SECS: u64 = 900;

/// (窗口内失败次数, 窗口起点, 封禁到)
fn mfa_fails() -> &'static std::sync::Mutex<(u32, u64, u64)> {
    static M: std::sync::OnceLock<std::sync::Mutex<(u32, u64, u64)>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new((0, 0, 0)))
}

/// 封禁中 → Some(还需等待秒数)
pub fn mfa_blocked(now: u64) -> Option<u64> {
    let m = mfa_fails().lock().unwrap();
    if m.2 > now {
        Some(m.2 - now)
    } else {
        None
    }
}

pub fn mfa_fail(now: u64) {
    let mut m = mfa_fails().lock().unwrap();
    if now.saturating_sub(m.1) > MFA_WINDOW_SECS {
        m.0 = 0;
        m.1 = now;
        if m.2 <= now {
            m.2 = 0;
        }
    }
    m.0 = m.0.saturating_add(1);
    if m.0 >= MFA_FAIL_MAX {
        let over = m.0 - MFA_FAIL_MAX;
        let secs = MFA_BLOCK_BASE_SECS.saturating_mul(1u64 << over.min(4)).min(MFA_BLOCK_MAX_SECS);
        m.2 = now + secs;
    }
}

pub fn mfa_ok() {
    *mfa_fails().lock().unwrap() = (0, 0, 0);
}

/// 密钥文件路径：`<dir>/dashboard_totp.secret`（0600；存在 = 已启用 MFA）
pub fn secret_path(dir: &std::path::Path) -> PathBuf {
    dir.join("dashboard_totp.secret")
}

/// 读密钥（去空白）；不存在/空 → None
pub fn load_secret(dir: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(secret_path(dir)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 生成并保存一个新密钥（返回 base32 明文）；旧文件被覆盖（CLI 侧用 dashboard_totp_armed 判重，见 main.rs totp init）
pub fn init_secret(dir: &std::path::Path) -> std::io::Result<String> {
    use rand::RngCore;
    let mut raw = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut raw);
    let b32 = base32_encode(&raw);
    std::fs::create_dir_all(dir)?;
    let p = secret_path(dir);
    std::fs::write(&p, &b32)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    // 同时落 armed 标记（记录指纹），用于之后的 fail-closed 防篡改校验
    let _ = arm_secret(dir, &b32);
    Ok(b32)
}

/// 密钥指纹：sha1(secret) 前 8 字节 hex（16 字符）——只用于检测「密钥被换」
pub fn secret_fingerprint(secret: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(secret.trim().as_bytes());
    let d = h.finalize();
    d.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// armed 标记文件：记录「曾经启用过 MFA」时的密钥指纹。
/// 存在它 → MFA 视为已启用（fail-closed）：之后 secret 文件被删/被换，
/// 不会静默关掉 MFA，而是校验失败 → 拒绝 + 审计（dash: mfa_secret_missing / mfa_secret_mismatch）
pub fn armed_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("dashboard_totp.armed")
}

/// 读 armed 指纹；无/空 → None
pub fn armed_fingerprint(dir: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(armed_path(dir)).ok()?;
    let s = s.lines().next().unwrap_or("").trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 写 armed 指纹（0600，tmp+rename），返回写入的指纹
pub fn arm_secret(dir: &std::path::Path, secret: &str) -> std::io::Result<String> {
    std::fs::create_dir_all(dir)?;
    let fp = secret_fingerprint(secret);
    let p = armed_path(dir);
    let tmp = p.with_extension("armed.tmp");
    std::fs::write(&tmp, format!("{fp}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &p)?;
    Ok(fp)
}

/// otpauth:// URI（给手机验证器 App 扫描/手动录入）
pub fn otpauth_uri(secret_b32: &str, account: &str) -> String {
    format!("otpauth://totp/lyzbot:{account}?secret={secret_b32}&issuer=lyzbot&digits=6&period=30")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 附录 B 的 SHA-1 测试向量（secret = "12345678901234567890"，6 位）
    #[test]
    fn rfc6238_vectors() {
        let secret = b"12345678901234567890";
        // T=59s → step 1 → 287082；T=1111111109 → step 37037036 → 081804；T=1234567890 → step 41152263 → 005924
        assert_eq!(hotp(secret, 1, 6), "287082");
        assert_eq!(hotp(secret, 37037036, 6), "081804");
        assert_eq!(hotp(secret, 41152263, 6), "005924");
        let b32 = base32_encode(secret);
        assert_eq!(b32, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(base32_decode(&b32).unwrap(), secret);
    }

    #[test]
    fn base32_roundtrip_and_tolerance() {
        for n in [0usize, 1, 5, 10, 20, 33] {
            let data: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
            let enc = base32_encode(&data);
            assert_eq!(base32_decode(&enc).unwrap(), data, "n={n}");
        }
        // 小写/空格/填充容忍
        assert_eq!(
            base32_decode("gezd gnbv gy3t qojq gezd gnbv gy3t qojq====").unwrap(),
            b"12345678901234567890"
        );
        assert!(base32_decode("!!!!").is_none());
    }

    #[test]
    fn verify_with_skew_and_replay_guard() {
        let mk_dir = |tag: &str| {
            let d = std::env::temp_dir().join(format!("lyzbot-totp-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        let secret = base32_encode(b"12345678901234567890");
        let now = 1_700_000_000u64; // 固定时间
        let step = now / TOTP_STEP_SECS;
        // 1) 正常验证 + 同码重放拒 + 下一窗口可用
        reset_replay_state();
        let d1 = mk_dir("a");
        let code = hotp(b"12345678901234567890", step, 6);
        assert_eq!(verify_step(&d1, &secret, &code, now), Some(step));
        assert_eq!(verify_step(&d1, &secret, &code, now), None, "同一个验证码再用应拒（防重放）");
        let next = hotp(b"12345678901234567890", step + 1, 6);
        assert_eq!(verify_step(&d1, &secret, &next, now), Some(step + 1));
        // 2) 模拟进程重启（内存清空、落盘 laststep 保留）：同码仍拒
        reset_replay_state_keep_file();
        assert_eq!(verify_step(&d1, &secret, &next, now), None, "落盘 step 应跨重启拦重放");
        // 3) ±1 步容错：全新目录，用上一窗口（30s 前）的码
        reset_replay_state();
        let d2 = mk_dir("b");
        let prev = hotp(b"12345678901234567890", step - 1, 6);
        assert_eq!(verify_step(&d2, &secret, &prev, now), Some(step - 1), "上一窗口（30s 前）应容忍");
        // 4) 错码 / 格式错 → 拒
        let d3 = mk_dir("c");
        assert_eq!(verify_step(&d3, &secret, "000000", now + 7 * 3600), None);
        assert_eq!(verify_step(&d3, &secret, "12345", now), None);
        assert_eq!(verify_step(&d3, &secret, "abcdef", now), None);
        reset_replay_state();
        let _ = std::fs::remove_dir_all(&d1);
        let _ = std::fs::remove_dir_all(&d2);
        let _ = std::fs::remove_dir_all(&d3);
    }

    #[test]
    fn mfa_fail_throttle() {
        mfa_ok();
        let t0 = 1_700_000_000u64;
        assert!(mfa_blocked(t0).is_none());
        for _ in 0..MFA_FAIL_MAX {
            mfa_fail(t0);
        }
        assert!(mfa_blocked(t0).is_some(), "连续失败达阈值应封");
        assert!(mfa_blocked(t0 + 61).is_none(), "60s 后解封");
        mfa_ok();
        assert!(mfa_blocked(t0).is_none(), "成功后清零");
    }

    #[test]
    fn secret_file_roundtrip_and_uri() {
        let dir = std::env::temp_dir().join(format!("lyzbot-totp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_secret(&dir).is_none());
        let s = init_secret(&dir).unwrap();
        assert_eq!(load_secret(&dir).as_deref(), Some(s.as_str()));
        assert!(s.len() >= 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(secret_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
        let uri = otpauth_uri(&s, "hub");
        assert!(uri.starts_with("otpauth://totp/lyzbot:hub?secret="), "{uri}");
        assert!(uri.contains("issuer=lyzbot"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
