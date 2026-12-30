#!/usr/bin/env bash
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 patch_file 升级：精确匹配+diff / 模糊匹配(空白差异) / 唯一性 / 语法告警 / write_text_file 语法告警
# 注意：输出变量叫 R，仓库路径必须叫 ROOT（曾因 `R=$(call ...)` 覆盖仓库路径导致 python3 找不到文件）
set -u
T=$(mktemp -d /tmp/lyzbot-patch.XXXX); trap 'rm -rf $T' EXIT
call(){ echo "$1" | python3 "$ROOT"/tools/patch_file.py; }
wcall(){ echo "$1" | python3 "$ROOT"/tools/write_text_file.py; }

# 1) 精确匹配 + diff
printf 'x = 1\nprint(x)\n' > "$T"/a.py
R=$(call "{\"args\":{\"path\":\"$T/a.py\",\"old_string\":\"x = 1\",\"new_string\":\"x = 42\"}}")
echo "$R" | grep -q "已修改" && echo "$R" | grep -q '+x = 42' && echo "$R" | grep -q '"ok": true' \
  && echo "✅ 精确匹配 + 返回 diff" || echo "❌ 精确匹配异常: $R"

# 2) 模糊匹配：old 带多余/缺失空白与引号差异
printf 'def f():\n    s = "hi"\n    return s\n' > "$T"/b.py
R=$(call "{\"args\":{\"path\":\"$T/b.py\",\"old_string\":\"def f():\\n  s =  \u201chi\u201d\\n  return s\",\"new_string\":\"def f():\\n    s = \\\"bye\\\"\\n    return s\"}}")
echo "$R" | grep -q "模糊匹配" && grep -q '"bye"' "$T"/b.py && echo "✅ 模糊匹配（空白/引号差异）成功" || echo "❌ 模糊匹配失败: $R / $(cat "$T"/b.py)"

# 3) 不唯一 → 报错且不写
printf 'a\nsame\nb\nsame\n' > "$T"/c.txt
R=$(call "{\"args\":{\"path\":\"$T/c.txt\",\"old_string\":\"same\",\"new_string\":\"X\"}}")
echo "$R" | grep -q "不唯一" && [ "$(grep -c same "$T"/c.txt)" = "2" ] && echo "✅ 不唯一报错未修改" || echo "❌ 唯一性检查异常: $R"

# 4) 精确匹配同样不唯一时 replace_all
R=$(call "{\"args\":{\"path\":\"$T/c.txt\",\"old_string\":\"same\",\"new_string\":\"X\",\"replace_all\":true}}")
[ "$(grep -c '^X$' "$T"/c.txt)" = "2" ] && echo "✅ replace_all 全替换" || echo "❌ replace_all 失败"

# 5) 语法告警（写入后 py 语法坏）
R=$(call "{\"args\":{\"path\":\"$T/a.py\",\"old_string\":\"print(x)\",\"new_string\":\"print(x\"}}")
echo "$R" | grep -q "语法检查未通过" && echo "$R" | grep -q "Python 语法错误" && [ "$(grep -c 'print(x$' "$T"/a.py)" = "1" ] \
  && echo "✅ 语法告警且文件已写入" || echo "❌ 语法检查异常: $R"

# 6) write_text_file 语法告警
R=$(wcall "{\"args\":{\"path\":\"$T/d.json\",\"content\":\"{\\\"a\\\":1,\"}}")
echo "$R" | grep -q "JSON 语法错误" && echo "✅ write_text_file JSON 语法告警" || echo "❌ write_text_file 异常: $R"
R=$(wcall "{\"args\":{\"path\":\"$T/e.py\",\"content\":\"print(1)\\n\"}}")
echo "$R" | grep -q '"ok": true' && echo "✅ write_text_file 正常文件 ok" || echo "❌ 异常: $R"

# 7) 模糊匹配保留缩进
printf 'if True:\n    x = 1\n    y = 2\n' > "$T"/f.py
R=$(call "{\"args\":{\"path\":\"$T/f.py\",\"old_string\":\"x = 1   \\n   y = 2\",\"new_string\":\"x = 5\\ny = 6\"}}")
grep -q '    x = 5' "$T"/f.py && grep -q '    y = 6' "$T"/f.py && echo "✅ 模糊匹配保留缩进" || echo "❌ 缩进失败: $(cat "$T"/f.py)"

# 8) 模糊匹配不得吃掉行尾换行（否则新内容与下一行粘连: one\nTWOthree）
printf 'one\n  two  \nthree\n' > "$T"/g.txt
R=$(call "{\"args\":{\"path\":\"$T/g.txt\",\"old_string\":\"two\\n\",\"new_string\":\"TWO\"}}")
grep -q '^three' "$T"/g.txt && echo "✅ 模糊匹配保留行尾换行" || echo "❌ 换行被吞: $(cat "$T"/g.txt)"
