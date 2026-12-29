#!/usr/bin/env python3
"""独立冒烟测试 Python 工具（terminal/patch_file/write_text_file）；
read_file/find_files/search_files/web_search/ssh_exec/approve_echo/macos 已内置为 Rust（见 src/native_tools.rs 单测）"""
import json, subprocess, os, tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

def call(script, args):
    p = subprocess.run(["python3", os.path.join(ROOT, "tools", f"{script}.py")],
                       input=json.dumps({"args": args}), capture_output=True, text=True)
    return json.loads(p.stdout)

ok = True
def check(name, cond, detail=""):
    global ok
    print(("✅ " if cond else "❌ ") + name + ("" if cond else f"  -> {detail}"))
    if not cond: ok = False

# terminal
r = call("terminal", {"command": "echo hello && echo err >&2 && exit 3"})
check("terminal 输出+stderr+退出码", r["ok"] and "hello" in r["text"] and "[exit code 3]" in r["text"], r)
r = call("terminal", {"command": "true && sleep 5", "timeout": 1})
check("terminal 超时", not r["ok"] and "超时" in r["text"], r)

# patch_file（write_text_file 也会用到 _syntax）
tf = "/tmp/lyzbot_tooltest.txt"
open(tf, "w").write("line1\nline2\nline3\nline4\n")
r = call("patch_file", {"path": tf, "old_string": "line3", "new_string": "LINE-3"})
check("patch_file 替换", r["ok"] and "LINE-3" in open(tf).read(), r)
r = call("patch_file", {"path": tf, "old_string": "lineNOPE", "new_string": "x"})
check("patch_file 未命中报错", not r["ok"], r)
open(tf, "w").write("dup dup dup\n")
r = call("patch_file", {"path": tf, "old_string": "dup", "new_string": "D"})
check("patch_file 不唯一拒绝", not r["ok"] and "不唯一" in r["text"], r)
r = call("patch_file", {"path": tf, "old_string": "dup", "new_string": "D", "replace_all": True})
check("patch_file replace_all", r["ok"] and open(tf).read() == "D D D\n", r)

os.remove(tf)
print("=== 工具冒烟 " + ("全部通过 ===" if ok else "有失败 ==="))
exit(0 if ok else 1)
