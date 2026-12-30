#!/usr/bin/env python3
"""execute_code: 用一段 Python 代码批量调用 lyzbot 工具（循环、过滤、聚合，避免把大输出全塞进上下文）。
args: {"code": "python 源码", "max_output": 8000(可选)}

代码里可用：
  tool("terminal", command="ls", timeout=20)   → 调用 ~/.lyzbot/tools/ 里注册的 JSON 工具，返回其 text（失败抛异常）
  标准库随意用（json/subprocess/os/re 等）。
用 print() 把要看的精简结果输出（超 max_output 截断返回）。

注意：只能调 JSON 工具（terminal/read_file/write_text_file/patch_file/search_files/find_files/web_search/web_fetch/voice_asr/vision_analyze 等），
不能调内置工具（send_media/ask_user/remember/skill_manage/cron_manage 要在外层直接调）。
"""
import io
import json
import os
import subprocess
import sys
from contextlib import redirect_stdout
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import _paths
TOOLS_DIR = os.path.join(_paths.data_dir(), "tools")


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    code = args.get("code", "")
    max_out = int(args.get("max_output") or 8000)
    if not code.strip():
        return {"type": "result", "ok": False, "text": "code 不能为空"}

    def tool(name, **kwargs):
        p = os.path.join(TOOLS_DIR, name + ".json")
        if not os.path.exists(p):
            raise RuntimeError(f"没有这个工具: {name}")
        spec = json.load(open(p))
        r = subprocess.run(spec["command"], input=json.dumps({"id": "x", "args": kwargs}) + "\n",
                           capture_output=True, text=True, timeout=290)
        lines = [l for l in (r.stdout or "").strip().splitlines() if l.strip()]
        if not lines:
            raise RuntimeError(f"工具 {name} 无输出: {(r.stderr or '')[:300]}")
        res = json.loads(lines[-1])
        if not res.get("ok", False):
            raise RuntimeError(res.get("text", f"工具 {name} 失败"))
        return res.get("text", "")

    ns = {"tool": tool, "__name__": "__main__"}
    buf = io.StringIO()
    try:
        with redirect_stdout(buf):
            exec(compile(code, "<execute_code>", "exec"), ns)
    except Exception as e:
        got = buf.getvalue()
        return {"type": "result", "ok": False, "text":
                f"{type(e).__name__}: {e}\n---- 异常前已 print ----\n{got[:3000]}"}
    out = buf.getvalue().rstrip("\n")
    if len(out) > max_out:
        out = out[:max_out] + f"\n…[输出超 {max_out} 字符，已截断]"
    return {"type": "result", "ok": True, "text": out or "（无 print 输出）"}


print(json.dumps(main(), ensure_ascii=False))
