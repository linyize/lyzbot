#!/usr/bin/env bash
# 验证 goose 借鉴 2 项：超长工具输出落盘（可续读） + delegate_task verify 校验命令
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

run_chat() {
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
  (cd "$W" && "$B" chat "hi" 2>/dev/null)
  kill $MPID 2>/dev/null; MPID=
}
tool_results() { python3 - "$T/req.jsonl" <<'PY'
import json, sys
for l in open(sys.argv[1]):
    if not l.strip(): continue
    for m in json.loads(l).get("messages", []):
        if m.get("role") == "tool":
            c = m.get("content", "")
            if isinstance(c, list):
                c = "".join(p.get("text", "") for p in c if isinstance(p, dict))
            if "完整输出已写入" in c:
                print(c)
                raise SystemExit(0)
raise SystemExit(0)
PY
}

# ---------- A: 超长工具输出落盘 ----------
# 注：terminal 工具自身在 8000 字符裁剪中段、read_file 限 200 行——用一个不受内部裁剪的自定义工具输出 40K 触发 cap_tool_output
cat > "$T"/bigout.py <<'PY'
import json
print(json.dumps({"type": "result", "ok": True, "text": "BIGLINE " * 6000}))
PY
python3 - "$T/.lyzbot/tools/bigout.json" "$T/bigout.py" <<'PY'
import json, sys
json.dump({"name": "bigout", "description": "输出一段很大的文本（测试用）",
           "input_schema": {"type": "object", "properties": {}, "required": []},
           "command": ["python3", sys.argv[2]]}, open(sys.argv[1], "w"), ensure_ascii=False)
PY
cat > "$T"/s1.json <<'EOF'
[
  {"tool_calls":[{"tool":"bigout","arguments":{},"id":"t1"}]},
  {"text":"ok"}
]
EOF
run_chat "$T"/s1.json >/dev/null
OUT=$(tool_results)
if echo "$OUT" | grep -q "完整输出已写入"; then echo "✅ A1 超长输出不再丢尾部：消息里给出落盘路径"; else echo "❌ A1 未见落盘提示: ${OUT: -200}"; FAIL=1; fi
P=$(echo "$OUT" | sed -n 's/.*完整输出已写入 \(.*\.txt\)，.*/\1/p' | head -1)
if [ -n "$P" ] && [ -f "$P" ] && [ "$(wc -c < "$P")" -ge 40000 ] && grep -q "BIGLINE" "$P"; then echo "✅ A2 落盘文件存在且全文完整（$(wc -c < "$P") 字节）"; else echo "❌ A2 落盘文件异常: $P"; FAIL=1; fi
case "$P" in "$T"/.lyzbot/tool_outputs/*) echo "✅ A3 落在 data_dir/tool_outputs 下";; *) echo "❌ A3 落盘路径不在 data_dir/tool_outputs: $P"; FAIL=1;; esac

# ---------- B: delegate_task verify ----------
cat > "$T"/s2.json <<'EOF'
[
  {"tool_calls":[{"tool":"delegate_task","arguments":{"tasks":[
      {"goal":"校验通过任务","verify":"true"},
      {"goal":"校验失败任务","verify":"echo oops >&2; exit 3"}
  ]},"id":"d1"}]},
  {"text":"子代理结果一"},
  {"text":"子代理结果二"},
  {"text":"父回复完成"}
]
EOF
run_chat "$T"/s2.json >/dev/null
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
blob = json.dumps(recs[-1]["messages"], ensure_ascii=False)
ok = True
if "[verify] ✅ 校验命令通过: true" in blob:
    print("✅ B1 通过型 verify：结果尾部标注 [verify] ✅")
else:
    print("❌ B1 未见通过标注"); ok = False
if "[verify] ⚠️ 校验命令失败（退出码 3）" in blob and "oops" in blob:
    print("✅ B2 失败型 verify：标注退出码 + 输出尾部，且保留子代理原有结果")
else:
    print("❌ B2 未见失败标注/输出尾部"); ok = False
if "子代理结果一" in blob and "子代理结果二" in blob:
    print("✅ B3 两个子代理的结果都保留（校验只附加标注，不吞结果）")
else:
    print("❌ B3 子代理结果丢失"); ok = False
sys.exit(0 if ok else 1)
PY
[ $? -eq 0 ] || FAIL=1
exit ${FAIL:-0}
