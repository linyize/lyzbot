#!/usr/bin/env python3
"""cluster: 只读操作 lyzbot 组网（多服务器）—— 经本机 dashboard 的联机代理看别的节点。

前提：本机 dashboard 在跑（`lyzbot dashboard` 或 `lyzbot serve`，默认 http://127.0.0.1:8787），
本机 <data_dir>/dashboard_token 存在（dashboard 首次启动自动生成）。
节点链：空/local=本机；b=直连邻居；b:c=经 b 到 c（最多 3 跳），邻居登记在 <data_dir>/nodes.toml。

鉴权：$LYZBOT_DASHBOARD_TOKEN > <data_dir>/dashboard_token（data_dir = $LYZBOT_HOME 或 ~/.lyzbot，
      有 LYZBOT_PROFILE 时优先 profiles/<profile>/dashboard_token，回落根目录）。
地址：args.url > $LYZBOT_DASHBOARD_URL > http://127.0.0.1:8787。
只读：只调 GET 只读端点（status/sessions/messages/usage/cron/memory/subagents/profiles/nodes/logs/skills/tools）。
加节点/改 nodes.toml 等写操作请用 write_text_file 改文件，然后重启 dashboard 才生效。

args: {action, node?, session?, limit?, offset?, days?, unit?, lines?, profile?, path?, url?}
"""
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

MAX_CHARS = 55000
DEFAULT_URL = "http://127.0.0.1:8787"
NODE_CHAIN_RE = re.compile(r"^[A-Za-z0-9_-]{1,32}(:[A-Za-z0-9_-]{1,32}){0,2}$")  # 最多 3 跳
ALLOWED_PATHS = (
    "/api/status",
    "/api/sessions",
    "/api/usage",
    "/api/cron",
    "/api/memory",
    "/api/subagents",
    "/api/profiles",
    "/api/nodes",
    "/api/logs",
    "/api/skills",
    "/api/tools",
)
ACTIONS = (
    "nodes",
    "check",
    "status",
    "sessions",
    "messages",
    "usage",
    "cron",
    "memory",
    "subagents",
    "logs",
    "skills",
    "tools",
    "get",
)


def root_dir() -> Path:
    return Path(os.environ.get("LYZBOT_HOME") or (Path.home() / ".lyzbot"))


def data_dir() -> Path:
    base = root_dir()
    prof = (os.environ.get("LYZBOT_PROFILE") or "").strip()
    if prof and prof != "default":
        return base / "profiles" / prof
    return base


def find_token():
    """返回 (token, 来源)；找不到返回 ("", "")"""
    env = (os.environ.get("LYZBOT_DASHBOARD_TOKEN") or "").strip()
    if env:
        return env, "env LYZBOT_DASHBOARD_TOKEN"
    cands = [data_dir() / "dashboard_token"]
    if root_dir() / "dashboard_token" not in cands:
        cands.append(root_dir() / "dashboard_token")
    for p in cands:
        if p.is_file():
            t = p.read_text(encoding="utf-8", errors="replace").strip()
            if t:
                return t, str(p)
    return "", ""


def base_url(args):
    return str(args.get("url") or os.environ.get("LYZBOT_DASHBOARD_URL") or DEFAULT_URL).strip().rstrip("/")


def truncate(text: str, limit: int = MAX_CHARS) -> str:
    if len(text) <= limit:
        return text
    head = limit * 2 // 3
    tail = limit - head - 80
    return (
        text[:head]
        + f"\n…[输出过长 {len(text)} 字符，已裁剪；缩小参数或分页查]…\n"
        + text[-tail:]
    )


def fmt_ts_min(sec) -> str:
    """cron last_run：dashboard API 暴露 Unix 秒（0=从未运行）"""
    try:
        m = int(sec)
    except (TypeError, ValueError):
        return "—"
    if m <= 0:
        return "—"
    return fmt_ts(m)


def fmt_ts(ts) -> str:
    try:
        ts = int(ts)
    except (TypeError, ValueError):
        return "—"
    if ts <= 0:
        return "—"
    return time.strftime("%m-%d %H:%M", time.localtime(ts))


def api_get(base: str, path: str, token: str, params=None, timeout: float = 15.0):
    """返回 (status, body, err)；连接失败时 status=None"""
    qs = urllib.parse.urlencode({k: v for k, v in (params or {}).items() if v not in (None, "")})
    url = base + path + (("?" + qs) if qs else "")
    req = urllib.request.Request(url, headers={"Authorization": "Bearer " + token})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", "replace"), ""
    except urllib.error.HTTPError as e:
        body = ""
        try:
            body = e.read().decode("utf-8", "replace")
        except Exception:
            pass
        return e.code, body, f"HTTP {e.code}"
    except Exception as e:  # URLError / 超时等
        return None, "", str(e)


def err_text(body: str, fallback: str) -> str:
    try:
        v = json.loads(body)
        if isinstance(v, dict) and v.get("error"):
            return str(v["error"])
    except Exception:
        pass
    return (body or fallback).strip()[:300]


def fmt_node(node: str) -> str:
    return "本机" if node in ("", "local") else f"节点 {node}"


def fmt_status(node: str, v: dict) -> str:
    head = (
        f"[{fmt_node(node)}] profile={v.get('profile', 'default')} "
        f"{'⏸已暂停' if v.get('paused') else '▶运行中'} "
        f"写={'开' if v.get('write') else '关'} 多profile={'开' if v.get('all') else '关'}\n"
        f"model={v.get('model', '?')} 通道={','.join(v.get('channels') or []) or '无'} "
        f"消息={v.get('messages', '?')} 会话={v.get('sessions', '?')} "
        f"cron={v.get('cron_enabled', '?')}/{v.get('cron', '?')}启用 "
        f"子代理运行中={v.get('subagents_running', 0)} "
        f"工具={v.get('tools', '?')} 技能={v.get('skills', '?')} "
        f"DB={v.get('db_size_mb', 0):.2f}MB"
    )
    lines = [head]
    if v.get("db_error"):
        lines.append(f"⚠ db_error: {v['db_error']}")
    if v.get("config_error"):
        lines.append(f"⚠ config_error: {v['config_error']}")
    svc = v.get("services") or []
    if svc:
        lines.append(
            "服务: "
            + ", ".join(
                f"{s.get('unit')}={'✅' if s.get('running') else '❌'}{s.get('state', '')}" for s in svc
            )
        )
    return "\n".join(lines)


def fmt_sessions(v: dict) -> str:
    rows = v.get("sessions") or []
    if not rows:
        return "（无会话）"
    out = [f"共 {len(rows)} 个会话（按最近活跃排序）:"]
    for r in rows[:80]:
        prev = str(r.get("preview") or "").replace("\n", " ")[:80]
        out.append(f"- {r.get('session')} ({r.get('messages')} 条, 最后 {fmt_ts(r.get('last_ts'))}): {prev}")
    if len(rows) > 80:
        out.append(f"…还有 {len(rows) - 80} 个")
    return "\n".join(out)


def fmt_messages(v: dict, limit: int) -> str:
    rows = v.get("messages") or []
    out = [f"会话 {v.get('session')}（本次 {len(rows)} 条）:"]
    if v.get("summary"):
        out.append(f"[summary] {str(v['summary'])[:400]}")
    for m in rows:
        content = str(m.get("content") or "").replace("\r", "")
        if len(content) > 600:
            content = content[:600] + "…"
        out.append(f"[{m.get('id')}] {m.get('role')} {fmt_ts(m.get('ts'))}: {content}")
    return "\n".join(out)


def fmt_cron(v: dict) -> str:
    rows = v.get("cron") or []
    if not rows:
        return "（无定时任务）"
    out = []
    for c in rows:
        st = "启用" if c.get("enabled") else "停用"
        script = f" script={c['script']}" if c.get("script") else ""
        out.append(
            f"#{c.get('id')} [{st}] {c.get('cron')} target={c.get('target')}"
            f"{script} 上次={fmt_ts_min(c.get('last_run'))} prompt={str(c.get('prompt') or '')[:120]!r}"
        )
    return "\n".join(out)


def fmt_memory(v: dict) -> str:
    rows = v.get("memories") or []
    if not rows:
        return "（无记忆）"
    out = []
    for m in rows:
        out.append(f"#{m.get('id')} [{m.get('store', 'memory')}] {str(m.get('content') or '')[:400]}")
    return "\n".join(out)


def fmt_subagents(v: dict) -> str:
    rows = v.get("subagents") or []
    if not rows:
        return "（无子代理记录）"
    out = []
    for s in rows:
        out.append(
            f"- {s.get('id')} [{s.get('state')}] {fmt_ts(s.get('updated_at'))} "
            f"goal={str(s.get('goal') or '')[:100]!r} result={str(s.get('result') or '')[:200]!r}"
        )
    return "\n".join(out)


def fmt_usage(v: dict) -> str:
    days = v.get("days") or []
    sess = v.get("by_session") or []
    out = []
    if days:
        out.append("按天:")
        for d in days:
            out.append(f"- {d.get('day')}: prompt={d.get('prompt')} completion={d.get('completion')}")
    if sess:
        out.append("按会话:")
        for s in sess[:20]:
            out.append(f"- {s.get('session')}: prompt={s.get('prompt')} completion={s.get('completion')}")
    return "\n".join(out) or "（无用量数据）"


def fmt_skills(v: dict) -> str:
    rows = v.get("skills") or []
    if not rows:
        return "（无技能）"
    return "\n".join(
        f"- {s.get('name')}" + (f" [{s.get('category')}]" if s.get("category") else "") + f": {str(s.get('description') or '')[:120]}"
        for s in rows
    )


def fmt_tools(v: dict) -> str:
    rows = v.get("tools") or []
    if not rows:
        return "（无工具）"
    return "\n".join(
        f"- {t.get('name')}" + ("(需审批)" if t.get("needs_approval") else "") + ("(deferred)" if t.get("deferred") else "")
        + f": {str(t.get('description') or '')[:120]}"
        for t in rows
    )


def fmt_nodes(v: dict) -> str:
    rows = v.get("nodes") or []
    cluster = "已启用" if v.get("cluster") else "未启用（只列直连，不展开多跳）"
    out = [f"组网节点（cluster_token: {cluster}）:"]
    for n in rows:
        if n.get("local"):
            out.append("- 本机")
            continue
        chain = str(n.get("chain") or n.get("name") or "")
        hops = chain.split(":")
        label = n.get("name") or chain
        via = f"（经 {'→'.join(hops[:-1])}，链 {chain}）" if len(hops) > 1 else f"（链 {chain}）"
        out.append(f"- {label}{via} url={n.get('url', '')}")
    return "\n".join(out)


def do_check(base: str, token: str):
    """返回 (ok, text)"""
    code, body, err = api_get(base, "/api/nodes", token, {"tree": "1"})
    if code != 200:
        return False, f"❌ 取节点列表失败: {err_text(body, err)}"
    try:
        v = json.loads(body)
    except Exception:
        return False, f"❌ /api/nodes 返回非 JSON: {body[:200]}"
    rows = v.get("nodes") or []
    out = [f"节点巡检（cluster_token: {'启用' if v.get('cluster') else '未启用'}）:"]
    for n in rows:
        chain = "" if n.get("local") else str(n.get("chain") or n.get("name") or "")
        label = "本机" if n.get("local") else (n.get("name") or chain)
        params = {"node": chain} if chain else {}
        c2, b2, e2 = api_get(base, "/api/status", token, params, timeout=8.0)
        if c2 == 200:
            try:
                st = json.loads(b2)
                out.append(
                    f"✅ {label}" + (f"（链 {chain}）" if chain else "")
                    + f": model={st.get('model', '?')} 消息={st.get('messages', '?')} "
                    + f"cron={st.get('cron_enabled', '?')}/{st.get('cron', '?')} "
                    + f"{'⏸暂停' if st.get('paused') else '▶运行'}"
                )
            except Exception:
                out.append(f"⚠ {label}: 200 但非 JSON")
        else:
            out.append(f"❌ {label}" + (f"（链 {chain}）" if chain else "") + f": {err_text(b2, e2 or f'HTTP {c2}')}")
    return True, "\n".join(out)


def main(req):
    args = req.get("args") or {}
    action = str(args.get("action") or "").strip().lower()
    if action not in ACTIONS:
        return {"type": "result", "ok": False, "text": f"未知 action: {action!r}；可用: {', '.join(ACTIONS)}"}

    node = str(args.get("node") or "").strip()
    if node == "local":
        node = ""
    if node and not NODE_CHAIN_RE.match(node):
        return {
            "type": "result",
            "ok": False,
            "text": f"节点链非法: {node!r}（应形如 b 或 b:c，最多 3 跳，名字 [A-Za-z0-9_-] 1-32 字符）",
        }

    base = base_url(args)
    if not base.startswith("http://"):
        return {"type": "result", "ok": False, "text": f"url 必须是 http://（经本机隧道/回环）: {base!r}"}

    token, src = find_token()
    if not token:
        return {
            "type": "result",
            "ok": False,
            "text": (
                "找不到 dashboard_token（先启动 `lyzbot dashboard` 或 `lyzbot serve` 会自动生成 "
                f"<data_dir>/dashboard_token，候选路径: {data_dir() / 'dashboard_token'}；"
                "也可设环境变量 LYZBOT_DASHBOARD_TOKEN）"
            ),
        }

    if action == "nodes":
        code, body, err = api_get(base, "/api/nodes", token, {"tree": "1"})
        if code is None:
            return {
                "type": "result",
                "ok": False,
                "text": f"连不上本机 dashboard（{base}）: {err}\n先启动：lyzbot dashboard --bind 127.0.0.1:8787（或 lyzbot serve）",
            }
        if code != 200:
            return {"type": "result", "ok": False, "text": f"❌ /api/nodes HTTP {code}: {err_text(body, err)}"}
        try:
            return {"type": "result", "ok": True, "text": fmt_nodes(json.loads(body))}
        except Exception as e:
            return {"type": "result", "ok": False, "text": f"/api/nodes 返回非 JSON: {e}；{body[:200]}"}

    if action == "check":
        code, _, err = api_get(base, "/api/status", token, timeout=5.0)
        if code is None:
            return {
                "type": "result",
                "ok": False,
                "text": f"连不上本机 dashboard（{base}）: {err}\n先启动：lyzbot dashboard --bind 127.0.0.1:8787（或 lyzbot serve）",
            }
        okc, text = do_check(base, token)
        return {"type": "result", "ok": okc, "text": text}

    # 构造只读请求
    params = {}
    if node:
        params["node"] = node
    if args.get("profile"):
        params["profile"] = str(args["profile"])

    if action == "status":
        path = "/api/status"
    elif action == "sessions":
        path = "/api/sessions"
    elif action == "messages":
        session = str(args.get("session") or "").strip()
        if not session:
            return {"type": "result", "ok": False, "text": "action=messages 需要 session（先用 action=sessions 看有哪些）"}
        path = "/api/sessions/" + urllib.parse.quote(session, safe="") + "/messages"
        for k in ("limit", "offset"):
            if args.get(k) is not None:
                params[k] = args[k]
    elif action == "usage":
        path = "/api/usage"
        if args.get("days") is not None:
            params["days"] = args["days"]
    elif action == "cron":
        path = "/api/cron"
    elif action == "memory":
        path = "/api/memory"
    elif action == "subagents":
        path = "/api/subagents"
    elif action == "logs":
        path = "/api/logs"
        unit = str(args.get("unit") or "wecom").strip()
        if unit not in ("qq", "wecom", "weixin"):
            return {"type": "result", "ok": False, "text": f"unit 只允许 qq/wecom/weixin: {unit!r}"}
        params["unit"] = unit
        if args.get("lines") is not None:
            params["lines"] = args["lines"]
    elif action == "skills":
        path = "/api/skills"
    elif action == "tools":
        path = "/api/tools"
    elif action == "get":
        path = str(args.get("path") or "").strip()
        allowed = path in ALLOWED_PATHS or (
            path.startswith("/api/sessions/") and path.endswith("/messages") and ".." not in path
        )
        if not allowed:
            return {
                "type": "result",
                "ok": False,
                "text": f"get 只允许只读路径 {', '.join(ALLOWED_PATHS)}（或 /api/sessions/<key>/messages）: {path!r}",
            }
    else:  # pragma: no cover
        return {"type": "result", "ok": False, "text": f"未处理的 action: {action}"}

    t0 = time.time()
    code, body, err = api_get(base, path, token, params)
    dt = time.time() - t0
    if code is None:
        hint = "先启动：lyzbot dashboard --bind 127.0.0.1:8787（或 lyzbot serve）"
        if "timed out" in err.lower() or "timeout" in err.lower():
            hint = "（超时：远端节点可能不可达，多跳链每跳 5s）"
        return {"type": "result", "ok": False, "text": f"连不上本机 dashboard（{base}）: {err}\n{hint}"}
    if code != 200:
        return {
            "type": "result",
            "ok": False,
            "text": f"❌ {fmt_node(node)} {action}: HTTP {code} {err_text(body, err)}",
        }

    tag = f"[{fmt_node(node)} {action} {dt:.1f}s]" if node else f"[本机 {action} {dt:.1f}s]"
    try:
        if action == "get":
            try:
                text = json.dumps(json.loads(body), ensure_ascii=False, indent=1)
            except Exception:
                text = body
            return {"type": "result", "ok": True, "text": truncate(f"{tag}\n{text}")}
        if action == "logs":
            return {"type": "result", "ok": True, "text": truncate(f"{tag}\n{body.rstrip()}")}
        v = json.loads(body)
        if action == "status":
            text = fmt_status(node, v)
        elif action == "sessions":
            text = fmt_sessions(v)
        elif action == "messages":
            text = fmt_messages(v, 100)
        elif action == "cron":
            text = fmt_cron(v)
        elif action == "memory":
            text = fmt_memory(v)
        elif action == "subagents":
            text = fmt_subagents(v)
        elif action == "usage":
            text = fmt_usage(v)
        elif action == "skills":
            text = fmt_skills(v)
        elif action == "tools":
            text = fmt_tools(v)
        elif action == "logs":
            text = body.rstrip("\n")
        else:  # pragma: no cover
            text = body
        return {"type": "result", "ok": True, "text": truncate(f"{tag}\n{text}")}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"{tag} 解析失败: {e}；原始响应前 300 字: {body[:300]}"}


if __name__ == "__main__":
    line = sys.stdin.readline()
    try:
        req = json.loads(line) if line.strip() else {}
    except Exception:
        req = {}
    print(json.dumps(main(req), ensure_ascii=False))
