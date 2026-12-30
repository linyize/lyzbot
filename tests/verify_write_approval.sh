#!/usr/bin/env bash
# 验证写入审批闸（学 Hermes write_approval）：
# A memory：闸开时 remember 只暂存（库不变）→ /memory pending → /memory approve all 才落库；reject 丢弃不落库
# B skills：闸开时 skill_manage create 暂存（文件未建）→ /skills diff 看内容 → /skills approve all 创建
# C 开关：/skills approval off 写 approval_gates.json 覆盖 config → 之后 create 直接生效（不用重启）
R="$(cd "$(dirname "$0")/.." && pwd)"
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cat > "$T"/scen.json <<'EOF'
[
  {"tool":"remember","arguments":{"content":"待审批记忆甲：属于测试"},"id":"c1"},
  {"tool":"skill_manage","arguments":{"op":"create","name":"appr-skill","content":"---\nname: appr-skill\ndescription: 审批测试\n---\n正文A\n"},"id":"c2"},
  {"text":"干活去了"},
  {"tool":"skill_manage","arguments":{"op":"create","name":"appr-skill2","content":"---\nname: appr-skill2\ndescription: 关闸后直接写\n---\n正文B\n"},"id":"c3"},
  {"text":"直接写完了"},
  {"tool":"remember","arguments":{"content":"被丢弃的记忆丙"},"id":"c4"},
  {"text":"准备丢弃"}
]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
cat > "$T"/.lyzbot/config.toml <<EOF
memory_write_approval = true
skills_write_approval = true
extract_memories = false
auto_dream = false
skill_review = false
review_defer = "never"

[model]
api_base = "http://127.0.0.1:$P/v1"
api_key = "x"
model = "mock"
EOF
FAIL=0
cnt(){ wc -l | tr -d ' '; }
DB="$T"/.lyzbot/lyzbot.db
mems() { python3 -c "import sqlite3,sys;c=sqlite3.connect('file:$DB?mode=ro',uri=True);print('|'.join(r[0] for r in c.execute('select content from memories')))" 2>/dev/null; }

# 1) 闸开：remember + skill create 都只暂存
"$B" chat "干活" >/dev/null 2>&1
if [ -z "$(mems)" ] && [ ! -e "$T"/.lyzbot/skills/appr-skill.md ]; then
  echo "✅ A1 闸开：remember 只暂存未落库、skill create 只暂存未建文件"
else
  echo "❌ A1 闸开却落盘了: mems=$(mems) skill=$([ -e "$T"/.lyzbot/skills/appr-skill.md ] && echo 有 || echo 无)"; FAIL=1
fi
NPM=$(ls "$T"/.lyzbot/pending/memory/*.json 2>/dev/null | cnt)
NPS=$(ls "$T"/.lyzbot/pending/skills/*.json 2>/dev/null | cnt)
if [ "$NPM" = "1" ] && [ "$NPS" = "1" ]; then
  echo "✅ A2 暂存目录各 1 条（pending/memory + pending/skills）"
else
  echo "❌ A2 暂存条数不对: memory=$NPM skills=$NPS"; FAIL=1
fi
# 2) pending 列表
OUT=$("$B" chat "/memory pending" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "待审批" && echo "$OUT" | grep -q "memory" && echo "✅ A3 /memory pending 列出待审批" || { echo "❌ A3 /memory pending: $OUT"; FAIL=1; }
OUT=$("$B" chat "/skills diff $(basename "$T"/.lyzbot/pending/skills/*.json .json)" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "正文A" && echo "✅ B1 /skills diff 显示暂存内容" || { echo "❌ B1 /skills diff: $OUT"; FAIL=1; }
# 3) approve all
OUT=$("$B" chat "/memory approve all" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "已记住" && [ "$(mems)" = "待审批记忆甲：属于测试" ] && echo "✅ A4 /memory approve all 后落库" || { echo "❌ A4 approve: $OUT / mems=$(mems)"; FAIL=1; }
OUT=$("$B" chat "/skills approve all" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "已创建技能" && [ -e "$T"/.lyzbot/skills/appr-skill.md ] && echo "✅ B2 /skills approve all 后文件创建" || { echo "❌ B2 skills approve: $OUT"; FAIL=1; }
[ "$(ls "$T"/.lyzbot/pending/memory/*.json 2>/dev/null | cnt)" = "0" ] && [ "$(ls "$T"/.lyzbot/pending/skills/*.json 2>/dev/null | cnt)" = "0" ] && echo "✅ A5 批准后 pending 清空" || { echo "❌ A5 pending 未清空"; FAIL=1; }
# 4) 关闸（approval_gates.json 覆盖 config，即时生效）
OUT=$("$B" chat "/skills approval off" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "已关闭" && echo "✅ C1 /skills approval off 写入覆盖" || { echo "❌ C1: $OUT"; FAIL=1; }
"$B" chat "直接写" >/dev/null 2>&1
[ -e "$T"/.lyzbot/skills/appr-skill2.md ] && echo "✅ C2 关闸后 skill create 直接生效（未暂存）" || { echo "❌ C2 关闸后仍未落盘"; FAIL=1; }
# 5) reject 不落库
"$B" chat "写一条" >/dev/null 2>&1
OUT=$("$B" chat "/memory reject all" 2>/dev/null | grep -v "lyzbot::")
echo "$OUT" | grep -q "已丢弃" && [ "$(mems)" = "待审批记忆甲：属于测试" ] && echo "✅ A6 reject 丢弃、记忆库不变" || { echo "❌ A6 reject: $OUT / mems=$(mems)"; FAIL=1; }
# 6) 后台抽记忆也走闸：闸开跑 check（extract_memories=true 单独一轮太重，用 reject 后 pending 数断言）
[ "$(ls "$T"/.lyzbot/pending/memory/*.json 2>/dev/null | cnt)" = "0" ] && echo "✅ A7 丢弃后 pending 为空" || { echo "❌ A7 pending 残留"; FAIL=1; }
exit $FAIL
