#!/usr/bin/env bash
# lyzbot macOS 一键安装（release zip 解压目录里直接跑；仓库里也能跑，用 target/release/lyzbot）
# 用法: bash scripts/install-macos.sh [--src <含 lyzbot 二进制的目录>]
# 做的事: 去 quarantine → 装二进制到 ~/.local/bin/lyzbot（旧的先备份）→ ad-hoc 签名 →
#         拷工具脚本 + 渲染工具 JSON 模板 → PATH 提示 → 首次 lyzbot init（仅当没有 config.toml）→ lyzbot doctor
# 安全: 不删任何用户数据；已有的 ~/.lyzbot/config.toml / 数据库 / 技能一律不动。
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
  echo "此脚本仅用于 macOS（Linux 见 README 的 tar.gz 步骤；Windows 用 scripts/install-windows.ps1）" >&2
  exit 1
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC=""
while [ $# -gt 0 ]; do
  case "$1" in
    --src) SRC="${2:?--src 需要目录}"; shift 2 ;;
    -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

# 1) 找二进制所在目录（zip 布局: <root>/lyzbot；仓库布局: <root>/target/release/lyzbot）
if [ -z "$SRC" ]; then
  for c in "$ROOT" "$ROOT/target/release"; do
    if [ -x "$c/lyzbot" ]; then SRC="$c"; break; fi
  done
fi
[ -n "$SRC" ] && [ -x "$SRC/lyzbot" ] || { echo "找不到 lyzbot 二进制（用 --src 指定目录）" >&2; exit 1; }
TOOLS_SRC=""
for c in "$ROOT/tools" "$SRC/tools"; do
  if [ -d "$c" ]; then TOOLS_SRC="$c"; break; fi
done
TPL_SRC=""
for c in "$ROOT/templates/tools" "$SRC/templates/tools"; do
  if [ -d "$c" ]; then TPL_SRC="$c"; break; fi
done

BIN="$HOME/.local/bin/lyzbot"
TS="$(date +%Y%m%d-%H%M%S)"

# 2) 去隔离 + 装二进制（旧版先备份）
xattr -d com.apple.quarantine "$SRC/lyzbot" 2>/dev/null || true
mkdir -p "$HOME/.local/bin" "$HOME/.lyzbot/tools"
if [ -f "$BIN" ]; then
  cp -a "$BIN" "$BIN.bak-$TS"
  echo "== 已备份旧二进制 → $BIN.bak-$TS"
fi
install -m 755 "$SRC/lyzbot" "$BIN"
echo "== 已安装 $BIN"

# 3) ad-hoc 签名（TCC 按 路径+签名 记权限；未签名的会被 Gatekeeper 杀）
if command -v codesign >/dev/null 2>&1; then
  if codesign --force --options runtime --timestamp=none --sign - "$BIN" 2>/dev/null; then
    echo "== ad-hoc 签名完成（hardened runtime）"
  elif codesign --force --sign - "$BIN" 2>/dev/null; then
    echo "== ad-hoc 签名完成（无 hardened runtime）"
  else
    echo "⚠️ codesign 失败（不影响运行，但首次执行可能被 Gatekeeper 拦，去 系统设置→隐私与安全性 允许）"
  fi
  codesign --verify --verbose=1 "$BIN" 2>&1 | sed 's/^/   /' || true
else
  echo "⚠️ 未找到 codesign（xcode-select --install 后可补签名）"
fi

# 4) 工具脚本 + JSON 模板渲染（{PYTHON}=解释器绝对路径；{LYZBOT_TOOLS}=工具目录）
if [ -n "$TOOLS_SRC" ]; then
  cp -f "$TOOLS_SRC"/*.py "$HOME/.lyzbot/tools/"
  echo "== 已同步工具脚本 → ~/.lyzbot/tools（$(ls "$TOOLS_SRC"/*.py | wc -l | tr -d ' ') 个 .py）"
fi
PY="$(command -v python3 || true)"
if [ -z "$PY" ]; then
  echo "⚠️ 没找到 python3：工具层（terminal/execute_code 等）需要它；装 Homebrew 后 brew install python，或装 Xcode 命令行工具（xcode-select --install）"
else
  echo "== python3: $PY ($("$PY" -V 2>&1))"
  if [ -n "$TPL_SRC" ]; then
    for f in "$TPL_SRC"/*.json; do
      sed -e "s|{PYTHON}|$PY|g" -e "s|{LYZBOT_TOOLS}|$HOME/.lyzbot/tools|g" "$f" > "$HOME/.lyzbot/tools/$(basename "$f")"
    done
    echo "== 已渲染工具 JSON 模板（$(ls "$TPL_SRC"/*.json | wc -l | tr -d ' ') 个）"
  fi
fi

# 5) PATH：~/.local/bin 不在 PATH 就追加到 ~/.zprofile（幂等；只加一次）
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *)
    if ! grep -qs '\.local/bin' "$HOME/.zprofile" 2>/dev/null; then
      printf '\nexport PATH="$HOME/.local/bin:$PATH"\n' >> "$HOME/.zprofile"
      echo "== 已把 ~/.local/bin 写入 ~/.zprofile（重开终端生效；当前会话: export PATH=\"\$HOME/.local/bin:\$PATH\"）"
    else
      echo "== ~/.zprofile 已含 ~/.local/bin（重开终端生效）"
    fi
    ;;
esac

# 6) 首次 init（只在没有 config.toml 时；已有配置不动）
if [ ! -f "$HOME/.lyzbot/config.toml" ]; then
  "$BIN" init || true
  echo "== 已生成默认配置 ~/.lyzbot/config.toml（记得填 model.api_key 与通道凭据）"
else
  echo "== 已有 ~/.lyzbot/config.toml，保持不动"
fi

# 7) doctor（best effort）
"$BIN" doctor || true

cat <<EOF

✅ 安装完成。下一步：
  lyzbot --version
  编辑 ~/.lyzbot/config.toml（model.api_key / [wecom] 或 [qq] 等）
  lyzbot service install --channel wecom     # 生成 LaunchAgent com.lyzbot.wecom 并启动
  lyzbot service status                      # state/pid
  日志: ~/Library/Logs/lyzbot/<name>.{out,err}.log
  改了配置或换了二进制后: launchctl kickstart -k gui/\$(id -u)/com.lyzbot.wecom
EOF
