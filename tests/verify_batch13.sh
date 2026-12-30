#!/usr/bin/env bash
# 验证 dsh 移植批（skill 双面可调用 / /技能名 直呼 / 压缩边界配对对齐）
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
PIDS=""
cleanup(){ for p in $PIDS; do kill $p 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT INT TERM

init_home() {
  local h=$1; mkdir -p "$h"
  HOME="$h" "$B" init >/dev/null 2>&1
  mkdir -p "$h"/.lyzbot/tools
  cp "$RH"/.lyzbot/tools/*.json "$h"/.lyzbot/tools/ 2>/dev/null
  HOME="$h" "$B" memory >/dev/null 2>&1
}
MODEL_PID=""
start_model() {
  python3 "$MOCK" "$2" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MODEL_PID=$!; PIDS="$PIDS $MODEL_PID"
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$1"/.lyzbot/config.toml
  : > "$T"/req.jsonl
}
stop_model() { [ -n "$MODEL_PID" ] && kill $MODEL_PID 2>/dev/null; MODEL_PID=; }

FAIL=""
H="$T"/h; init_home "$H"
mkdir -p "$H"/.lyzbot/skills
cat > "$H"/.lyzbot/skills/demo.md <<'EOF'
---
name: demo
description: 演示技能
---
# Demo
技能正文XYZ：第一步先做 A。
EOF
cat > "$H"/.lyzbot/skills/humanonly.md <<'EOF'
---
name: humanonly
description: 仅人工可用
disable-model-invocation: true
---
# HumanOnly
仅人工技能正文QQQ。
EOF
cat > "$H"/.lyzbot/skills/modelonly.md <<'EOF'
---
name: modelonly
description: 仅模型可用
user-invocable: false
---
# ModelOnly
仅模型技能正文RRR。
EOF

# A: 系统提示/目录：disable-model-invocation 不进模型目录
echo '[ {"text":"好"} ]' > "$T"/sA.json
start_model "$H" "$T"/sA.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "随便聊聊" 2>/dev/null | grep -v "lyzbot::")
stop_model
python3 - "$T/req.jsonl" <<'PY' && echo "✅ A1 模型目录含 demo/modelonly，不含 humanonly（disable-model-invocation 隐藏）" || FAIL=1
import json,sys
r=json.loads(open(sys.argv[1]).readline())
sysmsg=r["messages"][0]["content"] if isinstance(r["messages"][0].get("content"),str) else json.dumps(r["messages"][0],ensure_ascii=False)
ok = "demo" in sysmsg and "modelonly" in sysmsg and "humanonly" not in sysmsg
print("  catalog:", [n for n in ("demo","modelonly","humanonly") if n in sysmsg])
sys.exit(0 if ok else 1)
PY

# B: /skills 标注由单测（exec::skills_command_flags）覆盖（chat CLI 不走 session_command）

# C: /demo 直呼 → 技能正文拼进本轮请求
echo '[ {"text":"好"} ]' > "$T"/sC.json
start_model "$H" "$T"/sC.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "/demo 帮我做X" 2>/dev/null | grep -v "lyzbot::")
stop_model
python3 - "$T/req.jsonl" <<'PY' && echo "✅ C1 /demo 直呼：技能正文+用户请求拼进本轮 user 消息" || FAIL=1
import json,sys
r=json.loads(open(sys.argv[1]).readline())
us=[m for m in r["messages"] if m["role"]=="user"]
last=json.dumps(us[-1],ensure_ascii=False)
ok = "技能正文XYZ" in last and "用户请求：帮我做X" in last and "/demo" in last
sys.exit(0 if ok else 1)
PY

# D: /humanonly 可直呼（仅禁止模型）；/modelonly 直呼不变（user-invocable:false）
echo '[ {"text":"好"} ]' > "$T"/sD.json
start_model "$H" "$T"/sD.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "/humanonly 做事" 2>/dev/null | grep -v "lyzbot::")
stop_model
if grep -q "仅人工技能正文QQQ" "$T"/req.jsonl; then echo "✅ D1 /humanonly 直呼生效（disable-model-invocation 只挡模型、不挡用户）"; else echo "❌ D1"; FAIL=1; fi
echo '[ {"text":"好"} ]' > "$T"/sE.json
start_model "$H" "$T"/sE.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "/modelonly 试试" 2>/dev/null | grep -v "lyzbot::")
stop_model
if grep -q "仅模型技能正文RRR" "$T"/req.jsonl; then echo "❌ D2 user-invocable:false 仍被直呼了"; FAIL=1; else echo "✅ D2 user-invocable:false 不许 /直呼（原样当普通消息）"; fi

exit ${FAIL:-0}
