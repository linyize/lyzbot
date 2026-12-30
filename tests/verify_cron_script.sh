#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 cron script 字段：定时任务先跑 scripts/<name>，stdout 拼进 prompt；prompt 可省
set -u
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools "$T"/.lyzbot/scripts
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
cat > "$T"/.lyzbot/scripts/hello.py <<'EOF'
print("CRON_SCRIPT_OUT 每天数据：42 条")
EOF

printf '[{"text":"定时任务完成"}]\n' > "$T"/s.json
python3 "$MOCK" "$T"/s.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml

"$B" cron add "0 0 1 1 *" "" "qq:c2c:TESTUSER" --script hello.py >/dev/null 2>&1
"$B" cron list | grep -q "script=hello.py" && echo "✅ CLI cron add --script 入库并显示" || echo "❌ cron list 未显示 script: $("$B" cron list)"
ID=$("$B" cron list | grep '^\[' | head -1 | sed 's/^\[\([0-9]*\)\].*/\1/')
OUT=$("$B" cron run "$ID" 2>/dev/null)
kill $MPID; MPID=
echo "$OUT" | grep -q "定时任务完成" && echo "✅ cron run 执行并收到模型回复" || echo "❌ cron run 异常: $OUT"
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
u = json.dumps(recs[-1]["messages"], ensure_ascii=False)
ok = "CRON_SCRIPT_OUT 每天数据：42 条" in u and "[定时任务触发]" in u and "定时脚本的输出" in u
print(("✅ " if ok else "❌ ") + "脚本 stdout 已拼进 prompt（prompt 为空时自动整理输出）")
PY

# 2) prompt + script 同时给：prompt 在、脚本输出在
printf '[{"text":"完成2"}]\n' > "$T"/s2.json
python3 "$MOCK" "$T"/s2.json "$T"/req2.jsonl "$T"/port2 >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port2 ] && break; sleep 0.1; done
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port2)" > "$T"/.lyzbot/config.toml
"$B" cron add "0 0 1 1 *" "把脚本结果总结成一句话" "qq:c2c:TESTUSER" --script hello.py >/dev/null 2>&1
ID2=$("$B" cron list | grep '^\[' | tail -1 | sed 's/^\[\([0-9]*\)\].*/\1/')
"$B" cron run "$ID2" >/dev/null 2>&1
kill $MPID; MPID=
python3 - "$T/req2.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
u = json.dumps(recs[-1]["messages"], ensure_ascii=False)
ok = "把脚本结果总结成一句话" in u and "[脚本 hello.py 输出]" in u and "CRON_SCRIPT_OUT" in u
print(("✅ " if ok else "❌ ") + "prompt+script：两者都进 prompt")
PY
