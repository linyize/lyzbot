#!/usr/bin/env bash
# 验证提速两项（学 Codex 共享 HTTP client + dsh Retry-After）：
#   429 + Retry-After: 2 → 重试等待 ~2s（而不是默认 1s），最终成功
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT INT TERM
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
W="$T"/w; mkdir -p "$W"

cat > "$T"/s.json <<'EOF'
[
  {"http_status": 429, "headers": {"Retry-After": "2"}},
  {"text": "好的"}
]
EOF
python3 "$MOCK" "$T"/s.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
: > "$T"/req.jsonl

T0=$(date +%s%N)
OUT=$(cd "$W" && timeout 30 "$B" chat "hi" 2>&1)
RC=$?
T1=$(date +%s%N)
MS=$(( (T1 - T0) / 1000000 ))
NREQ=$(wc -l < "$T"/req.jsonl | tr -d ' ')

if [ $RC -eq 0 ] && echo "$OUT" | grep -q "好的"; then
  echo "✅ B1 429 后重试成功，最终回复正常（requests=${NREQ}）"
else
  echo "❌ B1 重试后失败 rc=$RC out=$OUT"; echo "$OUT" | tail -3; exit 1
fi
if [ "$NREQ" = "2" ]; then
  echo "✅ B2 共发 2 次请求（429 一次 + 成功一次）"
else
  echo "❌ B2 请求数 $NREQ != 2"; exit 1
fi
# Retry-After: 2 → 至少等 2s；默认退避是 1s，用 >=2000ms 区分
if [ "$MS" -ge 2000 ] && [ "$MS" -le 8000 ]; then
  echo "✅ B3 等待 ~${MS}ms 符合 Retry-After: 2（不是默认 1s）"
else
  echo "❌ B3 等待 ${MS}ms 不符合 Retry-After: 2 预期（2–8s）"; exit 1
fi
echo "$OUT" | grep -q "Retry-After" && echo "✅ B4 重试日志标注了服务端 Retry-After" || { echo "❌ B4 日志未见 Retry-After 标注"; echo "$OUT" | tail -3; exit 1; }
