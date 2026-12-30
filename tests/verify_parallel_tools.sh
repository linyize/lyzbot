#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 同轮多工具并行执行（两个 sleep 应并行，不是串行累加）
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

cat > "$T"/scen.json <<'EOF'
[
  {"tool_calls": [
    {"tool": "terminal", "arguments": {"command": "sleep 1.2; echo SLOW_A"}, "id": "c1"},
    {"tool": "terminal", "arguments": {"command": "sleep 1.2; echo SLOW_B"}, "id": "c2"}
  ]},
  {"text": "两个都跑完了\n<evidence>\n- 需求：并行跑两个慢命令 | 证据：tool:terminal\n</evidence>"}
]
EOF
python3 "$MOCK" "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml

T0=$(date +%s%N)
"$B" chat "跑两个慢命令" >/dev/null 2>&1
T1=$(date +%s%N)
MS=$(( (T1 - T0) / 1000000 ))
python3 - "$T/req.jsonl" "$MS" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ms = int(sys.argv[2])
last = recs[-1]
tools = [m for m in last["messages"] if m.get("role") == "tool"]
order = [t.get("tool_call_id") for t in tools]
txt = json.dumps(tools, ensure_ascii=False)
print(f"耗时 {ms}ms（串行需 ≥2400ms）")
print(("✅ 并行执行（<2000ms）" if ms < 2000 else "❌ 疑似串行"), f"[{ms}ms]")
print(("✅ 两个结果齐全且顺序 c1,c2" if order == ["c1", "c2"] and "SLOW_A" in txt and "SLOW_B" in txt else f"❌ 结果异常: {order}"))
PY
