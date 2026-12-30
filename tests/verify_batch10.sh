#!/usr/bin/env bash
# 验证 Claude Code 借鉴 5 项：时间驱动旧工具结果清理 / 回归小结 / 回合结束抽记忆 / autoDream / 规划模式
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

init_home() { # init_home <home>
  local h=$1; mkdir -p "$h"
  HOME="$h" "$B" init >/dev/null 2>&1
  mkdir -p "$h"/.lyzbot/tools
  cp "$RH"/.lyzbot/tools/*.json "$h"/.lyzbot/tools/ 2>/dev/null
  # 先开一次库（建表），后面 seed 直插才有表可插
  HOME="$h" "$B" memory >/dev/null 2>&1
}

MODEL_PID=""
start_model() { # start_model <home> <scenario>
  python3 "$MOCK" "$2" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MODEL_PID=$!; PIDS="$PIDS $MODEL_PID"
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$1"/.lyzbot/config.toml
  : > "$T"/req.jsonl
}
stop_model() { [ -n "$MODEL_PID" ] && kill $MODEL_PID 2>/dev/null; MODEL_PID=; }

# 往 HOME 的 db 里直接塞消息/记忆/flag（e2e 用）
seed() { # seed <home> <python 代码（可访问 c 连接）>
  python3 - "$1/.lyzbot/lyzbot.db" <<PY
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1])
now = int(time.time())
$2
c.commit()
PY
}

FAIL=""

# ---------- A: 时间驱动旧工具结果清理 ----------
H="$T"/ha; init_home "$H"
seed "$H" "
c.execute(\"INSERT INTO messages(session,role,content,ts) VALUES ('local','user','开始',?)\", (now-7200,))
for i in range(7):
    c.execute(\"INSERT INTO messages(session,role,content,ts) VALUES ('local','tool',?,?)\", (f'巨大的旧工具输出 BIGTOOLOUT {i}', now-7200))
c.execute(\"INSERT INTO messages(session,role,content,ts) VALUES ('local','assistant','好的',?)\", (now-7100,))
"
echo '[ {"text":"ok"} ]' > "$T"/sA.json
start_model "$H" "$T"/sA.json
(cd "$T" && HOME="$H" "$B" chat "hi" >/dev/null 2>&1)
stop_model
if grep -q "旧的工具结果已清理" "$T"/req.jsonl; then echo "✅ A1 空闲>60min 后，旧 tool 结果在下一轮被清成占位符（请求里可见）"; else echo "❌ A1 未见占位符"; FAIL=1; fi
A_DB=$(python3 - "$H/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys
c=sqlite3.connect(sys.argv[1])
r=c.execute("SELECT content FROM messages WHERE role='tool' ORDER BY id LIMIT 1").fetchone()
print(r[0] if r else '')
PY
)
case "$A_DB" in "[旧的工具结果已清理"*) echo "✅ A2 清理已落库（持久生效）";; *) echo "❌ A2 库中未清: $A_DB"; FAIL=1;; esac

# ---------- B: 回归小结 awaySummary ----------
H="$T"/hb; init_home "$H"
seed "$H" "
c.execute(\"INSERT INTO messages(session,role,content,ts) VALUES ('local','user','帮我统计文件数',?)\", (now-40000,))
c.execute(\"INSERT INTO messages(session,role,content,ts) VALUES ('local','assistant','已完成 A/B 统计，待确认 C',?)\", (now-39990,))
"
cat > "$T"/sB.json <<'EOF'
[ {"text":"上次在统计文件，已做完 A/B，待确认 C"},
  {"text":"好的，继续做 C"} ]
EOF
start_model "$H" "$T"/sB.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "hi" 2>/dev/null)
stop_model
N=$(grep -c . "$T"/req.jsonl || true)
if [ "$N" = "2" ] && python3 - "$T/req.jsonl" <<'PY'
import json,sys
recs=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
blob=json.dumps(recs[-1]["messages"], ensure_ascii=False)
ok = "上次对话小结" in blob and "上次在统计文件" in blob
sys.exit(0 if ok else 1)
PY
then echo "✅ B1 间隔≥8h 回来：自动生成小结并注入上下文（2 个请求：小结+主轮）"; else echo "❌ B1 回归小结异常 (requests=$N)"; FAIL=1; fi
case "$OUT" in *"好的，继续做 C"*) echo "✅ B2 主轮正常回复";; *) echo "❌ B2 输出异常: $OUT"; FAIL=1;; esac

# ---------- C: 回合结束抽记忆 extractMemories（QQ 通道端到端）----------
H="$T"/hc; init_home "$H"
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/evC.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"跑一下命令","author":{"user_openid":"u1"}}} ]
EOF
cat > "$T"/sC.json <<'EOF'
[ {"tool_calls":[{"tool":"terminal","arguments":{"command":"echo hi"},"id":"c1"}]},
  {"text":"好"},
  {"text":"- 事实C：QQ通道端到端抽记忆有效"} ]
EOF
: > "$T"/qqlogC.jsonl; : > "$T"/req.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evC.json "$T"/qqlogC.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sC.json "$T"/req.jsonl "$T"/portC >/dev/null 2>&1 &
PIDS="$PIDS $!"
rm -f "$T"/portC; for i in $(seq 1 50); do [ -s "$T"/portC ] && break; sleep 0.1; done
cat > "$H"/.lyzbot/config.toml <<EOF
[model]
api_base = "http://127.0.0.1:$(cat "$T"/portC)/v1"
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
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqC.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 250); do grep -q '"/v2/users/u1/messages"' "$T"/qqlogC.jsonl 2>/dev/null && break; sleep 0.1; done
for i in $(seq 1 100); do
  HOME="$H" "$B" memory 2>/dev/null | grep -q "事实C" && break; sleep 0.1
done
if HOME="$H" "$B" memory 2>/dev/null | grep -q "事实C：QQ通道端到端抽记忆有效"; then echo "✅ C1 有工具调用的通道回合结束后，后台抽记忆写入 memory 库"; else echo "❌ C1 未抽到记忆"; FAIL=1; fi
NC=$(grep -c . "$T"/req.jsonl || true)
if [ "$NC" = "3" ] && grep -q "记忆抽取器" "$T"/req.jsonl; then echo "✅ C2 抽取调用确实走了独立模型请求（第 3 个，含「记忆抽取器」系统提示）"; else echo "❌ C2 抽取请求异常 (requests=$NC)"; FAIL=1; fi

# ---------- D: autoDream 记忆整理（QQ 通道，≥6 条 + 时间门控 + 备份）----------
H="$T"/hd; init_home "$H"
seed "$H" "
for i in range(6):
    c.execute(\"INSERT INTO memories(store, content, ts) VALUES ('memory', ?, ?)\", (f'旧记忆条目 {i}', now-90000))
"
QPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
WSPORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
cat > "$T"/evD.json <<'EOF'
[ {"t":"C2C_MESSAGE_CREATE","delay":0.2,"d":{"id":"m1","content":"在吗","author":{"user_openid":"u1"}}} ]
EOF
cat > "$T"/sD.json <<'EOF'
[ {"text":"在的"},
  {"text":"- 合并后的记忆A\n- 合并后的记忆B"} ]
EOF
: > "$T"/qqlogD.jsonl; : > "$T"/reqD.jsonl
PYTHONPATH="$WSPATH" python3 "$QGMOCK" $QPORT $WSPORT "$T"/evD.json "$T"/qqlogD.jsonl >/dev/null 2>&1 &
PIDS="$PIDS $!"
python3 "$MOCK" "$T"/sD.json "$T"/reqD.jsonl "$T"/portD >/dev/null 2>&1 &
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
(cd "$T" && HOME="$H" exec "$B" qq >"$T"/qqD.out 2>&1) &
PIDS="$PIDS $!"
for i in $(seq 1 250); do [ -f "$H"/.lyzbot/auto_dream.json ] && break; sleep 0.1; done
sleep 0.3
DM=$(python3 - "$H/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys
c=sqlite3.connect(sys.argv[1])
rows=[r[0] for r in c.execute("SELECT content FROM memories WHERE store='memory' ORDER BY id")]
print("|".join(rows))
PY
)
if [ "$DM" = "合并后的记忆A|合并后的记忆B" ]; then echo "✅ D1 autoDream：6 条旧记忆被合并整理为 2 条"; else echo "❌ D1 记忆未整理: $DM"; FAIL=1; fi
if ls "$H"/.lyzbot/memory_backups/memory-*.txt >/dev/null 2>&1; then echo "✅ D2 整理前旧清单已备份（memory_backups/）"; else echo "❌ D2 未见备份"; FAIL=1; fi
if [ -f "$H"/.lyzbot/auto_dream.json ]; then echo "✅ D3 整理时间已记录（auto_dream.json，下一次受时间门控）"; else echo "❌ D3 无状态文件"; FAIL=1; fi

# ---------- E: 规划模式 /plan ----------
H="$T"/he; init_home "$H"
seed "$H" "
c.execute(\"INSERT INTO session_flags(session, flag, ts) VALUES ('local','plan_mode',?)\", (now,))
"
cat > "$T"/sE.json <<'EOF'
[ {"tool_calls":[{"tool":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: /tmp/lyzbot_plan_should_not_exist.txt\n+hi\n*** End Patch"},"id":"p1"}]},
  {"text":"计划：1. 做这个 2. 做那个"} ]
EOF
start_model "$H" "$T"/sE.json
OUT=$(cd "$T" && HOME="$H" "$B" chat "帮我建个文件" 2>/dev/null)
stop_model
python3 - "$T/req.jsonl" <<'PY' || FAIL=1
import json,sys
recs=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
b0=json.dumps(recs[0]["messages"], ensure_ascii=False)
b1=json.dumps(recs[-1]["messages"], ensure_ascii=False)
ok=True
if "当前是[规划模式]" in b0:
    print("✅ E1 规划模式：系统上下文注入只读/给计划指令")
else:
    print("❌ E1 未见规划模式提示"); ok=False
if "规划模式禁止写文件" in b1:
    print("✅ E2 规划模式下 apply_patch 被拦截（写操作不会发生）")
else:
    print("❌ E2 写操作未被拦截"); ok=False
sys.exit(0 if ok else 1)
PY
if [ -f /tmp/lyzbot_plan_should_not_exist.txt ]; then echo "❌ E3 文件居然被写了"; rm -f /tmp/lyzbot_plan_should_not_exist.txt; FAIL=1; else echo "✅ E3 目标文件确实未创建"; fi
case "$OUT" in *"计划：1."*) echo "✅ E4 规划模式下正常输出执行计划";; *) echo "❌ E4 输出异常: $OUT"; FAIL=1;; esac

exit ${FAIL:-0}
