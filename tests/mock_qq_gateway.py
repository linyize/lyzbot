#!/usr/bin/env python3
"""极简 QQ 开放平台 mock：HTTP(token/发消息) + WebSocket 网关(派发事件)。

用法: mock_qq_gateway.py <http_port> <ws_port> <events.json> <log.jsonl>
  - POST .../getAppAccessToken 或 /token → access_token
  - POST /v2/... 或其它路径 → 记入 log.jsonl 并返回成功
  - GET  /gateway → {"url": "ws://127.0.0.1:<port>/ws"}
  - WS   /ws: op10 hello → 等 identify(op2) → 发 READY → 按 events.json 依序派发 op0 事件
      events.json: [{"t":"C2C_MESSAGE_CREATE","d":{...},"delay":0.3}, ...]
"""
import asyncio, json, sys, threading, time, http.server

PORT = int(sys.argv[1])
WSPORT = int(sys.argv[2])
EVENTS = sys.argv[3]
LOG = sys.argv[4]
_lock = threading.Lock()


def rec(d):
    with _lock:
        with open(LOG, "a") as f:
            f.write(json.dumps(d, ensure_ascii=False) + "\n")


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, obj, code=200):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path == "/gateway":
            return self._json({"url": f"ws://127.0.0.1:{WSPORT}/ws"})
        self._json({"ok": True})

    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(n)
        if "getAppAccessToken" in self.path or self.path.endswith("/token"):
            return self._json({"access_token": "mock-token", "expires_in": 7200})
        try:
            body = json.loads(raw)
        except Exception:
            body = {}
        rec({"http": "POST", "path": self.path, "body": body})
        self._json({"id": "srv_" + str(int(time.time() * 1000))})

    def do_PUT(self):
        n = int(self.headers.get("Content-Length", 0))
        self.rfile.read(n)
        self._json({"ok": True})


def run_http():
    http.server.ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()


async def handler(ws):
    import websockets
    await ws.send(json.dumps({"op": 10, "d": {"heartbeat_interval": 30000}}))
    try:
        m = await asyncio.wait_for(ws.recv(), timeout=5)
    except Exception:
        return
    v = json.loads(m)
    if v.get("op") != 2:
        return
    rec({"ws": "identify", "shard": v.get("d", {}).get("shard")})
    await ws.send(json.dumps({"op": 0, "s": 1, "t": "READY", "d": {}}))
    events = json.load(open(EVENTS))
    s = 1
    for ev in events:
        d = ev.get("delay", 0)
        if d:
            await asyncio.sleep(d)
        s += 1
        await ws.send(json.dumps({"op": 0, "s": s, "t": ev["t"], "d": ev["d"]}, ensure_ascii=False))
    try:
        async for m in ws:
            v = json.loads(m)
            if v.get("op") == 1:
                await ws.send(json.dumps({"op": 11}))
    except Exception:
        pass


async def main():
    import websockets
    threading.Thread(target=run_http, daemon=True).start()
    async with websockets.serve(handler, "127.0.0.1", WSPORT):
        await asyncio.Future()


if __name__ == "__main__":
    asyncio.run(main())
