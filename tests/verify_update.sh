#!/usr/bin/env bash
# 验证自检版本 + 自升级（src/update.rs）：
#   --check 退出码 3 / 直连失败→镜像1 升级成功 / 备份 .prev + update_state.json /
#   --rollback / 坏 sha256 拒装 / 直连可用时不走镜像 / 无新版退出码 0
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"
unset LYZBOT_PROFILE LYZBOT_UPDATE_API_BASE LYZBOT_UPDATE_MIRRORS LYZBOT_UPDATE_CHECK_HOURS
MPID=
cleanup(){ [ -n "$MPID" ] && kill $MPID 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
pass=0; fail=0
ck(){ if eval "$2"; then echo "✅ $1"; pass=$((pass+1)); else echo "❌ $1"; fail=$((fail+1)); fi; }

"$B" init >/dev/null 2>&1

# 按平台+架构造「新版 9.9.9」假二进制 + 对应资产
BINNAME="lyzbot"
case "$(uname -s)" in
  Darwin)
    ASSET="lyzbot-macos-universal-9.9.9.zip"; DIRN="lyzbot-macos-universal" ;;
  MINGW*|MSYS*|CYGWIN*)
    case "$(uname -m)" in aarch64|arm64) ARCH=arm64 ;; *) ARCH=x64 ;; esac
    ASSET="lyzbot-windows-$ARCH-9.9.9.zip"; DIRN="lyzbot-windows-$ARCH"; BINNAME="lyzbot.exe" ;;
  *)
    case "$(uname -m)" in aarch64|arm64) ARCH=arm64 ;; *) ARCH=x64 ;; esac
    ASSET="lyzbot-linux-$ARCH-9.9.9.tar.gz"; DIRN="lyzbot-linux-$ARCH" ;;
esac
mkdir -p "$T/new/$DIRN"
cat > "$T/new/$DIRN/$BINNAME" <<'EOF'
#!/bin/sh
if [ "$1" = "--version" ]; then echo "lyzbot 9.9.9 (git deadbeef)"; else echo fake; fi
EOF
chmod +x "$T/new/$DIRN/$BINNAME"
# 工具脚本 + 模板（验证升级会同步 tools/*.py，templates/*.json 只补缺失）
mkdir -p "$T/new/$DIRN/tools" "$T/new/$DIRN/templates/tools"
echo "VERSION = 999" > "$T/new/$DIRN/tools/sync_probe.py"
echo '{"name":"new_tpl_probe"}' > "$T/new/$DIRN/templates/tools/new_tpl_probe.json"
echo '{"name":"custom_keep"}' > "$T/new/$DIRN/templates/tools/keep_tpl_probe.json"
mkdir -p "$T/.lyzbot/tools"
echo '{"name":"mine"}' > "$T/.lyzbot/tools/keep_tpl_probe.json"
echo "OLD = 1" > "$T/.lyzbot/tools/sync_probe.py"
ASSETFILE="$T/asset"
if [ "$(uname -s)" = Darwin ] || [ "$BINNAME" = "lyzbot.exe" ]; then
  # macOS 的 Info-ZIP 会给无扩展名输出自动追加 .zip，所以显式带后缀
  ASSETFILE="$T/asset.zip"
  (cd "$T/new" && zip -qr "$ASSETFILE" "$DIRN")
else
  tar -czf "$ASSETFILE" -C "$T/new" "$DIRN"
fi

mkdir -p "$T/.local/bin"
cp "$B" "$T/.local/bin/lyzbot"
OLDSHA=$(sha256sum "$T/.local/bin/lyzbot" | cut -d' ' -f1)
EXE="$T/.local/bin/lyzbot"

start_mock(){ # $1=portfile 其余 env 已设
  rm -f "$1"
  MOCK_ASSET="$ASSET" python3 "$R/tests/mock_update_server.py" "$ASSETFILE" "$1" >/dev/null 2>&1 &
  MPID=$!
  for i in $(seq 1 50); do [ -s "$1" ] && break; sleep 0.1; done
  PORT=$(cat "$1")
}
stop_mock(){ [ -n "$MPID" ] && kill "$MPID" 2>/dev/null; MPID=; }

# ───── 场景 1：--check（有新版 → 退出码 3）─────
MOCK_DIGEST=ok MOCK_DIRECT=dead MOCK_TAG=v9.9.9 start_mock "$T/port1"
export LYZBOT_UPDATE_API_BASE="http://127.0.0.1:$PORT"
export LYZBOT_UPDATE_MIRRORS="http://127.0.0.1:$PORT/mirror/{filename}"
OUT=$("$EXE" update --check 2>&1); RC=$?
ck "check 有新版退出码=3" "[ $RC -eq 3 ]"
ck "check 输出含 9.9.9" "echo \"\$OUT\" | grep -q '9.9.9'"

# ───── 场景 2：直连死 → 镜像1 升级成功 ─────
OUT=$("$EXE" update --yes 2>&1); RC=$?
ck "升级退出码 0" "[ $RC -eq 0 ]"
ck "走镜像1（直连失败回退）" "echo \"\$OUT\" | grep -q '镜像1'"
ck "新二进制 --version 是 9.9.9" "\"$EXE\" --version | grep -q '9.9.9'"
ck "旧版备份 .prev 存在且=旧内容" "[ -f \"$EXE.prev\" ] && [ \"\$(sha256sum \"$EXE.prev\" | cut -d' ' -f1)\" = \"$OLDSHA\" ]"
ck "update_state.json 记 to=9.9.9" "grep -q '\"to\": \"9.9.9\"' \"$T/.lyzbot/update_state.json\""
ck "升级会同步 tools/*.py（覆盖旧脚本）" "grep -q 'VERSION = 999' \"$T/.lyzbot/tools/sync_probe.py\""
ck "升级补齐缺失的 templates/tools/*.json" "[ -f \"$T/.lyzbot/tools/new_tpl_probe.json\" ]"
ck "已存在的工具 JSON 不被覆盖" "grep -q 'mine' \"$T/.lyzbot/tools/keep_tpl_probe.json\""

# ───── 场景 3：--rollback 回滚（真二进制 + 人造 .prev）─────
mkdir -p "$T/rb"
cp "$B" "$T/rb/lyzbot"
echo "PREV_CONTENT" > "$T/rb/lyzbot.prev"
"$T/rb/lyzbot" update --rollback >/dev/null 2>&1; RC=$?
ck "rollback 退出码 0" "[ $RC -eq 0 ]"
ck "rollback 后 exe 内容=prev" "grep -q PREV_CONTENT \"$T/rb/lyzbot\""
stop_mock
cp "$EXE.prev" "$EXE"   # 复原真二进制（假脚本不能再执行其它子命令）

# ───── 场景 4：坏 sha256 拒装（直连可用，但 digest 全 0）─────
MOCK_DIGEST=bad MOCK_DIRECT=live MOCK_TAG=v9.9.9 start_mock "$T/port2"
export LYZBOT_UPDATE_API_BASE="http://127.0.0.1:$PORT"
export LYZBOT_UPDATE_MIRRORS="http://127.0.0.1:$PORT/mirror/{filename}"
OUT=$("$EXE" update --yes 2>&1); RC=$?
ck "坏 sha 退出码非 0" "[ $RC -ne 0 ]"
ck "坏 sha 报校验失败" "echo \"\$OUT\" | grep -q 'sha256 校验失败'"
ck "坏 sha 不替换二进制" "[ \"\$(sha256sum \"$EXE\" | cut -d' ' -f1)\" = \"$OLDSHA\" ]"
stop_mock

# ───── 场景 5：直连可用时走直连（不走镜像）─────
MOCK_DIGEST=ok MOCK_DIRECT=live MOCK_TAG=v9.9.9 start_mock "$T/port3"
export LYZBOT_UPDATE_API_BASE="http://127.0.0.1:$PORT"
export LYZBOT_UPDATE_MIRRORS="http://127.0.0.1:1/dead/{filename}"
OUT=$("$EXE" update --yes 2>&1); RC=$?
ck "直连升级成功" "[ $RC -eq 0 ]"
ck "来源=直连" "echo \"\$OUT\" | grep -q '来源: 直连'"
ck "新二进制 9.9.9" "\"$EXE\" --version | grep -q '9.9.9'"
stop_mock
cp "$EXE.prev" "$EXE"   # 复原

# ───── 场景 6：无新版 → check 退出码 0 ─────
MOCK_DIGEST=ok MOCK_DIRECT=dead MOCK_TAG=v0.0.1 start_mock "$T/port4"
export LYZBOT_UPDATE_API_BASE="http://127.0.0.1:$PORT"
OUT=$("$EXE" update --check 2>&1); RC=$?
ck "无新版 check 退出码=0" "[ $RC -eq 0 ]"
ck "无新版输出含已是最新" "echo \"\$OUT\" | grep -q '已是最新'"
stop_mock

echo "---- $pass 通过 / $fail 失败 ----"
[ "$fail" -eq 0 ]
