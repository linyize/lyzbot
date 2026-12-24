//! 沙箱语义档（学 Codex 的 SandboxPolicy；只做审批层的判定，不做 OS 级隔离）
//!
//! 配置 `sandbox = "read-only" | "workspace-write" | "danger-full-access"`（config.toml 顶层）：
//! - workspace-write（默认）：行为与原先一致（needs_approval / hooks / execpolicy）
//! - read-only：写文件类工具（write_text_file / patch_file）直接拒绝；
//!   terminal / ssh_exec 必须在 execpolicy.rules 里有 allow 规则，否则需要确认（Forbidden 仍直接拒）
//! - danger-full-access：全部自动放行（重放守卫 replay_unknown 仍生效，由调用方保证）

use crate::execpolicy::{PolicyDecision, Verdict};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl SandboxMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "read-only" | "readonly" => Some(Self::ReadOnly),
            "workspace-write" | "workspace" | "" => Some(Self::WorkspaceWrite),
            "danger-full-access" | "full" | "off" => Some(Self::DangerFullAccess),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "read-only",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::DangerFullAccess => "danger-full-access",
        }
    }
    /// 写进系统提示 [环境] 的一句话说明
    pub fn hint_cn(&self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => {
                "写文件类工具被拒；终端命令须在 execpolicy.rules 允许清单内或被确认"
            }
            SandboxMode::WorkspaceWrite => "默认档",
            SandboxMode::DangerFullAccess => "全部工具自动放行（谨慎使用）",
        }
    }
}

/// 写文件类工具（read-only 档直接拒）
pub const WRITE_TOOLS: &[&str] = &["write_text_file", "patch_file", "apply_patch"];

/// 审批链最前端（先于 hooks/needs_approval）的沙箱判定；None = 不表态。
/// `policy` 是调用方对 terminal/ssh_exec 的 execpolicy 求值结果（其它工具传 None）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Allow(String),
    Ask(String),
    Deny(String),
}

pub fn gate(mode: SandboxMode, tool: &str, policy: Option<&PolicyDecision>) -> Option<Gate> {
    match mode {
        SandboxMode::WorkspaceWrite => None,
        SandboxMode::DangerFullAccess => {
            Some(Gate::Allow("danger-full-access 沙箱模式自动放行".to_string()))
        }
        SandboxMode::ReadOnly => {
            if WRITE_TOOLS.contains(&tool) {
                return Some(Gate::Deny(format!(
                    "read-only 沙箱模式禁止写文件（工具 {tool}）"
                )));
            }
            let is_cmd = tool == "terminal" || tool == "ssh_exec";
            if is_cmd {
                return Some(match policy {
                    Some(p) => match p.verdict {
                        Verdict::Allow => Gate::Allow(p.reason.clone()),
                        Verdict::Prompt => Gate::Ask(p.reason.clone()),
                        Verdict::Forbidden => Gate::Deny(p.reason.clone()),
                    },
                    None => Gate::Ask(
                        "read-only 沙箱模式：命令不在 execpolicy.rules 允许清单内，需要确认"
                            .to_string(),
                    ),
                });
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pol(v: Verdict) -> PolicyDecision {
        PolicyDecision { verdict: v, reason: "execpolicy: test".into() }
    }

    #[test]
    fn parse_and_gate() {
        assert_eq!(SandboxMode::parse("read-only"), Some(SandboxMode::ReadOnly));
        assert_eq!(SandboxMode::parse("READ_ONLY"), Some(SandboxMode::ReadOnly));
        assert_eq!(SandboxMode::parse(""), Some(SandboxMode::WorkspaceWrite));
        assert_eq!(SandboxMode::parse("danger-full-access"), Some(SandboxMode::DangerFullAccess));
        assert_eq!(SandboxMode::parse("whatever"), None);

        // workspace-write：不表态
        assert!(gate(SandboxMode::WorkspaceWrite, "write_text_file", None).is_none());
        // danger-full-access：全放行
        assert!(matches!(
            gate(SandboxMode::DangerFullAccess, "terminal", None),
            Some(Gate::Allow(_))
        ));
        // read-only：写文件工具拒
        assert!(matches!(
            gate(SandboxMode::ReadOnly, "write_text_file", None),
            Some(Gate::Deny(_))
        ));
        assert!(matches!(
            gate(SandboxMode::ReadOnly, "patch_file", None),
            Some(Gate::Deny(_))
        ));
        // read-only：命令无策略 → 需确认；策略 allow → 放行；forbidden → 拒
        assert!(matches!(
            gate(SandboxMode::ReadOnly, "terminal", None),
            Some(Gate::Ask(_))
        ));
        assert!(matches!(
            gate(SandboxMode::ReadOnly, "terminal", Some(&pol(Verdict::Allow))),
            Some(Gate::Allow(_))
        ));
        assert!(matches!(
            gate(SandboxMode::ReadOnly, "terminal", Some(&pol(Verdict::Forbidden))),
            Some(Gate::Deny(_))
        ));
        // read-only：只读工具不表态（走原流程）
        assert!(gate(SandboxMode::ReadOnly, "read_file", None).is_none());
    }
}
