#!/usr/bin/env bash
# lyzbot 一条命令离线全量验证：单测 → 构建 → 全部 verify 脚本 → e2e → 工具冒烟
# 用法: bash scripts/ci.sh   （不触碰 ~/.lyzbot 真实数据，各脚本自隔离 HOME）
# 行为：单测/构建失败立即停；verify 脚本等逐项跑完汇总失败清单（不再第一个失败就停），最后任一失败 exit 1
set -uo pipefail
cd "$(dirname "$0")/.."
T0=$(date +%s)

echo "== [1/5] cargo test --release"
cargo test --release || exit 1

echo "== [2/5] cargo build --release"
cargo build --release || exit 1

FAILS=()
echo "== [3/5] tests/verify_*.sh"
for f in tests/verify_*.sh; do
  echo "-- $f"
  if ! bash "$f"; then
    FAILS+=("$f")
  fi
done

echo "== [4/5] tests/e2e.sh"
if ! bash tests/e2e.sh; then
  FAILS+=("tests/e2e.sh")
fi

echo "== [5/5] tests/smoke_tools.py + tests/verify_cluster_tool.py"
if ! python3 tests/smoke_tools.py; then
  FAILS+=("tests/smoke_tools.py")
fi
if ! python3 tests/verify_cluster_tool.py; then
  FAILS+=("tests/verify_cluster_tool.py")
fi

if [ ${#FAILS[@]} -gt 0 ]; then
  echo "❌ ci.sh 失败项（${#FAILS[@]}）: ${FAILS[*]}  ($(($(date +%s)-T0))s)"
  exit 1
fi
echo "✅ ci.sh 全部通过 ($(($(date +%s)-T0))s)"
