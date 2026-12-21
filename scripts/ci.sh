#!/usr/bin/env bash
# lyzbot 一条命令离线全量验证：单测 → 构建 → 16 个 verify 脚本 → e2e → 工具冒烟
# 用法: bash scripts/ci.sh   （任一步失败即停；不触碰 ~/.lyzbot 真实数据，各脚本自隔离 HOME）
set -euo pipefail
cd "$(dirname "$0")/.."
T0=$(date +%s)

echo "== [1/5] cargo test --release"
cargo test --release

echo "== [2/5] cargo build --release"
cargo build --release

echo "== [3/5] tests/verify_*.sh"
for f in tests/verify_*.sh; do
  echo "-- $f"
  bash "$f"
done

echo "== [4/5] tests/e2e.sh"
bash tests/e2e.sh

echo "== [5/5] tests/smoke_tools.py + tests/verify_cluster_tool.py"
python3 tests/smoke_tools.py
python3 tests/verify_cluster_tool.py

echo "✅ ci.sh 全部通过 ($(($(date +%s)-T0))s)"
