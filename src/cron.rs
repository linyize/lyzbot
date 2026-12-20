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
}
