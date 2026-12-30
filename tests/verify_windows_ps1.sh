#!/usr/bin/env bash
# 回归守卫：Windows 安装/升级脚本的两个已踩过的坑
#  1) PowerShell 5.1 没有 -Encoding utf8NoBOM（那是 pwsh 6+ 枚举）→ 不许再出现 "-Encoding utf8NoBOM"
#  2) .ps1 必须 UTF-8 with BOM（否则 5.1 解析中文注释/字符串会乱码报错）
#  3) 工具模板仍用 {PYTHON}/{LYZBOT_TOOLS} 占位符，且脚本把 {PYTHON} 解析成绝对路径（Source/Path），不是命令名
set -euo pipefail
R="$(cd "$(dirname "$0")/.." && pwd)"
cd "$R"

fail() { echo "❌ $1" >&2; exit 1; }

for f in scripts/install-windows.ps1 scripts/upgrade-windows.ps1; do
  [ -f "$f" ] || fail "缺文件 $f"
  # BOM
  if [ "$(head -c 3 "$f" | od -An -tx1 | tr -d ' \n')" != "efbbbf" ]; then
    fail "$f 不是 UTF-8 with BOM（PowerShell 5.1 会乱码）"
  fi
  # 禁止 5.1 不认识的 -Encoding utf8NoBOM（注释里提到可以）
  if grep -vE '^[[:space:]]*#' "$f" | grep -nE -- '-Encoding[[:space:]]+utf8NoBOM'; then
    fail "$f 用了 PowerShell 5.1 不支持的 -Encoding utf8NoBOM"
  fi
done

# install 脚本必须按绝对路径解析解释器（Source/Path），且优先 py
grep -q 'Get-Command' scripts/install-windows.ps1 || fail "install-windows.ps1 未探测 Python"
grep -qE "@\('py','python'" scripts/install-windows.ps1 || fail "install-windows.ps1 应优先探测 py（系统级 launcher）"
grep -qE '\$cmd\.(Source|Path)' scripts/install-windows.ps1 || fail "install-windows.ps1 应写解释器绝对路径而非命令名"

# 模板占位符仍在，且 install 脚本负责替换
n=$(grep -l '{PYTHON}' templates/tools/*.json | wc -l)
[ "$n" -ge 10 ] || fail "templates/tools/*.json 占位符数量异常（${n}）"
grep -q "{PYTHON}" scripts/install-windows.ps1 || fail "install-windows.ps1 未替换 {PYTHON}"

# 5.1 下写文件用 .NET 无 BOM UTF-8
grep -q 'UTF8Encoding($false)' scripts/install-windows.ps1 || fail "install-windows.ps1 应使用 UTF8Encoding(false) 写 JSON"

echo "✅ windows ps1 回归守卫通过"
