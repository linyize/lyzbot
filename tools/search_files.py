#!/usr/bin/env python3
"""search_files: 内容搜索(rg) 或按文件名找文件。
args: {"pattern": "...", "path": "~"(可选), "target": "content"|"files"(默认content),
       "glob": "*.py"(可选), "limit": 50}
"""
import sys, json, subprocess, shutil


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    pattern = args.get("pattern", "")
    if not pattern:
        return {"type": "result", "ok": False, "text": "pattern 不能为空"}
    path = args.get("path") or os.path.expanduser("~")
    target = args.get("target") or "content"
    limit = max(1, min(int(args.get("limit") or 50), 200))
    rg = shutil.which("rg")
    if target == "files":
        if rg:
            cmd = [rg, "--files", "--glob", f"*{pattern}*", path] if args.get("glob") is None \
                else [rg, "--files", "--glob", args["glob"], path]
        else:
            cmd = ["find", path, "-name", f"*{pattern}*"]
        p = subprocess.run(cmd, capture_output=True, text=True)
        lines = [l for l in p.stdout.splitlines() if l.strip()]
        # rg --files 按名字过滤：pattern 为文件名关键词
        if rg and args.get("glob") is None:
            lines = [l for l in lines if pattern.lower() in l.rsplit("/", 1)[-1].lower()]
    else:
        if rg:
            cmd = [rg, "-n", "--no-heading", "--max-count", "5", pattern, path]
            if args.get("glob"):
                cmd += ["--glob", args["glob"]]
        else:
            cmd = ["grep", "-rn", pattern, path]
        p = subprocess.run(cmd, capture_output=True, text=True)
        lines = [l for l in p.stdout.splitlines() if l.strip()]
    if not lines:
        return {"type": "result", "ok": True, "text": "（无匹配）"}
    extra = f"\n…[共 {len(lines)} 条，仅显示前 {limit}]" if len(lines) > limit else ""
    return {"type": "result", "ok": True, "text": "\n".join(lines[:limit]) + extra}


print(json.dumps(main(), ensure_ascii=False))
