#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 hooks/after_tool + hooks/before_compact
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MPID 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/hooks/after_tool "$T"/.lyzbot/hooks/before_compact "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
echo hello > "$T"/a.txt

cat > "$T"/.lyzbot/hooks/after_tool/mark.py <<'EOF'
import sys, os, json
d = json.loads(sys.stdin.read() or "{}")
print(f"AFTER_TOOL_MARK env={os.environ.get('TOOL_NAME')} stdin_tool={d.get('tool')} has_result={'result' in d}")
EOF
cat > "$T"/.lyzbot/hooks/before_compact/mark.py <<'EOF'
import sys, os
t = sys.stdin.read()
print(f"COMPACT_HOOK_MARK session={os.environ.get('SESSION')} transcript_len={len(t)}")
EOF

cat > "$T"/scen1.json <<EOF
[
  {"tool": "find_files", "arguments": {"ext": "txt", "dirs": ["$T"], "max": 3}, "id": "c1"},
  {"text": "done"}
]
EOF
cat > "$T"/scen2.json <<EOF
[
  {"text": "摘要：测试对话"},
  {"text": "已压缩"}
]
EOF

run_with() { # run_with <scen> <cfg_extra>
  python3 "$(dirname "$0")/mock_openai_full.py" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  P=$(cat "$T"/port)
  printf '%s\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$2" "$P" > "$T"/.lyzbot/config.toml
}

# 1) after_tool
: > "$T"/req.jsonl
run_with "$T"/scen1.json ""
"$B" chat "找个txt" >/dev/null 2>&1
kill $MPID 2>/dev/null
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
m2 = json.dumps(recs[-1].get("messages", []), ensure_ascii=False)
ok = "AFTER_TOOL_MARK env=find_files stdin_tool=find_files has_result=True" in m2
print("✅ after_tool 钩子注入工具结果" if ok else "❌ after_tool 未注入")
PY

# 2) before_compact：第二次 chat 触发压缩（摘要请求先发）
: > "$T"/req.jsonl
printf 'context_budget = 5\nkeep_recent = 1\n' > "$T"/cfg_top
run_with "$T"/scen2.json "$(cat "$T"/cfg_top)"
"$B" chat "继续" >/dev/null 2>&1
kill $MPID 2>/dev/null
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = any("COMPACT_HOOK_MARK" in json.dumps(r.get("messages", []), ensure_ascii=False)
         and "transcript_len=" in json.dumps(r.get("messages", []), ensure_ascii=False)
         and "transcript_len=0" not in json.dumps(r.get("messages", []), ensure_ascii=False)
         for r in recs)
print("✅ before_compact 钩子注入摘要指令" if ok else "❌ before_compact 未注入")
PY
