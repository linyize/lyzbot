#!/usr/bin/env bash
# lyzbot 端到端自动化测试：mock OpenAI 服务 + 隔离 HOME，不碰真实配置/通道
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/lyzbot"
[ -x "$BIN" ] || { echo "先 cargo build --release"; exit 1; }

RH="$HOME"   # 真实 HOME（下面会 export HOME=$TMP 隔离）
TMP="$(mktemp -d /tmp/lyzbot-e2e.XXXXXX)"
trap 'kill "$MOCK_PID" 2>/dev/null; rm -rf "$TMP"' EXIT
export HOME="$TMP"
mkdir -p "$TMP/.lyzbot/tools"
cp "$ROOT"/../../.lyzbot/tools/*.json "$TMP/.lyzbot/tools/" 2>/dev/null || \
  cp "$RH"/.lyzbot/tools/*.json "$TMP/.lyzbot/tools/"
printf 'sentinel\n' > "$TMP/sentinel.txt"

cat > "$TMP/scenario.json" <<EOF
[
  {"text": "pong"},
  {"tool": "find_files", "arguments": {"ext": "txt", "dirs": ["$TMP"], "max": 3}, "id": "c1"},
  {"tool": "send_media", "arguments": {"path": "$TMP/sentinel.txt"}, "id": "c2"},
  {"text": "已发送\n<evidence>\n- 需求：发送 sentinel.txt | 证据：tool:find_files\n</evidence>"},
  {"tool": "write_text_file", "arguments": {"path": "$TMP/gen.md", "content": "# hello lyzbot"}, "id": "c3"},
  {"tool": "send_media", "arguments": {"path": "$TMP/gen.md"}, "id": "c4"},
  {"text": "生成并发送完毕"},
  {"tool": "send_media", "arguments": {"path": "$TMP/nope.txt"}, "id": "c5"},
  {"text": "文件不存在"},
  {"tool": "send_media", "arguments": {"path": "$TMP/voice.silk"}, "id": "c6"},
  {"text": "语音已发"},
  {"text": "摘要：之前对话涉及 ping、找文件、写 md、发语音。"},
  {"text": "已压缩"}
]
EOF
printf 'silk-data-fake\n' > "$TMP/voice.silk"

python3 "$ROOT/tests/mock_openai.py" "$TMP/scenario.json" "$TMP/req.jsonl" "$TMP/port" &
MOCK_PID=$!
for _ in $(seq 1 50); do [ -s "$TMP/port" ] && break; sleep 0.1; done
PORT="$(cat "$TMP/port")"

cat > "$TMP/.lyzbot/config.toml" <<EOF
[model]
api_base = "http://127.0.0.1:$PORT/v1"
api_key = "test-key"
model = "mock"
EOF

fail=0
check() { # check <名称> <条件表达式结果0/1>
  if [ "$2" = 0 ]; then echo "✅ $1"; else echo "❌ $1"; fail=1; fi
}

# A: 纯文本回复
out="$("$BIN" chat "ping" 2>/dev/null)"
echo "$out" | grep -q "^pong$"; check "A 纯文本回复" $?

# B: find_files → send_media → MEDIA 行
out="$("$BIN" chat "找一个txt文件发给我" 2>/dev/null)"
echo "$out" | grep -q "MEDIA:$TMP/sentinel.txt"; check "B find_files+send_media 出 MEDIA 行" $?

# C: write_text_file → send_media
out="$("$BIN" chat "写个md发给我" 2>/dev/null)"
echo "$out" | grep -q "MEDIA:$TMP/gen.md"; r1=$?
[ "$(cat "$TMP/gen.md" 2>/dev/null)" = "# hello lyzbot" ]; r2=$?
check "C write_text_file+send_media" $((r1 | r2))

# D: 不存在的文件不应产生 MEDIA 行
out="$("$BIN" chat "把 nope.txt 发给我" 2>/dev/null)"
echo "$out" | grep -q "MEDIA:"; check "D 不存在的文件不产生 MEDIA（grep 应失败）" $((1 - $?))

# E: 请求里下发了三个工具 schema
python3 - "$TMP/req.jsonl" <<'PY'; check "E 工具 schema 下发(含 send_media/find_files/write_text_file)" $?
import json, sys
tools = set()
for line in open(sys.argv[1]):
    tools.update(json.loads(line).get("tools", []))
need = {"send_media", "find_files", "write_text_file"}
sys.exit(0 if need <= tools else 1)
PY

# F: 脚本恰好用完（无 scenario exhausted 500）
python3 - "$TMP" <<'PY'; check "F mock 请求数 = 9（无多余模型调用）" $?
import sys, glob, os
# 9 条脚本 = 9 次模型请求
n = sum(1 for _ in open(os.path.join(sys.argv[1], "req.jsonl")))
sys.exit(0 if n == 9 else 1)
PY

# G: 语音(.silk)文件也能通过 send_media 排队
out="$("$BIN" chat "把语音发给我" 2>/dev/null)"
echo "$out" | grep -q "MEDIA:$TMP/voice.silk"; check "G .silk 语音文件出 MEDIA 行" $?

# H: 历史压缩（context_budget 很小 → 触发摘要压缩，非流式摘要请求 + 流式回复）
cat > "$TMP/.lyzbot/config.toml" <<EOF
context_budget = 50
keep_recent = 2

[model]
api_base = "http://127.0.0.1:$PORT/v1"
api_key = "test-key"
model = "mock"
EOF
out="$("$BIN" chat "继续" 2>&1)"
echo "$out" | grep -q "已压缩"; r1=$?
echo "$out" | grep -q "压缩了"; r2=$?
[ $((r1 | r2)) != 0 ] && echo "---H debug out---"$'\n'"$out"
check "H 历史压缩(摘要+回复)" $((r1 | r2))

[ "$fail" = 0 ] && echo "=== E2E 全部通过 ===" || echo "=== E2E 有失败 ==="
exit "$fail"