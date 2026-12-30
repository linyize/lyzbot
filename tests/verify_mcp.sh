#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 MCP 客户端：config [[mcp_servers]] → 工具注册 mcp__<server>__<tool>，调用走 tools/call（成功/失败）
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

cat > "$T"/s.json <<'EOF'
[
  {"tool_calls": [
    {"tool": "mcp__mock__echo", "arguments": {"text": "hello"}, "id": "c1"},
    {"tool": "mcp__mock__fail", "arguments": {}, "id": "c2"}
  ]},
  {"text": "完成"}
]
EOF
python3 "$MOCK" "$T"/s.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
cat > "$T"/.lyzbot/config.toml <<EOF
[[mcp_servers]]
name = "mock"
command = "python3"
args = ["$R/tests/mock_mcp.py"]

[model]
api_base = "http://127.0.0.1:$(cat "$T"/port)/v1"
api_key = "x"
model = "mock"
EOF
"$B" chat "调 MCP 工具" >/dev/null 2>&1
kill $MPID; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
tools = recs[0].get("tools", [])
ok1 = "mcp__mock__echo" in tools and "mcp__mock__fail" in tools
print(("✅ " if ok1 else "❌ ") + f"MCP 工具已注册到 schema（{len(tools)} 个工具，含 mcp__mock__echo/fail）")
last = recs[-1]
tm = [m for m in last["messages"] if m.get("role") == "tool"]
txt = json.dumps(tm, ensure_ascii=False)
ok2 = "ECHO: hello" in txt
print(("✅ " if ok2 else "❌ ") + "tools/call 成功返回文本")
ok3 = "工具执行失败示例" in txt and "ERROR" in txt
print(("✅ " if ok3 else "❌ ") + "isError=true → 以错误返回")
PY
