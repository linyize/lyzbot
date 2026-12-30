#!/usr/bin/env bash
# 验证子代理两项补齐：① 子代理内多个工具调用并行执行 ② 子代理步数上限跟 cfg.max_steps（不再硬编码 6）
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
MOCK="$R"/tests/mock_openai_full.py
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT INT TERM
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
W="$T"/w; mkdir -p "$W"

cat > "$T"/dusleep.py <<'PY'
import json, sys, time
args = json.loads(sys.stdin.readline())["args"]
time.sleep(float(args.get("secs", 1.2)))
print(json.dumps({"type": "result", "ok": True, "text": "slept " + str(args.get("tag", ""))}))
PY
cat > "$T"/.lyzbot/tools/dusleep.json <<EOF
{"name": "dusleep", "description": "睡 secs 秒后返回（测试并行用）",
 "input_schema": {"type": "object", "properties": {"secs": {"type": "number"}, "tag": {"type": "string"}}, "required": []},
 "command": ["python3", "$T/dusleep.py"]}
EOF

run_with() {
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
}
reset_scen() { kill $MPID 2>/dev/null; MPID=; rm -f "$T"/.lyzbot/lyzbot.db "$T"/.lyzbot/lyzbot.db-wal "$T"/.lyzbot/lyzbot.db-shm; }

# ---- A) 子代理内并行工具：同回复两个 1.2s 工具 → 总耗时应 ~1.2s 而非 ~2.4s
cat > "$T"/sa.json <<'EOF'
[
  {"tool_calls": [{"tool": "delegate_task", "arguments": {"tasks": [{"goal": "并行跑两个 dusleep"}]}, "id": "d1"}]},
  {"tool_calls": [
    {"tool": "dusleep", "arguments": {"secs": 1.2, "tag": "A"}, "id": "s1"},
    {"tool": "dusleep", "arguments": {"secs": 1.2, "tag": "B"}, "id": "s2"}
  ]},
  {"text": "子代理搞定"},
  {"text": "汇总：子代理搞定"}
]
EOF
run_with "$T"/sa.json
T0=$(date +%s%N)
OUT=$(cd "$W" && timeout 40 "$B" chat "派个子代理" 2>&1)
T1=$(date +%s%N)
MS=$(( (T1 - T0) / 1000000 ))
kill $MPID; MPID=
FAIL=0
if [ "$MS" -lt 2200 ] && [ "$MS" -ge 1000 ]; then
  echo "✅ A1 两个 1.2s 工具在子代理内并行：总耗时 ${MS}ms（串行需 ~2400ms+）"
else
  echo "❌ A1 耗时 ${MS}ms 不像并行（预期 1000–2200ms）"; FAIL=1
fi
echo "$OUT" | grep -q "子代理并行执行 2 个工具调用" && echo "✅ A2 日志确认走了子代理并行分支" || { echo "❌ A2 未见并行日志"; echo "$OUT" | tail -3; FAIL=1; }
python3 - "$T/req.jsonl" <<'PY' && echo "✅ A3 两个工具结果（slept A / slept B）都已回灌子代理" || FAIL=1
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
# 子代理收到工具结果的请求里 messages 应同时含两个结果（父终答请求里只有子代理结论）
ok = any("slept A" in json.dumps(r["messages"], ensure_ascii=False)
         and "slept B" in json.dumps(r["messages"], ensure_ascii=False) for r in recs)
sys.exit(0 if ok else 1)
PY
grep -q "汇总：子代理搞定" <<< "$OUT" && echo "✅ A4 父最终回复正常" || { echo "❌ A4 父回复异常"; FAIL=1; }

# ---- B) 子代理步数 > 6：7 轮工具调用后仍能给出结论（旧代码 6 步就被截断）
reset_scen
python3 - <<'PY' > "$T"/sb.json
import json
sc = [{"tool_calls": [{"tool": "delegate_task", "arguments": {"tasks": [{"goal": "多步子任务"}]}, "id": "d1"}]}]
for i in range(7):
    sc.append({"tool": "dusleep", "arguments": {"secs": 0.01, "tag": f"r{i}"}, "id": f"r{i}"})
sc.append({"text": "七步子代理结论"})
sc.append({"text": "父汇总：七步子代理结论"})
print(json.dumps(sc, ensure_ascii=False))
PY
run_with "$T"/sb.json
OUT=$(cd "$W" && timeout 40 "$B" chat "派个子代理" 2>&1)
kill $MPID; MPID=
if echo "$OUT" | grep -q "七步子代理结论" && ! echo "$OUT" | grep -q "步数用尽"; then
  echo "✅ B1 子代理跑满 7 轮工具调用仍正常收尾（max_steps 生效）"
else
  echo "❌ B1 子代理 7 步失败"; echo "$OUT" | tail -3; FAIL=1
fi
NR=$(wc -l < "$T"/req.jsonl | tr -d ' ')
if [ "$NR" = "10" ]; then echo "✅ B2 请求数=10（父1 + 子7轮工具+终答 + 父终答）"; else echo "❌ B2 请求数 $NR != 10"; FAIL=1; fi
exit $FAIL
