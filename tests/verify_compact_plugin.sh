#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 常驻压缩插件（hooks/compact/*）：替代内置摘要 / 常驻复用 / 失败回退内置
set -u
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools "$T"/.lyzbot/hooks/compact
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null

COUNTER="$T"/spawns.txt
cat > "$T"/.lyzbot/hooks/compact/sum.py <<EOF
import sys, json
open("$COUNTER", "a").write("spawn\n")
for line in sys.stdin:
    req = json.loads(line)
    t = req.get("transcript", "")
    print(json.dumps({"type": "progress", "text": "summarizing"}), flush=True)
    print(json.dumps({"type": "result", "ok": True, "text": f"PLUGIN_SUMMARY len={len(t)} hook_extra={len(req.get('hook_extra',''))}"}), flush=True)
EOF

summ() { python3 -c "import sqlite3,sys; r=sqlite3.connect('$T/.lyzbot/lyzbot.db').execute('select text from summaries').fetchall(); print(r[0][0] if r else '')"; }

run_with() { # run_with <scen> <cfg_extra>
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  P=$(cat "$T"/port)
  printf '%s\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$2" "$P" > "$T"/.lyzbot/config.toml
}
printf '[{"text":"回复一"}]\n' > "$T"/s1.json
printf '[{"text":"回复二"}]\n' > "$T"/s2.json

# 1) 压缩 1：chat1（不触发）→ chat2（触发，插件出摘要）
run_with "$T"/s1.json "context_budget = 5
keep_recent = 1"
"$B" chat "第一条消息" >/dev/null 2>&1
"$B" chat "第二条消息" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
S1=$(summ)
echo "$S1" | grep -q "PLUGIN_SUMMARY len=" && echo "✅ 摘要由常驻插件生成: $S1" || echo "❌ 插件摘要未生效: [$S1]"
# 内置摘要会发非流式请求（无 stream 字段）；插件接管后不应出现
python3 - "$T/req.jsonl" <<'PY' && echo "✅ 未调用内置 LLM 摘要（无摘要请求）" || echo "❌ 仍发了内置摘要请求"
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
bad = [r for r in recs if any("把下面这段对话压缩成要点摘要" in str(m.get("content")) for m in r.get("messages", []))]
sys.exit(1 if bad else 0)
PY
N1=$(wc -l < $COUNTER | tr -d ' ')
[ "$N1" = "1" ] && echo "✅ 常驻：只启动 1 次进程" || echo "❌ 进程启动了 $N1 次"

# 2) 压缩 2：chat3 再次触发 → 复用同一常驻进程（spawn 计数仍为 1）
run_with "$T"/s2.json "context_budget = 5
keep_recent = 1"
"$B" chat "第三条消息" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
N2=$(wc -l < $COUNTER | tr -d ' ')
S2=$(summ)
# 注：chat 是一次性进程，每进程起 1 次（常驻复用由单测 resident_once_and_respawn 验：两次调用只 spawn 1 次）
[ "$N2" = "2" ] && echo "$S2" | grep -q "PLUGIN_SUMMARY" \
  && echo "✅ 第二次压缩摘要已更新（每进程仅 spawn 1 次，共 ${N2}）: $S2" \
  || echo "❌ 复用失败 spawn=$N2 摘要=[$S2]"

# 3) 回退：插件返回 ok:false → 回退内置 LLM 摘要（mock 非流式返回「摘要：…」）
cat > "$T"/.lyzbot/hooks/compact/sum.py <<'EOF'
import sys, json
for line in sys.stdin:
    print(json.dumps({"type": "result", "ok": False, "text": ""}), flush=True)
EOF
: > "$T"/req.jsonl
printf '[{"text":"摘要：内置兜底"},{"text":"回复四"}]\n' > "$T"/s3.json
run_with "$T"/s3.json "context_budget = 5
keep_recent = 1"
"$B" chat "第四条消息" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
S3=$(summ)
echo "$S3" | grep -q "摘要：内置兜底" && echo "✅ 插件失败 → 回退内置 LLM 摘要: $S3" || echo "❌ 回退失败: [$S3]"
