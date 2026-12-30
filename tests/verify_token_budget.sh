#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 token 口径的压缩预算：context_tokens 触发压缩 / 优先级高于 context_budget / context_window 推导（窗口/2，hard=85%）
set -u
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null

run_with() {
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '%s\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$2" "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
}
summ() { python3 -c "import sqlite3; r=sqlite3.connect('$T/.lyzbot/lyzbot.db').execute('select text from summaries').fetchall(); print(r[0][0] if r else '')"; }
msg() { python3 -c "print('长消息' * ${1:-12})"; }

# 1) context_tokens=25 keep_recent=1：长消息超过 token 预算 → 压缩
printf '[{"text":"回复一"},{"text":"摘要：token口径触发"},{"text":"回复二"}]' > "$T"/s.json
run_with "$T"/s.json "context_tokens = 25
keep_recent = 1"
"$B" chat "$(msg 10)" >/dev/null 2>&1
"$B" chat "$(msg 10)" >/dev/null 2>&1
kill $MPID; MPID=
S=$(summ)
echo "$S" | grep -q "摘要：token口径触发" && echo "✅ context_tokens 触发压缩: $S" || echo "❌ token 口径未触发: [$S]"

# 2) 优先级：context_budget 很小（5 字符）但 context_tokens 很大 → 不压缩
rm -f "$T"/.lyzbot/lyzbot.db "$T"/.lyzbot/lyzbot.db-wal "$T"/.lyzbot/lyzbot.db-shm
printf '[{"text":"回复一"},{"text":"回复二"}]' > "$T"/s2.json
run_with "$T"/s2.json "context_budget = 5
context_tokens = 100000
keep_recent = 1"
"$B" chat "$(msg 10)" >/dev/null 2>&1
"$B" chat "$(msg 10)" >/dev/null 2>&1
kill $MPID; MPID=
S=$(summ)
[ -z "$S" ] && echo "✅ context_tokens 优先于 context_budget（未触发压缩）" || echo "❌ 优先级错误: [$S]"

# 3) context_window=25 → 预算=12 token，hard 水位=10：长消息触发压缩
rm -f "$T"/.lyzbot/lyzbot.db "$T"/.lyzbot/lyzbot.db-wal "$T"/.lyzbot/lyzbot.db-shm
printf '[{"text":"回复一"},{"text":"摘要：窗口口径触发"},{"text":"回复二"}]' > "$T"/s3.json
run_with "$T"/s3.json "context_window = 25
keep_recent = 1"
"$B" chat "$(msg 10)" >/dev/null 2>&1
"$B" chat "$(msg 10)" >/dev/null 2>&1
kill $MPID; MPID=
S=$(summ)
echo "$S" | grep -q "摘要：窗口口径触发" && echo "✅ context_window 推导预算触发压缩" || echo "❌ 窗口口径未触发: [$S]"
