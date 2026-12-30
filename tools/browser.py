#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""lyzbot 工具：真·浏览器自动化（Playwright + 系统 Chrome，headless，持久 profile 保留登录态）。

协议（lyzbot JSON 工具协议）：
  stdin  {"id": "...", "args": { action|steps, ... }}
  stdout {"type":"progress","text":"..."}...
         {"type":"result","ok":true|false,"text":"..."}

args：
  action: goto|click|fill|type|press|scroll|wait|text|links|html|eval|screenshot|back|forward|reload
  或 steps: [{"action": "...", ...}, ...] 顺序执行
  - goto   {url, wait_ms=0, wait_selector?}
  - click  {selector}             CSS 或 text=按钮文字
  - fill   {selector, text}       清空后填入
  - type   {selector, text, enter?} 逐字输入，enter=true 回车
  - press  {key}                  如 Enter / Tab
  - scroll {times=1}              向下滚动 times 屏
  - wait   {ms} / wait_selector {selector, timeout_ms=15000}
  - text   {}                     页面可见文本（最多 8000 字）
  - links  {}                     页面链接列表（最多 40 条）
  - html   {selector?}            外/内层 HTML（最多 4000 字）
  - eval   {js}                   执行 JS 表达式，返回 JSON 化结果
  - screenshot {path, full_page?} 截图保存 png
  - back / forward / reload {}
公共可选：headless(default true), proxy("http://127.0.0.1:7890"), timeout_ms(default 30000),
  session("名字", 可选；每个 session 独立 profile 目录+锁，不同 session 可并行；default=原名)
注意：持久 profile（~/.lyzbot/browser_profile[_<session>]）首次运行约 10MB（Chromium 用户数据，保留登录态），
  每个 session 各占一份；不用了可整个删掉（下次运行自动重建，只丢浏览器登录态/缓存）。
"""
import sys, os, json, tempfile
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

try:  # POSIX 文件锁
    import fcntl

    def _lock_ex(f):
        fcntl.flock(f, fcntl.LOCK_EX)
except ImportError:  # Windows：msvcrt.locking 阻塞锁
    import msvcrt

    def _lock_ex(f):
        f.seek(0)
        try:
            msvcrt.locking(f.fileno(), msvcrt.LK_LOCK, 1)
        except Exception:
            pass

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import _paths
PROFILE_DIR = os.path.join(_paths.data_dir(), "browser_profile")
LOCK_FILE = os.path.join(tempfile.gettempdir(), "lyzbot_browser.lock")


def session_paths(name):
    """命名会话：各自独立的 profile 目录与锁文件（可并发）；default 沿用旧路径"""
    import re as _re
    n = (name or "").strip() or "default"
    if n == "default":
        return PROFILE_DIR, LOCK_FILE
    if not _re.fullmatch(r"[A-Za-z0-9_-]{1,32}", n):
        raise ValueError("session 名只能 [A-Za-z0-9_-]，≤32 字符")
    return (
        os.path.join(_paths.data_dir(), f"browser_profile_{n}"),
        os.path.join(tempfile.gettempdir(), f"lyzbot_browser_{n}.lock"),
    )


def emit(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def progress(t):
    emit({"type": "progress", "text": t})


def do_action(page, a, default_timeout):
    act = a.get("action", "")
    tmo = int(a.get("timeout_ms", default_timeout))
    if act == "goto":
        page.goto(a["url"], timeout=tmo, wait_until="domcontentloaded")
        if a.get("wait_selector"):
            page.wait_for_selector(a["wait_selector"], timeout=tmo)
        if a.get("wait_ms"):
            page.wait_for_timeout(int(a["wait_ms"]))
        return f"goto {a['url']} -> {page.title()!r} ({page.url})"
    if act == "click":
        page.click(a["selector"], timeout=tmo)
        page.wait_for_timeout(300)
        return f"click {a['selector']} ok ({page.title()!r} {page.url})"
    if act == "fill":
        page.fill(a["selector"], a.get("text", ""), timeout=tmo)
        return f"fill {a['selector']} ok"
    if act == "type":
        loc = page.locator(a["selector"]).first
        loc.click(timeout=tmo)
        loc.press_sequentially(a.get("text", ""))
        if a.get("enter"):
            loc.press("Enter")
            page.wait_for_timeout(800)
        return f"type {a['selector']} ok"
    if act == "press":
        page.keyboard.press(a["key"])
        page.wait_for_timeout(300)
        return f"press {a['key']} ok"
    if act == "scroll":
        for _ in range(int(a.get("times", 1))):
            page.mouse.wheel(0, 1600)
            page.wait_for_timeout(400)
        return f"scroll x{a.get('times',1)} ok"
    if act == "wait":
        page.wait_for_timeout(int(a.get("ms", 1000)))
        return "wait ok"
    if act == "wait_selector":
        page.wait_for_selector(a["selector"], timeout=tmo)
        return f"wait_selector {a['selector']} ok"
    if act == "text":
        return page.inner_text("body")[:8000]
    if act == "links":
        links = page.eval_on_selector_all(
            "a[href]",
            "els => els.map(e => ({t: (e.innerText||'').trim().slice(0,60), h: e.href}))",
        )
        seen, out = set(), []
        for l in links:
            if l["h"] not in seen and len(out) < 40:
                seen.add(l["h"])
                out.append(f"{l['t']} | {l['h']}")
        return "\n".join(out) or "(无链接)"
    if act == "html":
        if a.get("selector"):
            return page.inner_html(a["selector"], timeout=tmo)[:4000]
        return page.content()[:4000]
    if act == "eval":
        r = page.evaluate(a["js"])
        return json.dumps(r, ensure_ascii=False)[:8000]
    if act == "screenshot":
        path = a["path"]
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
        page.screenshot(path=path, full_page=bool(a.get("full_page")))
        return f"截图已保存: {path}"
    if act == "back":
        page.go_back(timeout=tmo)
        return f"back -> {page.url}"
    if act == "forward":
        page.go_forward(timeout=tmo)
        return f"forward -> {page.url}"
    if act == "reload":
        page.reload(timeout=tmo)
        return f"reload ok ({page.url})"
    raise ValueError(f"未知 action: {act}")


def main():
    line = sys.stdin.readline()
    req = json.loads(line)
    args = req.get("args", {})
    steps = args.get("steps")
    if not steps:
        steps = [args]
    headless = args.get("headless", True)
    proxy_url = args.get("proxy") or os.environ.get("LYZBOT_BROWSER_PROXY") or ""
    default_timeout = int(args.get("timeout_ms", 30000))
    try:
        profile_dir, lock_file = session_paths(args.get("session"))
    except ValueError as e:
        emit({"type": "result", "ok": False, "text": f"参数错误: {e}"})
        return

    # 同 session 内串行化（不同 session 各自独立 profile/锁，可并发）
    lockf = open(lock_file, "w")
    _lock_ex(lockf)

    try:
        from playwright.sync_api import sync_playwright
    except ImportError as e:
        return {"type": "result", "ok": False,
                "text": f"browser 需要 Playwright 但未安装（{e}）：先 `pip install playwright` 和 `playwright install chromium`（或装 Chrome）"}

    pw = sync_playwright().start()
    ctx = None
    try:
        kwargs = dict(
            user_data_dir=profile_dir,
            headless=headless,
            channel="chrome",
            args=["--no-sandbox", "--disable-dev-shm-usage"],
            viewport={"width": 1366, "height": 900},
        )
        if proxy_url:
            kwargs["proxy"] = {"server": proxy_url}
        ctx = pw.chromium.launch_persistent_context(**kwargs)
        page = ctx.pages[0] if ctx.pages else ctx.new_page()
        results = []
        for i, a in enumerate(steps, 1):
            if len(steps) > 1:
                progress(f"[{i}/{len(steps)}] {a.get('action','')} ...")
            results.append(str(do_action(page, a, default_timeout)))
        text = "\n".join(results)
        if len(text) > 16000:
            text = text[:16000] + f"\n...(截断，共 {len(text)} 字)"
        emit({"type": "result", "ok": True, "text": text})
    except Exception as e:
        msg = f"{type(e).__name__}: {str(e)[:1500]}"
        try:
            page_info = page.url if page else ""
        except Exception:
            page_info = ""
        emit({"type": "result", "ok": False, "text": f"浏览器操作失败: {msg} {page_info}"})
    finally:
        try:
            if ctx:
                ctx.close()
        except Exception:
            pass
        pw.stop()


if __name__ == "__main__":
    r = main()
    if isinstance(r, dict):
        emit(r)
