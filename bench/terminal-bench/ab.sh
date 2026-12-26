#!/usr/bin/env bash
# 固定 A/B 基线：round4.yaml 的 25 题 × deepseek-flash
# 用法: bash ab.sh <tag>      （tag 例: ctxcompact1 → job_name tb2-lyzbot-ab-ctxcompact1）
# 跑完自动 analyze + 与基线 tb2-lyzbot-round4 逐题对比。
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.local/bin:$PATH"
TAG="${1:?用法: bash ab.sh <tag>}"
BASE_JOB=tb2-lyzbot-round4
OUT=$PWD/tb2-lyzbot-results

# key：env 优先，否则读 ~/.lyzbot/config.toml 的 api_key
if [ -z "${DEEPSEEK_API_KEY:-}" ]; then
  DEEPSEEK_API_KEY=$(grep -E '^\s*api_key\s*=' "$HOME/.lyzbot/config.toml" | head -1 | sed -E 's/.*=\s*"?([^"]+)"?/\1/')
  export DEEPSEEK_API_KEY
fi
[ -n "$DEEPSEEK_API_KEY" ] || { echo "❌ 无 DEEPSEEK_API_KEY" >&2; exit 1; }

# 由 round4.yaml 生成 A/B 配置（只改 job_name）
CFG=$(mktemp --suffix=.yaml)
sed -E "s/^job_name:.*/job_name: tb2-lyzbot-ab-${TAG}/" round4.yaml > "$CFG"

echo "== harbor run: tb2-lyzbot-ab-${TAG} (25 题, deepseek-flash)"
PYTHONPATH="$PWD" harbor run -c "$CFG"
python3 analyze.py "$OUT/tb2-lyzbot-ab-${TAG}" --compare "$OUT/$BASE_JOB" | tee "$OUT/tb2-lyzbot-ab-${TAG}/analyze.txt"
