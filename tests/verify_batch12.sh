#!/usr/bin/env bash
# 验证防“会话卡住”四项：模糊重复护栏 / 单轮墙钟预算 / 静默进度看门狗 / (提示词纪律由单测+prompt 文本覆盖)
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
start_model() { # start_model <home> <scenario> [extra config lines]
  python3 "$MOCK" "$2" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MODEL_PID=$!; PIDS="$PIDS $MODEL_PID"
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  { printf '%s\n' "${3:-}"; printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)"; } > "$1"/.lyzbot/config.toml
  : > "$T"/req.jsonl
}
stop_model() { [ -n "$MODEL_PID" ] && kill $MODEL_PID 2>/dev/null; MODEL_PID=; }

FAIL=""

# ---------- A: 模糊重复护栏（同一实验只换数字参数 → 4 次提醒 / 10 次拦截）----------
H="$T"/ha; init_home "$H"
python3 - > "$T"/sA.json <<'PY'
import json
sc=[{"tool_calls":[{"tool":"terminal","arguments":{"command":f"echo {100+i}"},"id":f"c{i}"}]} for i in range(1,11)]
json.dump(sc, open('/dev/stdout','w'), ensure_ascii=False)
PY
start_model "$H" "$T"/sA.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "跑个会变参的实验" 2>/dev/null | grep -v "lyzbot::")
stop_model
if echo "$OUT" | grep -q "tool_repeat_limit" && echo "$OUT" | grep -q "几乎相同的参数调用 terminal"; then echo "✅ A1 变参重复（echo 100→109）第 10 次被拦截结束本轮"; else echo "❌ A1 未拦截: $OUT"; FAIL=1; fi
if grep -q "几乎相同的参数" "$T"/req.jsonl; then echo "✅ A2 第 4 次起注入「几乎相同参数」nudge（请求里可见）"; else echo "❌ A2 未见 nudge"; FAIL=1; fi
NA=$(grep -c . "$T"/req.jsonl || true)
if [ "$NA" = "10" ]; then echo "✅ A3 共 10 次模型请求即停（不跑满 40 步）"; else echo "❌ A3 请求数=$NA"; FAIL=1; fi

# ---------- B: 单轮墙钟预算 → 注入收尾提示、模型给结论 ----------
H="$T"/hb; init_home "$H"
cat > "$T"/sB.json <<'EOF'
[ {"tool_calls":[{"tool":"terminal","arguments":{"command":"true && sleep 2"},"id":"c1"}]},
  {"text":"结论：A 可行，B 待评估"} ]
EOF
start_model "$H" "$T"/sB.json "turn_max_seconds = 1"
OUT=$(cd "$T" && HOME="$H" "$B" chat "慢活" 2>/dev/null | grep -v "lyzbot::")
stop_model
if grep -q "时间预算上限" "$T"/req.jsonl; then echo "✅ B1 超时后注入「时间预算上限」收尾提示（第 2 个请求可见）"; else echo "❌ B1 未见预算提示"; FAIL=1; fi
case "$OUT" in *"结论：A 可行"*) echo "✅ B2 模型据此给出最终结论";; *) echo "❌ B2 输出异常: $OUT"; FAIL=1;; esac

# ---------- C: 预算已提示后模型仍要调工具 → 不执行，无工具总结收尾 ----------
H="$T"/hc; init_home "$H"
cat > "$T"/sC.json <<'EOF'
[ {"tool_calls":[{"tool":"terminal","arguments":{"command":"true && sleep 2"},"id":"c1"}]},
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"echo SHOULD_NOT_RUN_XYZ"},"id":"c2"}]},
  {"text":"总结：已做 X，未完成 Y"} ]
EOF
start_model "$H" "$T"/sC.json "turn_max_seconds = 1"
OUT=$(cd "$T" && HOME="$H" "$B" chat "慢活2" 2>/dev/null | grep -v "lyzbot::")
stop_model
nc=$(grep -c . "$T"/req.jsonl || true)
python3 - "$T/req.jsonl" <<'PY' && echo "✅ C1 预算后用过的请求 3 个，第 3 个是「无工具总结」且被拒执行的命令从未出现" || FAIL=1
import json,sys
recs=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = len(recs)==3 and recs[2].get("tools")==[] and all("SHOULD_NOT_RUN_XYZ" not in json.dumps(r["messages"],ensure_ascii=False) for r in recs)
sys.exit(0 if ok else 1)
PY
case "$OUT" in *"总结：已做 X"*) echo "✅ C2 输出为总结收尾文本";; *) echo "❌ C2 输出异常: $OUT (requests=$nc)"; FAIL=1;; esac

# ---------- D: 静默看门狗（QQ 通道，长工具执行中自动发进度）----------
H="$T"/hd; init_home "$H"
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/evD.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"跑个慢活","author":{"user_openid":"u1"}}} ]
EOF
cat > "$T"/sD.json <<'EOF'
[ {"tool_calls":[{"tool":"terminal","arguments":{"command":"true && sleep 12"},"id":"c1"}]},
  {"text":"好"} ]
EOF
: > "$T"/qqlogD.jsonl; : > "$T"/req.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evD.json "$T"/qqlogD.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sD.json "$T"/req.jsonl "$T"/portD >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portD; for i in $(seq 1 50); do [ -s "$T"/portD ] && break; sleep 0.1; done
cat > "$H"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$(cat "$T"/portD)/v1"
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
(cd "$T" && HOME="$H" LYZBOT_PROGRESS_QUIET_SECS=3 exec "$B" qq >"$T"/qqD.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 350); do grep -q '"content": "好"' "$T"/qqlogD.jsonl 2>/dev/null && break; sleep 0.1; done
python3 - "$T/qqlogD.jsonl" <<'PY' && echo "✅ D1 工具 sleep 12 期间看门狗先发了「仍在执行」进度，随后才发最终回复" || FAIL=1
import json,sys
def _txt(b):
    return b.get("content","") or (b.get("markdown") or {}).get("content","")
rows=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
posts=[r for r in rows if r.get("http")=="POST" and _txt(r.get("body",{}))]
texts=[_txt(p["body"]) for p in posts]
ip = next((i for i,t in enumerate(texts) if "仍在执行" in t), None)
ifin = next((i for i,t in enumerate(texts) if t.strip()=="好"), None)
print("  texts:", [t[:30] for t in texts])
sys.exit(0 if (ip is not None and ifin is not None and ip < ifin) else 1)
PY

exit ${FAIL:-0}
