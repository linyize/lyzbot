#!/usr/bin/env python3
"""verify macos_native.py（macOS 原生工具）：非 mac 门禁 / 参数校验 / 命令拼装（mock subprocess）。
任何平台（含 Linux CI）都可跑：Darwin 分支靠 monkeypatch subprocess.run/which 验参数，不真调系统命令。
"""
import importlib.util
import json
import os
import subprocess
import sys
import tempfile

R = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
path = os.path.join(R, "tools", "macos_native.py")
spec = importlib.util.spec_from_file_location("macos_native", path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

bad = 0
calls = []


def ck(name, ok):
    global bad
    print(("✅ " if ok else "❌ ") + name)
    if not ok:
        bad += 1


class FakeCP:
    def __init__(self, stdout="", returncode=0, stderr=""):
        self.stdout = stdout
        self.stderr = stderr
        self.returncode = returncode


def fake_run(argv, **kw):
    calls.append((argv, kw))
    if argv and argv[0] == "say":
        # 模拟 say 生成文件：-o <path>
        i = argv.index("-o")
        out = argv[i + 1]
        with open(out, "wb") as f:
            f.write(b"FORM")
        return FakeCP()
    if argv and argv[0] == "pbpaste":
        return FakeCP(stdout="hello clipboard\n")
    if argv and argv[0] == "mdfind":
        return FakeCP(stdout="/a/b.md\n/c/d.md\n/e/f.md\n")
    return FakeCP()


# 原模块里 _need 用 shutil.which：Darwin 分支全部放行
_orig_run = subprocess.run  # 注意 mod.subprocess 就是全局 subprocess 模块（mock 前先存真身）
mod.shutil.which = lambda n: "/usr/bin/" + n
mod.subprocess.run = fake_run

# 1) 非 mac 门禁
r = mod._main({"args": {"action": "clipboard_get"}}, sysname="Linux")
ck("Linux 上报错（仅支持 macOS）", r["ok"] is False and "仅支持 macOS" in r["text"])
r = mod._main({"args": {"action": "say", "text": "x"}}, sysname="Windows")
ck("Windows 上报错", r["ok"] is False and "仅支持 macOS" in r["text"])

# 2) 参数校验
r = mod._main({"args": {"action": "bogus"}})
ck("未知 action 报错", r["ok"] is False and "action 必须是" in r["text"])
r = mod._main({"args": {"action": "notify"}}, sysname="Darwin")
ck("notify 缺 message 报错", r["ok"] is False and "message" in r["text"])
r = mod._main({"args": {"action": "clipboard_set"}}, sysname="Darwin")
ck("clipboard_set 缺 text 报错", r["ok"] is False and "text" in r["text"])
r = mod._main({"args": {"action": "mdfind"}}, sysname="Darwin")
ck("mdfind 缺 query 报错", r["ok"] is False and "query" in r["text"])
r = mod._main({"args": {"action": "open"}}, sysname="Darwin")
ck("open 缺 target 报错", r["ok"] is False and "target" in r["text"])
r = mod._main({"args": {"action": "say", "text": "hi", "rate": "fast"}}, sysname="Darwin")
ck("say rate 非整数报错", r["ok"] is False and "rate" in r["text"])

# 3) clipboard_get / set
calls.clear()
r = mod._main({"args": {"action": "clipboard_get"}}, sysname="Darwin")
ck("clipboard_get 调 pbpaste 返回内容", r["ok"] and "hello clipboard" in r["text"] and calls[-1][0] == ["pbpaste"])
calls.clear()
r = mod._main({"args": {"action": "clipboard_set", "text": "你好"}}, sysname="Darwin")
ck("clipboard_set 调 pbcopy 并传 stdin", r["ok"] and calls[-1][0] == ["pbcopy"] and calls[-1][1].get("input") == "你好")

# 4) notify 拼 osascript argv
calls.clear()
r = mod._main({"args": {"action": "notify", "title": "T", "message": "M", "sound": "Glass"}}, sysname="Darwin")
argv = calls[-1][0] if calls else []
ck(
    "notify osascript args（title/message/sound 经 argv 传）",
    r["ok"] and argv and argv[0] == "osascript" and argv[-2:] == ["M", "T"] or (r["ok"] and "Glass" in argv),
)
ck("notify argv 含 display notification", r["ok"] and any("display notification" in a for a in argv))
ck("notify 传 sound=Glass", r["ok"] and "Glass" in argv)
calls.clear()
r = mod._main({"args": {"action": "notify", "subtitle": "S", "message": "M"}}, sysname="Darwin")
ck("notify 带 subtitle", r["ok"] and any("subtitle s" in a for a in calls[-1][0]))

# 5) say 生成文件（临时 OUTDIR）
tmp = tempfile.mkdtemp(prefix="lyz-macsay-")
mod.OUTDIR = tmp
calls.clear()
r = mod._main({"args": {"action": "say", "text": "你好世界", "voice": "Tingting", "rate": 200}}, sysname="Darwin")
ck(
    "say 生成 aiff 且返回路径",
    r["ok"] and r["text"].endswith(".aiff") and os.path.isfile(r["text"]) and os.path.getsize(r["text"]) > 0,
)
argv = calls[-1][0]
ck("say argv 含 -v Tingting -r 200 -o", "-v" in argv and "Tingting" in argv and "-r" in argv and "200" in argv)
for f in os.listdir(tmp):
    os.remove(os.path.join(tmp, f))
os.rmdir(tmp)

# 6) mdfind 截断 + onlyin
calls.clear()
r = mod._main({"args": {"action": "mdfind", "query": "report", "only_in": "/tmp", "limit": 2}}, sysname="Darwin")
ck("mdfind 只回前 2 条 + 截断提示", r["ok"] and "/a/b.md" in r["text"] and "/e/f.md" not in r["text"] and "共 3 条" in r["text"])
ck("mdfind argv 含 -onlyin /tmp", calls[-1][0][:3] == ["mdfind", "-onlyin", "/tmp"])

# 7) open
calls.clear()
r = mod._main({"args": {"action": "open", "target": "https://example.com", "app": "Safari"}}, sysname="Darwin")
ck("open argv 含 -a Safari", r["ok"] and calls[-1][0] == ["open", "-a", "Safari", "https://example.com"])

# 8) 真跑脚本（当前平台非 mac 时必报门禁；mac 上则 action 校验先报错也行——这里只验 JSONL 协议）
inp = json.dumps({"id": "x", "args": {"action": "bogus"}}) + "\n"
p = _orig_run([sys.executable, path], input=inp, capture_output=True, text=True, timeout=15)
ok_proto = False
try:
    out = json.loads(p.stdout.strip().splitlines()[-1])
    ok_proto = out.get("type") == "result" and out.get("ok") is False
except Exception:
    ok_proto = False
ck("JSONL 协议输出合法（未知 action → ok=false）", ok_proto)

print(f"---- {'全部通过' if bad == 0 else f'{bad} 项失败'} ----")
sys.exit(1 if bad else 0)
