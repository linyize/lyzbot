#!/usr/bin/env bash
# 验证模型自动适配：端点能力探测（llama-server /props → model_probe.json）+ 模型档位（weak/standard）
#   A. 本机端点 → 自动 weak：探测 n_ctx 落缓存、run 日志标 weak、status 显示 weak（本机端点）
#   B. 显式 tier="standard" 覆盖自动判定：status 显示 standard（config 指定）、run 不再标 weak
R="$(cd "$(dirname "$0")/.." && pwd)"
. "$R/tests/_compat.sh"
RH="$HOME"
B="$R"/target/release/lyzbot
T=$(mktemp -d); export HOME="$T"; unset LYZBOT_PROFILE LYZBOT_HOME
PIDS=""
cleanup(){ for p in $PIDS; do kill $p 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT INT TERM
mkdir -p "$T"/.lyzbot
PORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()")
# 迷你 mock：GET /props → n_ctx；POST /v1/chat/completions → 固定 SSE（非完成声明，不触发证据打回）
cat > "$T"/mock.py <<'EOF'
import sys, json, socketserver, http.server
port = int(sys.argv[1]); n_ctx = int(sys.argv[2])
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        if self.path == "/props":
            b = json.dumps({"default_generation_settings": {"n_ctx": n_ctx}}).encode()
            self.send_response(200); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
        else:
            self.send_response(404); self.end_headers()
    def do_POST(self):
        ln = int(self.headers.get("Content-Length", "0")); self.rfile.read(ln)
        if self.path == "/v1/chat/completions":
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
            line = "data: " + json.dumps({"choices":[{"index":0,"delta":{"content":"好的，收到"}}]}, ensure_ascii=False) + "\n\n"
            self.wfile.write(line.encode()); self.wfile.write(b"data: [DONE]\n\n"); self.wfile.flush()
        else:
            self.send_response(404); self.end_headers()
socketserver.TCPServer.allow_reuse_address = True
socketserver.TCPServer(("127.0.0.1", port), H).serve_forever()
EOF
python3 "$T"/mock.py $PORT 8192 >/dev/null 2>&1 &
PIDS="$PIDS $!"
sleep 0.5
cat > "$T"/.lyzbot/config.toml <<EOF
sandbox = "danger-full-access"

[model]
api_base = "http://127.0.0.1:$PORT/v1"
api_key = ""
model = "mock-local"
EOF
FAIL=0

# ---- A. 自动 weak + 探测 /props ----
out=$(env -u TMPDIR -u TEMP -u TMP timeout 60 "$B" chat "打个招呼" 2>&1)
if grep -q "模型档位 weak" <<<"$out"; then echo "✅ A1 本机端点自动判 weak，run 日志有「模型档位 weak」"; else echo "❌ A1 没看到 weak 档日志"; echo "$out" | tail -3; FAIL=1; fi
if python3 - "$T/.lyzbot/model_probe.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
e=[v for k,v in d.items() if "127.0.0.1" in k]
assert e and e[0]["context_window"]==8192 and e[0]["source"]=="props", d
PY
then echo "✅ A2 探测 llama-server /props：n_ctx=8192 落盘 model_probe.json（source=props）"; else echo "❌ A2 探测结果不对"; FAIL=1; fi
st=$(env -u TMPDIR -u TEMP -u TMP timeout 60 "$B" status 2>&1)
if grep -q "模型档位: weak（本机端点）" <<<"$st"; then echo "✅ A3 status 显示「模型档位: weak（本机端点）」"; else echo "❌ A3 status 档位不对"; echo "$st" | grep 档位; FAIL=1; fi

# ---- B. 显式 tier 覆盖 ----
cat > "$T"/.lyzbot/config.toml <<EOF
sandbox = "danger-full-access"

[model]
api_base = "http://127.0.0.1:$PORT/v1"
api_key = ""
model = "mock-local"
tier = "standard"
EOF
rm -f "$T"/.lyzbot/model_probe.json
out2=$(env -u TMPDIR -u TEMP -u TMP timeout 60 "$B" chat "再来一次" 2>&1)
if ! grep -q "模型档位 weak" <<<"$out2"; then echo "✅ B1 显式 tier=standard 覆盖自动判定（run 不再标 weak）"; else echo "❌ B1 仍判 weak"; FAIL=1; fi
st2=$(env -u TMPDIR -u TEMP -u TMP timeout 60 "$B" status 2>&1)
if grep -q "模型档位: standard（config 指定）" <<<"$st2"; then echo "✅ B2 status 显示「模型档位: standard（config 指定）」"; else echo "❌ B2 status 档位不对"; echo "$st2" | grep 档位; FAIL=1; fi
exit $FAIL
