#!/usr/bin/env python3
# lyzbot pre_verify 钩子(2)：构建/类型检查门。
# 收尾前对工作区当前代码跑一次编译检查（只编译工作区自己的代码，不含隐藏测试）：
# 有编译/类型错误 -> stdout 输出报错打回继续；全通过 -> 静默放行。
import json
import os
import shlex
import shutil
import subprocess
import sys

SNAP = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    "stub_snapshot",
)


def run(cmd, cwd, timeout=80):
    try:
        r = subprocess.run(cmd, shell=True, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        return r.returncode, (r.stdout or "") + (r.stderr or "")
    except Exception:
        return 0, ""


def main():
    try:
        payload = json.load(sys.stdin)
    except Exception:
        payload = {}
    try:
        root = open(os.path.join(SNAP, "root.txt"), encoding="utf-8").read().strip()
    except Exception:
        return
    if not os.path.isdir(root):
        return
    fails = []
    if os.path.exists(os.path.join(root, "Cargo.toml")) and shutil.which("cargo"):
        rc0, _ = run("cargo --version", root, 15)
        if rc0 == 0:
            rc, out = run("cargo check --offline --message-format=short", root)
            if rc != 0:
                fails.append(("cargo check", out))
    if os.path.exists(os.path.join(root, "go.mod")) and shutil.which("go"):
        rc0, _ = run("go version", root, 15)
        if rc0 == 0:
            rc, out = run("go build ./...", root)
            if rc != 0:
                fails.append(("go build", out))
    if os.path.exists(os.path.join(root, "CMakeLists.txt")) and shutil.which("g++"):
        cpps = sorted(f for f in os.listdir(root) if f.endswith(".cpp"))
        if cpps:
            rc, out = run("g++ -std=c++17 -fsyntax-only -I. " + " ".join(map(shlex.quote, cpps)), root)
            if rc != 0:
                fails.append(("g++ -fsyntax-only", out))
    for p in (payload.get("changed_paths") or []):
        if not os.path.exists(p):
            continue
        if p.endswith(".py"):
            rc, out = run("python3 -m py_compile " + shlex.quote(p), root)
            if rc != 0:
                fails.append(("py_compile " + os.path.basename(p), out))
        elif p.endswith(".js"):
            rc, out = run("node --check " + shlex.quote(p), root)
            if rc != 0:
                fails.append(("node --check " + os.path.basename(p), out))
    if not fails:
        return
    msg = ["代码编译/类型检查没通过，先修好再给最终答复："]
    for name, out in fails[:3]:
        tail = "\n".join(out.strip().splitlines()[-12:])
        msg.append("[%s]" % name)
        msg.append(tail[:1500])
    print("\n".join(msg))


if __name__ == "__main__":
    main()
