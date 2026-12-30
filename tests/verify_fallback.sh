#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 [model].fallback 兜底模型：主模型不可用（端口不可达）→ 自动切到 fallback
set -u
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null

printf '[{"text":"兜底模型回答成功"}]\n' > "$T"/s.json
python3 "$MOCK" "$T"/s.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
cat > "$T"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:1/v1"
api_key = "x"
model = "主模型占位"

[[model.fallback]]
api_base = "http://127.0.0.1:$(cat "$T"/port)/v1"
api_key = "x"
model = "mock"
EOF
T0=$(date +%s)
OUT=$("$B" chat "测试兜底" 2>/dev/null)
T1=$(date +%s)
kill $MPID; MPID=
echo "$OUT" | grep -q "兜底模型回答成功" && echo "✅ 主模型不可用 → 自动切 fallback 成功（耗时 $((T1-T0))s）" || echo "❌ fallback 未生效: [$OUT]"
