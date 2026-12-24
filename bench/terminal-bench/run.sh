#!/usr/bin/env bash
# 跑 lyzbot 的 Terminal-Bench 2.0 评测。
# 依赖: harbor(uv tool install harbor) + Docker + DEEPSEEK_API_KEY（或 LYZBOT_API_KEY+LYZBOT_BASE_URL）
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.local/bin:$PATH"

if [ -z "${DEEPSEEK_API_KEY:-}" ] && [ -z "${LYZBOT_API_KEY:-}" ]; then
  echo "❌ 需要 export DEEPSEEK_API_KEY=sk-...（或 LYZBOT_API_KEY + LYZBOT_BASE_URL）" >&2
  exit 1
fi
if ! docker info >/dev/null 2>&1; then
  echo "❌ Docker 不可用：先安装并启动 docker（sudo apt-get install -y docker.io && sudo usermod -aG docker \$USER 重登）" >&2
  exit 1
fi

MODEL="${MODEL:-deepseek/deepseek-flash}"
N="${N:-4}"
ATTEMPTS="${ATTEMPTS:-1}"
OUT="${OUT:-./tb2-lyzbot-results}"

PYTHONPATH="$PWD" harbor run \
  -d terminal-bench@2.0 \
  --agent-import-path lyzbot_agent:LyzbotAgent \
  -m "$MODEL" \
  -n "$N" \
  --n-attempts "$ATTEMPTS" \
  --jobs-dir "$OUT" \
  "$@"
