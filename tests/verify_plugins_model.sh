#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 hooks/before_model（改写 + drop）与插件包（tools/skills/hooks/disabled）
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MPID 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/hooks/before_model "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null

# before_model 钩子：改写最后 user 消息中的 REWRITE_ME；含 BLOCK 则 drop
cat > "$T"/.lyzbot/hooks/before_model/rw.py <<'EOF'
import sys, json
body = json.loads(sys.stdin.read() or "{}")
msgs = body.get("messages", [])
users = [m for m in msgs if m.get("role") == "user"]
if users and isinstance(users[-1].get("content"), str) and "BLOCK" in users[-1]["content"]:
    print(json.dumps({"drop": True, "reason": "blocked by test hook"}))
    sys.exit(0)
for m in reversed(msgs):
    if m.get("role") == "user" and isinstance(m.get("content"), str) and "REWRITE_ME" in m["content"]:
        m["content"] = m["content"].replace("REWRITE_ME", "REWRITTEN_TEXT")
        print(json.dumps({"messages": msgs}, ensure_ascii=False))
        sys.exit(0)
print("")
EOF

# 插件包 p1：tool + skill + hook
mkdir -p "$T"/.lyzbot/plugins/p1/tools "$T"/.lyzbot/plugins/p1/skills "$T"/.lyzbot/plugins/p1/hooks/before_prompt
cat > "$T"/.lyzbot/plugins/p1/tools/p1_echo.json <<'EOF'
{"name": "p1_echo", "description": "插件测试工具", "input_schema": {"type":"object","properties":{}}, "command": ["bash","-c","echo '{\"type\":\"result\",\"ok\":true,\"text\":\"p1_ok\"}'"]}
EOF
cat > "$T"/.lyzbot/plugins/p1/skills/p1skill.md <<'EOF'
---
description: 插件技能描述P1
---
插件技能正文
EOF
cat > "$T"/.lyzbot/plugins/p1/hooks/before_prompt/p1hook.py <<'EOF'
print("P1_HOOK_MARK")
EOF

cat > "$T"/scen.json <<'EOF'
[{"text": "pong"}, {"text": "pong2"}]
EOF
python3 "$(dirname "$0")/mock_openai_full.py" "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml

# 1) 改写
"$B" chat "please REWRITE_ME now" >/dev/null 2>&1
python3 - "$T/req.jsonl" <<'PY'
import json, sys
r = json.loads(open(sys.argv[1]).readline())
lu = r["last_user"][0]
print("✅ before_model 改写消息" if "REWRITTEN_TEXT" in lu and "REWRITE_ME" not in lu else f"❌ 未改写: {lu}")
sysmsg = r["messages"][0]["content"]
print("✅ 插件技能进索引" if "p1skill" in sysmsg and "插件技能描述P1" in sysmsg else "❌ 插件技能未进索引")
print("✅ 插件钩子进 prompt" if "P1_HOOK_MARK" in sysmsg else "❌ 插件钩子未注入")
print("✅ 插件工具进工具表" if "p1_echo" in (r.get("tools") or []) else f"❌ 插件工具未注册: {r.get('tools')}")
PY

# 2) drop
: > "$T"/req.jsonl
out=$("$B" chat "please BLOCK this" 2>&1); rc=$?
n=$(wc -l < "$T"/req.jsonl)
if [ $rc -ne 0 ] && [ "$n" = 0 ] && echo "$out" | grep -q "blocked by test hook"; then
  echo "✅ before_model drop 中止请求（未发 HTTP）"
else
  echo "❌ drop 未生效 rc=$rc n=$n out=$out"
fi

# 3) plugins 列表 + disabled
python3 - "$B" "$T" <<'PY'
import subprocess, sys, os
B, T = sys.argv[1], sys.argv[2]
out = subprocess.run([B, "plugins"], capture_output=True, text=True).stdout
ok = "✅ p1" in out and "tools:1" in out and "skills:1" in out and "hooks/before_prompt:1" in out
print("✅ lyzbot plugins 列表" if ok else f"❌ plugins 列表异常: {out!r}")
open(os.path.join(T, ".lyzbot/plugins/p1/disabled"), "w").close()
out2 = subprocess.run([B, "plugins"], capture_output=True, text=True).stdout
print("✅ disabled 停用显示" if "⛔" in out2 else f"❌ disabled 未停用: {out2!r}")
PY

kill $MPID 2>/dev/null
