#!/usr/bin/env bash
# 验证第 8 批（OpenClaw 2 项）：tool loop-detection 护栏（第3次提醒/第20次拦截） + QQ 入站去重/防抖
R="$(cd "$(dirname "$0")/.." && pwd)"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
QGMOCK="$R"/tests/mock_qq_gateway.py
# 改 HOME 之前先记下用户级 websockets 的 site-packages 和真实工具 JSON 目录
WSPATH=$(python3 -c "import websockets,os;print(os.path.dirname(os.path.dirname(websockets.__file__)))" 2>/dev/null)
REALHOME=$HOME
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE

PIDS=""
cleanup(){ for p in $PIDS; do kill $p 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT INT TERM
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$REALHOME"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
W="$T"/w; mkdir -p "$W"

run_chat() { # run_chat <scenario.json>
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  PIDS="$PIDS $MPID"
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  # max_steps 显式 40：本脚本测 RepeatGuard（第 20 次拦截），不依赖默认步数（本机端点自动 weak 档默认 16）
  printf 'max_steps = 40\n\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
  (cd "$W" && "$B" chat "hi" 2>/dev/null)
  kill $MPID 2>/dev/null; MPID=
}

# ---------- A: tool loop-detection ----------
# 20 次完全相同的 terminal 调用 → 第 3 次起每条请求里出现「换方法」提醒；第 20 次被拦截并结束本轮
python3 - "$T/s1.json" <<'PY'
import json, sys
item = {"tool": "terminal", "arguments": {"command": "echo ping"}, "id": "call_r"}
json.dump([item] * 20, open(sys.argv[1], "w"))
PY
OUT=$(run_chat "$T"/s1.json)
case "$OUT" in *tool_repeat_limit*) echo "✅ A1 连续 20 次相同调用被拦截（tool_repeat_limit 提示）";; *) echo "❌ A1 未拦截: $OUT"; FAIL=1;; esac
NUDGE=$(grep -c "你已连续 3 次用相同或几乎相同的参数调用" "$T"/req.jsonl || true)
if [ "$NUDGE" -ge 1 ]; then echo "✅ A2 第 3 次起给模型注入「换方法」提醒（命中 $NUDGE 条请求）"; else echo "❌ A2 未见 nudge 提醒"; FAIL=1; fi

# 换参数不受影响：同一命令重复 2 次 → 不提醒、正常答复
cat > "$T"/s2.json <<'EOF'
[
  {"tool":"terminal","arguments":{"command":"echo aaa"},"id":"c1"},
  {"tool":"terminal","arguments":{"command":"echo bbb"},"id":"c2"},
  {"tool":"terminal","arguments":{"command":"echo aaa"},"id":"c3"},
  {"text":"done"}
]
EOF
OUT=$(run_chat "$T"/s2.json)
case "$OUT" in *done*|*完成*) : ;; *tool_repeat_limit*) echo "❌ A3 交替调用被误拦"; FAIL=1;; esac
if grep -q "你已连续" "$T"/req.jsonl; then echo "❌ A3 交替调用被误提醒"; FAIL=1; else echo "✅ A3 交替/不同参数调用不触发护栏"; fi

# ---------- B: QQ 入站去重 + 防抖合并（mock 网关端到端）----------
T2="$T"/h2; mkdir -p "$T2"
export HOME="$T2"
"$B" init >/dev/null 2>&1
mkdir -p "$T2"/.lyzbot/tools
cp "$REALHOME"/.lyzbot/tools/*.json "$T2"/.lyzbot/tools/ 2>/dev/null
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
MPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/events.json <<'EOF'
[
  {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"第一条","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.3,"d":{"id":"m1","content":"第一条","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.25,"d":{"id":"m2","content":"第二条","author":{"user_openid":"u1"}}}
]
EOF
echo '[ {"text":"收到"} ]' > "$T"/qq_scenario.json
: > "$T"/qqlog.jsonl; : > "$T"/qqreq.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/events.json "$T"/qqlog.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/qq_scenario.json "$T"/qqreq.jsonl "$T"/port2 >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/port2; for i in $(seq 1 50); do [ -s "$T"/port2 ] && break; sleep 0.1; done
cat > "$T2"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$(cat "$T"/port2)/v1"
api_key = "x"
model = "mock"

[qq]
app_id = "1"
client_secret = "s"
api_base = "http://127.0.0.1:$QPORT"
token_url = "http://127.0.0.1:$QPORT/token"
gateway_url = "ws://127.0.0.1:$WSPORT/ws"
debounce_ms = 1200
EOF
(cd "$W" && exec "$B" qq >"$T2"/qq.out 2>&1) &
PIDS="$PIDS $!"
# 等模型请求出现，再等 lyzbot 把回复发到 mock HTTP
for i in $(seq 1 250); do [ -s "$T"/qqreq.jsonl ] && break; sleep 0.1; done
for i in $(seq 1 150); do grep -q '"/v2/users/u1/messages"' "$T"/qqlog.jsonl 2>/dev/null && break; sleep 0.1; done
sleep 0.5

NREQ=$(grep -c . "$T"/qqreq.jsonl || true)
if [ "$NREQ" = "1" ]; then echo "✅ B1 重推的同 msg_id 被去重 + 两条连发合并：3 条入站只触发 1 个模型回合"; else echo "❌ B1 模型请求数=${NREQ}（应为 1）"; FAIL=1; fi
python3 - "$T/qqreq.jsonl" "$T/qqlog.jsonl" <<'PY' || FAIL=1
import json, sys
reqs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = True
if reqs:
    u = (reqs[0].get("last_user") or [""])[0]
    if u == "第一条\n第二条":
        print("✅ B2 合并内容 =「第一条\\n第二条」（去重后仅一份，顺序正确）")
    else:
        print(f"❌ B2 合并内容不对: {u!r}"); ok = False
else:
    print("❌ B2 没有模型请求"); ok = False
sends = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
reply = [s for s in sends if s.get("http") == "POST" and "/v2/users/u1/messages" in s.get("path", "")
         and s.get("body", {}).get("msg_type") != 6]
rb = reply[0]["body"] if reply else {}
rc = rb.get("content", "") or (rb.get("markdown") or {}).get("content", "")
if reply and rb.get("msg_id") == "m2" and "收到" in rc:
    print("✅ B3 回复用最新 msg_id=m2 发出，内容含「收到」")
else:
    print(f"❌ B3 回复不对: {reply}"); ok = False
sys.exit(0 if ok else 1)
PY
if [ -n "${FAIL:-}" ]; then echo "--- qq.out (tail) ---"; tail -25 "$T2"/qq.out 2>/dev/null; echo "--- gw/qqlog ---"; tail -5 "$T"/qqlog.jsonl 2>/dev/null; fi
exit ${FAIL:-0}
