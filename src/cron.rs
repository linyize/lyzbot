// 定时任务（M3）：SQLite cron 表 + 每个通道进程内 tick 循环。
// 表达式：标准 5 字段 minute hour dom month dow（本地时间），支持 *、a、a-b、*/n、a-b/n、逗号列表；
// dow 0/7 都是周日。target 形如 qq:c2c:<openid> / qq:group:<gid> / wecom:single:<userid> / wecom:group:<chatid>，
// 各通道进程只跑自己前缀的任务（靠 target 前缀分流，避免两进程重复触发）。

/// 取本地时间 (minute, hour, dom, month(1-12), dow(0=Sun))
#[cfg(unix)]
pub fn local_now() -> (i32, i32, u32, u32, u32) {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_min, tm.tm_hour, tm.tm_mday as u32, (tm.tm_mon + 1) as u32, tm.tm_wday as u32)
    }
}

/// Windows：本地时间（用 chrono Local，见 Cargo.toml 的 cfg(windows) 依赖）
#[cfg(windows)]
pub fn local_now() -> (i32, i32, u32, u32, u32) {
    use chrono::{Datelike, Local, Timelike};
    let n = Local::now();
    (
        n.minute() as i32,
        n.hour() as i32,
        n.day(),
        n.month(),
        n.weekday().num_days_from_sunday(),
    )
}

/// 当前分钟编号（unix 秒 / 60），用于 last_run 去重
pub fn minute_key() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 / 60)
        .unwrap_or(0)
}

/// 单个字段匹配：field 支持 *、a、a-b、*/n、a/n、a-b/n、逗号列表
fn field_match(field: &str, val: i32) -> bool {
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<i32>().unwrap_or(1).max(1)),
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (0, 59) // 上限由 val 决定，范围宽一点没关系
        } else if let Some((a, b)) = range.split_once('-') {
            match (a.parse::<i32>(), b.parse::<i32>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => continue,
            }
        } else if let Ok(a) = range.parse::<i32>() {
            (a, a)
        } else {
            continue;
        };
        if step == 1 {
            if val >= lo && val <= hi {
                return true;
            }
        } else {
            // */n 从 lo 起每 n 一个
            let start = if range == "*" { 0 } else { lo };
            if val >= start && val <= hi && (val - start) % step == 0 {
                return true;
            }
        }
    }
    false
}

/// 判断 cron 表达式当前是否命中（五字段）
pub fn cron_match(expr: &str, minute: i32, hour: i32, dom: u32, month: u32, dow: u32) -> bool {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return false;
    }
    let dow_match = {
        // dow 字段 0 和 7 都表示周日
        let v = dow as i32;
        field_match(f[4], v) || (v == 0 && field_match(f[4], 7))
    };
    field_match(f[0], minute)
        && field_match(f[1], hour)
        && field_match(f[2], dom as i32)
        && field_match(f[3], month as i32)
        && dow_match
}

/// 当前本地时间是否命中
pub fn is_due_now(expr: &str) -> bool {
    let (m, h, dom, mon, dow) = local_now();
    cron_match(expr, m, h, dom, mon, dow)
}

/// 补跑回看窗口（分钟）：错过的 occurrence 超过 7 天就不再补跑（对齐 dsh 的 latest-only catch-up）
pub const CATCHUP_LOOKBACK_MIN: i64 = 7 * 24 * 60;

/// 补跑判定阈值（分钟）：tick 间隔 20s，准点触发时 now_min == due_min；
/// 任何 late ≥ 1（错过了原定分钟）即标记为“补跑”
pub const CATCHUP_LATE_MIN: i64 = 0;

/// 某个 unix 分钟编号对应的本地时间 (minute, hour, dom, month, dow)
#[cfg(unix)]
fn local_parts_at(epoch_min: i64) -> (i32, i32, u32, u32, u32) {
    unsafe {
        let t = (epoch_min * 60) as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_min, tm.tm_hour, tm.tm_mday as u32, (tm.tm_mon + 1) as u32, tm.tm_wday as u32)
    }
}

#[cfg(windows)]
fn local_parts_at(epoch_min: i64) -> (i32, i32, u32, u32, u32) {
    use chrono::{Datelike, Local, TimeZone, Timelike};
    match Local.timestamp_opt(epoch_min * 60, 0).single() {
        Some(n) => (
            n.minute() as i32,
            n.hour() as i32,
            n.day(),
            n.month(),
            n.weekday().num_days_from_sunday(),
        ),
        None => (0, 0, 1, 1, 0),
    }
}

/// 某个 unix 分钟编号的本地时间是否命中该 cron 表达式
pub fn cron_match_min(expr: &str, epoch_min: i64) -> bool {
    let (m, h, dom, mon, dow) = local_parts_at(epoch_min);
    cron_match(expr, m, h, dom, mon, dow)
}

/// 最近一次已到期的命中：返回 (last_run, now_min] 内**最晚**的那个命中分钟编号；
/// 倒查下界 = max(last_run, now_min - CATCHUP_LOOKBACK_MIN)。无命中返回 None。
///
/// 同时覆盖两种情形：准点（命中恰好是 now_min）与错过后补跑（命中在过去几分钟/几天内）。
/// latest-only：只返回最近一次，绝不枚举积压的多次命中（对齐 dsh-schedule 的语义）。
pub fn prev_due_after(expr: &str, now_min: i64, last_run: i64) -> Option<i64> {
    if expr.split_whitespace().count() != 5 {
        return None; // 非法表达式直接跳过，避免无谓的全窗口倒查
    }
    let floor = std::cmp::max(last_run, now_min - CATCHUP_LOOKBACK_MIN);
    if now_min <= floor {
        return None;
    }
    let mut t = now_min;
    while t > floor {
        if cron_match_min(expr, t) {
            return Some(t);
        }
        t -= 1;
    }
    None
}

/// 把 unix 分钟编号格式化成 "MM-DD HH:MM"（本地时间），用于补跑提示
pub fn format_minute_local(epoch_min: i64) -> String {
    let (m, h, dom, mon, _) = local_parts_at(epoch_min);
    format!("{mon:02}-{dom:02} {h:02}:{m:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_basic() {
        // 每天 9:30 → 2026-12-20 是周日（dow=0）
        assert!(cron_match("30 9 * * *", 30, 9, 20, 12, 0));
        assert!(!cron_match("30 9 * * *", 31, 9, 20, 12, 0));
        // 周日两种写法
        assert!(cron_match("0 8 * * 0", 0, 8, 20, 12, 0));
        assert!(cron_match("0 8 * * 7", 0, 8, 20, 12, 0));
        assert!(!cron_match("0 8 * * 1", 0, 8, 20, 12, 0));
        // 列表 + 范围 + 步长
        assert!(cron_match("0,15,30 9-17 * * *", 15, 10, 1, 1, 1));
        assert!(cron_match("*/5 * * * *", 10, 3, 5, 6, 3));
        assert!(!cron_match("*/5 * * * *", 11, 3, 5, 6, 3));
        assert!(cron_match("*/10 * * * *", 20, 0, 1, 1, 0));
        // 非法表达式
        assert!(!cron_match("bad", 0, 0, 1, 1, 0));
        assert!(!cron_match("* * * *", 0, 0, 1, 1, 0));
    }

    /// 本地时间 → unix 分钟编号（仅 unix 测试用）
    #[cfg(unix)]
    fn local_min(y: i32, mo: u32, d: u32, h: i32, mi: i32) -> i64 {
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = y - 1900;
            tm.tm_mon = mo as i32 - 1;
            tm.tm_mday = d as i32;
            tm.tm_hour = h;
            tm.tm_min = mi;
            tm.tm_isdst = -1;
            let t = libc::mktime(&mut tm);
            (t as i64) / 60
        }
    }

    #[test]
    #[cfg(unix)]
    fn prev_due_on_time() {
        let now = local_min(2026, 12, 20, 9, 30);
        let last = now - 24 * 60;
        // 9:30 准点 → 命中就是 now 本身
        assert_eq!(prev_due_after("30 9 * * *", now, last), Some(now));
        // 9:29 已命中过（last=now），同一分钟不重复
        assert_eq!(prev_due_after("30 9 * * *", now, now), None);
    }

    #[test]
    #[cfg(unix)]
    fn prev_due_latest_only() {
        // 12-25 09:30 跑过，服务停了 3 天，12-28 14:35 启动：
        // 只补最近一次命中（12-28 09:30），不是 3 条积压
        let last = local_min(2026, 12, 25, 9, 30);
        let now = local_min(2026, 12, 28, 14, 35);
        let due = prev_due_after("30 9 * * *", now, last).unwrap();
        assert_eq!(due, local_min(2026, 12, 28, 9, 30));
        // 补跑后 last_run 推进到 now → 不再命中
        assert_eq!(prev_due_after("30 9 * * *", now, now), None);
    }

    #[test]
    #[cfg(unix)]
    fn prev_due_weekly_and_interval() {
        // 2026-12-21 是周一
        let mon = local_min(2026, 12, 21, 8, 0);
        let now = local_min(2026, 12, 23, 15, 0); // 周三
        assert_eq!(prev_due_after("0 8 * * 1", now, mon - 14 * 24 * 60), Some(mon));
        // */5：10:07 的最近命中是 10:05
        let now5 = local_min(2026, 12, 20, 10, 7);
        assert_eq!(
            prev_due_after("*/5 * * * *", now5, now5 - 60),
            Some(local_min(2026, 12, 20, 10, 5))
        );
    }

    #[test]
    #[cfg(unix)]
    fn prev_due_lookback_cap() {
        // 每年 1-1 00:00 的任务，上次跑的 2026-01-01，现在 2026-12-20：
        // 最近命中 2026-01-01 已超 7 天回看窗口 → 不补跑
        let last = local_min(2026, 1, 1, 0, 0);
        let now = local_min(2026, 12, 20, 12, 0);
        assert_eq!(prev_due_after("0 0 1 1 *", now, last), None);
        // 非法表达式不补跑也不死循环
        assert_eq!(prev_due_after("bad expr", now, 0), None);
    }
}
