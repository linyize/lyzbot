#!/usr/bin/env bash
# 验证 1) 工具调用持久记录（tool_calls 表）2) 中断≠失败（running→interrupted + 注入提示）3) 子代理 continue 续跑
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"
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

start_mock() { # start_mock <scenario.json>
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
}

DB="$T"/.lyzbot/lyzbot.db
: > "$T"/req.jsonl

# ---- A: 工具调用持久落盘（done 行 + 字段 + audit.jsonl）----
cat > "$T"/sA.json <<'EOF'
[
  {"tool":"terminal","arguments":{"command":"echo durable_ok_123"},"id":"cA"},
  {"text":"好的，拿到了"}
]
EOF
start_mock "$T"/sA.json
"$B" chat "跑个命令" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
python3 - "$DB" "$T/.lyzbot/audit.jsonl" <<'PY'
import sqlite3, sys, json, os
db, audit = sys.argv[1], sys.argv[2]
c = sqlite3.connect(db)
rows = c.execute("SELECT tool,state,ok,approval,dur_ms,result_preview,args_preview FROM tool_calls WHERE session='local' ORDER BY id").fetchall()
ok = len(rows) == 1 and rows[0][0] == "terminal" and rows[0][1] == "done" and rows[0][2] == 1 and rows[0][3] == "none" and "durable_ok_123" in rows[0][5] and "echo durable_ok_123" in rows[0][6]
print("✅ A 工具调用落盘：state=done + ok/approval/dur/结果预览齐全" if ok else f"❌ A 异常: {rows}")
ok2 = os.path.isfile(audit) and any(json.loads(l).get("kind") == "tool_call" for l in open(audit) if l.strip())
print("✅ audit.jsonl 同步记录 tool_call" if ok2 else "❌ audit.jsonl 缺 tool_call")
raise SystemExit(0 if (ok and ok2) else 1)
PY
[ $? = 0 ] || FAIL=1

# ---- B: 遗留 running 行 → 标 interrupted + 下轮上下文注入「状态未知」提示 ----
python3 - "$DB" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1])
now = int(time.time())
c.execute("INSERT INTO tool_calls(session,call_id,tool,args_hash,args_preview,approval,state,created_at,updated_at) VALUES ('local','old1','terminal','h','{\"command\":\"rm -f something\"}','ask_once','running',?,?)", (now, now))
c.commit()
PY
: > "$T"/req.jsonl
cat > "$T"/sB.json <<'EOF'
[ {"text":"pong2"} ]
EOF
start_mock "$T"/sB.json
"$B" chat "继续" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
python3 - "$T/req.jsonl" "$DB" <<'PY'
import json, sqlite3, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
txt = json.dumps(recs[0]["messages"], ensure_ascii=False) if recs else ""
ok = "上一轮会话被中断" in txt and "状态未知" in txt and "rm -f something" in txt
print("✅ B 中断注入：模型上下文收到「上轮被中断、状态未知」提示" if ok else f"❌ B 未注入: {txt[:300]}")
c = sqlite3.connect(sys.argv[2])
st = c.execute("SELECT state FROM tool_calls WHERE call_id='old1'").fetchone()
ok2 = st and st[0] == "interrupted"
print("✅ B 遗留 running 行已标 interrupted" if ok2 else f"❌ B 状态异常: {st}")
raise SystemExit(0 if (ok and ok2) else 1)
PY
[ $? = 0 ] || FAIL=1

# ---- C: 子代理 continue 续跑（带原目标+上轮结果）----
: > "$T"/req.jsonl
cat > "$T"/sC1.json <<'EOF'
[
  {"tool_calls":[{"tool":"delegate_task","arguments":{"tasks":[{"goal":"子任务甲"}]},"id":"d1"}]},
  {"text":"子代理结果A"},
  {"text":"父：已收到子结果"}
]
EOF
start_mock "$T"/sC1.json
"$B" chat "派个子代理" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
: > "$T"/req.jsonl
cat > "$T"/sC2.json <<'EOF'
[
  {"tool_calls":[{"tool":"delegate_task","arguments":{"action":"continue","id":"sub-1","message":"再查一下B"},"id":"d2"}]},
  {"text":"子代理结果B"},
  {"text":"父：续跑完成"}
]
EOF
start_mock "$T"/sC2.json
OUT2=$("$B" chat "让子代理接着查" 2>/dev/null)
kill $MPID 2>/dev/null; MPID=
python3 - "$T/req.jsonl" "$OUT2" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
alltxt = json.dumps([r.get("messages") for r in recs], ensure_ascii=False)
ok = ("继续指令：再查一下B" in alltxt) and ("子代理结果A" in alltxt) and ("子代理结果B" in alltxt)
print("✅ C continue：新子代理上下文带原目标+上轮结果+新指令，并拿到新结果" if ok else f"❌ C 异常: {alltxt[-400:]}")
# 父的最终回合请求里应带「续跑 sub-1…结果：…子代理结果B」的回执
ok2 = any("续跑 sub-1" in json.dumps(r.get("messages"), ensure_ascii=False) and "子代理结果B" in json.dumps(r.get("messages"), ensure_ascii=False) for r in recs)
print("✅ C 续跑结果以工具回执回填父上下文" if ok2 else f"❌ C 父上下文缺回执: {alltxt[-300:]}")
raise SystemExit(0 if (ok and ok2) else 1)
PY
[ $? = 0 ] || FAIL=1

exit ${FAIL:-0}
