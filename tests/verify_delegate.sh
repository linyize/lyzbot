#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 子代理（delegate_task）：阻塞结果 / background+完成注入 / action=list|steer|stop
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
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
}
reset_scen() { kill $MPID 2>/dev/null; MPID=; : > "$T"/req.jsonl; rm -f "$T"/.lyzbot/lyzbot.db "$T"/.lyzbot/lyzbot.db-wal "$T"/.lyzbot/lyzbot.db-shm; }

# ---- 1) 阻塞模式：结果回填到父上下文
cat > "$T"/s1.json <<'EOF'
[
  {"tool_calls": [{"tool": "delegate_task", "arguments": {"tasks": [{"goal": "子任务甲"}]}, "id": "d1"}]},
  {"text": "子代理结果A"},
  {"text": "父回复完成"}
]
EOF
: > "$T"/req.jsonl
run_with "$T"/s1.json
OUT=$("$B" chat "派个子代理" 2>/dev/null)
kill $MPID; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
last = recs[-1]
txt = json.dumps(last["messages"], ensure_ascii=False)
ok = "子任务「子任务甲」结果" in txt and "子代理结果A" in txt
print("✅ 阻塞模式：子代理结果回填父上下文" if ok else f"❌ 阻塞模式异常: {txt[-500:]}")
print("请求数:", len(recs), "(应为3: 父→子→父)")
PY
echo "$OUT" | grep -q "父回复完成" && echo "✅ 父最终回复正常" || echo "❌ 父回复异常: $OUT"

# ---- 2) background + 完成后注入（父在 sleep 期间子代理完成，下一轮注入）
reset_scen
cat > "$T"/s2.json <<'EOF'
[
  {"tool_calls": [
    {"tool": "delegate_task", "arguments": {"tasks": [{"goal": "后台小任务"}], "background": true}, "id": "d1"},
    {"tool": "terminal", "arguments": {"command": "sleep 1; echo waited"}, "id": "t1"}
  ]},
  {"text": "后台子代理答复"},
  {"text": "整合完成\n<evidence>\n- 需求：整合后台子代理结果 | 证据：tool:terminal\n</evidence>"}
]
EOF
: > "$T"/req.jsonl
run_with "$T"/s2.json
OUT=$("$B" chat "后台跑个子代理" 2>/dev/null)
kill $MPID; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
last = recs[-1]
txt = json.dumps(last["messages"], ensure_ascii=False)
ok = "子代理 sub-" in txt and "后台子代理答复" in txt and "后台子代理的完成结果" in txt
print("✅ background：完成结果自动注入父上下文" if ok else f"❌ background 注入异常（请求数 {len(recs)}）: {txt[-600:]}")
m = [json.dumps(r, ensure_ascii=False) for r in recs]
print("✅ 父收到『已后台启动』回执" if any("已在后台启动" in x for x in m) else "❌ 缺少后台启动回执")
PY
echo "$OUT" | grep -q "整合完成" && echo "✅ 注入后父最终回复=整合结果" || echo "❌ 最终回复异常: $OUT"

# ---- 3) list / steer / stop 的错误与空态路径
reset_scen
cat > "$T"/s3.json <<'EOF'
[
  {"tool_calls": [
    {"tool": "delegate_task", "arguments": {"action": "list"}, "id": "l1"},
    {"tool": "delegate_task", "arguments": {"action": "steer", "id": "sub-999", "message": "换方向"}, "id": "s1"},
    {"tool": "delegate_task", "arguments": {"action": "stop"}, "id": "x1"}
  ]},
  {"text": "控制完"}
]
EOF
run_with "$T"/s3.json
"$B" chat "试控制" >/dev/null 2>&1
kill $MPID; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
txt = json.dumps(recs[-1]["messages"], ensure_ascii=False)
a = "本会话没有子代理记录" in txt
b = "不存在或不在运行中" in txt
c = "已停止 0 个子代理" in txt
print(("✅ " if a else "❌ ") + "action=list 空态")
print(("✅ " if b else "❌ ") + "action=steer 无效 id 报错")
print(("✅ " if c else "❌ ") + "action=stop 全停计数")
PY
