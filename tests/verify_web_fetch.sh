#!/usr/bin/env bash
R="$(cd "$(dirname "$0")/.." && pwd)"
RH="$HOME"   # 真实 HOME（脚本后面会 export HOME=$T 隔离）
# 验证 web_fetch 多级降级：直连 HTTP / Playwright 渲染 / render=true / 报错
set -u
T=$(mktemp -d); export HOME="$T"
trap 'kill ${SP:-0} 2>/dev/null; rm -rf $T' EXIT
mkdir -p "$T"/site
python3 - "$T/site/plain.html" <<'PY'
import sys
body = "".join(f"<p>第 {i} 段：用于测试的正文内容，包含足够长度以通过 300 字阈值。</p>" for i in range(30))
open(sys.argv[1], "w", encoding="utf-8").write(
    f'<html><head><meta charset="utf-8"><title>测试页 Plain</title><style>.x{{color:red}}</style></head><body>{body}</body></html>')
PY
cat > "$T"/site/js.html <<'EOF'
<html><head><meta charset="utf-8"><title>JS 页</title></head><body>
<div id="app">loading...</div>
<script>
document.getElementById('app').textContent = 'JS 渲染完成：' + Array.from({length: 15}, (_, i) => '第' + i + '块动态内容模块，验证真浏览器渲染能拿到脚本注入的正文').join(' ');
</script>
</body></html>
EOF
python3 -m http.server 18767 --directory "$T"/site >/dev/null 2>&1 &
SP=$!
sleep 1
BASE=http://127.0.0.1:18767
call(){ echo "$1" | timeout 120 python3 "$R"/tools/web_fetch.py; }

OUT=$(call "{\"args\":{\"url\":\"$BASE/plain.html\"}}")
echo "$OUT" | grep -q '"ok": true' && echo "$OUT" | grep -q '方式: 直连 HTTP' && echo "$OUT" | grep -q '第 0 段' \
  && echo "✅ 普通页走 直连 HTTP 降级" || echo "❌ plain 异常: $OUT" | head -c 400

OUT=$(call "{\"args\":{\"url\":\"$BASE/js.html\"}}")
echo "$OUT" | grep -q '"ok": true' && echo "$OUT" | grep -q '方式: playwright 渲染' && echo "$OUT" | grep -q 'JS 渲染完成' \
  && echo "✅ JS 页降级到 Playwright 渲染" || echo "❌ js 异常: $OUT" | head -c 400

OUT=$(call "{\"args\":{\"url\":\"$BASE/plain.html\",\"render\":true}}")
echo "$OUT" | grep -q '方式: playwright 渲染' && echo "$OUT" | grep -q '第 0 段' \
  && echo "✅ render=true 直接走浏览器渲染" || echo "❌ render 异常: $OUT" | head -c 400

OUT=$(call '{"args":{"url":"ftp://x"}}')
echo "$OUT" | grep -q '"ok": false' && echo "✅ 非法 URL 报错" || echo "❌ 非法URL 异常: $OUT"
