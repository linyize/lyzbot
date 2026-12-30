#!/usr/bin/env bash
# terminal 删除/改写前快照（terminal_undo.py）+ Rust 侧 restore（kind=dir）端到端验证
#   - rm -rf 目录 → 目录内文件逐个备份，lyzbot snapshot restore 恢复旧内容
#   - 重定向新建文件 → existed=false，restore 时删除
#   - mv / sed -i 目标也进快照
#   - tools/terminal.py 执行 rm 后输出含「已快照」提示
#   - 隔离 HOME / LYZBOT_HOME，不碰真实 ~/.lyzbot
set -u
R="$(cd "$(dirname "$0")/.." && pwd)"
B="$R/target/release/lyzbot"
python3 - "$R" "$B" <<'PY'
import json, os, shutil, subprocess, sys, tempfile

ROOT, BIN = sys.argv[1], sys.argv[2]
fail = []
ok = 0


def check(label, cond, detail=""):
    global ok
    if cond:
        ok += 1
        print(f"✅ {label}")
    else:
        print(f"❌ {label} {detail}")
        fail.append(label)


tmp = tempfile.mkdtemp(prefix="lyzbot_undo_test_")
home = os.path.join(tmp, "home")
os.makedirs(home)
os.environ["HOME"] = home
os.environ["LYZBOT_HOME"] = os.path.join(home, ".lyzbot")
sys.path.insert(0, os.path.join(ROOT, "tools"))
import terminal_undo  # noqa: E402

wd = os.path.join(tmp, "work")
sub = os.path.join(wd, "sub")
os.makedirs(os.path.join(sub, "deep"))
with open(os.path.join(sub, "a.txt"), "w", encoding="utf-8") as f:
    f.write("旧A")
with open(os.path.join(sub, "deep", "b.txt"), "w", encoding="utf-8") as f:
    f.write("旧B")
c = os.path.join(wd, "c.txt")
with open(c, "w", encoding="utf-8") as f:
    f.write("旧C")

# 1) rm -rf 目录：目录 + 目录内每个文件都有条目
n = terminal_undo.snapshot_command("rm -rf sub", wd)
check("rm -rf sub 生成快照条目", n >= 3, f"n={n}")
sroot = os.path.join(os.environ["LYZBOT_HOME"], "snapshots")
snaps = [d for d in os.listdir(sroot) if not d.startswith(".")]
check("快照目录存在", len(snaps) == 1, str(snaps))
snap = os.path.join(sroot, snaps[0])
entries = json.load(open(os.path.join(snap, "manifest.json"), encoding="utf-8"))
kinds = {e["path"]: e for e in entries}
check("含 sub 目录条目 kind=dir", kinds.get(sub, {}).get("kind") == "dir", str(entries))
a = os.path.join(sub, "a.txt")
b = os.path.join(sub, "deep", "b.txt")
check("含 a.txt 备份", kinds.get(a, {}).get("existed") is True)
check("含 deep/b.txt 备份", kinds.get(b, {}).get("existed") is True)
blob = open(os.path.join(snap, kinds[a]["backup"]), "rb").read()
check("备份内容正确", blob == "旧A".encode())
shutil.rmtree(sub)  # 模拟 rm -rf sub
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("lyzbot snapshot restore 成功", r.returncode == 0, r.stdout + r.stderr)
check("目录恢复", os.path.isdir(sub))
check("a.txt 内容恢复", os.path.exists(a) and open(a, encoding="utf-8").read() == "旧A")
check("deep/b.txt 内容恢复", os.path.exists(b) and open(b, encoding="utf-8").read() == "旧B")

# 2) 重定向新建文件：existed=false → restore 删除
newf = os.path.join(wd, "new.txt")
n = terminal_undo.snapshot_command("echo hi > new.txt", wd)
check("重定向命令生成快照", n >= 1, f"n={n}")
snaps = sorted(d for d in os.listdir(sroot) if not d.startswith("."))
entries = json.load(open(os.path.join(sroot, snaps[-1], "manifest.json"), encoding="utf-8"))
check("重定向目标 existed=false", any(e["path"] == newf and e["existed"] is False for e in entries), str(entries))
open(newf, "w", encoding="utf-8").write("hi")
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("restore 删除新建文件", r.returncode == 0 and not os.path.exists(newf), r.stdout + r.stderr)

# 3) mv / sed -i 的目标也进快照
n = terminal_undo.snapshot_command("mv c.txt d.txt", wd)
check("mv 源文件进快照", n >= 1 and os.path.exists(os.path.join(sroot, sorted(x for x in os.listdir(sroot) if not x.startswith("."))[-1], "manifest.json")), f"n={n}")
n = terminal_undo.snapshot_command("sed -i 's/旧/新/' c.txt", wd)
check("sed -i 目标进快照", n >= 1, f"n={n}")

# 4) 只读命令不产生快照
n = terminal_undo.snapshot_command("ls -l && cat c.txt", wd)
check("只读命令不快照", n == 0, f"n={n}")
n = terminal_undo.snapshot_command("rm -rf /etc", wd)  # 受保护路径本就硬拒；以防万一也不快照整个系统
check("指向 /etc 的快照请求被忽略或仅少量条目", n == 0, f"n={n}")

# 5) terminal.py 端到端：rm -rf 后输出含「已快照」
p = subprocess.run(
    [sys.executable, os.path.join(ROOT, "tools", "terminal.py")],
    input=json.dumps({"args": {"command": "rm -rf sub", "cwd": wd}}),
    capture_output=True, text=True, timeout=60, env=dict(os.environ),
)
out = json.loads(p.stdout)
check("terminal.py 成功执行 rm", out.get("ok") is True, p.stdout + p.stderr)
check("输出含已快照提示", "已快照" in out.get("text", ""), out.get("text", "")[:200])
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("terminal rm 后可 /rollback 恢复", r.returncode == 0 and os.path.exists(a) and open(a, encoding="utf-8").read() == "旧A", r.stdout + r.stderr)

# 6) 脚本内删除快照：内联 python -c rmtree / bash -c rm -rf / 脚本文件
sub2 = os.path.join(wd, "sub2")
os.makedirs(sub2)
f2 = os.path.join(sub2, "c.txt")
open(f2, "w", encoding="utf-8").write("旧C2")
n = terminal_undo.snapshot_command("python3 -c \"import shutil; shutil.rmtree('sub2')\"", wd)
check("内联 python rmtree 生成快照", n >= 2, f"n={n}")
shutil.rmtree(sub2)
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("内联 rmtree 后可 /rollback 恢复", r.returncode == 0 and os.path.exists(f2) and open(f2, encoding="utf-8").read() == "旧C2", r.stdout + r.stderr)

sub3 = os.path.join(wd, "sub3")
os.makedirs(sub3)
f3 = os.path.join(sub3, "d.txt")
open(f3, "w", encoding="utf-8").write("旧D")
n = terminal_undo.snapshot_command("bash -c 'rm -rf sub3'", wd)
check("bash -c rm -rf 生成快照", n >= 2, f"n={n}")
shutil.rmtree(sub3)
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("bash -c 删除后可恢复", r.returncode == 0 and os.path.exists(f3) and open(f3, encoding="utf-8").read() == "旧D", r.stdout + r.stderr)

sub4 = os.path.join(wd, "sub4")
os.makedirs(sub4)
f4 = os.path.join(sub4, "e.txt")
open(f4, "w", encoding="utf-8").write("旧E")
delsc = os.path.join(wd, "del.py")
open(delsc, "w", encoding="utf-8").write("import shutil\nshutil.rmtree('sub4')\n")
n = terminal_undo.snapshot_command("python3 del.py", wd)
check("脚本文件内 rmtree 生成快照", n >= 2, f"n={n}")
shutil.rmtree(sub4)
r = subprocess.run([BIN, "snapshot", "restore"], env=dict(os.environ), capture_output=True, text=True, timeout=60)
check("脚本删除后可恢复", r.returncode == 0 and os.path.exists(f4) and open(f4, encoding="utf-8").read() == "旧E", r.stdout + r.stderr)

shutil.rmtree(tmp, ignore_errors=True)
print(f"通过 {ok} 项" + (f"，失败 {len(fail)} 项: {fail}" if fail else ""))
sys.exit(1 if fail else 0)
PY
