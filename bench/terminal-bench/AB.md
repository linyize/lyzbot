# A/B 固定基线（25 题）与失败归因

改动 harness 后用它量化对比，避免每次跑 89 题、避免被单次运气带偏。

## 基线

- 配置：`round4.yaml` — Terminal-Bench 2.0 的 **25 题** × `deepseek/deepseek-flash`，并发 4
- 基线 job：`tb2-lyzbot-results/tb2-lyzbot-round4`
- **mean = 0.720（18/25 PASS）**，2026-12-25

| 失败题 | bucket | 信号 |
|---|---|---|
| caffe-cifar-10 | TIMEOUT | term=54 调用、压缩 3 次、时间预算已注入收尾提示 |
| extract-moves-from-video | VERIFIER_FAIL | term=100、压缩 **44** 次 → 上下文压力；solution 文件没写对 |
| polyglot-c-py | VERIFIER_FAIL | 证据校验打回 1 次，261s 就交了 |
| query-optimize | VERIFIER_FAIL | golden 对比运行时没过 |
| raman-fitting | VERIFIER_FAIL | 压缩 24 次、证据打回 1 次，峰值拟合不对 |
| sam-cell-seg | VERIFIER_FAIL | 压缩 15 次 |
| pytorch-model-recovery | AGENT_ERR | NonZeroAgentExitCodeError（另有 r4fix/r4fix2 单题重跑已 PASS） |

归因初判：7 个失败里 6 个有 harness 侧可操作信号（上下文压缩过频 / 时间预算收尾 / 证据打回），
**不是模型能力天花板**——这是改进的重点。

## 跑一次 A/B

```bash
bash bench/terminal-bench/ab.sh <tag>     # 例: bash ab.sh ctxcompact1
```

- 自动生成 `tb2-lyzbot-ab-<tag>`（job_name 改自 round4.yaml），跑完后 `analyze.py --compare` 输出：
  mean 变化、↑变好 / ↓变差 逐题、每道失败题的 bucket + 信号 + 提示
- key 默认读 `~/.lyzbot/config.toml` 的 `api_key`（或 `export DEEPSEEK_API_KEY`）
- 结果存 `tb2-lyzbot-results/tb2-lyzbot-ab-<tag>/`，分析文本存 `analyze.txt`

## 直接分析任意已有 job

```bash
python3 bench/terminal-bench/analyze.py tb2-lyzbot-results/<job> [--compare <base>] [--json out.json] [--all]
```

## bucket 定义

| bucket | 含义 | 是否值得改 harness |
|---|---|---|
| PASS | reward≥1 | — |
| TIMEOUT | AgentTimeoutError | 大概率（看 budget_hit/压缩次数/term 数） |
| VERIFIER_FAIL | reward 0 且无异常 → 结果不对 | 看失败测试/压缩/证据打回 |
| AGENT_ERR | NonZeroAgentExitCode / RuntimeError 等 | 看 exception.txt |
| INFRA | NetworkConnection / *SetupTimeout / VerifierTimeout / EnvironmentStart | 否（重跑即可） |

每行信号：`term`=terminal 调用次数（smart approval 放行计数）、`cmp`=上下文压缩次数、
`ev`=证据校验打回次数、`bud`=时间预算收尾提示是否注入、`retry`=模型请求失败重试次数。

> 注：全量 89 题 job `tb2-lyzbot` 的 INFRA=38/89（网络/环境/校验器超时）——这种噪声正是选固定 25 题 A/B 的理由。

> 版本注意：release 资产目前只发布到 v0.5.1（v0.5.2/v0.5.3 的 workflow 未跑，下载 404），
> 所以 A/B 默认跑 0.5.1；发版后可改 `lyzbot_agent.py` 的 `LYZBOT_VERSION` 默认值。

## 历史

| 日期 | job | commit | mean | 备注 |
|---|---|---|---|---|
| 2026-12-25 | tb2-lyzbot-round4 | (v0.5.1 前后) | 0.720 (18/25) | **基线** |
| 2026-12-26 | tb2-lyzbot-abhi3 | df28828 (0.5.3, **reasoning_effort=high**) | 3 题子集 0.667 (2/3) | 上轮 ↓3 题重测：polyglot-rust-c ✅、rstan-to-pystan ✅（low 档 665s 被超时杀 → high 779s/30 term 通过）、model-extraction-relu-logits ❌（20 行只对上 19 行，row 8 符号错） |
| 2026-12-26 | tb2-lyzbot-ab-df28828 | df28828 (0.5.3) | 0.720 (18/25) | ↑caffe-cifar-10 / extract-moves-from-video / pytorch-model-recovery；↓model-extraction-relu-logits / polyglot-rust-c / rstan-to-pystan。cmp 全 0（基线 44/24/15 次），0 TIMEOUT，用时 72min |
| 2026-12-28 | tb2-lyzbot-ab-sysrule1 | 9b64653 + 系统规则（用户点头当轮即执行，不重复确认） | 0.680 (17/25) | 对比 round4 -1 题（噪声内）：↑pytorch-model-recovery；↓db-wal-recovery / mteb-retrieve；1 TIMEOUT caffe-cifar-10（3137s 撞 2400s 限）。同期 τ-bench airline 40/43 vs 42/44 基线，user simulator 噪声大 |
