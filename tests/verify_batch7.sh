#!/usr/bin/env bash
# 验证第 7 批（OpenClaw 5 项）：strictInlineEval / NO_REPLY / 压缩前 memory flush / 群聊记忆隔离(单测) / 二次校验
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
W="$T"/w; mkdir -p "$W"

run_chat() { # run_chat <scenario.json> [extra_config_lines]
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  { [ -n "${2:-}" ] && printf '%s\n' "$2"; printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)"; } > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
  (cd "$W" && "$B" chat "hi" 2>/dev/null)
  kill $MPID 2>/dev/null; MPID=
}
tool_result() { python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
for r in recs:
    for m in r.get("messages", []):
        if m.get("role") == "tool":
            print(m.get("content", "")[:300])
            raise SystemExit(0)
print("(no tool result)")
PY
}

# ---------- A: strictInlineEval ----------
cat > "$T"/s1.json <<'EOF'
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"python3 -c 'print(123)'"},"id":"c1"}]},
  {"text":"got it"}
]
EOF
run_chat "$T"/s1.json >/dev/null
OUT=$(tool_result)
case "$OUT" in *ERROR*) echo "✅ A1 python -c 被强制审批（无通道→拒）";; *) echo "❌ A1 python -c 未拦: $OUT"; FAIL=1;; esac

echo 'print(456)' > "$W"/ok.py
cat > "$T"/s2.json <<EOF
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"python3 \"$W/ok.py\""},"id":"c2"}]},
  {"text":"got it"}
]
EOF
run_chat "$T"/s2.json >/dev/null
OUT=$(tool_result)
case "$OUT" in *456*) echo "✅ A2 python3 脚本文件形式正常执行";; *) echo "❌ A2 脚本文件被误拦: $OUT"; FAIL=1;; esac

# execpolicy allow 也绕不过 strictInlineEval
printf 'allow python3\n' > "$T"/.lyzbot/execpolicy.rules
run_chat "$T"/s1.json >/dev/null
OUT=$(tool_result)
case "$OUT" in *ERROR*) echo "✅ A3 即使 execpolicy allow python3，python -c 仍需确认";; *) echo "❌ A3 allow 白名单绕过了内联检查: $OUT"; FAIL=1;; esac
rm -f "$T"/.lyzbot/execpolicy.rules

# ---------- B: NO_REPLY 静默 ----------
cat > "$T"/s3.json <<'EOF'
[ {"text":"NO_REPLY"} ]
EOF
OUT=$(run_chat "$T"/s3.json | grep -v "lyzbot::")
if [ -z "$(echo "$OUT" | tr -d '[:space:]')" ]; then echo "✅ B NO_REPLY：无输出（静默）"; else echo "❌ B NO_REPLY 仍输出了: $OUT"; FAIL=1; fi
# 历史里记了 NO_REPLY
MSG=$(python3 -c "
import sqlite3
c=sqlite3.connect('$T/.lyzbot/lyzbot.db')
print(c.execute(\"SELECT content FROM messages WHERE session='local' ORDER BY id DESC LIMIT 1\").fetchone()[0])")
[ "$MSG" = "NO_REPLY" ] && echo "✅ B2 历史记入 NO_REPLY" || { echo "❌ B2 历史记录异常: $MSG"; FAIL=1; }

# ---------- C: 压缩前 memory flush ----------
python3 - "$T/.lyzbot/lyzbot.db" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1])
now = int(time.time())
# 造 15 条旧消息（默认 keep_recent=12，压缩会切掉最早 3 条）
for i in range(15):
    c.execute("INSERT INTO messages(session, role, content, ts) VALUES ('local', ?, ?, ?)",
              ("user" if i % 2 == 0 else "assistant", f"旧消息内容第{i}条 " + "填充" * 40, now - 1000 + i))
c.commit()
PY
cat > "$T"/s4.json <<'EOF'
[
  {"text":"这是摘要正文。\n\nMEMORY:\n- 项目代号蓝鲸二期 | 客户要求月底交付\n- 事实B"},
  {"text":"ok"}
]
EOF
run_chat "$T"/s4.json "context_budget = 200" >/dev/null
MEM=$("$B" memory 2>&1)
case "$MEM" in *"蓝鲸二期"*) echo "✅ C1 压缩前 memory flush：MEMORY 段写入记忆库";; *) echo "❌ C1 未写入记忆: $MEM"; FAIL=1;; esac
# 摘要正文不含 MEMORY 段
SUM=$(python3 -c "
import sqlite3
c=sqlite3.connect('$T/.lyzbot/lyzbot.db')
r=c.execute(\"SELECT text FROM summaries WHERE session='local'\").fetchone()
print(r[0] if r else '')")
case "$SUM" in *"这是摘要正文"*) ;; *) echo "❌ C2 摘要未生成: $SUM"; FAIL=1;; esac
case "$SUM" in *"MEMORY"*) echo "❌ C3 摘要把 MEMORY 段留下了"; FAIL=1;; *) echo "✅ C2 摘要正文已剥离 MEMORY 段";; esac

exit ${FAIL:-0}
