#!/usr/bin/env python3
"""web_fetch: 抓取单个网页为正文（多级降级，适合搜索结果链接/被挡页面）。

降级链（前一级失败或正文过短就走下一级）：
  1) DeepSeek Fetch API（POST /v1/tools/fetch，按成功请求计费；有 api_key 才用）
  2) 直连 HTTP GET（Chrome UA）＋ HTML→文本（处理 403 之外的普通页面；不用付费 API）
  3) Playwright 真浏览器渲染（~/lyzbot/tools/browser.py；JS 渲染页 / 反爬简单页）
args: {url, render?（true=直接用 Playwright 渲染）, proxy?}  proxy 例 "http://127.0.0.1:7890"
"""
import sys, json, os, re, subprocess, urllib.request, urllib.error
from html.parser import HTMLParser
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

MAX_CHARS = 30000
BROWSER_PY = os.path.join(os.path.dirname(os.path.abspath(__file__)), "browser.py")
def _pick_venv_py():
    """渲染降级用的解释器：优先仓库 .venv-browser，其次当前解释器（已装 playwright 时也能用）"""
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    for cand in (
        os.path.join(root, ".venv-browser", "bin", "python"),
        os.path.join(root, ".venv-browser", "Scripts", "python.exe"),
    ):
        if os.path.exists(cand):
            return cand
    return sys.executable


VENV_PY = _pick_venv_py()
UA = ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) "
      "Chrome/126.0.0.0 Safari/537.36")


def load_cfg():
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import _paths
    p = _paths.config_path()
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


class TextExtractor(HTMLParser):
    SKIP = {"script", "style", "noscript", "template", "svg", "head"}
    BLOCK = {"p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6",
             "section", "article", "header", "footer", "blockquote", "pre", "td"}

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.skip = 0
        self.parts = []
        self.title = ""
        self.in_title = False

    def handle_starttag(self, tag, attrs):
        if tag == "title":
            self.in_title = True
        if tag in self.SKIP:
            self.skip += 1
        if tag in self.BLOCK:
            self.parts.append("\n")

    def handle_endtag(self, tag):
        if tag == "title":
            self.in_title = False
        if tag in self.SKIP and self.skip > 0:
            self.skip -= 1
        if tag in self.BLOCK:
            self.parts.append("\n")

    def handle_data(self, data):
        if self.in_title:
            self.title += data.strip()
            return
        if self.skip > 0:
            return
        if data.strip():
            self.parts.append(data)


def html_to_text(html):
    ex = TextExtractor()
    try:
        ex.feed(html)
    except Exception:
        pass
    txt = "".join(ex.parts)
    txt = re.sub(r"[ \t\r\f\v]+", " ", txt)
    txt = re.sub(r"\n\s*\n+", "\n\n", txt)
    return ex.title.strip(), txt.strip()


def fetch_deepseek(url):
    key, base = load_cfg()
    if not key:
        raise RuntimeError("没有 api_key，跳过 DeepSeek Fetch")
    r = urllib.request.Request(
        f"{base}/v1/tools/fetch",
        data=json.dumps({"url": url}).encode(),
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(r, timeout=60) as resp:
        data = json.loads(resp.read())
    title = data.get("title") or ""
    content = data.get("content") or ""
    if not content:
        raise RuntimeError("DeepSeek 返回空正文")
    return title, content


def fetch_http(url, proxy=None):
    handlers = [urllib.request.ProxyHandler({"http": proxy, "https": proxy})] if proxy else []
    opener = urllib.request.build_opener(*handlers)
    req = urllib.request.Request(url, headers={
        "User-Agent": UA,
        "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
        "Accept-Encoding": "identity",
    })
    with opener.open(req, timeout=20) as resp:
        raw = resp.read(3_000_000)
        ctype = resp.headers.get("Content-Type", "")
    charset = "utf-8"
    m = re.search(r"charset=([\w-]+)", ctype or "", re.I)
    if m:
        charset = m.group(1)
    else:
        head = raw[:4096].decode("ascii", "ignore")
        m = re.search(r'charset=["\']?([\w-]+)', head, re.I)
        if m:
            charset = m.group(1)
    try:
        html = raw.decode(charset, "replace")
    except LookupError:
        html = raw.decode("utf-8", "replace")
    if "json" in ctype.lower():
        return "", html[:MAX_CHARS]
    if "text/plain" in ctype.lower():
        return "", html.strip()[:MAX_CHARS]
    title, txt = html_to_text(html)
    return title, txt[:MAX_CHARS]


def fetch_render(url, proxy=None):
    if not os.path.exists(VENV_PY) or not os.path.exists(BROWSER_PY):
        raise RuntimeError("Playwright 环境不存在")
    args = {"steps": [
        {"action": "goto", "url": url, "wait_ms": 1200, "timeout_ms": 45000},
        {"action": "text"},
    ]}
    if proxy:
        args["proxy"] = proxy
    req = {"id": "web_fetch", "args": args}
    p = subprocess.run([VENV_PY, BROWSER_PY], input=json.dumps(req),
                       capture_output=True, text=True, timeout=120)
    text = ""
    for line in (p.stdout or "").splitlines():
        try:
            o = json.loads(line)
        except Exception:
            continue
        if o.get("type") == "result":
            if not o.get("ok"):
                raise RuntimeError(o.get("text", "渲染失败")[:300])
            text = o.get("text", "")
    if not text.strip():
        raise RuntimeError("渲染后无文本")
    # browser.py 的 text = 各步返回值拼接：去掉首行 "goto ... -> 'title' (url)" 样板
    lines = text.splitlines()
    if lines and lines[0].startswith("goto "):
        text = "\n".join(lines[1:])
    return "", text[:MAX_CHARS]


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    url = (args.get("url") or "").strip()
    proxy = (args.get("proxy") or "").strip() or None
    if not url:
        return {"type": "result", "ok": False, "text": "url 不能为空"}
    if not re.match(r"^https?://", url):
        return {"type": "result", "ok": False, "text": "url 必须以 http:// 或 https:// 开头"}
    stages = [("playwright 渲染", lambda: fetch_render(url, proxy)),
              ("DeepSeek Fetch", lambda: fetch_deepseek(url)),
              ("直连 HTTP", lambda: fetch_http(url, proxy))]
    if args.get("render"):
        order = stages
    else:
        order = [stages[1], stages[2], stages[0]]  # DeepSeek → HTTP → 渲染
    errors = []
    for name, fn in order:
        try:
            title, content = fn()
        except Exception as e:
            errors.append(f"{name}: {str(e).splitlines()[0][:200]}")
            continue
        content = (content or "").strip()
        # 正文太短且还有下一级可试 → 试下一级（记下短结果作兜底）
        if len(content) < 300 and name != order[-1][0]:
            if not errors or errors[-1].split(":")[0] != name:
                pass
            short = (name, title, content)
            errors.append(f"{name}: 正文过短({len(content)}字)，继续降级")
            try:
                for name2, fn2 in order[[n for n, _ in order].index(name) + 1:]:
                    t2, c2 = fn2()
                    c2 = (c2 or "").strip()
                    if len(c2) >= len(content):
                        name, title, content = name2, t2, c2
                        break
            except Exception as e2:
                errors.append(f"{str(e2).splitlines()[0][:200]}")
            break
        break
    else:
        return {"type": "result", "ok": False,
                "text": "抓取失败（所有降级方式都没拿到正文）：\n" + "\n".join(errors[:6])}
    if not content:
        return {"type": "result", "ok": False, "text": "抓取成功但无正文内容: " + " | ".join(errors[:4])}
    total = len(content)
    if total > MAX_CHARS:
        content = content[:MAX_CHARS // 2] + "\n\n…[正文超长已截断]…\n\n" + content[-MAX_CHARS // 2:]
    head = f"[{title}]\n" if title else ""
    note = "; ".join(e for e in errors if "过短" in e or "失败" in e)
    return {"type": "result", "ok": True,
            "text": f"{head}{content}\n\n[来源: {url} | 方式: {name} | 正文 {total} 字]"
                    + (f" | 备注: {note}" if note else "")}


print(json.dumps(main(), ensure_ascii=False))
