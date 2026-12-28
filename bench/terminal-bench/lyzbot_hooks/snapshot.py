#!/usr/bin/env python3
# configure 时在容器内跑：快照工作区原始源码到 ~/.lyzbot/stub_snapshot/files/
import os
import shutil

ROOT = os.getcwd()
DATA = os.path.join(os.path.expanduser("~"), ".lyzbot")
SNAP = os.path.join(DATA, "stub_snapshot")
FILES = os.path.join(SNAP, "files")

EXT2LANG = {".py": "py", ".go": "go", ".rs": "rs", ".h": "cpp", ".hpp": "cpp",
            ".hh": "cpp", ".cc": "cpp", ".cpp": "cpp", ".cxx": "cpp", ".c": "cpp",
            ".js": "js", ".ts": "js"}
SKIP_DIRS = {"node_modules", "target", "build", ".git", "__pycache__", ".venv", "venv", "dist"}

shutil.rmtree(FILES, ignore_errors=True)
n = 0
for dirpath, dirnames, filenames in os.walk(ROOT):
    dirnames[:] = [d for d in dirnames if not d.startswith(".") and d not in SKIP_DIRS]
    for fn in filenames:
        if os.path.splitext(fn)[1].lower() not in EXT2LANG:
            continue
        src = os.path.join(dirpath, fn)
        try:
            if os.path.getsize(src) > 512 * 1024:
                continue
            rel = os.path.relpath(src, ROOT)
            dst = os.path.join(FILES, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            with open(src, "rb") as f:
                data = f.read()
            with open(dst, "wb") as f:
                f.write(data)
            n += 1
        except Exception:
            pass
os.makedirs(SNAP, exist_ok=True)
with open(os.path.join(SNAP, "root.txt"), "w", encoding="utf-8") as f:
    f.write(ROOT)
print("stub_snapshot files:", n, "root:", ROOT)
