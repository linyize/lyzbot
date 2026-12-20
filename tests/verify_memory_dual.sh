#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证双库记忆（memory/user）+ 预算墙 + replace_memory
set -u
B=$R/target/release/lyzbot
T=$(mktemp -d); export HOME=$T; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
$B init >/dev/null 2>&1
mkdir -p $T/.lyzbot/tools
cat > $T/scen.json <<'EOF'
[
  {"tool":"remember","arguments":{"content":"笔记内容B"},"id":"c1"},
  {"tool":"replace_memory","arguments":{"old_text":"笔记内容B","new_text":"笔记已压缩C"},"id":"c2"},
  {"tool":"remember","arguments":{"content":"用户偏好：极简回复","store":"user"},"id":"c3"},
  {"tool":"remember","arguments":{"content":"这是一条非常非常长的记忆条目用来把用户画像库撑爆超出预算所以应该被拒绝写入","store":"user"},"id":"c4"},
  {"text":"done"},
  {"text":"done2"}
]
EOF
python3 $R/tests/mock_openai_full.py $T/scen.json $T/req.jsonl $T/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s $T/port ] && break; sleep 0.1; done
P=$(cat $T/port)
printf 'user_budget = 60\nmemory_budget = 4500\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > $T/.lyzbot/config.toml
$B chat "测试记忆双库" >/dev/null 2>&1
$B chat "第二轮看注入" >/dev/null 2>&1
python3 - "$T/req.jsonl" <<'PY'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
last = recs[-1]
sysmsg = last["messages"][0]["content"]
# 工具回执在第一轮请求里找（带 tool 消息最多的那条）
tr = max(recs[:-1], key=lambda r: sum(1 for m in r["messages"] if m.get("role") == "tool"))
tools = "\n".join(str(m.get("content")) for m in tr["messages"] if m.get("role") == "tool")
ok1 = "[记忆]" in sysmsg and "笔记已压缩C" in sysmsg and "笔记内容B" not in sysmsg
print("✅ replace_memory 生效且旧内容消失" if ok1 else "❌ 记忆库注入异常: " + sysmsg[sysmsg.find("[记忆]"):][:200])
ok2 = "[用户画像]" in sysmsg and "用户偏好：极简回复" in sysmsg and "用量" in sysmsg
print("✅ 用户画像库注入+用量%" if ok2 else "❌ 用户画像注入异常")
ok3 = "已记住[user]" in tools and "ERROR: [user] 记忆已满" in tools and "已替换记忆" in tools
print("✅ 预算墙拒绝超限 + 工具回执" if ok3 else f"❌ 工具回执异常: {tools[:300]}")
PY
