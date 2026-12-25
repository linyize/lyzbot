//! 上下文预算统一口径（ContextPlan）+ 运行时自适应（ctx_auto.json）。
//!
//! 背景：此前 trim_old_tool_outputs 用「context_budget 未配置 → 写死 24000 字符」，
//! 而 maybe_compact 用「探测窗口 × 3/5」的 token 口径——两者不一致，且 24k 字符
//! 在 1M 窗口模型上不到 1%，导致每步都触发「较早工具输出已压缩」，模型把同一份
//! 文件反复重读（2026-12-25 PRJNA1569782 一轮 58 次 terminal 调用、19 次 sed 分片）。
//!
//! 现在两处预算都从 `plan()` 得来：
//!   budget_tokens = min(window/2, cap)（或显式 context_tokens / context_budget），
//!   weak 档（小模型）封顶 12k；auto_mult 由 ctx_auto.json 运行时自适应（×1.5 上调，
//!   连续 5 轮无信号 ×0.85 回落，API 上下文超限 ×0.7）。
//!   soft = 60% → 裁剪较早工具输出；hard = 85% → 历史摘要压缩。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_CAP_TOKENS: usize = 96_000;
pub const DEFAULT_FALLBACK_WINDOW: usize = 32_000;
pub const MIN_MULT: f64 = 0.5;
pub const MAX_MULT: f64 = 1.5;
const DECAY_AFTER_CLEAN_TURNS: u32 = 5;

#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub window_tokens: Option<usize>,
    pub budget_tokens: usize,
    pub budget_chars: usize,
    pub soft_tokens: usize,
    pub soft_chars: usize,
    pub hard_tokens: usize,
    pub explicit: bool,
    pub source: &'static str,
    pub weak: bool,
    pub auto_mult: f64,
    pub cap_tokens: usize,
}

/// 纯函数：从配置/窗口/weak/自动倍数推导预算。显式 context_tokens / context_budget 永远优先（不看 auto_mult）。
pub fn plan(
    ctx_tokens: Option<usize>,
    ctx_budget_chars: Option<usize>,
    window_tokens: Option<usize>,
    cap_tokens: Option<usize>,
    weak: bool,
    auto_mult: f64,
) -> Plan {
    let cap = cap_tokens.unwrap_or(DEFAULT_CAP_TOKENS).max(2_000);
    let mult = if auto_mult.is_finite() && auto_mult > 0.0 {
        auto_mult.clamp(MIN_MULT, MAX_MULT)
    } else {
        1.0
    };
    let mut explicit = false;
    let source: &'static str;
    let budget_tokens: usize;
    if let Some(t) = ctx_tokens {
        explicit = true;
        source = "context_tokens";
        budget_tokens = t.max(1);
    } else if let Some(c) = ctx_budget_chars {
        explicit = true;
        source = "context_budget";
        budget_tokens = (c / 3).max(1);
    } else {
        let w = window_tokens.unwrap_or(DEFAULT_FALLBACK_WINDOW);
        source = if window_tokens.is_some() { "window" } else { "default" };
        let base = (w / 2).min(cap);
        let mut b = ((base as f64) * mult).round() as usize;
        if weak {
            b = b.min(crate::agents::WEAK_TOK_BUDGET);
        }
        budget_tokens = b.max(1);
    }
    let soft_tokens = (budget_tokens * 6 / 10).max(1);
    let hard_tokens = (budget_tokens * 17 / 20).max(soft_tokens + 1);
    Plan {
        window_tokens,
        budget_tokens,
        budget_chars: budget_tokens.saturating_mul(3),
        soft_tokens,
        soft_chars: soft_tokens.saturating_mul(3),
        hard_tokens,
        explicit,
        source,
        weak,
        auto_mult: if explicit { 1.0 } else { mult },
        cap_tokens: cap,
    }
}

/// API 返回「上下文超长」类错误（DeepSeek: "context length exceeded" / "maximum context length" 等）。
pub fn is_context_overflow(err: &str) -> bool {
    let s = err.to_ascii_lowercase();
    [
        "context length",
        "context_length_exceeded",
        "maximum context",
        "context window",
        "reduce the length",
        "prompt is too long",
        "input length",
        "too many tokens",
    ]
    .iter()
    .any(|k| s.contains(k))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Auto {
    #[serde(default = "one")]
    pub mult: f64,
    #[serde(default)]
    pub clean_turns: u32,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub reason: String,
}

fn one() -> f64 {
    1.0
}

impl Default for Auto {
    fn default() -> Self {
        Auto { mult: 1.0, clean_turns: 0, updated_at: 0, reason: String::new() }
    }
}

pub fn default_path() -> PathBuf {
    crate::config::data_dir().join("ctx_auto.json")
}

pub fn load(path: &Path) -> Auto {
    let mut a: Auto = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if !a.mult.is_finite() || a.mult <= 0.0 {
        a.mult = 1.0;
    }
    a.mult = a.mult.clamp(MIN_MULT, MAX_MULT);
    a
}

pub fn save(path: &Path, a: &Auto) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(t) = serde_json::to_string_pretty(a) {
        let _ = std::fs::write(path, t);
    }
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 预算太紧的信号：×1.5 上调（封顶 MAX_MULT），清零连续无信号计数。
pub fn bump(path: &Path, reason: &str) -> Auto {
    let mut a = load(path);
    a.mult = (a.mult * 1.5).min(MAX_MULT);
    a.clean_turns = 0;
    a.updated_at = now_ts();
    a.reason = reason.chars().take(120).collect();
    save(path, &a);
    a
}

/// 本轮回调正常（没触发压缩/重复/预算耗尽）：连续 5 轮无信号则 ×0.85 回落（不低于 1.0 之下限 MIN_MULT）。
pub fn decay(path: &Path) -> Auto {
    let mut a = load(path);
    if (a.mult - 1.0).abs() < 1e-9 {
        if a.clean_turns != 0 {
            a.clean_turns = 0;
            save(path, &a);
        }
        return a;
    }
    a.clean_turns = a.clean_turns.saturating_add(1);
    if a.clean_turns >= DECAY_AFTER_CLEAN_TURNS {
        a.mult = (a.mult * 0.85).max(MIN_MULT);
        if (a.mult - 1.0).abs() < 0.02 {
            a.mult = 1.0;
        }
        a.clean_turns = 0;
        a.updated_at = now_ts();
        a.reason = "连续 5 轮无压缩信号，自动回落".to_string();
    }
    save(path, &a);
    a
}

/// API 上下文超限：×0.7 收缩，避免撞墙重试。
pub fn shrink(path: &Path, reason: &str) -> Auto {
    let mut a = load(path);
    a.mult = (a.mult * 0.7).max(MIN_MULT);
    a.clean_turns = 0;
    a.updated_at = now_ts();
    a.reason = reason.chars().take(120).collect();
    save(path, &a);
    a
}

/// /ctxreset：删掉自适应状态，回到默认 ×1.0。
pub fn reset(path: &Path) -> bool {
    std::fs::remove_file(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_window_derivation() {
        // deepseek 1M 窗口 → 封顶 96k
        let p = plan(None, None, Some(1_000_000), None, false, 1.0);
        assert_eq!(p.source, "window");
        assert_eq!(p.budget_tokens, 96_000);
        assert_eq!(p.soft_tokens, 57_600);
        assert_eq!(p.hard_tokens, 81_600);
        assert_eq!(p.budget_chars, 288_000);
        // 32k 窗口 → 16k
        let p = plan(None, None, Some(32_000), None, false, 1.0);
        assert_eq!(p.budget_tokens, 16_000);
        // 未探测窗口 → 32k 假设 → 16k
        let p = plan(None, None, None, None, false, 1.0);
        assert_eq!(p.source, "default");
        assert_eq!(p.budget_tokens, 16_000);
        // weak 封顶 12k
        let p = plan(None, None, Some(1_000_000), None, true, 1.0);
        assert_eq!(p.budget_tokens, 12_000);
    }

    #[test]
    fn plan_explicit_wins() {
        let p = plan(Some(50_000), Some(9_999), Some(1_000_000), None, true, 1.5);
        assert!(p.explicit);
        assert_eq!(p.source, "context_tokens");
        assert_eq!(p.budget_tokens, 50_000);
        assert_eq!(p.auto_mult, 1.0);
        let p = plan(None, Some(120_000), Some(1_000_000), None, false, 1.5);
        assert_eq!(p.source, "context_budget");
        assert_eq!(p.budget_tokens, 40_000);
    }

    #[test]
    fn plan_auto_mult_clamped() {
        let p = plan(None, None, Some(1_000_000), Some(40_000), false, 1.5);
        assert_eq!(p.budget_tokens, 60_000); // 40k cap × 1.5
        let p = plan(None, None, Some(1_000_000), Some(40_000), false, 99.0);
        assert_eq!(p.budget_tokens, 60_000);
        let p = plan(None, None, Some(1_000_000), Some(40_000), false, 0.1);
        assert_eq!(p.budget_tokens, 20_000); // 40k × 0.5 floor
    }

    #[test]
    fn auto_bump_decay_shrink_roundtrip() {
        let dir = std::env::temp_dir().join(format!("lyz_ctxauto_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ctx_auto.json");
        assert_eq!(load(&path).mult, 1.0);
        let a = bump(&path, "重复调用且本轮压缩过工具输出");
        assert!((a.mult - 1.5).abs() < 1e-9);
        assert!(a.reason.contains("重复调用"));
        // 已到上限不再涨
        assert!((bump(&path, "x").mult - 1.5).abs() < 1e-9);
        // 连续 5 轮无信号 → 回落 1.5*0.85=1.275
        let mut a = load(&path);
        for _ in 0..4 {
            a = decay(&path);
            assert!((a.mult - 1.5).abs() < 1e-9, "第 {} 轮不该回落", a.clean_turns);
        }
        a = decay(&path);
        assert!((a.mult - 1.275).abs() < 1e-6);
        assert_eq!(a.clean_turns, 0);
        // shrink → ×0.7
        let a = shrink(&path, "API 上下文超限");
        assert!((a.mult - 1.275 * 0.7).abs() < 1e-6);
        assert_eq!(a.clean_turns, 0);
        // reset
        assert!(reset(&path));
        assert_eq!(load(&path).mult, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decay_noop_at_one() {
        let dir = std::env::temp_dir().join(format!("lyz_ctxauto_noop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ctx_auto.json");
        for _ in 0..8 {
            assert_eq!(decay(&path).mult, 1.0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overflow_error_detection() {
        assert!(is_context_overflow("HTTP 400: This model's maximum context length is 65536 tokens"));
        assert!(is_context_overflow("error: context_length_exceeded"));
        assert!(is_context_overflow("Prompt is too long: 200000 tokens"));
        assert!(!is_context_overflow("connection reset by peer"));
    }
}
