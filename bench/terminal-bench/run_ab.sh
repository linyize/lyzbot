#!/usr/bin/env bash
# 后台跑固定 25 题 A/B（systemd-run --user 独立 cgroup，网关重启不掉）
# 用法: bash run_ab.sh <tag>         → job tb2-lyzbot-ab-<tag>，日志 ab-<tag>.log
set -euo pipefail
BASE="$(cd "$(dirname "$0")" && pwd)"
TAG="${1:?用法: bash run_ab.sh <tag>}"
UNIT="tb2-lyzbot-ab-${TAG}"
KEY=$(python3 "$BASE/_getkey.py")
TGZ=${LYZBOT_LOCAL_TGZ:-$(ls -t "$HOME"/.cache/lyzbot-tb2/lyzbot-local-*-glibc231.tar.gz | head -1)}
echo "unit=$UNIT tgz=$TGZ"
systemd-run --user --unit="$UNIT" --collect \
  --working-directory="$BASE" \
  --setenv=DEEPSEEK_API_KEY="$KEY" \
  --setenv=HTTPS_PROXY=http://127.0.0.1:10809 \
  --setenv=HTTP_PROXY=http://127.0.0.1:10809 \
  --setenv=NO_PROXY=localhost,127.0.0.1,api.deepseek.com \
  --setenv=LYZBOT_LOCAL_TGZ="$TGZ" \
  --setenv=PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" \
  --setenv=PYTHONPATH="$BASE" \
  --property=StandardOutput=append:"$BASE/ab-${TAG}.log" \
  --property=StandardError=append:"$BASE/ab-${TAG}.log" \
  bash ab.sh "$TAG"
