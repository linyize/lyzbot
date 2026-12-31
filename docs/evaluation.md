# Evaluating lyzbot

Independent evaluation is welcome — including unflattering results. This page is everything you
need to reproduce our numbers or run your own suites with your own model.

- Version this page describes: **v0.6.3** (git `87353dd`)
- License: [MITNC-1.0](../LICENSE) (MIT-style, excludes Anthropic PBC and affiliates)
- Contact: open a GitHub Discussion in the **Evaluations** category, or an issue with the
  `🧪 third-party evaluation` template. We read every report and link it from `docs/evaluations/`.

## 1. Get a binary (pick one)

**A. Docker (recommended for evaluation — nothing to install)**

```sh
docker run --rm -e LYZBOT_API_KEY=sk-... ghcr.io/linyize/lyzbot:latest chat "reply with: ok"
```

The image is `rust:1-bookworm` → `debian:bookworm-slim` with `python3` (for the Python tool
templates) and the default tools preinstalled under `~/.lyzbot/tools`. Configuration is generated
from environment variables on first run (see `docker/entrypoint.sh`):

| env | default | meaning |
| --- | --- | --- |
| `LYZBOT_API_KEY` | `sk-no-key` | any OpenAI-compatible key (mock servers accept a placeholder) |
| `LYZBOT_API_BASE` | `https://api.deepseek.com/v1` | e.g. `http://host.docker.internal:8080/v1` for a local llama-server/vLLM/Ollama |
| `LYZBOT_MODEL` | `deepseek-flash` | model name to send |
| `LYZBOT_HOME` | `$HOME/.lyzbot` | data dir inside the container |

**B. Release binaries** — [Releases](https://github.com/linyize/lyzbot/releases) has
`lyzbot-{linux-x64,linux-arm64}-<ver>.tar.gz`, `lyzbot-macos-universal-<ver>.zip`,
`lyzbot-windows-{x64,arm64}-<ver>.zip`. Verify the SHA-256 the workflow prints in the release
notes before running (CI computes `sha256sum` of every asset).

**C. Build from source**

```sh
git clone https://github.com/linyize/lyzbot && cd lyzbot
git checkout v0.6.3
cargo build --release     # pure Rust deps (rustls, bundled sqlite); needs only a C compiler
./target/release/lyzbot --version   # → lyzbot 0.6.3 (git 87353dd)
```

## 2. Point it at your model

`~/.lyzbot/config.toml`:

```toml
[model]
api_base = "http://127.0.0.1:8080/v1"   # any OpenAI-compatible endpoint
api_key  = "sk-..."                      # placeholder is fine for local servers
model    = "your-model-name"
reasoning_effort = "low"                 # none | low | high | max (only written when set)
```

For a local server: `llama-server -m model.gguf --port 8080` (lyzbot auto-detects context window
from `/props` or `GET /v1/models` and picks a conservative budget for small windows). vLLM and
Ollama `/v1` work the same way. DeepSeek's official endpoint is the default.

## 3. Three reproducible checks (fast → slow)

### 3.1 Offline self-check (no model, no network) — ~3 minutes

```sh
bash scripts/ci.sh
```

Runs `cargo test --release` (**334 unit tests**), builds the release binary, then the
**45 `tests/verify_*.sh` end-to-end scripts** plus two Python e2e suites. Each script uses an
isolated temp `HOME`/`LYZBOT_HOME` and a local mock OpenAI server, so it never touches your real
data. Expected: every step green, exit code 0.

### 3.2 One-shot chat smoke (needs a model key)

```sh
lyzbot init                                  # writes ~/.lyzbot/config.toml template
$EDITOR ~/.lyzbot/config.toml                # fill [model]
lyzbot chat "run 'uname -a' with the terminal tool, then tell me the kernel"
```

You should see a tool call for `terminal` and a final answer. `lyzbot status` prints the resolved
model, tier, context budget, tools, skills, db and unit status.

### 3.3 The suites we report on

| suite | what it is | how to run | our result (v0.6.3) |
| --- | --- | --- | --- |
| **Terminal-Bench 2.0** (89 tasks) | [terminal-bench@2.0](https://terminalbench.com), official harbor harness, requires Docker | adapter + docs: [`bench/terminal-bench/`](../bench/terminal-bench/README.md); fixed 25-task A/B subset: `bash bench/eval.sh terminal-bench <tag>` | **77/89 (86.5%)** cumulative across 3 + rerun rounds (`bench/terminal-bench/AB.md`, per-round logs in the same directory) |
| **Terminal-Bench 2.0 A/B subset** (25 tasks) | the 25-task subset pinned in `round4.yaml`, used for regression A/B on harness changes | `bash bench/eval.sh terminal-bench <tag>` | mean **0.720 (18/25)** at v0.5.3 (pre-ctxplan binary); see `AB.md` for the breakdown |
| **Aider polyglot** | aider's polyglot benchmark (non-Java tasks) via harbor | `bench/terminal-bench/polyglot*.yaml` + `lyzbot_agent.py` | **38/38** on our supplemented spec set (non-Java); Java excluded (Maven mirror 429s) |
| **τ²-bench** | tool-agent-user airline / retail (sierra-research) | see `bench/` and `references/tau2-bench-eval.md` notes | airline **44/50**, retail **100/114** |

Notes for fairness when re-running:
- All Terminal-Bench numbers use `deepseek-flash` with `reasoning_effort=low` over the
  OpenAI-compatible API (the adapter writes this into the container's `config.toml` — earlier
  rounds accidentally ran at the provider default `high`; results before 2026-12-25 are not
  directly comparable). Check the `reasoning_effort` line in your run's `config.toml` before
  comparing.
- Our benchmark rounds include a settlement period: we fixed infra-caused zeros (container EOL
  apt mirrors, verifier containers without network) and re-ran only those tasks. `AB.md` and the
  per-job logs show exactly which tasks were re-run and why — we don't count infra failures as
  either pass or model failure.
- Harbor's setup/verifier timeouts are generous (`agent_timeout×2`, `verifier×3` in the rerun
  configs). Copy the yaml you want to critique.

## 4. What we'd like you to measure

Anything, but these are the axes we think matter for an agent harness:

1. **Task success** on a suite with a published harness (terminal-bench, BFCL v4, aider
   polyglot, SWE-bench Verified subset, τ²-bench) — with the model held constant.
2. **Cost / tokens** per solved task (`usage` table in `lyzbot.db` records prompt/completion per
   request; `lyzbot usage` or `GET /api/usage?days=` on the dashboard).
3. **Resource footprint**: idle RSS and CPU per process, binary size, cold start. Baseline at
   v0.6.3: single binary ~17 MB; idle ≈13–15 MB RSS per process (see `docs/whitepaper-lyzbot.md`).
4. **Robustness**: kill the model server mid-turn, feed malformed tool calls, run with an
   8k-context local model, starve it of disk. (We collect structured local incidents in
   `<data_dir>/incidents/incidents.jsonl`; `lyzbot incidents --json` exports them.)
5. **Safety review** of the approval / sandbox / dashboard-authentication code paths
   (`src/approve.rs`, `src/execpolicy.rs`, `src/sandbox.rs`, `src/dashboard.rs`). Please use a
   [private security advisory](https://github.com/linyize/lyzbot/security/advisories/new) for
   vulnerabilities; we'll credit you in CHANGELOG.

## 5. How to report a result

Open a GitHub Discussion under **Evaluations** (or an issue with the `🧪 third-party evaluation`
template) with:

- lyzbot version + git sha (`lyzbot --version`), OS, CPU, RAM
- model name + endpoint + `reasoning_effort`
- suite name + version/config used (paste the yaml or command)
- score per task or the aggregate + **raw logs** (a link to a gist/repo is fine)
- anything you had to patch to make it run (we'll fix it)

We add external results to `docs/evaluations/` with a link to your write-up and a credit line.
Negative results are especially useful — if a suite fails, we'd rather know than not.

## 6. Known limitations (so your report can skip the discovery phase)

- Single-user, single-machine focus: channels are inbound only (QQ / WeCom / Weixin bots); there
  is no public web API besides the local read-only dashboard / cluster link protocol.
- The context-compaction strategy is tuned for DeepSeek-class 100k+ windows; very small windows
  (≤8k) trigger an automatic "weak" tier that caps steps/budget — expect lower scores there.
- The bundled Python tools assume `python3` on PATH (the Docker image provides it).
- Terminal-Bench results come from a single provider (DeepSeek); a different model will produce
  different numbers and that's fine — report what you get.
