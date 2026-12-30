#!/usr/bin/env bash
# 验证三件套：execpolicy 规则（allow/forbidden/拼接不放行）、read-only 沙箱语义、AGENTS.md 层级注入
# 前置：临时 HOME 里放一个「terminal 永远 ask」的 hooks/approve 脚本，模拟真实 profile 的 smart approval
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools "$T"/.lyzbot/hooks/approve
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
[ -f "$RH"/.lyzbot/soul.md ] && cp "$RH"/.lyzbot/soul.md "$T"/.lyzbot/soul.md
cat > "$T"/.lyzbot/hooks/approve/ask_all.py <<'EOF'
#!/usr/bin/env python3
import sys, json
req = json.loads(sys.stdin.read() or "{}")
if req.get("tool") == "terminal":
    print(json.dumps({"decision": "ask", "reason": "模拟 smart approval 拦截"}))
EOF
chmod +x "$T"/.lyzbot/hooks/approve/ask_all.py

run_chat() { # run_chat <scenario.json> <workdir>
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  [ "${SANDBOX:-}" != "" ] && prepend_line "sandbox = \"$SANDBOX\"" "$T/.lyzbot/config.toml"
  : > "$T"/req.jsonl
  (cd "$2" && "$B" chat "hi" >/dev/null 2>&1)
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
W="$T"/w; mkdir -p "$W"

# ---------- A: execpolicy ----------
cat > "$T"/.lyzbot/execpolicy.rules <<'EOF'
allow echo
prompt mkfs
forbidden rm | 删除类命令禁止
EOF
# A1: allow → 策略放行优先于 ask 钩子
cat > "$T"/s1.json <<'EOF'
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"echo EP_ALLOW_OK"},"id":"c1"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s1.json "$W"
OUT=$(tool_result)
case "$OUT" in *EP_ALLOW_OK*) echo "✅ A1 execpolicy allow：命中 allow 优先于 ask 钩子，命令执行";; *) echo "❌ A1 allow 未生效: $OUT"; FAIL=1;; esac

# A2: forbidden → 直接拒（不问）
cat > "$T"/s2.json <<'EOF'
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"rm -rf /tmp/ep_forbid_nonexist"},"id":"c2"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s2.json "$W"
OUT=$(tool_result)
case "$OUT" in *"审批规则拒绝执行"*) echo "✅ A2 forbidden：命中规则直接拒（无需确认）";; *) echo "❌ A2 forbidden 未拦: $OUT"; FAIL=1;; esac

# A3: 拼接命令不放行（allow echo && 未覆盖的 rm → 落回 ask 钩子 → 无通道拒绝）
cat > "$T"/s3.json <<'EOF'
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"echo hi && rm -rf /tmp/ep_nonexist2"},"id":"c3"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s3.json "$W"
OUT=$(tool_result)
case "$OUT" in *ERROR*) echo "✅ A3 拼接命令：未因前半段白名单整条放行（落回审批→无通道拒绝）";; *) echo "❌ A3 拼接命令被放行了: $OUT"; FAIL=1;; esac

# ---------- B: read-only 沙箱 ----------
SANDBOX=read-only run_chat "$T"/s1.json "$W"
OUT=$(tool_result)
case "$OUT" in *EP_ALLOW_OK*) echo "✅ B1 read-only：execpolicy allow 的命令仍可跑";; *) echo "❌ B1 read-only 白名单命令被误拒: $OUT"; FAIL=1;; esac

cat > "$T"/s4.json <<'EOF'
[
  {"tool_calls":[{"tool":"write_text_file","arguments":{"path":"/tmp/ep_ro_should_not_exist.txt","content":"x"},"id":"c4"}]},
  {"text":"got it"}
]
EOF
SANDBOX=read-only run_chat "$T"/s4.json "$W"
OUT=$(tool_result)
rm -f /tmp/ep_ro_should_not_exist.txt
case "$OUT" in *"read-only 沙箱模式禁止写文件"*) echo "✅ B2 read-only：写文件工具被拒";; *) echo "❌ B2 read-only 未拒写文件: $OUT"; FAIL=1;; esac

cat > "$T"/s5.json <<'EOF'
[
  {"tool_calls":[{"tool":"terminal","arguments":{"command":"curl -s http://127.0.0.1:1"},"id":"c5"}]},
  {"text":"got it"}
]
EOF
SANDBOX=read-only run_chat "$T"/s5.json "$W"
OUT=$(tool_result)
case "$OUT" in *ERROR*) echo "✅ B3 read-only：未列入白名单的命令需确认（无通道→拒，且未执行）";; *) echo "❌ B3 read-only 未拦未覆盖命令: $OUT"; FAIL=1;; esac

# ---------- C: AGENTS.md 层级注入 ----------
echo "AGENTS_MD_MARK 本项目用 4 空格缩进" > "$W"/AGENTS.md
SANDBOX= run_chat "$T"/s1.json "$W"
python3 - "$T/req.jsonl" <<'PY'
import json, sys
s = json.loads(open(sys.argv[1]).readline())["messages"][0]["content"]
ok = "[项目指令 AGENTS.md]" in s and "AGENTS_MD_MARK" in s
print("✅ C AGENTS.md 自动注入" if ok else "❌ C 未注入 AGENTS.md")
raise SystemExit(0 if ok else 1)
PY
[ $? = 0 ] || FAIL=1

exit ${FAIL:-0}
