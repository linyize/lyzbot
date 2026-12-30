#!/usr/bin/env bash
# macOS / 非 GNU 环境兼容垫片（幂等；在 verify 脚本里 `R=...` 之后 source 即可）
# 1) timeout：系统没有就造一个可执行 wrapper 放进 PATH（`env ... timeout` 也能找到，
#    因为 env 只查 PATH 不认 shell 函数）；gtimeout 可用时 wrapper 转调它，否则 perl alarm
if ! command -v timeout >/dev/null 2>&1; then
  _compat_td="$(mktemp -d)"
  if command -v gtimeout >/dev/null 2>&1; then
    cat > "$_compat_td/timeout" <<'SH'
#!/bin/sh
exec gtimeout "$@"
SH
  else
    cat > "$_compat_td/timeout" <<'SH'
#!/bin/sh
t=$1; shift
exec perl -e 'alarm shift; exec @ARGV or exit 127' "$t" "$@"
SH
  fi
  chmod +x "$_compat_td/timeout"
  PATH="$_compat_td:$PATH"
  export PATH
  unset _compat_td
  # 仍保留 shell 函数（不依赖 PATH 查找的调用）
  timeout() { command timeout "$@"; }
fi
# 2) 文件头插入一行（替代 GNU 专有的 sed -i '1i ...'）
prepend_line() {
  local line=$1 file=$2
  { printf '%s\n' "$line"; cat "$file"; } > "$file.tmp.$$" && mv "$file.tmp.$$" "$file"
}
# 3) N 分钟前的 "MM HH"（替代 GNU date -d '-N minutes'）
mins_ago_hm() {
  python3 - "$1" <<'PY'
import sys, datetime
d = datetime.datetime.now() - datetime.timedelta(minutes=int(sys.argv[1]))
print(d.strftime("%M %H"))
PY
}
