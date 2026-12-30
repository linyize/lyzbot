#!/usr/bin/env bash
# macOS / 非 GNU 环境兼容垫片（幂等；在 verify 脚本里 `R=...` 之后 source 即可）
# 1) timeout：系统没有就用 gtimeout（coreutils），再没有用 perl alarm（macOS 自带 perl）
if ! command -v timeout >/dev/null 2>&1; then
  if command -v gtimeout >/dev/null 2>&1; then
    timeout() { gtimeout "$@"; }
  else
    timeout() { local t=$1; shift; perl -e 'alarm shift; exec @ARGV or exit 127' "$t" "$@"; }
  fi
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
