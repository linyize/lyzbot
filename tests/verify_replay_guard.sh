#!/usr/bin/env bash
# 验证「未知结果不盲目重放」（NOCA 式）：工具超时=结果未知；同一调用(名+参)再次出现必须重新审批，不同参数不受限
R="$(cd "$(dirname "$0")/.." && pwd)"
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cat > "$T"/.lyzbot/tools/slow.json <<EOF
{"name":"slow","description":"测试用慢工具(有副作用后超时)","input_schema":{"type":"object","properties":{"tag":{"type":"string"}},"required":["tag"]},
 "command":["bash","-c","echo fired >> \"$T\"/fired.txt; sleep 30"]}
EOF
cat > "$T"/scen.json <<'EOF'
[
  {"tool":"slow","arguments":{"tag":"X"},"id":"c1"},
  {"tool":"slow","arguments":{"tag":"X"},"id":"c2"},
  {"tool":"slow","arguments":{"tag":"Y"},"id":"c3"},
  {"text":"done"}
]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml
LYZBOT_TOOL_TIMEOUT_SECS=2 "$B" chat "测试重放守卫" >/dev/null 2>&1
python3 - "$T/req.jsonl" "$T/fired.txt" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
last = recs[-1]
tools = [str(m.get("content")) for m in last["messages"] if m.get("role") == "tool"]
fired = open(sys.argv[2]).read().splitlines() if len(sys.argv) > 2 else []
n = len(tools)
ok = True
if n != 3:
    print(f"❌ 期望 3 条工具回执，实际 {n}: {tools}"); ok = False
else:
    c1 = "超时" in tools[0] and "未知" in tools[0] and "确认状态" in tools[0]
    print("✅ 第1次超时：回执明确『结果未知，重试前先确认状态』" if c1 else f"❌ 超时文案异常: {tools[0][:200]}"); ok &= c1
    c2 = "审批未通过" in tools[1] and "没有审批通道" in tools[1]
    print("✅ 第2次同参重放：被强制走审批（无通道→拒绝，未执行）" if c2 else f"❌ 重放未被拦截: {tools[1][:200]}"); ok &= c2
    c3 = "超时" in tools[2] and "审批未通过" not in tools[2]
    print("✅ 第3次不同参数：正常执行（守卫只拦同一次调用）" if c3 else f"❌ 不同参数被误拦: {tools[2][:200]}"); ok &= c3
if len(fired) != 2:
    print(f"❌ 期望副作用发生 2 次（c1+c3），实际 {len(fired)} 次"); ok = False
else:
    print("✅ 副作用计数=2：被拦的重放确实没有执行")
raise SystemExit(0 if ok else 1)
PY
