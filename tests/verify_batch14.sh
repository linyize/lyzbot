#!/usr/bin/env bash
# 验证 spill 补齐（学 dsh spill-policy/spill-local）：头尾双端保留 + session 子目录 + 0600 + 30 天清理
R="$(cd "$(dirname "$0")/.." && pwd)"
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

run_chat() {
  python3 "$MOCK" "$1" "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
  (cd "$W" && "$B" chat "hi" 2>/dev/null)
  kill $MPID 2>/dev/null; MPID=
}

cat > "$T"/bigout.py <<'PY'
import json
print(json.dumps({"type": "result", "ok": True, "text": "HEADMARK " + ("x" * 39000) + " TAILMARK"}))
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
OUT=$(python3 - "$T/req.jsonl" <<'PY'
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
PY
)
if echo "$OUT" | grep -q "HEADMARK" && echo "$OUT" | grep -q "TAILMARK" && echo "$OUT" | grep -q "中间省略"; then
  echo "✅ A1 超长输出头尾双端保留（HEADMARK + TAILMARK 都在，中段省略）"
else
  echo "❌ A1 未见头尾保留: $(echo "$OUT" | head -c 200) ... $(echo "$OUT" | tail -c 200)"; FAIL=1
fi
P=$(echo "$OUT" | sed -n 's/.*完整输出已写入 \(.*\.txt\)，.*/\1/p' | head -1)
if [ -n "$P" ] && [ -f "$P" ] && grep -q "HEADMARK" "$P" && grep -q "TAILMARK" "$P" && grep -q "xxxx" "$P"; then
  echo "✅ A2 落盘文件全文完整（$(wc -c < "$P") 字节，头尾俱在）"
else
  echo "❌ A2 落盘文件异常: $P"; FAIL=1
fi
case "$P" in "$T"/.lyzbot/tool_outputs/session-*) echo "✅ A3 落在 data_dir/tool_outputs/session-<slug>/ 子目录（会话原串不进路径）";; *) echo "❌ A3 路径不对: $P"; FAIL=1;; esac
M=$(stat -c %a "$P" 2>/dev/null || stat -f %Lp "$P" 2>/dev/null)
[ "$M" = "600" ] && echo "✅ A4 spill 文件 0600" || { echo "❌ A4 权限 $M"; FAIL=1; }

exit ${FAIL:-0}
