#!/usr/bin/env bash
# 验证 soul.md：init 写默认模板且不覆盖已有；注入 system prompt；>2000 字截断
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

# 1) init 写默认 soul.md
"$B" init >/dev/null 2>&1
python3 - "$T/.lyzbot/soul.md" <<'PY'
import sys
s = open(sys.argv[1], encoding="utf-8").read()
ok = "人设与语气" in s and "## 语气" in s and "## 边界" in s and "先确认" in s
print("✅ init 写出默认 soul.md（语气/边界段）" if ok else f"❌ 默认 soul.md 异常: {s[:200]}")
raise SystemExit(0 if ok else 1)
PY
[ $? = 0 ] || FAIL=1

# 2) 自定义后 re-init 不覆盖
echo "我是自定义人设_SOULMARK" > "$T"/.lyzbot/soul.md
"$B" init >/dev/null 2>&1
grep -q "自定义人设_SOULMARK" "$T"/.lyzbot/soul.md && echo "✅ re-init 不覆盖已有 soul.md" || { echo "❌ re-init 覆盖了 soul.md"; FAIL=1; }

# 3) 注入 system prompt
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
echo '[{"text":"ok"}]' > "$T"/scen.json
start_mock() {
  python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
  MPID=$!
  rm -f "$T"/port; for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
  printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
  : > "$T"/req.jsonl
}
start_mock
"$B" chat "hi" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
s = json.loads(open(sys.argv[1]).readline())["messages"][0]["content"]
ok = "[自定义设定 soul.md]" in s and "自定义人设_SOULMARK" in s
print("✅ soul.md 注入 system prompt" if ok else "❌ soul.md 未注入")
raise SystemExit(0 if ok else 1)
PY
[ $? = 0 ] || FAIL=1

# 4) >2000 字截断
python3 - "$T/.lyzbot/soul.md" <<'PY'
import sys
open(sys.argv[1], "w", encoding="utf-8").write("甲" * 2500 + "尾标记TAILXYZ")
PY
start_mock
"$B" chat "hi" >/dev/null 2>&1
kill $MPID 2>/dev/null; MPID=
python3 - "$T/req.jsonl" <<'PY'
import json, sys
s = json.loads(open(sys.argv[1]).readline())["messages"][0]["content"]
seg = s.split("[自定义设定 soul.md]")[1]
ok = ("尾标记TAILXYZ" not in seg) and ("已截断" in seg) and (seg.count("甲") == 2000)
print("✅ 超长 soul.md 截断到 2000 字并附提示" if ok else f"❌ 截断异常: 甲数={seg.count('甲')} 截断提示={'已截断' in seg} 尾部残留={'尾标记TAILXYZ' in seg}")
raise SystemExit(0 if ok else 1)
PY
[ $? = 0 ] || FAIL=1

exit ${FAIL:-0}
