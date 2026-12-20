#!/usr/bin/env python3
"""find_files: 在若干目录下按文件名/扩展名搜索文件。
协议: stdin 一行 JSON {"id":..., "args":{"keyword"?, "ext"?, "dirs"?, "max"?}} → stdout JSONL result
"""
import sys, os, json

req = json.loads(sys.stdin.readline())
args = req.get("args", {})
keyword = (args.get("keyword") or "").lower()
ext = (args.get("ext") or "").lower().lstrip(".")
import tempfile
dirs = args.get("dirs") or [os.path.expanduser("~"), tempfile.gettempdir()]
maxn = int(args.get("max") or 20)

SKIP = {".cache", ".git", ".config", ".local", ".hermes", ".lyzbot", "target",
        "node_modules", "__pycache__", ".venv", "venv", ".rustup", ".cargo", "snap"}

found = []
for root in dirs:
    root = os.path.expanduser(root)
    if not os.path.isdir(root):
        continue
    base_depth = root.rstrip("/").count("/")
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP and not d.startswith(".")]
        if dirpath.count("/") - base_depth >= 4:
            dirnames[:] = []
        for f in filenames:
            fe = f.rsplit(".", 1)[-1].lower() if "." in f else ""
            if ext and fe != ext:
                continue
            if keyword and keyword not in f.lower():
                continue
            found.append(os.path.join(dirpath, f))
            if len(found) >= 60:
                break
        if len(found) >= 60:
            break
    if len(found) >= 60:
        break

found = found[:maxn]
out_lines = []
for p in found:
    try:
        sz = os.path.getsize(p)
        out_lines.append(f"{p}\t{sz} 字节")
    except OSError:
        out_lines.append(p)
print(json.dumps({"type": "result", "ok": True,
                  "text": "\n".join(out_lines) if out_lines else "（未找到匹配文件）"},
                 ensure_ascii=False))
