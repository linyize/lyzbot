#!/usr/bin/env bash
# 验证：技能后台复盘（background review · 重放快照）+ curator 内容锁（lock/unlock）端到端
# A: QQ 通道回合结束 → 按工具迭代节流 fork 技能复盘 → 模型调 skill_manage create → 技能真被创建
# B: curator lock 后 → 模型调 skill_manage update 被拒（工具结果含「已锁定」）→ 技能文件未被改；unlock 后恢复
R="$(cd "$(dirname "$0")/.." && pwd)"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
QGMOCK="$R"/tests/mock_qq_gateway.py
WSPATH=$(python3 -c "import websockets,os;print(os.path.dirname(os.path.dirname(websockets.__file__)))" 2>/dev/null)
REALHOME=$HOME
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
export LYZBOT_NOTICE_TICK_SECS=1   # 复盘提醒轮询间隔（默认 5s），e2e 提速
PIDS=""
FAIL=0
cleanup(){ for p in $PIDS; do kill $p 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT INT TERM
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$REALHOME"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
W="$T"/w; mkdir -p "$W"
freeport(){ python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()"; }

phase_start() { # $1 events.json $2 scenario.json $3 tag
  QPORT=$(freeport); WSPORT=$(freeport)
  : > "$T"/qqlog_$3.jsonl; : > "$T"/req_$3.jsonl
  PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$1" "$T"/qqlog_$3.jsonl >/dev/null 2>&1 & PIDS="$PIDS $!"
  python3 "$MOCK" "$2" "$T"/req_$3.jsonl "$T"/port_$3 >/dev/null 2>&1 & PIDS="$PIDS $!"
  rm -f "$T"/port_$3; for i in $(seq 1 50); do [ -s "$T"/port_$3 ] && break; sleep 0.1; done
  cat > "$T"/.lyzbot/config.toml <<EOF
skill_review_iters = 1
review_defer = "never"
extract_memories = false
auto_dream = false

[model]
api_base = "http://127.0.0.1:$(cat "$T"/port_$3)/v1"
api_key = "x"
model = "mock"

[qq]
app_id = "1"
client_secret = "s"
api_base = "http://127.0.0.1:$QPORT"
token_url = "http://127.0.0.1:$QPORT/token"
gateway_url = "ws://127.0.0.1:$WSPORT/ws"
debounce_ms = 0
EOF
  (cd "$W" && exec "$B" qq >"$T"/qq_$3.out 2>&1) & PIDS="$PIDS $!"
}
phase_stop(){ for p in $PIDS; do kill $p 2>/dev/null; done; PIDS=""; sleep 0.4; }

# ---------- A: 技能后台复盘（create） ----------
cat > "$T"/ev1.json <<'EOF'
[{"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"干点活","author":{"user_openid":"u1"}}}]
EOF
cat > "$T"/sc1.json <<'EOF'
[
 {"tool":"terminal","arguments":{"command":"echo hello"},"id":"c1"},
 {"text":"干完了\n<evidence>\n- 需求：干点活 | 证据：tool:terminal\n</evidence>"},
 {"tool":"skill_manage","arguments":{"op":"create","name":"rev-demo","content":"---\nname: rev-demo\ndescription: 复盘测试\n---\n正文 v1\n"},"id":"r1"},
 {"text":"NONE"}
]
EOF
phase_start "$T"/ev1.json "$T"/sc1.json 1
SK="$T"/.lyzbot/skills/rev-demo.md
for i in $(seq 1 100); do [ -s "$SK" ] && break; sleep 0.1; done
if [ -s "$SK" ] && grep -q "正文 v1" "$SK"; then echo "✅ A1 复盘 fork 调 skill_manage create → skills/rev-demo.md 已创建（正文 v1）"; else echo "❌ A1 技能文件未创建: $SK"; FAIL=1; fi
# A5: 复盘真改了技能 → 通道收到「技能复盘」短提醒（review::take_notices → client.send）
for i in $(seq 1 100); do grep -q "技能复盘" "$T"/qqlog_1.jsonl 2>/dev/null && break; sleep 0.1; done
if grep "技能复盘" "$T"/qqlog_1.jsonl 2>/dev/null | grep -q "新建 rev-demo"; then
  echo "✅ A5 复盘改了技能 → QQ 通道收到提醒「🔧 后台技能复盘：新建 rev-demo」"
else
  echo "❌ A5 未见复盘提醒（qqlog 出站 $(wc -l < "$T"/qqlog_1.jsonl) 条）"; FAIL=1
fi
python3 - "$T/req_1.jsonl" <<'PY' || FAIL=1
import json, sys
reqs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = True
if len(reqs) < 4:
    print(f"❌ A2 模型请求数={len(reqs)}（应 ≥4：回合2 + 复盘2）"); ok = False
else:
    r = reqs[2]
    lu = (r.get("last_user") or [""])[0] if r.get("last_user") else ""
    if "对话快照" in lu and "干点活" in json.dumps(r.get("messages", []), ensure_ascii=False):
        print("✅ A2 复盘请求带「重放快照」（含用户原话）")
    else:
        print(f"❌ A2 复盘请求快照不对: {str(lu)[:80]!r}"); ok = False
    if r.get("tools") == ["skill_manage"]:
        print("✅ A3 复盘请求只开放 skill_manage 工具")
    else:
        print(f"❌ A3 复盘请求工具集不对: {r.get('tools')}"); ok = False
    r3 = reqs[3]
    if "已创建技能 rev-demo" in json.dumps(r3.get("messages", []), ensure_ascii=False):
        print("✅ A4 第二次复盘请求带回工具执行结果「已创建技能 rev-demo」")
    else:
        print("❌ A4 复盘缺工具结果回灌"); ok = False
sys.exit(0 if ok else 1)
PY
phase_stop

# ---------- B: curator lock → agent 改不动 ----------
OUT=$("$B" curator lock rev-demo 2>&1)
if echo "$OUT" | grep -q "已锁定"; then echo "✅ B1 curator lock rev-demo 已锁定"; else echo "❌ B1 lock 失败: $OUT"; FAIL=1; fi
if "$B" curator status 2>&1 | grep -q "🔒"; then echo "✅ B2 curator status 显示 🔒"; else echo "❌ B2 status 无 🔒"; FAIL=1; fi
cat > "$T"/ev2.json <<'EOF'
[{"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m2","content":"把 rev-demo 改成 v2","author":{"user_openid":"u1"}}}]
EOF
cat > "$T"/sc2.json <<'EOF'
[
 {"tool":"skill_manage","arguments":{"op":"update","name":"rev-demo","old_string":"正文 v1","new_string":"正文 v2"},"id":"u1"},
 {"text":"没改成，技能被锁了。"},
 {"text":"NONE"}
]
EOF
phase_start "$T"/ev2.json "$T"/sc2.json 2
for i in $(seq 1 100); do [ "$(wc -l < "$T"/req_2.jsonl 2>/dev/null || echo 0)" -ge 2 ] && break; sleep 0.1; done
sleep 0.5
python3 - "$T/req_2.jsonl" "$SK" <<'PY' || FAIL=1
import json, sys
reqs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = True
if len(reqs) >= 2 and "已锁定" in json.dumps(reqs[1].get("messages", []), ensure_ascii=False):
    print("✅ B3 锁定技能的 skill_manage update 被拒（工具结果含「已锁定」回到模型）")
else:
    print(f"❌ B3 未见锁定拒绝: {len(reqs)} 条请求"); ok = False
body = open(sys.argv[2]).read()
if "正文 v1" in body and "正文 v2" not in body:
    print("✅ B4 技能文件未被改动（仍是正文 v1）")
else:
    print("❌ B4 技能文件被改了"); ok = False
sys.exit(0 if ok else 1)
PY
phase_stop
OUT=$("$B" curator unlock rev-demo 2>&1)
if echo "$OUT" | grep -q "已解锁" && ! "$B" curator status 2>&1 | grep -q "🔒"; then echo "✅ B5 unlock 后 🔒 消失"; else echo "❌ B5 unlock 失败: $OUT"; FAIL=1; fi

if [ -n "${FAIL:-}" ] && [ "$FAIL" != "0" ]; then echo "--- qq_1.out (tail) ---"; tail -20 "$T"/qq_1.out 2>/dev/null; echo "--- qq_2.out (tail) ---"; tail -20 "$T"/qq_2.out 2>/dev/null; fi
exit ${FAIL:-0}
