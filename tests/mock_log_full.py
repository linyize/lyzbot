#!/usr/bin/env python3
import sys, json, http.server
scenario = json.load(open(sys.argv[1])); log_path = sys.argv[2]; port_file = sys.argv[3]
idx = {"i": 0}
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        # 只把 /chat/completions 当模型请求记录并消费脚本；/api/show 等能力探测 POST 直接 404
        if "chat/completions" not in self.path:
            self.send_response(404); self.end_headers(); self.wfile.write(b'{"error":"not found"}'); return
        i = idx["i"]; idx["i"] += 1
        body = json.loads(raw)
        sysmsg = [m.get("content") for m in body.get("messages", []) if m.get("role") == "system"]
        rec = {"i": i, "model": body.get("model"), "stream": body.get("stream"),
               "system": (sysmsg[0][:60000] if sysmsg else None),
               "last_user": [m.get("content") for m in body.get("messages", []) if m.get("role") == "user"][-1:]}
        with open(log_path, "a") as f: f.write(json.dumps(rec, ensure_ascii=False) + "\n")
        item = scenario[i] if i < len(scenario) else None
        if item is None:
            self.send_response(500); self.end_headers(); self.wfile.write(b'{"error":"exhausted"}'); return
        lines = ["data: " + json.dumps({"choices": [{"index": 0, "delta": {"content": item.get("text","")}}]}, ensure_ascii=False), "", "data: [DONE]", "", ""]
        b = "\n".join(lines).encode()
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
open(port_file, "w").write(str(srv.server_address[1]))
srv.serve_forever()
