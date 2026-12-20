#!/usr/bin/env python3
"""read_file: 带行号读取文本文件。args: {path, offset?=1, limit?=200}"""
import sys, json

MAX_CHARS = 60000


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    path = args.get("path", "")
    offset = max(1, int(args.get("offset") or 1))
    limit = max(1, min(int(args.get("limit") or 200), 2000))
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            lines = f.readlines()
    except FileNotFoundError:
        return {"type": "result", "ok": False, "text": f"文件不存在: {path}"}
    except IsADirectoryError:
        return {"type": "result", "ok": False, "text": f"是目录不是文件: {path}"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"读取失败: {e}"}
    total = len(lines)
    seg = lines[offset - 1: offset - 1 + limit]
    out = []
    used = 0
    for i, ln in enumerate(seg, start=offset):
        row = f"{i}|{ln.rstrip(chr(10))}"
        if used + len(row) > MAX_CHARS:
            out.append("…[输出超限，已截断；用 offset/limit 翻页]")
            break
        out.append(row)
        used += len(row)
    if not out:
        out = ["（offset 超出文件范围）"]
    out.append(f"[共 {total} 行]")
    return {"type": "result", "ok": True, "text": "\n".join(out)}


print(json.dumps(main(), ensure_ascii=False))
