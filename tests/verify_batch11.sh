#!/usr/bin/env bash
# 验证 /btw 旁路提问（学 Claude Code sideQuestion）：不进历史 / 不打断在跑任务 / 无工具 / 一次性回答
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
QGMOCK="$R"/tests/mock_qq_gateway.py
WSPATH=$(python3 -c "import websockets,os;print(os.path.dirname(os.path.dirname(websockets.__file__)))" 2>/dev/null)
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

# ---------- A: chat CLI —— 旁路提问有上下文、无工具、不落库 ----------
H="$T"/ha; init_home "$H"
python3 - "$H/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1]); now = int(time.time())
c.execute("INSERT INTO messages(session,role,content,ts) VALUES ('local','user','之前我们在讨论仓库结构，主分支 main',?)", (now,))
c.execute("INSERT INTO messages(session,role,content,ts) VALUES ('local','assistant','好的，记下了 main 分支',?)", (now,))
c.commit()
PY
echo '[ {"text":"你在 main 分支上工作"} ]' > "$T"/sA.json
start_model "$H" "$T"/sA.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "/btw 我们在哪个分支上？" 2>/dev/null | grep -v "lyzbot::")
stop_model
python3 - "$T/req.jsonl" <<'PY' || FAIL=1
import json,sys
recs=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = len(recs) == 1
print("✅ A1 旁路提问只发 1 个模型请求（单轮，无工具循环）" if ok else f"❌ A1 请求数 {len(recs)}")
if not ok: sys.exit(1)
b = json.dumps(recs[0]["messages"], ensure_ascii=False)
checks = [
    (recs[0].get("tools") == [], "A2 请求不带任何工具（无工具可用）"),
    ("旁路问答实例" in b, "A3 系统提示是旁路问答实例（独立轻量、不要承诺/不提被打断）"),
    ("主分支 main" in b, "A4 带上了会话历史作上下文"),
    ("旁路提问 /btw" in b and "我们在哪个分支上" in b, "A5 问题正文包在旁路提问提示里"),
]
bad=False
for c,msg in checks:
    print(("✅ " if c else "❌ ")+msg)
    bad = bad or not c
sys.exit(0 if not bad else 1)
PY
case "$OUT" in *"main 分支"*) echo "✅ A6 输出直接是旁路回答";; *) echo "❌ A6 输出异常: $OUT"; FAIL=1;; esac
NC=$(python3 - "$H/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys
c=sqlite3.connect(sys.argv[1])
print(c.execute("SELECT COUNT(*) FROM messages WHERE session='local'").fetchone()[0])
PY
)
if [ "$NC" = "2" ]; then echo "✅ A7 对话历史未变（/btw 不写入 messages 表）"; else echo "❌ A7 历史被写入（条数=${NC}）"; FAIL=1; fi

# ---------- B: QQ 通道 —— 主任务在跑时旁路提问立即回答、不打断、不进历史 ----------
H="$T"/hb; init_home "$H"
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/evB.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"跑个慢任务","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.5,"d":{"id":"m2","content":"/btw 快问一句","author":{"user_openid":"u1"}}} ]
EOF
cat > "$T"/sB.json <<'EOF'
[ {"tool_calls":[{"tool":"terminal","arguments":{"command":"bash -c 'sleep 4' && echo done"},"id":"c1"}]},
  {"text":"旁路答复：好"},
  {"text":"好"} ]
EOF
: > "$T"/qqlogB.jsonl; : > "$T"/req.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evB.json "$T"/qqlogB.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sB.json "$T"/req.jsonl "$T"/portB >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portB; for i in $(seq 1 50); do [ -s "$T"/portB ] && break; sleep 0.1; done
cat > "$H"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$(cat "$T"/portB)/v1"
api_key = "x"
model = "mock"

[qq]
app_id = "1"
client_secret = "s"
api_base = "http://127.0.0.1:$QPORT"
token_url = "http://127.0.0.1:$QPORT/token"
gateway_url = "ws://127.0.0.1:$WSPORT/ws"
debounce_ms = 100
EOF
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqB.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 200); do grep -q '"content": "好"' "$T"/qqlogB.jsonl 2>/dev/null && break; sleep 0.1; done
B_OK=$(python3 - "$T/qqlogB.jsonl" <<'PY'
import json, sys
lines=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
poses=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
btw = next((i for i,x in enumerate(poses) if x.get("http")=="POST" and "旁路" in json.dumps(x,ensure_ascii=False)), None)
def _txt(x):
    b = x.get("body", {})
    return b.get("content", "") or (b.get("markdown") or {}).get("content", "")
fin = next((i for i,x in enumerate(poses) if x.get("http")=="POST" and _txt(x)=="好"), None)
print(f"{btw} {fin}")
sys.exit(0 if (btw is not None and fin is not None and btw < fin) else 1)
PY
)
if [ $? -eq 0 ]; then echo "✅ B1 主任务还在 sleep 时 /btw 已先送达答复（未排队、未打断；顺序 btw=${B_OK})"; else echo "❌ B1 旁路答复未抢在主任务前送达: $B_OK"; FAIL=1; fi
DB_CHK=$(python3 - "$H/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys
c=sqlite3.connect(sys.argv[1])
rows=[r[0] for r in c.execute("SELECT content FROM messages WHERE session='qq:c2c:u1' ORDER BY id")]
blob="\n".join(rows)
ok_new = ("快问一句" not in blob) and ("旁路答复" not in blob)
ok_main = ("跑个慢任务" in blob)
has_ans = any(r.strip()=="好" for r in rows)
print(("1" if ok_new else "0") + ("1" if ok_main else "0") + ("1" if has_ans else "0"))
PY
)
if [ "$DB_CHK" = "111" ]; then echo "✅ B2 主任务正常完成并落库；/btw 的问题与答复都不进历史"; else echo "❌ B2 历史检查异常: $DB_CHK"; FAIL=1; fi

# ---------- C: 裸 /btw 回帮助 ----------
H="$T"/hc; init_home "$H"
OUT=$(cd "$T" && HOME="$H" "$B" chat "/btw" 2>/dev/null | grep -v "lyzbot::")
case "$OUT" in *"/btw <问题>"*) echo "✅ C1 裸 /btw 返回帮助用法";; *) echo "❌ C1 帮助异常: $OUT"; FAIL=1;; esac

exit ${FAIL:-0}
