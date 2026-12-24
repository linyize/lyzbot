#!/usr/bin/env python3
"""极简 OpenAI 兼容 mock 服务端（SSE 流式），用于 lyzbot 自动化端到端测试。

用法: mock_openai.py <scenario.json> <request_log.jsonl> <port_file>
scenario.json: [ {"text": "..."} | {"tool": "name", "arguments": {...}, "id": "call_1"}, ... ]
每个 POST /chat/completions 消费一条脚本；耗尽后返回 500（测试应恰好用完）。
"""
import sys, json, http.server, threading

scenario = json.load(open(sys.argv[1]))
log_path = sys.argv[2]
port_file = sys.argv[3]
lock = threading.Lock()
idx = {"i": 0}


def sse_for(item):
    """把一条脚本转成 SSE 响应体"""
    lines = []
    if "tool_calls" in item:
        # 同轮多个工具调用（验证并行执行）
        calls = []
        for i, c in enumerate(item["tool_calls"]):
            calls.append({
                "index": i,
                "id": c.get("id", f"call_{i}"),
                "type": "function",
                "function": {"name": c["tool"], "arguments": json.dumps(c.get("arguments", {}), ensure_ascii=False)},
            })
        lines.append("data: " + json.dumps({"choices": [{"index": 0, "delta": {"tool_calls": calls}}]}, ensure_ascii=False))
        lines.append("")
        lines.append("data: [DONE]")
        lines.append("")
        lines.append("")
        return "\n".join(lines).encode()
    if "tool" in item:
        delta = {"tool_calls": [{
            "index": 0,
            "id": item.get("id", "call_1"),
            "type": "function",
            "function": {
                "name": item["tool"],
                "arguments": json.dumps(item.get("arguments", {}), ensure_ascii=False),
            },
        }]}
        lines.append("data: " + json.dumps({"choices": [{"index": 0, "delta": delta}]}, ensure_ascii=False))
        lines.append("")
    else:
        text = item.get("text", "")
        # 分两段发，验证客户端累积 delta.content
        mid = len(text) // 2
        for part in (text[:mid], text[mid:]):
            if part:
                lines.append("data: " + json.dumps({"choices": [{"index": 0, "delta": {"content": part}}]}, ensure_ascii=False))
                lines.append("")
    lines.append("data: [DONE]")
    lines.append("")
    lines.append("")
    return "\n".join(lines).encode()


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(n)
        # 只把 /chat/completions 当模型请求消费脚本；/api/show 等能力探测 POST 直接 404
        if "chat/completions" not in self.path:
            self.send_response(404)
            self.end_headers()
            self.wfile.write(b'{"error":"not found"}')
            return
        with lock:
            i = idx["i"]
            idx["i"] += 1
            rec = {"i": i, "path": self.path}
            try:
                body = json.loads(raw)
                rec["tools"] = [t["function"]["name"] for t in body.get("tools", [])]
                rec["last_user"] = [m.get("content") for m in body.get("messages", []) if m.get("role") == "user"][-1:]
                rec["messages"] = body.get("messages", [])
            except Exception as e:
                rec["error"] = str(e)
            with open(log_path, "a") as f:
                f.write(json.dumps(rec, ensure_ascii=False) + "\n")
            item = scenario[i] if i < len(scenario) else None
        if item is None:
            self.send_response(500)
            self.end_headers()
            self.wfile.write(b'{"error":"scenario exhausted"}')
            return
        # 自定义 HTTP 状态 + 响应头（如 429 + Retry-After，测试重试退避）
        if item.get("http_status"):
            self.send_response(item["http_status"])
            for k, v in (item.get("headers") or {}).items():
                self.send_header(k, v)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        # 非流式请求（如历史压缩）返回普通 JSON；流式返回 SSE
        try:
            stream_req = json.loads(raw).get("stream", False)
        except Exception:
            stream_req = True
        if not stream_req:
            body = json.dumps({"choices": [{"message": {"role": "assistant", "content": item.get("text", "")}}]}, ensure_ascii=False).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        body = sse_for(item)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
with open(port_file, "w") as f:
    f.write(str(srv.server_address[1]))
srv.serve_forever()
