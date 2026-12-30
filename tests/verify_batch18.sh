#!/usr/bin/env bash
# 验证多供应商配置 + /model 热切换（外部 API / 本机模型服务皆可）：
#   /model 列出供应商 → /model mockb 整端点切换(model_override.json) → 后续对话走 mockb 的端点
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
mkdir -p "$T"/.lyzbot
HOME="$T" "$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/ev.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"/model","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.4,"d":{"id":"m2","content":"/model mockb","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.4,"d":{"id":"m3","content":"/model","author":{"user_openid":"u1"}}},
  {"t":"C2C_MESSAGE_CREATE","delay":0.4,"d":{"id":"m4","content":"你好","author":{"user_openid":"u1"}}} ]
EOF
# A（主 config 端点）不该被用到；B（供应商 mockb）应答"你好"
cat > "$T"/sa.json <<'EOF'
[ {"text":"不该出现A的回答"} ]
EOF
cat > "$T"/sb.json <<'EOF'
[ {"text":"B 的回答 OK"} ]
EOF
: > "$T"/qqlog.jsonl; : > "$T"/reqa.jsonl; : > "$T"/reqb.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/ev.json "$T"/qqlog.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sa.json "$T"/reqa.jsonl "$T"/porta >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sb.json "$T"/reqb.jsonl "$T"/portb >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/porta "$T"/portb; for i in $(seq 1 50); do [ -s "$T"/porta ] && [ -s "$T"/portb ] && break; sleep 0.1; done
PA=$(cat "$T"/porta); PB=$(cat "$T"/portb)
cat > "$T"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$PA/v1"
api_key = "sk-main"
model = "model-a"

[[model.providers]]
name = "mockb"
api_base = "http://127.0.0.1:$PB/v1"
api_key = ""
model = "model-b"

[qq]
app_id = "1"
client_secret = "s"
api_base = "http://127.0.0.1:$QPORT"
token_url = "http://127.0.0.1:$QPORT/token"
gateway_url = "ws://127.0.0.1:$WSPORT/ws"
debounce_ms = 100
EOF
(cd "$T" && HOME="$T" exec "$B" qq >"$T"/qq.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 400); do grep -q "B 的回答 OK" "$T"/qqlog.jsonl 2>/dev/null && break; sleep 0.1; done
sleep 1
FAIL=0
python3 - "$T/qqlog.jsonl" "$PB" <<'PY' && echo "✅ A1 /model 列表 → /model mockb 切换 ack → 列表显示已切 → 后续对话走 mockb 端点" || FAIL=1
import json,sys
def _txt(b):
    return b.get("content","") or (b.get("markdown") or {}).get("content","")
rows=[json.loads(l) for l in open(sys.argv[1]) if l.strip() and json.loads(l).get("http")=="POST"]
texts=[_txt(r.get("body",{})) for r in rows]
texts=[t for t in texts if t]
joined="\n".join(texts)
pb=sys.argv[2]
ok = ("- mockb：model-b @ http://127.0.0.1:%s/v1" % pb) in joined \
     and "已切换到供应商「mockb」" in joined \
     and "当前模型: model-b（供应商切换" in joined \
     and "B 的回答 OK" in joined \
     and "不该出现A的回答" not in joined
print("  texts:", [t[:30] for t in texts])
sys.exit(0 if ok else 1)
PY
python3 - "$T/.lyzbot/model_override.json" "$PB" <<'PY' && echo "✅ A2 model_override.json 落盘：api_base=供应商B / model=model-b / api_key 空串" || FAIL=1
import json,sys
o=json.load(open(sys.argv[1]))
ok = o["api_base"]=="http://127.0.0.1:%s/v1"%sys.argv[2] and o["model"]=="model-b" and o["api_key"]==""
sys.exit(0 if ok else 1)
PY
NA=$(wc -l < "$T"/reqa.jsonl | tr -d ' '); NB=$(wc -l < "$T"/reqb.jsonl | tr -d ' ')
if [ "$NB" = "1" ] && [ "$NA" = "0" ]; then echo "✅ A3 请求路由正确：mockb 收到 1 次、主端点 0 次"; else echo "❌ A3 路由不对 $NB/$NA"; FAIL=1; fi
exit $FAIL
