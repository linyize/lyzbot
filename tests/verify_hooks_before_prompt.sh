#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 hooks/before_prompt：脚本输出进入 system prompt
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MPID 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/hooks/before_prompt
cat > "$T"/.lyzbot/hooks/before_prompt/clock.py <<'EOF'
print("HOOK_CLOCK_MARK")
EOF
cat > "$T"/.lyzbot/hooks/before_prompt/context.sh <<'EOF'
echo "HOOK_SH_MARK $(pwd | wc -c)"
EOF
echo '[{"text":"ok"}]' > "$T"/scen.json
python3 "$R/tests/mock_log_full.py" "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf 'owners = []\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "deepseek-flash"\n' $P > "$T"/.lyzbot/config.toml
"$B" chat "hi" >/dev/null 2>&1
python3 - "$T/req.jsonl" <<'PY'
import json, sys
s = json.loads(open(sys.argv[1]).readline())["system"]
print("✅ py hook 注入" if "HOOK_CLOCK_MARK" in s and "[hook: clock.py]" in s else "❌ py hook 未注入")
print("✅ sh hook 注入" if "HOOK_SH_MARK" in s and "[hook: context.sh]" in s else "❌ sh hook 未注入")
PY
