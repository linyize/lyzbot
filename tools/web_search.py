#!/usr/bin/env python3
"""web_search: DeepSeek 网页搜索 API (POST /v1/tools/search)。
args: {query, count?=10, need_content?=False, ori_question?}
"""
import sys, json, os, urllib.request

def load_cfg():
    p = os.path.expanduser("~/.lyzbot/config.toml")
    try:
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        import _toml as tomllib  # 3.11+ 走标准库，老版本走内置迷你解析器
        cfg = tomllib.load(open(p, "rb"))
        m = cfg.get("model", {})
        key = m.get("api_key") or os.environ.get("DEEPSEEK_API_KEY", "")
        base = (m.get("api_base") or "https://api.deepseek.com").rstrip("/")
    except Exception:
        key = os.environ.get("DEEPSEEK_API_KEY", "")
        base = "https://api.deepseek.com"
    if base.endswith("/v1"):
        base = base[:-3]
    return key, base

def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    query = (args.get("query") or "").strip()
    if not query:
        return {"type": "result", "ok": False, "text": "query 不能为空"}
    count = max(1, min(int(args.get("count") or 10), 50))
    need_content = bool(args.get("need_content", False))
    payload = {"query": query, "count": count}
    if need_content:
        payload["need_content"] = True
    if args.get("ori_question"):
        payload["ori_question"] = args["ori_question"]
    key, base = load_cfg()
    r = urllib.request.Request(
        f"{base}/v1/tools/search",
        data=json.dumps(payload).encode(),
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(r, timeout=60) as resp:
            data = json.loads(resp.read())
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", "replace")[:500]
        return {"type": "result", "ok": False, "text": f"搜索失败 HTTP {e.code}: {body}"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"搜索失败: {e}"}
    results = data.get("results") or []
    if not results:
        return {"type": "result", "ok": True, "text": "（无搜索结果）"}
    out = []
    for i, it in enumerate(results, 1):
        title = it.get("title") or "(无标题)"
        url = it.get("url") or ""
        snip = it.get("snippet") or it.get("summary") or ""
        date = it.get("date") or ""
        site = it.get("site_name") or ""
        body = it.get("content") or ""
        row = [f"{i}. {title}\n   {url}"]
        if site or date:
            row.append(f"   [{' | '.join(x for x in (site, date) if x)}]")
        if snip:
            row.append(f"   {snip}")
        if need_content and body:
            cap = 4000
            if len(body) > cap:
                body = body[:cap // 2] + "\n…[截断]\n" + body[-cap // 2:]
            row.append("   ---\n   " + body.replace("\n", "\n   "))
        out.append("\n".join(row))
    text = f"[搜索: {query} | {len(results)} 条]\n" + "\n\n".join(out)
    if len(text) > 30000:
        text = text[:15000] + "\n…[输出超限已截断，可调小 count 或关 need_content]…\n" + text[-15000:]
    return {"type": "result", "ok": True, "text": text}

print(json.dumps(main(), ensure_ascii=False))
