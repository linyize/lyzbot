#!/usr/bin/env python3
"""独立冒烟测试新加的 4 个工具（terminal/read_file/patch_file/search_files）"""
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

# read_file
tf = "/tmp/lyzbot_tooltest.txt"
open(tf, "w").write("line1\nline2\nline3\nline4\n")
r = call("read_file", {"path": tf, "offset": 2, "limit": 2})
check("read_file 行号+分页", "2|line2" in r["text"] and "3|line3" in r["text"] and "4|" not in r["text"], r)
r = call("read_file", {"path": "/nope/none"})
check("read_file 不存在报错", not r["ok"], r)

# patch_file
r = call("patch_file", {"path": tf, "old_string": "line3", "new_string": "LINE-3"})
check("patch_file 替换", r["ok"] and "LINE-3" in open(tf).read(), r)
r = call("patch_file", {"path": tf, "old_string": "lineNOPE", "new_string": "x"})
check("patch_file 未命中报错", not r["ok"], r)
open(tf, "w").write("dup dup dup\n")
r = call("patch_file", {"path": tf, "old_string": "dup", "new_string": "D"})
check("patch_file 不唯一拒绝", not r["ok"] and "不唯一" in r["text"], r)
r = call("patch_file", {"path": tf, "old_string": "dup", "new_string": "D", "replace_all": True})
check("patch_file replace_all", r["ok"] and open(tf).read() == "D D D\n", r)

# search_files
open("/tmp/lyzbot_s1.py", "w").write("# needle_xyz marker\nprint(1)\n")
r = call("search_files", {"pattern": "needle_xyz", "path": "/tmp", "glob": "*.py"})
check("search_files 内容搜索", "needle_xyz" in r["text"], r)
r = call("search_files", {"pattern": "lyzbot_s1", "path": "/tmp", "target": "files"})
check("search_files 文件名搜索", "lyzbot_s1.py" in r["text"], r)

os.remove(tf); os.remove("/tmp/lyzbot_s1.py")
print("=== 工具冒烟 " + ("全部通过 ===" if ok else "有失败 ==="))
exit(0 if ok else 1)
