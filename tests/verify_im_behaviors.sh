#!/usr/bin/env bash
# lyzbot 特有行为 e2e 回归（公开基准测不到的部分）：
#   A. QQ 长消息分片（chunk_markdown 编号、不丢内容）
#   B. cron 补跑 latest-only（停摆后启动只补最近一次、带 [定时任务补跑] 标记、last_run 推进、不重复）
#   C. 暂停态（lyzbot pause 挡 cron dispatch，resume 后补跑一次）
# 全程 mock（mock_qq_gateway + mock_openai_full），隔离 HOME，不碰真实数据
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
QGMOCK="$R"/tests/mock_qq_gateway.py
WSPATH=$(python3 -c "import websockets,os;print(os.path.dirname(os.path.dirname(websockets.__file__)))" 2>/dev/null)
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
PIDS=""
cleanup(){ for p in $PIDS; do kill $p 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT INT TERM
FAIL=""

freeport(){ python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()"; }

init_home() { # init_home <home>
  local h=$1; mkdir -p "$h"
  HOME="$h" "$B" init >/dev/null 2>&1
  mkdir -p "$h"/.lyzbot/tools
  cp "$RH"/.lyzbot/tools/*.json "$h"/.lyzbot/tools/ 2>/dev/null
  HOME="$h" "$B" memory >/dev/null 2>&1
}

write_qq_cfg() { # write_qq_cfg <home> <model_port> <qq_http_port> <ws_port> [extra qq lines]
  cat > "$1"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$2/v1"
api_key = "x"
model = "mock"

[qq]
app_id = "1"
client_secret = "s"
api_base = "http://127.0.0.1:$3"
token_url = "http://127.0.0.1:$3/token"
gateway_url = "ws://127.0.0.1:$4/ws"
debounce_ms = 100
$5
EOF
}

# ============ A: QQ 长消息分片 ============
H="$T"/ha; init_home "$H"
QPORT=$(freeport); WSPORT=$(freeport)
cat > "$T"/evA.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"发长文","author":{"user_openid":"u1"}}} ]
EOF
# 模型回一段需要切成多片的长文本（3 行，每行 100 字 → 共 300+ 字，chunk_chars 设 120）
python3 - "$T"/sA.json <<'PY'
import json, sys
lines = ["甲" * 100 + f"L{i}" for i in range(3)]
json.dump([{"text": "\n".join(lines)}], open(sys.argv[1], "w"), ensure_ascii=False)
PY
: > "$T"/qqlogA.jsonl; : > "$T"/reqA.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evA.json "$T"/qqlogA.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sA.json "$T"/reqA.jsonl "$T"/portA >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portA; for i in $(seq 1 50); do [ -s "$T"/portA ] && break; sleep 0.1; done
write_qq_cfg "$H" $(cat "$T"/portA) $QPORT $WSPORT "chunk_chars = 120"
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqA.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 150); do grep -q '3/3' "$T"/qqlogA.jsonl 2>/dev/null && sleep 0.3 && break; sleep 0.1; done
python3 - "$T"/qqlogA.jsonl <<'PY'
import json, sys
msgs = []
for l in open(sys.argv[1]):
    if not l.strip(): continue
    x = json.loads(l)
    if x.get("http") == "POST" and "/messages" in x.get("path", ""):
        b = x.get("body", {})
        if b.get("msg_type") != 2:  # 忽略 QQ 前置的 msg_type=6 空消息
            continue
        msgs.append((b.get("markdown") or {}).get("content") or b.get("content") or "")
if len(msgs) < 2:
    print(f"  期望多片，实际 {len(msgs)} 条"); sys.exit(1)
if not any(f"({i+1}/{len(msgs)})" in m for i, m in enumerate(msgs)):
    print("  未见 (i/n) 编号:", [m[:20] for m in msgs]); sys.exit(1)
if any(len(m) > 250 for m in msgs):
    print("  有分片超长:", [len(m) for m in msgs]); sys.exit(1)
joined = "".join(msgs)
if not all(("甲" * 100 + f"L{i}") in joined for i in range(3)):
    print("  分片后内容有缺失"); sys.exit(1)
PY
if [ $? = 0 ]; then echo "✅ A QQ 长消息分片（多片、带 (i/n) 编号、每片不超长、内容完整）"; else echo "❌ A QQ 长消息分片"; FAIL=1; fi

# ---------- 公共：造一条“错过后该补跑”的 qq cron 任务 ----------
# cron 表达式 = 5 分钟前的那个时刻（每日），last_run 拨回 3 天前 → 启动后 tick 应立即补跑一次并标 [定时任务补跑]
make_missed_task() { # make_missed_task <home>
  local h=$1 hm_min hm_hour
  read hm_min hm_hour <<< "$(mins_ago_hm 5)"
  HOME="$h" "$B" cron add "$hm_min $hm_hour * * *" "补跑回归：直接原样回复：收到" "qq:c2c:u1" >/dev/null 2>&1
  python3 - "$h" <<'PY'
import sqlite3, sys, time
db = f"{sys.argv[1]}/.lyzbot/lyzbot.db"
c = sqlite3.connect(db)
c.execute("UPDATE cron SET last_run = ? WHERE target = 'qq:c2c:u1'", (int(time.time() // 60) - 3 * 1440,))
c.commit()
PY
}

# ============ B: cron 补跑（latest-only + 标记 + 不重复） ============
H="$T"/hb; init_home "$H"
QPORT=$(freeport); WSPORT=$(freeport)
echo '[]' > "$T"/evB.json
echo '[{"text":"收到"}]' > "$T"/sB.json
: > "$T"/qqlogB.jsonl; : > "$T"/reqB.jsonl
make_missed_task "$H"
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evB.json "$T"/qqlogB.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sB.json "$T"/reqB.jsonl "$T"/portB >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portB; for i in $(seq 1 50); do [ -s "$T"/portB ] && break; sleep 0.1; done
write_qq_cfg "$H" $(cat "$T"/portB) $QPORT $WSPORT
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqB.out 2>&1) &
PIDS="$PIDS $!"
B_OK=0
for i in $(seq 1 300); do grep -q '"content": "收到"' "$T"/qqlogB.jsonl 2>/dev/null && grep -q '定时任务补跑' "$T"/reqB.jsonl 2>/dev/null && { B_OK=1; break; }; sleep 0.1; done
if [ $B_OK = 1 ]; then
  echo "✅ B1 cron 补跑：启动后 qq tick 补发最近一次、prompt 带 [定时任务补跑] 标记并推送"
else
  echo "❌ B1 cron 补跑未触发（qq log: $(tail -c 300 "$T"/qqlogB.jsonl) req: $(tail -c 200 "$T"/reqB.jsonl)）"; FAIL=1
fi
# 再等 25s：不应重复补跑
sleep 25
NPOST=$(grep -c '"/v2/users/u1/messages"' "$T"/qqlogB.jsonl 2>/dev/null || echo 0)
if [ "$NPOST" = "1" ]; then echo "✅ B2 补跑只发 1 次（25s 后无重复）"; else echo "❌ B2 补跑重复：POST 次数=$NPOST"; FAIL=1; fi
LR=$(python3 - "$H" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(f"{sys.argv[1]}/.lyzbot/lyzbot.db")
lr = c.execute("SELECT last_run FROM cron WHERE target='qq:c2c:u1'").fetchone()[0]
print("1" if abs(lr - int(time.time() // 60)) <= 2 else 0)
PY
)
if [ "$LR" = 1 ]; then echo "✅ B3 补跑后 last_run 已推进到当前分钟"; else echo "❌ B3 last_run 未推进"; FAIL=1; fi

# ============ C: 暂停态挡 cron dispatch，resume 后补跑 ============
H="$T"/hc; init_home "$H"
QPORT=$(freeport); WSPORT=$(freeport)
echo '[{"text":"收到"}]' > "$T"/sC.json
: > "$T"/qqlogC.jsonl; : > "$T"/reqC.jsonl
make_missed_task "$H"
(cd "$T" && HOME="$H" "$B" pause --reason "e2e 回归" >/dev/null 2>&1)
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evB.json "$T"/qqlogC.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sC.json "$T"/reqC.jsonl "$T"/portC >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portC; for i in $(seq 1 50); do [ -s "$T"/portC ] && break; sleep 0.1; done
write_qq_cfg "$H" $(cat "$T"/portC) $QPORT $WSPORT
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqC.out 2>&1) &
C_PID=$!; PIDS="$PIDS $C_PID"
sleep 25
if [ ! -s "$T"/reqC.jsonl ] && ! grep -q '"/v2/users/u1/messages"' "$T"/qqlogC.jsonl 2>/dev/null; then
  echo "✅ C1 暂停态：25s 内无模型调用、无推送"
else
  echo "❌ C1 暂停态仍触发（req/qqlog 有内容: $(tail -c 200 "$T"/reqC.jsonl) / $(tail -c 200 "$T"/qqlogC.jsonl)）"; FAIL=1
fi
(cd "$T" && HOME="$H" "$B" resume >/dev/null 2>&1)
C_OK=0
for i in $(seq 1 300); do grep -q '"content": "收到"' "$T"/qqlogC.jsonl 2>/dev/null && { C_OK=1; break; }; sleep 0.1; done
if [ $C_OK = 1 ] && grep -q '定时任务补跑' "$T"/reqC.jsonl; then
  echo "✅ C2 resume 后下一 tick 补跑一次并带补跑标记"
else
  echo "❌ C2 resume 后未补跑（qq log: $(tail -c 200 "$T"/qqlogC.jsonl)）"; FAIL=1
fi
kill $C_PID 2>/dev/null

if [ -z "$FAIL" ]; then echo "=== IM 行为 e2e 全部通过 ==="; else echo "=== IM 行为 e2e 有失败 ==="; exit 1; fi
