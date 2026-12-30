#!/usr/bin/env bash
# lyzbot macOS 升级脚本（源码构建路径；也可以在仓库里用 zip 里的 lyzbot 覆盖）
# 用法:
#   bash scripts/upgrade-macos.sh            # git pull? 不自动 pull；默认 cargo build --release 后安装
#   bash scripts/upgrade-macos.sh --no-build # 不重新编译，直接用 target/release/lyzbot
#   bash scripts/upgrade-macos.sh --service com.lyzbot.wecom   # 指定要重启的 LaunchAgent label
# 流程: 构建 → 新二进制校验/签名/就位（都在停服务之前，失败不影响线上）→ 停服务 → 原子替换 → 重启 LaunchAgent → --version 校验
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
  echo "此脚本仅用于 macOS（Linux 用 systemd，Windows 用 scripts/upgrade-windows.ps1）" >&2
  exit 1
fi

cd "$(dirname "$0")/.."
SERVICE="${SERVICE:-com.lyzbot.wecom}"
BIN="${LYZBOT_BIN:-$HOME/.local/bin/lyzbot}"
NO_BUILD=0
while [ $# -gt 0 ]; do
  case "$1" in
    --no-build) NO_BUILD=1; shift ;;
    --service) SERVICE="${2:?--service 需要 label}"; shift 2 ;;
    -h|--help) sed -n '2,9p' "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

SRC="target/release/lyzbot"
if [ "$NO_BUILD" = 0 ]; then
  echo "== cargo build --release（MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-12.0}）"
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.0}"
  cargo build --release
fi
[ -x "$SRC" ] || { echo "找不到 ${SRC}（先跑 cargo build --release，或去掉 --no-build）" >&2; exit 1; }
NEWVER="$("$SRC" --version 2>/dev/null || echo unknown)"
echo "== 新二进制: ${NEWVER}"

# 1) 准备新二进制（校验 + 去隔离 + 签名 + 放到同目录的 .new），全部在停服务之前完成
mkdir -p "$(dirname "$BIN")"
NEW="$BIN.new.$$"
trap 'rm -f "$NEW"' EXIT
cp -f "$SRC" "$NEW"
chmod 755 "$NEW"

xattr -d com.apple.quarantine "$NEW" 2>/dev/null || true
if command -v codesign >/dev/null 2>&1; then
  if codesign --force --options runtime --timestamp=none --sign - "$NEW" 2>/dev/null; then
    echo "== ad-hoc 签名完成"
  elif codesign --force --sign - "$NEW" 2>/dev/null; then
    echo "== ad-hoc 签名完成（无 hardened runtime）"
  else
    echo "⚠️ codesign 失败（不影响运行，但首次执行可能被 Gatekeeper 拦，需在系统设置里允许）"
  fi
  codesign --verify --verbose=1 "$NEW" 2>&1 | sed 's/^/   /' || true
else
  echo "⚠️ 未找到 codesign（需装 Xcode Command Line Tools: xcode-select --install）"
fi
[ -x "$NEW" ] || { echo "新二进制不可执行: ${NEW}" >&2; rm -f "$NEW"; exit 1; }
"$NEW" --version >/dev/null 2>&1 || true

# 2) 停服务（launchd 若在管；没有就跳过）
UID_NUM="$(id -u)"
WAS_RUNNING=0
if launchctl print "gui/${UID_NUM}/${SERVICE}" >/dev/null 2>&1; then
  echo "== 停 LaunchAgent ${SERVICE}"
  launchctl bootout "gui/${UID_NUM}/${SERVICE}" 2>/dev/null || true
  WAS_RUNNING=1
fi

# 3) 备份旧二进制并原子替换（rename 换 inode）
if [ -f "$BIN" ]; then
  BAK="$BIN.bak-$(date +%Y%m%d-%H%M%S)"
  cp -p "$BIN" "$BAK"
  echo "== 已备份旧二进制 → ${BAK}（回滚: cp '${BAK}' '${BIN}'）"
fi
mv -f "$NEW" "$BIN"

# 4) 重启服务
PLIST="$HOME/Library/LaunchAgents/${SERVICE}.plist"
if [ "$WAS_RUNNING" = 1 ] || [ -f "$PLIST" ]; then
  echo "== 重启 LaunchAgent ${SERVICE}"
  launchctl bootstrap "gui/${UID_NUM}" "$PLIST" 2>/dev/null || launchctl kickstart -k "gui/${UID_NUM}/${SERVICE}"
  sleep 2
  launchctl print "gui/${UID_NUM}/${SERVICE}" 2>/dev/null | grep -E '^\s*(state|pid) =' | sed 's/^/   /' || true
else
  echo "ℹ️ 没有 ${PLIST} —— 未装 LaunchAgent，跳过重启（可先跑: lyzbot service install --channel wecom）"
fi

# 5) 校验
echo "== 校验: $("$BIN" --version)"
echo "✅ 升级完成。建议再跑一次: lyzbot doctor"
