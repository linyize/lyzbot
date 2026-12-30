#!/usr/bin/env bash
# 验证「完成绑证据」（NOCA 式）：<evidence> 块校验 + 通过后剥掉 + 失败打回重写
R="$(cd "$(dirname "$0")/.." && pwd)"
set -u
RH="$HOME"
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
trap 'kill $MP 2>/dev/null; rm -rf $T' EXIT
"$B" init >/dev/null 2>&1
# 隔离 HOME 后 init 已建 tools 目录；把真实 terminal.py 路径写进去（init 已生成）
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
cat > "$T"/scen.json <<'EOF'
[
  {"tool":"terminal","arguments":{"command":"echo ev_snippet_123 TOKENabcdefghijklmnop1234"},"id":"a1"},
  {"text":"已完成统计。\n<evidence>\n- 需求：确认输出 | 证据：\"ev_snippet_123\"\n- 需求：跑过终端 | 证据：tool:terminal\n</evidence>"},
  {"tool":"terminal","arguments":{"command":"echo ev_snippet_123"},"id":"b1"},
  {"text":"已修复。\n<evidence>\n- 需求：修复 | 证据：file:/no/such/file_zzz\n</evidence>"},
  {"text":"已修复。\n<evidence>\n- 需求：修复 | 证据：tool:terminal\n</evidence>"},
  {"tool":"terminal","arguments":{"command":"echo ev_snippet_123"},"id":"c1"},
  {"text":"搞定了"},
  {"text":"已确认。\n<evidence>\n- 需求：确认 | 证据：tool:terminal\n</evidence>"},
  {"tool":"skill_view","arguments":{"name":"demo"},"id":"e1"},
  {"tool":"terminal","arguments":{"command":"echo ev_snippet_123"},"id":"e2"},
  {"text":"搞定了"},
  {"text":"已确认。\n<evidence>\n- 需求：确认 | 证据：tool:terminal\n</evidence>"},
  {"tool":"skill_view","arguments":{"name":"demo"},"id":"f1"},
  {"tool":"terminal","arguments":{"command":"echo ev_snippet_123"},"id":"f2"},
  {"text":"搞定了。\n<evidence>\n- 需求：确认 | 证据：file:/no/such/file_zzz\n</evidence>"},
  {"text":"已确认。\n<evidence>\n- 需求：确认 | 证据：tool:terminal\n</evidence>"},
  {"text":"APGp1 的 160 个样本已上传完成，全部核对通过。"},
  {"text":"其实还没上传：站点上只有 1 条 APGp1 记录，现在开始真上传。"}
]
EOF
mkdir -p "$T"/.lyzbot/skills
cat > "$T"/.lyzbot/skills/demo.md <<'EOF'
---
name: demo
description: demo skill for verification section
---
# Demo

## Usage
做点什么

## Verification
- 运行 echo ev_snippet_123 应输出该片段
EOF
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MP=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
P=$(cat "$T"/port)
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$P" > "$T"/.lyzbot/config.toml
"$B" chat "统计一下" > "$T"/out1.txt 2>&1
"$B" chat "修一下" > "$T"/out2.txt 2>&1
"$B" chat "确认一下" > "$T"/out3.txt 2>&1
"$B" chat "验证技能" > "$T"/out4.txt 2>&1
"$B" chat "验证技能2" > "$T"/out5.txt 2>&1
"$B" chat "上传" > "$T"/out6.txt 2>&1
python3 - "$T" <<'PY'
import json, sys, os
T = sys.argv[1]
recs = [json.loads(l) for l in open(f"{T}/req.jsonl") if l.strip()]
def last_user(i):
    lu = recs[i].get("last_user") or [""]
    return str(lu[0]) if lu else ""
def out(name):
    return open(f"{T}/{name}").read()
ok = True

# ---- chat1: 合法证据块 → 通过并剥掉（2 次请求：tool + final）----
o1 = out("out1.txt")
c1 = "已完成统计" in o1 and "<evidence>" not in o1 and "需求：" not in o1 and "证据校验未通过" not in o1
print("✅ chat1 合法块：正文交付、证据块已剥掉" if c1 else f"❌ chat1: {o1[:300]}")
ok &= c1
c1b = len(recs) >= 2 and "证据" not in last_user(1)
print("✅ chat1 未被打回（第 2 次请求不是系统提示）" if c1b else f"❌ chat1 打回异常: {last_user(1)[:120]}")
ok &= c1b

# ---- chat2: 假证据 → 打回 → 第 3 次带合法块通过（第 3 个请求应含打回提示）----
push = any("证据校验未通过" in last_user(i) for i in range(len(recs)))
print("✅ chat2 假证据被打回（提示里含失败原因）" if push else "❌ chat2 未打回")
ok &= push
o2 = out("out2.txt")
c2 = "已修复" in o2 and "file:/no/such/file_zzz" not in o2 and "<evidence>" not in o2
print("✅ chat2 修正后交付（无证据块、走的是修正稿）" if c2 else f"❌ chat2: {o2[:300]}")
ok &= c2

# ---- chat3: 有工具调用 + 声称完成但缺块 → 打回一次要求补块 ----
need = any("缺少证据清单" in last_user(i) for i in range(len(recs)))
print("✅ chat3 缺块被打回要求补证据清单" if need else "❌ chat3 未打回缺块")
ok &= need
o3 = out("out3.txt")
c3 = "已确认" in o3 and "<evidence>" not in o3
print("✅ chat3 补块后交付" if c3 else f"❌ chat3: {o3[:300]}")
ok &= c3

# ---- chat4: 用过带 ## Verification 的 skill → 打回提示里带验证要求 ----
hint = any("验证要求" in last_user(i) and "ev_snippet_123" in last_user(i) for i in range(len(recs)))
print("✅ chat4 打回提示附带 skill 的 Verification 要求" if hint else "❌ chat4 未带验证要求")
ok &= hint
o4 = out("out4.txt")
c4 = "已确认" in o4 and "<evidence>" not in o4
print("✅ chat4 补块后交付" if c4 else f"❌ chat4: {o4[:300]}")
ok &= c4

# ---- 审计流：audit.jsonl 有 tool_call 元数据 ----
try:
    lines = [json.loads(l) for l in open(f"{T}/.lyzbot/audit.jsonl") if l.strip()]
except Exception as e:
    print(f"❌ audit.jsonl 缺失/坏行: {e}"); raise SystemExit(1)
tc = [x for x in lines if x.get("kind") == "tool_call" and x.get("tool") == "terminal"]
okaudit = any(x.get("ok") is True and x.get("approval") == "none" and "args_hash" in x and "args_preview" in x for x in tc)
print(f"✅ audit.jsonl: {len(lines)} 行，tool_call 元数据齐全（hash/preview/ok/approval）" if okaudit else f"❌ audit 异常: {lines[:2]}")
ok &= okaudit
# ---- chat5: skill Verification + 证据不成立 → 打回同时含验证要求和失败原因 ----
hint2 = any("验证要求" in last_user(i) and "文件不存在" in last_user(i) for i in range(len(recs)))
print("✅ chat5 证据不成立打回同时带 skill 验证要求 + 失败原因" if hint2 else "❌ chat5 缺验证要求或失败原因")
ok &= hint2
o5 = out("out5.txt")
c5 = "已确认" in o5 and "<evidence>" not in o5
print("✅ chat5 修正后交付" if c5 else f"❌ chat5: {o5[:300]}")
ok &= c5

# ---- chat6: 无工具调用却声称「已上传完成」 → 打回核实（防 0 工具编造）----
retry6 = any("一个工具都没有调用" in last_user(i) for i in range(len(recs)))
print("✅ chat6 无工具调用却声称完成 → 被打回核实" if retry6 else "❌ chat6 未打回无工具完成声明")
ok &= retry6
o6 = out("out6.txt")
c6 = "其实还没上传" in o6 and "已上传完成" not in o6
print("✅ chat6 如实说明后交付（未保留编造的「已上传完成」）" if c6 else f"❌ chat6: {o6[:300]}")
ok &= c6

# ---- 审计流脱敏：长 token 被 *** 掩掉 ----
masked = any(x.get("kind") == "tool_call" and "***" in str(x.get("args_preview")) for x in lines)
leaked = any("TOKENabcdefghijklmnop1234" in str(x.get("args_preview")) for x in lines)
print("✅ audit 长 token 掩码 ***，未泄露原文" if masked and not leaked else f"❌ audit 脱敏异常 masked={masked} leaked={leaked}")
ok &= masked and not leaked
raise SystemExit(0 if ok else 1)
PY
