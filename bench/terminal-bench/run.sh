#!/usr/bin/env bash
# 跑 lyzbot 的 Terminal-Bench 2.0 评测（全量 89 题）。
# 依赖: harbor(uv tool install harbor) + Docker(+docker compose v2) + DEEPSEEK_API_KEY（或 LYZBOT_API_KEY+LYZBOT_BASE_URL）
# 常用 env: MODEL=deepseek/deepseek-flash  N=4(并发)  ATTEMPTS=1(n_samples)  OUT=./tb2-lyzbot-results  LYZBOT_VERSION=0.4.1
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.local/bin:$PATH"

if [ -z "${DEEPSEEK_API_KEY:-}" ] && [ -z "${LYZBOT_API_KEY:-}" ]; then
  echo "❌ 需要 export DEEPSEEK_API_KEY=sk-...（或 LYZBOT_API_KEY + LYZBOT_BASE_URL）" >&2
  exit 1
fi
if ! docker info >/dev/null 2>&1; then
  echo "❌ Docker 不可用：检查 docker daemon 是否在跑（systemctl status docker）" >&2
  exit 1
fi
if ! docker compose version >/dev/null 2>&1; then
  echo "❌ 缺 docker compose v2 插件（Ubuntu: sudo apt-get install -y docker-compose-v2）" >&2
  exit 1
fi

MODEL="${MODEL:-deepseek/deepseek-flash}"
N="${N:-4}"
ATTEMPTS="${ATTEMPTS:-1}"
OUT="${OUT:-$PWD/tb2-lyzbot-results}"
CFG="$(mktemp --suffix=.yaml)"

cat > "$CFG" <<EOF
schema_version: 1
job_name: tb2-lyzbot
jobs_dir: $OUT
n_concurrent_trials: $N
n_samples: $ATTEMPTS
datasets:
  - name: terminal-bench
    version: "2.0"
agents:
  - import_path: lyzbot_agent:LyzbotAgent
    model_name: $MODEL
EOF

PYTHONPATH="$PWD" harbor run -c "$CFG" "$@"
