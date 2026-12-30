#!/usr/bin/env bash
# 验证系统提示词新增段：环境块（时间/目录/系统/git）+ 并行调用 + 语言跟随 + 规则12-16
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
"$B" init >/dev/null 2>&1
mkdir -p "$T"/.lyzbot/tools
cp "$RH"/.lyzbot/tools/*.json "$T"/.lyzbot/tools/ 2>/dev/null
[ -f "$RH"/.lyzbot/soul.md ] && cp "$RH"/.lyzbot/soul.md "$T"/.lyzbot/soul.md
# 临时 git 仓库当 cwd，验证 git 分支/脏状态进提示
REPO="$T"/repo; mkdir -p "$REPO"
git -C "$REPO" init -q 2>/dev/null
echo x > "$REPO"/dirty.txt
echo '[{"text":"ok"}]' > "$T"/scen.json
python3 "$R"/tests/mock_openai_full.py "$T"/scen.json "$T"/req.jsonl "$T"/port >/dev/null 2>&1 &
MPID=$!
for i in $(seq 1 50); do [ -s "$T"/port ] && break; sleep 0.1; done
printf '[model]\napi_base = "http://127.0.0.1:%s/v1"\napi_key = "x"\nmodel = "mock"\n' "$(cat "$T"/port)" > "$T"/.lyzbot/config.toml
(cd "$REPO" && "$B" chat "hi" >/dev/null 2>&1)
python3 - "$T/req.jsonl" "$REPO" <<'PY'
import json, sys, re
recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
s = recs[0]["messages"][0]["content"]
import os
repo = os.path.realpath(sys.argv[2])  # macOS /tmp -> /private/tmp
import os as _os
def _norm(x):
    return _os.path.normpath(x).replace("\\", "/").lower()

checks = [
    ("环境块", "[环境]" in s and "当前时间：" in s and "当前目录：" in s and "系统：" in s),
    ("时间像日期", bool(re.search(r"当前时间：20\d\d-\d\d-\d\d \d\d:\d\d", s))),
    ("cwd 正确", _norm(repo) in _norm(s)),
    ("git 分支+脏状态", "git：" in s and "未提交改动" in s),
    ("并行调用提示", "互不依赖" in s and "并行执行" in s),
    ("语言跟随", "用用户说话的语言回复" in s),
    ("先读后改", "改已有文件前先调用 read_file" in s),
    ("范围克制", "只做用户要求的事" in s),
    ("改完跑构建/测试", "改代码后至少跑一次构建或测试" in s),
    ("git 纪律", "不 commit、不 push" in s and "不 force push" in s),
    ("记忆写法", "陈述句事实" in s and "token/密钥/密码不写进记忆" in s),
]
bad = 0
for name, ok in checks:
    print(("✅ " if ok else "❌ ") + name)
    if not ok:
        bad += 1
if bad:
    print("---- prompt 头部 ----")
    print(s[:1500])
raise SystemExit(1 if bad else 0)
PY
