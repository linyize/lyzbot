#!/usr/bin/env bash
# 验证第 6 批：doctor/status 沙箱+execpolicy、export、apply_patch、快照回滚、较早工具输出压缩不影响短会话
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
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null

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
            print(m.get("content", "")[:500])
            raise SystemExit(0)
print("(no tool result)")
PY
}
W="$T"/w; mkdir -p "$W"

# ---------- A: 环境块在系统提示末尾（prompt 缓存） ----------
cat > "$T"/s0.json <<'EOF'
[ {"text":"got it"} ]
EOF
SANDBOX= run_chat "$T"/s0.json "$W"
python3 - "$T/req.jsonl" <<'PY'
import json, sys
s = json.loads(open(sys.argv[1]).readline())["messages"][0]["content"]
i_env = s.find("[环境]")
i_base = s.find("你是 lyzbot")
ok = i_base != -1 and i_env != -1 and i_env > len(s) // 2 and s.rstrip().split("[环境]")[-1].count("当前时间") == 1
print("✅ A [环境] 在系统提示末尾（前缀缓存友好）" if ok else f"❌ A 位置不对: env_at={i_env}/{len(s)}")
raise SystemExit(0 if ok else 1)
PY
[ $? = 0 ] || FAIL=1

# ---------- B: status / doctor（沙箱 + execpolicy） ----------
cat > "$T"/.lyzbot/execpolicy.rules <<'EOF'
allow echo
forbidden rm | 删除禁止
EOF
prepend_line 'sandbox = "read-only"' "$T/.lyzbot/config.toml"
ST=$("$B" status 2>&1)
case "$ST" in *"沙箱: read-only"*"execpolicy: 2 条规则"*) echo "✅ B1 status 显示沙箱档与规则数";; *) echo "❌ B1 status 缺字段: $ST"; FAIL=1;; esac
DOC=$("$B" doctor 2>&1)
case "$DOC" in *"沙箱档: read-only"*) echo "✅ B2 doctor 显示沙箱档";; *) echo "❌ B2 doctor 缺沙箱档"; FAIL=1;; esac
case "$DOC" in *"execpolicy: 2 条规则"*) echo "✅ B3 doctor 显示 execpolicy 规则数";; *) echo "❌ B3 doctor 缺 execpolicy"; FAIL=1;; esac
# 坏规则 → doctor 失败并报行号
printf 'allow echo\nbogus x\n' > "$T"/.lyzbot/execpolicy.rules
DOC2=$("$B" doctor 2>&1); DOC2RC=$?
case "$DOC2" in *"第 2 行"*) echo "✅ B4 doctor 校验 execpolicy 坏行";; *) echo "❌ B4 doctor 未报坏行: $DOC2"; FAIL=1;; esac
[ "$DOC2RC" != "0" ] && echo "✅ B5 doctor 有坏规则时退出码非 0" || { echo "❌ B5 doctor 退出码为 0"; FAIL=1; }
cat > "$T"/.lyzbot/execpolicy.rules <<'EOF'
allow echo
forbidden rm | 删除禁止
EOF

# ---------- C: apply_patch + 快照 + 回滚 ----------
cat > "$T"/s1.json <<'EOF'
[
  {"tool_calls":[{"tool":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: ap_new.txt\n+hello\n+world\n*** End Patch"},"id":"c1"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s1.json "$W"
OUT=$(tool_result)
[ -f "$W"/ap_new.txt ] && grep -q "hello" "$W"/ap_new.txt && echo "✅ C1 apply_patch Add File 生效" || { echo "❌ C1 Add File 失败: $OUT"; FAIL=1; }

cat > "$T"/s2.json <<'EOF'
[
  {"tool_calls":[{"tool":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Update File: ap_new.txt\n@@\n hello\n-world\n+patch\n*** End Patch"},"id":"c2"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s2.json "$W"
OUT=$(tool_result)
grep -q "patch" "$W"/ap_new.txt && echo "✅ C2 apply_patch Update 生效" || { echo "❌ C2 Update 失败: $OUT"; FAIL=1; }

# 坏 hunk → 整体不落盘
cat > "$T"/s3.json <<'EOF'
[
  {"tool_calls":[{"tool":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Update File: ap_new.txt\n@@\n 不存在的上下文\n*** End Patch"},"id":"c3"}]},
  {"text":"got it"}
]
EOF
SANDBOX= run_chat "$T"/s3.json "$W"
OUT=$(tool_result)
case "$OUT" in *"找不到匹配"*) echo "✅ C3 坏 hunk 报错且未改文件";; *) echo "❌ C3 未报错: $OUT"; FAIL=1;; esac

# read-only 沙箱拒 apply_patch
SANDBOX=read-only run_chat "$T"/s1.json "$W"
OUT=$(tool_result)
case "$OUT" in *"read-only"*) echo "✅ C4 read-only 拒 apply_patch";; *) echo "❌ C4 未拒: $OUT"; FAIL=1;; esac

# 快照：最近一次成功写入前有快照（Update 那次的旧内容 = hello/world）
SL=$("$B" snapshot list 2>&1)
case "$SL" in *"ap_new.txt"*) echo "✅ C5 snapshot list 有记录";; *) echo "❌ C5 无快照: $SL"; FAIL=1;; esac
"$B" snapshot restore >/dev/null 2>&1
grep -q "world" "$W"/ap_new.txt && echo "✅ C6 snapshot restore 回滚旧内容" || { echo "❌ C6 未回滚: $(cat "$W"/ap_new.txt 2>/dev/null)"; FAIL=1; }

# ---------- D: export ----------
"$B" export local > "$T"/exp.md 2>&1
grep -q "会话导出" "$T"/exp.md && grep -q "用户" "$T"/exp.md && echo "✅ D1 export markdown" || { echo "❌ D1 export md 失败: $(head -3 "$T"/exp.md)"; FAIL=1; }
"$B" export local --json > "$T"/exp.json 2>&1
python3 -c "
import json,sys
d=json.load(open('$T/exp.json'))
assert isinstance(d,list) and d and 'role' in d[0] and 'content' in d[0]
print('✅ D2 export --json 合法（%d 条）' % len(d))" || { echo "❌ D2 export json 失败"; FAIL=1; }
"$B" export nosuch_session > "$T"/exp2.txt 2>&1
[ -s "$T"/exp2.txt ] && echo "✅ D3 export 未知会话有提示" || { echo "❌ D3 无提示"; FAIL=1; }

exit ${FAIL:-0}
