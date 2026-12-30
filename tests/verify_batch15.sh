#!/usr/bin/env bash
# 验证 /goal 持久目标 + 自动续跑（学 dsh goal-round-driver）：/goal 设定→ticker 自动起轮→[GOAL_COMPLETE] 停下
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
mkdir -p "$T"/.lyzbot
HOME="$T" "$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
HOME="$T" "$B" memory >/dev/null 2>&1
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/ev.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"/goal 把清单里的活干完并汇报","author":{"user_openid":"u1"}}} ]
EOF
cat > "$T"/s.json <<'EOF'
[ {"text":"进展：一半已处理，继续"},
  {"text":"两件都处理好了，结果 OK\n[GOAL_COMPLETE]"} ]
EOF
: > "$T"/qqlog.jsonl; : > "$T"/req.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/ev.json "$T"/qqlog.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/s.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
cat > "$T"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$(cat "$T"/port)/v1"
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
(cd "$T" && HOME="$T" LYZBOT_GOAL_TICK_SECS=1 exec "$B" qq >"$T"/qq.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 400); do grep -q "两件都处理好了" "$T"/qqlog.jsonl 2>/dev/null && break; sleep 0.1; done
sleep 3   # 再等 3 个 tick，确认不会继续第 3 轮
python3 - "$T/qqlog.jsonl" <<'PY' && echo "✅ A1 /goal 命令 ack → 第 1 轮自动续跑 → 第 2 轮 [GOAL_COMPLETE] 剥离后送达并停下" || FAIL=1
import json,sys
def _txt(b):
    return b.get("content","") or (b.get("markdown") or {}).get("content","")
rows=[json.loads(l) for l in open(sys.argv[1]) if l.strip() and json.loads(l).get("http")=="POST"]
texts=[_txt(r.get("body",{})) for r in rows]
texts=[t for t in texts if t]
joined="\n".join(texts)
# 第 2 轮回复必须是剥离标记后的纯文本（exact）；ack 里出现的示例标记不算漏出
ok = ("已设定目标并武装" in joined and "进展：一半已处理" in joined
      and any(t.strip()=="两件都处理好了，结果 OK" for t in texts))
print("  texts:", [t[:26] for t in texts])
sys.exit(0 if ok else 1)
PY
python3 - "$T/.lyzbot/lyzbot.db" <<'PY' && echo "✅ A2 goals 表：state=complete、rounds=2（自动续跑两轮后停）" || FAIL=1
import sqlite3,sys
c=sqlite3.connect(sys.argv[1])
row=c.execute("SELECT text,state,rounds FROM goals WHERE session='qq:c2c:u1'").fetchone()
print("  goal:", row)
sys.exit(0 if row and row[1]=="complete" and row[2]==2 else 1)
PY
NR=$(grep -c "进展：一半" "$T"/qqlog.jsonl || true)
if [ "$NR" = "1" ]; then echo "✅ A3 第 1 轮只发一次（会话锁占用时 ticker 不重入）"; else echo "❌ A3 第1轮重复 $NR 次"; FAIL=1; fi
exit ${FAIL:-0}
