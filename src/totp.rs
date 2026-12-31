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

/// 存放 secret/armed/key 的目录：`$LYZBOT_TOTP_DIR` 优先（可指向 root 所有目录，
/// 防同用户进程改/删），否则默认 `<data_dir>`（profile 目录）
pub fn store_dir(dir: &std::path::Path) -> std::path::PathBuf {
    match std::env::var("LYZBOT_TOTP_DIR") {
        Ok(v) if !v.trim().is_empty() => std::path::PathBuf::from(v.trim()),
        _ => dir.to_path_buf(),
    }
}

/// 密钥文件路径：`<store_dir>/dashboard_totp.secret`（0400；内容 = `enc:v1:...` AES-256-GCM 密文，
/// 兼容读旧明文；存在 = 已启用 MFA）
pub fn secret_path(dir: &std::path::Path) -> PathBuf {
    store_dir(dir).join("dashboard_totp.secret")
}

/// 加密密钥文件（32 字节 hex，0600）
pub fn key_path(dir: &std::path::Path) -> std::path::PathBuf {
    store_dir(dir).join("dashboard_totp.key")
}

/// 加密后的 secret 前缀（格式 `enc:v1:<base64(nonce12||ciphertext||tag)>`；无前缀 = 旧明文，兼容读）
pub const ENC_PREFIX: &str = "enc:v1:";

fn hex_encode32(k: &[u8; 32]) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn load_key(dir: &std::path::Path) -> Option<[u8; 32]> {
    let s = std::fs::read_to_string(key_path(dir)).ok()?;
    hex_decode32(&s)
}

/// 读密钥；没有就生成一个写盘（0600）
fn ensure_key(dir: &std::path::Path) -> std::io::Result<[u8; 32]> {
    if let Some(k) = load_key(dir) {
        return Ok(k);
    }
    use rand::RngCore;
    let mut k = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut k);
    write_private(&key_path(dir), &format!("{}\n", hex_encode32(&k)), 0o600)?;
    Ok(k)
}

/// 私密写：tmp（指定权限）→ rename 覆盖目标（原子；目标只读也能覆盖）
fn write_private(p: &std::path::Path, content: &str, mode: u32) -> std::io::Result<()> {
    if let Some(par) = p.parent() {
        std::fs::create_dir_all(par)?;
    }
    let mut t = p.as_os_str().to_os_string();
    t.push(format!(".tmp{}", std::process::id()));
    let t = std::path::PathBuf::from(t);
    std::fs::write(&t, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&t, std::fs::Permissions::from_mode(mode));
    }
    // Windows 的 rename 不覆盖已存在目标：失败先删再改名
    if std::fs::rename(&t, p).is_err() {
        let _ = std::fs::remove_file(p);
        std::fs::rename(&t, p)?;
    }
    Ok(())
}

/// AES-256-GCM 加密 secret → `enc:v1:<b64>`
fn encrypt_secret(key: &[u8; 32], plain: &str) -> Option<String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Key, Nonce};
    use base64::Engine as _;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut nonce = [0u8; 12];
    {
        use rand::RngCore;
        rand::thread_rng().fill_bytes(&mut nonce);
    }
    let ct = cipher.encrypt(Nonce::from_slice(&nonce), plain.as_bytes()).ok()?;
    let mut blob = nonce.to_vec();
    blob.extend_from_slice(&ct);
    Some(format!("{ENC_PREFIX}{}", base64::engine::general_purpose::STANDARD.encode(&blob)))
}

/// 解密 `enc:v1:...`；格式不对/密钥不对 → None
fn decrypt_secret(key: &[u8; 32], s: &str) -> Option<String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Key, Nonce};
    use base64::Engine as _;
    let b64 = s.strip_prefix(ENC_PREFIX)?;
    let blob = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    if blob.len() < 12 + 16 {
        return None;
    }
    let (nonce, ct) = blob.split_at(12);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let pt = cipher.decrypt(Nonce::from_slice(nonce), ct).ok()?;
    String::from_utf8(pt).ok().map(|x| x.trim().to_string())
}

/// 读密钥（已解密；兼容旧明文文件：无 enc:v1: 前缀直接当明文）；不存在/空/解密失败 → None
pub fn load_secret(dir: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(secret_path(dir)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        return None;
    }
    if s.starts_with(ENC_PREFIX) {
        let key = load_key(dir)?;
        return decrypt_secret(&key, &s);
    }
    Some(s)
}

/// 明文 secret 文件就地加密（旧部署迁移；已加密/没有 → Ok(false)）。armed 指纹基于明文，不变
pub fn encrypt_secret_in_place(dir: &std::path::Path) -> std::io::Result<bool> {
    let p = secret_path(dir);
    let raw = match std::fs::read_to_string(&p) {
        Ok(s) => s,
        Err(_) => return Ok(false),
    };
    let s = raw.trim().to_string();
    if s.is_empty() || s.starts_with(ENC_PREFIX) {
        return Ok(false);
    }
    let key = ensure_key(dir)?;
    let enc = encrypt_secret(&key, &s)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "加密失败"))?;
    write_private(&p, &format!("{enc}\n"), 0o400)?;
    Ok(true)
}

/// 生成并保存一个新密钥（返回 base32 明文；磁盘写加密文件 0400 + key 0600 + armed 指纹）。
/// 覆盖保护在 CLI 层（`lyzbot totp init` 已有密钥拒绝覆盖，--force 才重设）
pub fn init_secret(dir: &std::path::Path) -> std::io::Result<String> {
    use rand::RngCore;
    let mut raw = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut raw);
    let b32 = base32_encode(&raw);
    std::fs::create_dir_all(store_dir(dir))?;
    let key = ensure_key(dir)?;
    let enc = encrypt_secret(&key, &b32)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "加密失败"))?;
    write_private(&secret_path(dir), &format!("{enc}\n"), 0o400)?;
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
    store_dir(dir).join("dashboard_totp.armed")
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
    std::fs::create_dir_all(store_dir(dir))?;
    let fp = secret_fingerprint(secret);
    let p = armed_path(dir);
    let tmp = p.with_extension("armed.tmp");
    std::fs::write(&tmp, format!("{fp}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&p);
        std::fs::rename(&tmp, &p)?;
    }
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
            assert_eq!(m, 0o400, "secret 文件只读");
            let km = std::fs::metadata(key_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(km, 0o600, "key 文件 0600");
        }
        // 磁盘上不是明文 secret，而是 enc:v1: 密文
        let on_disk = std::fs::read_to_string(secret_path(&dir)).unwrap();
        assert!(on_disk.starts_with(ENC_PREFIX), "{on_disk}");
        assert!(!on_disk.contains(&s), "磁盘不应出现明文 secret");
        let uri = otpauth_uri(&s, "hub");
        assert!(uri.starts_with("otpauth://totp/lyzbot:hub?secret="), "{uri}");
        assert!(uri.contains("issuer=lyzbot"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 加密存储：明文旧文件可读 + 原地加密后可读 + 指纹不变；key 缺失/错 key → 解密失败(None)
    #[test]
    fn secret_encrypted_at_rest_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("lyzbot-totp-enc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plain = base32_encode(b"0123456789abcdefghij");
        // 1) 旧明文文件：可读、指纹稳定
        std::fs::write(secret_path(&dir), &plain).unwrap();
        assert_eq!(load_secret(&dir).as_deref(), Some(plain.as_str()));
        let fp = secret_fingerprint(&plain);
        arm_secret(&dir, &plain).unwrap();
        // 2) 原地加密：返回 true，再调返回 false（幂等）；磁盘是密文；仍可读；指纹不变
        assert!(encrypt_secret_in_place(&dir).unwrap());
        assert!(!encrypt_secret_in_place(&dir).unwrap());
        let on_disk = std::fs::read_to_string(secret_path(&dir)).unwrap();
        assert!(on_disk.starts_with(ENC_PREFIX) && !on_disk.contains(&plain));
        assert_eq!(load_secret(&dir).as_deref(), Some(plain.as_str()));
        assert_eq!(secret_fingerprint(&load_secret(&dir).unwrap()), fp);
        assert_eq!(armed_fingerprint(&dir), Some(fp));
        // 3) key 丢失 → 读不出（fail-closed 由上层 403+审计）
        std::fs::remove_file(key_path(&dir)).unwrap();
        assert!(load_secret(&dir).is_none());
        // 4) key 换成别的 → 解密失败
        write_private(&key_path(&dir), &format!("{}\n", "ab".repeat(32)), 0o600).unwrap();
        assert!(load_secret(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
