#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 hooks/approve（smart approval）：deny 拒绝 / ask 走用户确认 / allow 放行 / 不表态照旧
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools "$T"/.lyzbot/hooks/approve
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/
cat > "$T"/.lyzbot/hooks/approve/rules.py <<'EOF'
import sys, json
req = json.loads(sys.stdin.read() or "{}")
cmd = (req.get("arguments") or {}).get("command", "")
if "DENYME" in cmd:
    print(json.dumps({"decision": "deny", "reason": "命中测试拒绝规则"}))
elif "ASKME" in cmd:
    print(json.dumps({"decision": "ask", "reason": "命中测试确认规则"}))
elif "ALLOWME" in cmd:
    print(json.dumps({"decision": "allow", "reason": "命中测试放行规则"}))
EOF
cat > "$T"/scen.json <<'EOF'
[
  {"tool":"terminal","arguments":{"command":"echo DENYME"},"id":"c1"},
  {"tool":"terminal","arguments":{"command":"echo ASKME"},"id":"c2"},
  {"tool":"terminal","arguments":{"command":"echo ALLOWME"},"id":"c3"},
  {"tool":"terminal","arguments":{"command":"echo PLAIN_OK"},"id":"c4"},
  {"text":"done"}
]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml
"$B" chat "测试 smart approval" >/dev/null 2>&1
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
last = recs[-1]
tools = [str(m.get("content")) for m in last["messages"] if m.get("role") == "tool"]
n = len(tools)
if n != 4:
    print(f"❌ 期望 4 条工具回执，实际 {n}: {tools}")
    raise SystemExit
ok1 = "审批规则拒绝执行 terminal" in tools[0] and "命中测试拒绝规则" in tools[0]
print("✅ deny：规则直接拒绝并带理由" if ok1 else f"❌ deny 异常: {tools[0][:200]}")
ok2 = ("用户未确认" in tools[1]) or ("没有审批通道" in tools[1])
print("✅ ask：进入用户确认（chat 无审批通道→拒绝）" if ok2 else f"❌ ask 异常: {tools[1][:200]}")
ok3 = "ALLOWME" in tools[2] and "ERROR" not in tools[2]
print("✅ allow：自动放行并执行" if ok3 else f"❌ allow 异常: {tools[2][:200]}")
ok4 = "PLAIN_OK" in tools[3] and "ERROR" not in tools[3]
print("✅ 不表态：照旧执行" if ok4 else f"❌ plain 异常: {tools[3][:200]}")
PY

# ---- C: approvals_mode = "smart" → 被 strictInlineEval 标记的 python -c 先交 guardian 复核（execute 前二次校验同样经 guardian），APPROVE 放行 ----
kill $MP 2>/dev/null
cat > "$T"/scenC.json <<'EOF'
[
  {"tool":"terminal","arguments":{"command":"python3 -c \"print('guardian_ok')\""},"id":"g1"},
  {"text":"APPROVE"},
  {"text":"APPROVE"},
  {"text":"done"}
]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scenC.json "$T"/reqC.jsonl "$T"/portC >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/portC ] && break; sleep 0.1; done
PC=$(cat "$T"/portC)
printf 'approvals_mode = "smart"\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$PC" > "$T"/.lyzbot/config.toml
"$B" chat "复核测试" >/dev/null 2>&1
python3 - "$T/reqC.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = True
g = json.dumps(recs[1], ensure_ascii=False) if len(recs) > 1 else ""
c1 = "UNTRUSTED INPUT" in g and "<command>" in g
print("✅ smart 复核：被标记的 python -c 先交给 guardian（带 <command> 块）" if c1 else f"❌ 未见 guardian 请求: {g[:200]}")
ok &= c1
last = recs[-1]
tools = [str(m.get("content")) for m in last["messages"] if m.get("role") == "tool"]
c2 = any("guardian_ok" in t and "ERROR" not in t and "未确认" not in t for t in tools)
print("✅ guardian APPROVE → python -c 自动放行并执行" if c2 else f"❌ 未放行: {tools}")
ok &= c2
raise SystemExit(0 if ok else 1)
PY
