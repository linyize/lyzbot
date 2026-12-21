#!/usr/bin/env python3
"""verify_cluster_tool: tools/cluster.py 的离线验证（mock dashboard HTTP 服务，不碰 ~/.lyzbot）。

覆盖：token 解析优先级（env/文件/profile 目录回落）、url 优先级（args/env）、
找不到 token / dashboard 不可达 / 401 / 500 / 200 非 JSON / 403 /
未知 action / stdin 非法 JSON / 非法节点链（超跳/超长/中文/非法字符）/ 3 跳链放行 / node=local / https 拒绝 /
nodes 树（多跳标签、cluster 开/关）/ check 巡检（含 502 节点、nodes 失败 → ok=false）/ 各 action 格式化 /
messages（缺 session、URL 编码往返、limit/offset 透传、summary）/ usage days 透传 /
logs（unit、lines 透传、超长裁剪、非法 unit）/ get 白名单（含 /api/sessions/<key>/messages、拒 ..）/
profile 透传 / 模板 JSON 合法。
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


def run_tool(args, home, extra_env=None, raw_input=None):
    env = dict(os.environ)
    env["LYZBOT_HOME"] = home
    env.pop("LYZBOT_PROFILE", None)
    env.pop("LYZBOT_DASHBOARD_URL", None)
    env.pop("LYZBOT_DASHBOARD_TOKEN", None)
    if extra_env:
        env.update(extra_env)
    p = subprocess.run(
        [sys.executable, TOOL],
        input=raw_input if raw_input is not None else json.dumps({"args": args}),
        capture_output=True,
        text=True,
        env=env,
        timeout=40,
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
        if u.path.startswith("/api/sessions/") and u.path.endswith("/messages"):
            key = urllib.parse.unquote(u.path[len("/api/sessions/") : -len("/messages")])
            lim = (q.get("limit") or ["100"])[0]
            off = (q.get("offset") or ["0"])[0]
            return self._send(
                200,
                json.dumps(
                    {
                        "session": key,
                        "messages": [
                            {"id": 1, "role": "user", "content": "hi", "ts": 100},
                            {"id": 2, "role": "assistant", "content": "yo", "ts": 101},
                        ],
                        "summary": f"limit={lim} offset={off}",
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
            days = (q.get("days") or ["30"])[0]
            return self._send(
                200,
                json.dumps(
                    {
                        "days": [{"day": f"2026-12-20(days={days})", "prompt": 10, "completion": 5}],
                        "by_session": [{"session": "qq:c2c:x", "prompt": 10, "completion": 5}],
                    }
                ),
            )
        if u.path == "/api/skills":
            return self._send(200, json.dumps({"skills": [{"name": "sk1", "category": "ops", "description": "d"}]}))
        if u.path == "/api/tools":
            return self._send(200, json.dumps({"tools": [{"name": "t1", "description": "d", "deferred": False, "needs_approval": True}]}))
        if u.path == "/api/logs":
            unit = (q.get("unit") or ["wecom"])[0]
            lines = (q.get("lines") or ["120"])[0]
            if lines == "999":
                return self._send(200, "x" * 60000, ctype="text/plain; charset=utf-8")
            return self._send(200, f"unit={unit} lines={lines}\nlog line 1\nlog line 2\n", ctype="text/plain; charset=utf-8")
        return self._send(404, json.dumps({"error": "not found"}))


def mk_server(handler_cls):
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def main():
    tmp = tempfile.mkdtemp(prefix="lyzbot-cluster-tool-")
    home = os.path.join(tmp, "home")
    os.makedirs(home)
    home_notok = os.path.join(tmp, "home-notok")
    os.makedirs(home_notok)
    home_prof = os.path.join(tmp, "home-prof")
    os.makedirs(os.path.join(home_prof, "profiles", "weixin"))
    home_prof_rootonly = os.path.join(tmp, "home-prof-root")
    os.makedirs(os.path.join(home_prof_rootonly, "profiles", "weixin"))

    srv, url = mk_server(Handler)

    # ---------- token / url 解析优先级 ----------
    r = run_tool({"action": "status", "url": url}, home_notok)
    check("缺 dashboard_token → 报错提示", not r["ok"] and "dashboard_token" in r["text"], r)

    with open(os.path.join(home, "dashboard_token"), "w") as f:
        f.write("wrong-file-token-000\n")
    r = run_tool({"action": "status", "url": url}, home, {"LYZBOT_DASHBOARD_TOKEN": TOKEN})
    check("env LYZBOT_DASHBOARD_TOKEN 优先于文件", r["ok"], r)
    with open(os.path.join(home, "dashboard_token"), "w") as f:
        f.write(TOKEN + "\n")

    with open(os.path.join(home_prof, "profiles", "weixin", "dashboard_token"), "w") as f:
        f.write(TOKEN + "\n")
    r = run_tool({"action": "status", "url": url}, home_prof, {"LYZBOT_PROFILE": "weixin"})
    check("LYZBOT_PROFILE → profiles/<p>/dashboard_token", r["ok"], r)

    with open(os.path.join(home_prof_rootonly, "dashboard_token"), "w") as f:
        f.write(TOKEN + "\n")
    r = run_tool({"action": "status", "url": url}, home_prof_rootonly, {"LYZBOT_PROFILE": "weixin"})
    check("profile 目录无 token → 回落根 data_dir", r["ok"], r)

    r = run_tool({"action": "status"}, home, {"LYZBOT_DASHBOARD_URL": url})
    check("env LYZBOT_DASHBOARD_URL 生效（不传 url）", r["ok"] and "model=m1" in r["text"], r)

    # ---------- 参数校验 ----------
    r = run_tool({"action": "nope", "url": url}, home)
    check("未知 action → 报错", not r["ok"] and "未知 action" in r["text"], r)
    r = run_tool(None, home, raw_input="not json at all\n")
    check("stdin 非法 JSON → 报未知 action（不崩）", not r["ok"] and "未知 action" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:..%2Fx", "url": url}, home)
    check("非法节点链 → 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:c:d:e", "url": url}, home)
    check("超 3 跳链 → 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "node": "a" * 33, "url": url}, home)
    check("节点名超长（33）→ 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "node": "中文", "url": url}, home)
    check("节点名中文 → 报错", not r["ok"] and "节点链非法" in r["text"], r)
    r = run_tool({"action": "status", "url": "https://x:1"}, home)
    check("https url → 报错（只认 http://）", not r["ok"] and "http://" in r["text"], r)
    r = run_tool({"action": "status", "url": url, "node": "local"}, home)
    check("node=local 等价本机", r["ok"] and "model=m1" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:c:d", "url": url}, home)
    check("3 跳链放行（到服务端）", r["ok"] and "节点 b:c:d" in r["text"] and "model=mx" in r["text"], r)

    # ---------- HTTP 错误面 ----------
    r = run_tool({"action": "status", "url": url}, home, {"LYZBOT_DASHBOARD_TOKEN": "wrong-token-000000"})
    check("错误 token → 401 提示", not r["ok"] and "401" in r["text"], r)

    class ErrHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            mode = self.path.split("?")[0].rsplit("/", 1)[-1]
            if mode == "status":
                body = json.dumps({"error": "boom"}).encode()
                self.send_response(500)
            elif mode == "cron":
                body = b"<html>oops</html>"
                self.send_response(200)
            else:
                body = json.dumps({"error": "nodes boom"}).encode()
                self.send_response(403)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    esrv, eurl = mk_server(ErrHandler)
    r = run_tool({"action": "status", "url": eurl}, home)
    check("500 → 报 HTTP 500 + error 原文", not r["ok"] and "500" in r["text"] and "boom" in r["text"], r)
    r = run_tool({"action": "cron", "url": eurl}, home)
    check("200 非 JSON → 解析失败提示", not r["ok"] and "解析失败" in r["text"], r)
    r = run_tool({"action": "check", "url": eurl}, home)
    check("check 的 /api/nodes 失败 → ok=false + 原文", not r["ok"] and "nodes boom" in r["text"], r)
    r = run_tool({"action": "nodes", "url": eurl}, home)
    check("nodes 403 → 报错原文", not r["ok"] and "403" in r["text"] and "nodes boom" in r["text"], r)
    esrv.shutdown()

    class NoClusterHandler(Handler):
        def do_GET(self):
            if self.path.split("?")[0] == "/api/nodes":
                return self._send(200, json.dumps({"nodes": [{"name": "local", "local": True, "url": "", "chain": ""}], "cluster": False}))
            return super().do_GET()

    nsrv, nurl = mk_server(NoClusterHandler)
    r = run_tool({"action": "nodes", "url": nurl}, home)
    check("nodes：cluster 未启用文案 + 仅本机", r["ok"] and "未启用" in r["text"] and "本机" in r["text"], r)
    nsrv.shutdown()

    # ---------- 正常路径 ----------
    r = run_tool({"action": "nodes", "url": url}, home)
    t = r["text"]
    check(
        "nodes：多跳标签 + cluster 状态",
        r["ok"] and "本机" in t and "cluster_token: 已启用" in t and "c（经 b，链 b:c）" in t and "dead（链 dead）" in t,
        t,
    )

    r = run_tool({"action": "check", "url": url}, home)
    t = r["text"]
    check(
        "check：可达 ✅ + 不可达 ❌",
        r["ok"] and "✅ 本机" in t and "✅ b" in t and "✅ c" in t and "❌ dead" in t and "不可达" in t,
        t,
    )

    r = run_tool({"action": "status", "url": url}, home)
    check("status 本机", r["ok"] and "model=m1" in r["text"] and "消息=2" in r["text"] and "lyzbot.service=✅" in r["text"], r)
    r = run_tool({"action": "status", "node": "b:c", "url": url}, home)
    check("status 多跳 b:c → m3", r["ok"] and "节点 b:c" in r["text"] and "model=m3" in r["text"], r)
    r = run_tool({"action": "status", "node": "dead", "url": url}, home)
    check("status 节点 502 → 报错原文", not r["ok"] and "502" in r["text"] and "不可达" in r["text"], r)
    r = run_tool({"action": "status", "profile": "work", "url": url}, home)
    check("profile 参数透传", r["ok"] and "profile=work" in r["text"], r)

    r = run_tool({"action": "sessions", "url": url}, home)
    check("sessions 列表", r["ok"] and "qq:c2c:x" in r["text"] and "hi" in r["text"], r)
    r = run_tool({"action": "messages", "session": "qq:c2c:x", "limit": 5, "offset": 1, "url": url}, home)
    check(
        "messages：session 编码 + limit/offset 透传",
        r["ok"] and "[1] user" in r["text"] and "yo" in r["text"] and "limit=5 offset=1" in r["text"],
        r,
    )
    r = run_tool({"action": "messages", "session": "wecom:single:u 中文", "url": url}, home)
    check("messages：含空格/中文 session 正确编码往返", r["ok"] and "wecom:single:u 中文" in r["text"], r)
    r = run_tool({"action": "messages", "url": url}, home)
    check("messages 缺 session → 报错", not r["ok"] and "session" in r["text"], r)

    r = run_tool({"action": "cron", "url": url}, home)
    check("cron 格式化", r["ok"] and "#1 [启用]" in r["text"] and "巡检" in r["text"], r)
    r = run_tool({"action": "memory", "url": url}, home)
    check("memory 格式化", r["ok"] and "#1 [user]" in r["text"] and "记忆A" in r["text"], r)
    r = run_tool({"action": "subagents", "url": url}, home)
    check("subagents 格式化", r["ok"] and "s1 [done]" in r["text"], r)
    r = run_tool({"action": "usage", "days": 7, "url": url}, home)
    check("usage 格式化 + days 透传", r["ok"] and "days=7" in r["text"], r)
    r = run_tool({"action": "skills", "url": url}, home)
    check("skills 格式化", r["ok"] and "sk1 [ops]" in r["text"], r)
    r = run_tool({"action": "tools", "url": url}, home)
    check("tools 格式化", r["ok"] and "t1(需审批)" in r["text"], r)
    r = run_tool({"action": "logs", "unit": "qq", "lines": 10, "url": url}, home)
    check("logs：unit/lines 透传 + 文本原样", r["ok"] and "unit=qq lines=10" in r["text"] and "log line 1" in r["text"], r)
    r = run_tool({"action": "logs", "unit": "qq", "lines": 999, "url": url}, home)
    check("logs 超长 → 裁剪标记", r["ok"] and "已裁剪" in r["text"] and len(r["text"]) < 60000, len(r.get("text", "")))
    r = run_tool({"action": "logs", "unit": "../x", "url": url}, home)
    check("logs 非法 unit → 报错", not r["ok"] and "unit" in r["text"], r)

    r = run_tool({"action": "get", "path": "/api/status", "url": url}, home)
    check("get 允许只读路径", r["ok"] and '"model": "m1"' in r["text"], r)
    r = run_tool({"action": "get", "path": "/api/sessions/qq%3Ac2c%3Ax/messages", "url": url}, home)
    check("get 允许 /api/sessions/<key>/messages", r["ok"] and '"session": "qq:c2c:x"' in r["text"], r)
    r = run_tool({"action": "get", "path": "/api/pause", "url": url}, home)
    check("get 拒绝非白名单路径", not r["ok"] and "只允许只读路径" in r["text"], r)
    r = run_tool({"action": "get", "path": "/api/sessions/../../x/messages", "url": url}, home)
    check("get 拒绝带 .. 的 session 路径", not r["ok"] and "只允许只读路径" in r["text"], r)

    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    dead_port = s.getsockname()[1]
    s.close()
    r = run_tool({"action": "status", "url": f"http://127.0.0.1:{dead_port}"}, home)
    check("dashboard 不可达 → 提示先启动", not r["ok"] and "连不上本机 dashboard" in r["text"] and "lyzbot dashboard" in r["text"], r)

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
