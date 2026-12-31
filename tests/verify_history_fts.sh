#!/usr/bin/env bash
# 验证 search_history 升级（FTS5 trigram + 多形态：discovery / browse 走真模型调用；scroll/read 已有单测）：
# 1) 老库打开后 schema v4 + messages_fts 虚表存在且行数=messages 行数
# 2) 模型调 search_history(query=中文≥3字) → 走 FTS5（结果含「命中 N 条（范围 local，FTS5…」）
# 3) 模型调 search_history(空参数) → 浏览会话列表（含「有记录的会话」）
# 4) 短词（<3 字）回退子串匹配（含「子串匹配」）
R="$(cd "$(dirname "$0")/.." && pwd)"
set -u
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cat > "$T"/scen.json <<'EOF'
[
  {"text": "好的，记住了"},
  {"tool":"search_history","arguments":{"query":"白尾鹿"},"id":"c1"},
  {"tool":"search_history","arguments":{},"id":"c2"},
  {"tool":"search_history","arguments":{"query":"单倍"},"id":"c3"},
  {"text": "查完了"}
]
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf 'extract_memories = false\nauto_dream = false\nskill_review = false\n[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml
"$B" chat "记住：白尾鹿单倍群是C" >/dev/null 2>&1
"$B" chat "搜一下历史" >/dev/null 2>&1
python3 - "$T/req.jsonl" "$T/.lyzbot/lyzbot.db" <<'PY'
import json, sys, sqlite3
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ok = True
db = sqlite3.connect(f"file:{sys.argv[2]}?mode=ro", uri=True)
ver = db.execute("pragma user_version").fetchone()[0]
nmsg = db.execute("select count(*) from messages").fetchone()[0]
nfts = db.execute("select count(*) from messages_fts").fetchone()[0]
if ver >= 4 and nfts == nmsg and nmsg >= 4:
    print(f"✅ A1 库 schema v{ver}，messages_fts 行数={nfts} 与 messages 一致（{nmsg}）")
else:
    print(f"❌ A1 schema/fts: ver={ver} fts={nfts} msg={nmsg}"); ok = False
tools = "\n".join(str(m.get("content")) for r in recs for m in r.get("messages", []) if m.get("role") == "tool")
if "命中" in tools and "FTS5" in tools and "白尾鹿" in tools and "范围 local" in tools:
    print("✅ A2 query 中文≥3字走 FTS5（含命中条数/范围/相关度排序标注）")
else:
    print("❌ A2 FTS 结果异常: " + tools[:400]); ok = False
if "有记录的会话" in tools and "local" in tools:
    print("✅ A3 空参数浏览会话列表")
else:
    print("❌ A3 browse 异常"); ok = False
if "子串匹配" in tools and "单倍" in tools:
    print("✅ A4 短词(<3字)回退子串 LIKE 匹配")
else:
    print("❌ A4 短词回退异常"); ok = False
sys.exit(0 if ok else 1)
PY
