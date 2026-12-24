# AGENTS.md — 给贡献者/编码助手的铁律

lyzbot：单 crate Rust 个人 agent harness（QQ / 企业微信 / 微信通道 + CLI + cron + 子代理 + 技能）。
改代码前先读这里，改完跑 `bash scripts/ci.sh`（单测 → 构建 → 全部 verify 脚本 → e2e → 工具冒烟，约 2 分钟）。

## 构建与测试（只用离线手段）

- `cargo test --release` — 单测（含进程内 mock，不碰真实 `~/.lyzbot`）
- `bash scripts/ci.sh` — 全量；新增的端到端回归脚本放 `tests/verify_*.sh` 会自动被它扫到
- 端到端一律用 `tests/mock_openai_full.py` + 隔离 `HOME=$(mktemp -d)`，**禁止连真实模型 API，禁止读写真实 `~/.lyzbot`**
- 单测里起的会话名一律 `test:` 前缀（`audit.rs` 对 `test:` 会话不写真实审计流）

## 不变量（改到相关面时必须一起改）

| 面 | 铁律 |
|---|---|
| 工具 JSON 协议（stdin/stdout JSONL） | 改协议必须 bump `tools.rs` 的 `TOOL_PROTOCOL`，并跑 `protocol_version_gates_tool_loading` 测试；老工具靠 `"protocol"` 字段做版本闸 |
| sqlite schema | 新表用 `CREATE TABLE IF NOT EXISTS`、新列走幂等 `ALTER TABLE ... ADD COLUMN`（错误忽略），最后 bump `store.rs::SCHEMA_VERSION` |
| 技能格式 / 遥测 | `skills/.usage.json` 的 key 是跨版本契约（`use_count/last_used_at/patch_count/created_at/created_by/state/pinned`），curator 状态机（active/stale/归档/.archive/.curator_backups/.curator_ledger.jsonl）行为变更要更新 `skills.rs` 单测 |
| 工具调用记录 | `tool_calls` 表 = 先 `running` 再落终态（done/failed）；`running` 遗留行由下轮 run 开头标 `interrupted` 并注入「状态未知」提示；`audit.jsonl` 只记元数据（args 只留 hash + 脱敏预览 160 字） |
| 完成声明证据 | `<evidence>` 块校验是纯函数（`src/evidence.rs`），改动要保「通过→剥块 / 不过→打回最多 2 次 / 缺块且用过工具+完成措辞→打回 1 次」三条路径的 e2e |
| 审批 | `needs_approval` + `hooks/approve/*` + 「始终允许」白名单；审批校验失败（超时/拒绝/无通道）一律不放行；`approval` 标签取值见 `audit.rs` 注释 |

## 约定

- CHANGELOG.md 记在 `## [Unreleased]` 下，累计到发版
- 提交信息用中文一句话摘要 + 关键点；一个特性一提交
- 状态类文字/日志用中文；错误信息要能直接给用户看
- 部署：`install -m755 target/release/lyzbot ~/.local/bin/lyzbot` 后 `systemctl --user restart lyzbot.service lyzbot-wecom.service lyzbot-weixin.service lyzbot-link.service`（部署前 `touch build.rs` 让 `--version` 带上新 git hash）
- `~/.lyzbot` 下的真实数据（技能、记忆、审批白名单、审计）是用户资产：测试一律用临时 HOME，不就地改
