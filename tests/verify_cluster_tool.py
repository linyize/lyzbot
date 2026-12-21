#!/usr/bin/env python3
"""verify_cluster_tool: tools/cluster.py 的离线验证（mock dashboard HTTP 服务，不碰 ~/.lyzbot）。

覆盖：找不到 token / dashboard 不可达 / 401 / 未知 action / 非法节点链 /
nodes 树（多跳标签+cluster 状态）/ check 巡检（含 502 节点）/ 各 action 的格式化 /
messages 缺 session / logs 非法 unit / get 白名单 / profile 参数透传 / 模板 JSON 合法。
"""
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TOOL = os.path.join(ROOT, "tools", "cluster.py")
TOKEN = "test-token-123456"
ok = True


def check(name, cond, detail=""):
    global ok
    print(("✅ " if cond else "❌ ") + name + ("" if cond else f"  -> {detail}"))
    if not cond:
        ok = False


def run_tool(args, home, extra_env=None):
    env = dict(os.environ)
    env["LYZBOT_HOME"] = home
    env.pop("LYZBOT_PROFILE", None)
    env.pop("LYZBOT_DASHBOARD_URL", None)
    env.pop("LYZBOT_DASHBOARD_TOKEN", None)
    if extra_env:
        env.update(extra_env)
    p = subprocess.run(
        [sys.executable, TOOL],
        input=json.dumps({"args": args}),
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    try:
        return json.loads(p.stdout.strip().splitlines()[-1])
    except Exception:
        return {"ok": False, "text": f"非 JSON 输出: stdout={p.stdout!r} stderr={p.stderr!r}"}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, body, ctype="application/json; charset=utf-8"):
        data = body.encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            return self._send(401, json.dumps({"error": "未授权"}))
        u = urllib.parse.urlparse(self.path)
        q = urllib.parse.parse_qs(u.query)
        node = (q.get("node") or [""])[0]
        prof = (q.get("profile") or [""])[0]

        if u.path == "/api/nodes":
            return self._send(
                200,
                json.dumps(
                    {
                        "nodes": [
                            {"name": "local", "local": True, "url": "", "chain": ""},
                            {"name": "b", "local": False, "url": "http://127.0.0.1:19999", "chain": "b"},
                            {"name": "c", "local": False, "url": "http://127.0.0.1:19998", "chain": "b:c"},
                            {"name": "dead", "local": False, "url": "http://127.0.0.1:1", "chain": "dead"},
                        ],
                        "cluster": True,
                    }
                ),
            )
        if node == "dead":
            return self._send(502, json.dumps({"error": "节点 dead 不可达: 连接 127.0.0.1:1 失败"}))
        model = {"": "m1", "b": "m2", "b:c": "m3"}.get(node, "mx")
        if u.path == "/api/status":
            return self._send(
                200,
                json.dumps(
                    {
                        "profile": prof or "default",
                        "paused": False,
                        "write": False,
                        "all": False,
                        "model": model,
                        "channels": ["qq"],
                        "messages": 2,
                        "sessions": 1,
                        "cron": 1,
                        "cron_enabled": 1,
                        "subagents_running": 0,
                        "db_size_mb": 0.15,
                        "tools": 3,
                        "skills": 2,
                        "services": [{"unit": "lyzbot.service", "running": True, "state": "active/running"}],
                    }
                ),
            )
        if u.path == "/api/sessions":
            return self._send(
                200,
                json.dumps({"sessions": [{"session": "qq:c2c:x", "messages": 2, "last_ts": 100, "preview": "hi"}]}),
            )
        if u.path == "/api/sessions/qq%3Ac2c%3Ax/messages":
            return self._send(
                200,
                json.dumps(
                    {
                        "session": "qq:c2c:x",
                        "messages": [
                            {"id": 1, "role": "user", "content": "hi", "ts": 100},
                            {"id": 2, "role": "assistant", "content": "yo", "ts": 101},
                        ],
                        "summary": "S",
                    }
                ),
            )
        if u.path == "/api/cron":
            return self._send(
                200,
                json.dumps({"cron": [{"id": 1, "cron": "0 9 * * *", "prompt": "巡检", "target": "local", "enabled": 1, "script": "x.py", "last_run": 0}]}),
            )
        if u.path == "/api/memory":
            return self._send(200, json.dumps({"memories": [{"id": 1, "store": "user", "content": "记忆A"}]}))
        if u.path == "/api/subagents":
            return self._send(
                200,
                json.dumps({"subagents": [{"id": "s1", "session": "qq:c2c:x", "goal": "G", "state": "done", "result": "R", "created_at": 1, "updated_at": 2}]}),
            )
        if u.path == "/api/usage":
            return self._send(
                200,
                json.dumps({"days": [{"day": "2026-12-20", "prompt": 10, "completion": 5}], "by_session": [{"session": "qq:c2c:x", "prompt": 10, "completion": 5}]}),
            )
        if u.path == "/api/skills":
            return self._send(200, json.dumps({"skills": [{"name": "sk1", "category": "ops", "description": "d"}]}))
        if u.path == "/api/tools":
            return self._send(200, json.dumps({"tools": [{"name": "t1", "description": "d", "deferred": False, "needs_approval": True}]}))
        if u.path == "/api/logs":
            return self._send(200, "log line 1\nlog line 2\n", ctype="text/plain; charset=utf-8")
        return self._send(404, json.dumps({"error": "not found"}))


def main():
    tmp = tempfile.mkdtemp(prefix="lyzbot-cluster-tool-")
    home = os.path.join(tmp, "home")
    os.makedirs(home)
    home_notok = os.path.join(tmp, "home-notok")
    os.makedirs(home_notok)

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{port}"

    # 找 token 失败
    r = run_tool({"action": "status", "url": url}, home_notok)
    check("缺 dashboard_token → 报错提示", not r["ok"] and "dashboard_token" in r["text"], r)

    with open(os.path.join(home, "dashboard_token"), "w") as f:
        f.write(TOKEN + "\n")

    # 参数校验
    r = run_tool({"action": "nope", "url": url}, home)
    check("未知 action → 报错", not r["ok"] and "未知 action" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:..%2Fx", "url": url}, home)
    check("非法节点链 → 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:c:d:e", "url": url}, home)
    check("超 3 跳链 → 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "url": "http://x:1"}, home)
    r2 = run_tool({"action": "status", "url": url}, home, {"LYZBOT_DASHBOARD_TOKEN": "wrong-token-000000"})
    check("错误 token → 401 提示", not r2["ok"] and "401" in r2["text"], r2)

    # nodes
    r = run_tool({"action": "nodes", "url": url}, home)
    t = r["text"]
    check(
        "nodes：多跳标签 + cluster 状态",
        r["ok"] and "本机" in t and "cluster_token: 已启用" in t and "c（经 b，链 b:c）" in t and "dead（链 dead）" in t,
        t,
    )

    # check：含 502 节点
    r = run_tool({"action": "check", "url": url}, home)
    t = r["text"]
    check(
        "check：可达 ✅ + 不可达 ❌",
        r["ok"] and "✅ 本机" in t and "✅ b" in t and "✅ c" in t and "❌ dead" in t and "不可达" in t,
        t,
    )

    # status 各节点 & profile 透传
    r = run_tool({"action": "status", "url": url}, home)
    check("status 本机", r["ok"] and "model=m1" in r["text"] and "消息=2" in r["text"] and "lyzbot.service=✅" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:c", "url": url}, home)
    check("status 多跳 b:c → m3", r["ok"] and "节点 b:c" in r["text"] and "model=m3" in r["text"], r)
    r = run_tool({"action": "status", "node": "dead", "url": url}, home)
    check("status 节点 502 → 报错原文", not r["ok"] and "502" in r["text"] and "不可达" in r["text"], r)
    r = run_tool({"action": "status", "profile": "work", "url": url}, home)
    check("profile 参数透传", r["ok"] and "profile=work" in r["text"], r)

    # sessions / messages
    r = run_tool({"action": "sessions", "url": url}, home)
    check("sessions 列表", r["ok"] and "qq:c2c:x" in r["text"] and "hi" in r["text"], r)
    r = run_tool({"action": "messages", "session": "qq:c2c:x", "limit": 5, "url": url}, home)
    check("messages 需 session 且自动 URL 编码", r["ok"] and "[1] user" in r["text"] and "yo" in r["text"], r)
    r = run_tool({"action": "messages", "url": url}, home)
    check("messages 缺 session → 报错", not r["ok"] and "session" in r["text"], r)

    # 其它 action 的格式化
    r = run_tool({"action": "cron", "url": url}, home)
    check("cron 格式化", r["ok"] and "#1 [启用]" in r["text"] and "巡检" in r["text"], r)
    r = run_tool({"action": "memory", "url": url}, home)
    check("memory 格式化", r["ok"] and "#1 [user]" in r["text"] and "记忆A" in r["text"], r)
    r = run_tool({"action": "subagents", "url": url}, home)
    check("subagents 格式化", r["ok"] and "s1 [done]" in r["text"], r)
    r = run_tool({"action": "usage", "days": 7, "url": url}, home)
    check("usage 格式化", r["ok"] and "2026-12-20" in r["text"], r)
    r = run_tool({"action": "skills", "url": url}, home)
    check("skills 格式化", r["ok"] and "sk1 [ops]" in r["text"], r)
    r = run_tool({"action": "tools", "url": url}, home)
    check("tools 格式化", r["ok"] and "t1(需审批)" in r["text"], r)
    r = run_tool({"action": "logs", "unit": "qq", "lines": 10, "url": url}, home)
    check("logs 返回文本", r["ok"] and "log line 1" in r["text"], r)
    r = run_tool({"action": "logs", "unit": "../x", "url": url}, home)
    check("logs 非法 unit → 报错", not r["ok"] and "unit" in r["text"], r)

    # get 白名单
    r = run_tool({"action": "get", "path": "/api/status", "url": url}, home)
    check("get 允许只读路径", r["ok"] and '"model": "m1"' in r["text"], r)
    r = run_tool({"action": "get", "path": "/api/pause", "url": url}, home)
    check("get 拒绝非白名单路径", not r["ok"] and "只允许只读路径" in r["text"], r)

    # dashboard 不可达
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    dead_port = s.getsockname()[1]
    s.close()
    r = run_tool({"action": "status", "url": f"http://127.0.0.1:{dead_port}"}, home)
    check("dashboard 不可达 → 提示先启动", not r["ok"] and "连不上本机 dashboard" in r["text"] and "lyzbot dashboard" in r["text"], r)

    # 模板 JSON 合法且字段齐全
    tpl = json.load(open(os.path.join(ROOT, "templates", "tools", "cluster.json"), encoding="utf-8"))
    check(
        "模板 JSON：name/command/needs_approval=false/action 枚举",
        tpl["name"] == "cluster"
        and tpl["command"] == ["{PYTHON}", "{LYZBOT_TOOLS}/cluster.py"]
        and tpl["needs_approval"] is False
        and "nodes" in tpl["input_schema"]["properties"]["action"]["enum"]
        and tpl["input_schema"]["required"] == ["action"],
    )

    srv.shutdown()
    shutil.rmtree(tmp, ignore_errors=True)
    print("✅ 全部通过" if ok else "❌ 有失败项")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
