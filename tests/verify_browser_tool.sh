#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 browser 工具经 lyzbot 工具协议工作（mock LLM 发起 browser 工具调用）
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/
cat > "$T"/scen.json <<'EOF'
[{"tool":"browser","arguments":{"steps":[{"action":"goto","url":"https://www.baidu.com","timeout_ms":20000},{"action":"eval","js":"document.title"}],"timeout_ms":20000},"id":"c1"},{"text":"ok"}]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml
out=$("$B" chat "用浏览器打开百度看标题" 2>/dev/null)
echo "chat 输出: $out"
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
msgs = recs[-1].get("messages", [])
tool_msgs = [m for m in msgs if m.get("role") == "tool"]
c = str(tool_msgs[-1].get("content")) if tool_msgs else ""
ok = "百度一下" in c and ("goto https://www.baidu.com" in c)
print("✅ browser 工具经 lyzbot 协议执行成功" if ok else f"❌ tool msg: {c[:300]}")
PY
