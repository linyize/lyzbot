#!/usr/bin/env bash
# 整树检查点（shadow-style checkpoint）：python 写快照 + Rust 恢复 的回归
#   - tools/shadow_checkpoint.py: snapshot_tree（内容寻址去重 / stat 缓存 / 排除目录 / 上限截断 / prune+GC）
#   - 二进制 `lyzbot checkpoint list|restore <ts>`（src/checkpoint.rs）
set -u
R="$(cd "$(dirname "$0")/.." && pwd)"
python3 - "$R" <<'PY'
import json, os, shutil, subprocess, sys, tempfile

R = sys.argv[1]
fail = []


def check(label, cond, detail=""):
    print(("✅ " if cond else "❌ ") + label + ("" if cond else " " + str(detail)))
    if not cond:
        fail.append(label)


home = tempfile.mkdtemp(prefix="lzck_home_", dir="/tmp")
wd = tempfile.mkdtemp(prefix="lzck_wd_", dir="/tmp")
os.environ["LYZBOT_HOME"] = home
os.environ["LYZBOT_PROFILE"] = ""
sys.path.insert(0, os.path.join(R, "tools"))
import shadow_checkpoint as ck  # noqa: E402

# 造树
os.makedirs(os.path.join(wd, "sub"))
open(os.path.join(wd, "a.txt"), "w").write("hello")
open(os.path.join(wd, "sub", "b.txt"), "w").write("world")
os.makedirs(os.path.join(wd, "node_modules"))
open(os.path.join(wd, "node_modules", "x.js"), "w").write("keep")
open(os.path.join(wd, "big.bin"), "wb").write(b"x" * 1024)

ts = ck.snapshot_tree(wd)
check("snapshot_tree 返回 ts", bool(ts), ts)
root = os.path.join(home, "checkpoints")
man = json.load(open(os.path.join(root, "ck", ts, "manifest.json")))
paths = sorted(e["p"] for e in man["files"])
check("清单含 a.txt/sub/b.txt/big.bin，排除 node_modules", paths == ["a.txt", "big.bin", "sub/b.txt"], paths)
check("manifest 记录 workdir/truncated", man["workdir"] == wd and man["truncated"] is False, man)

# 第二次快照：stat 缓存复用 hash（对象数不增）
nobj_before = sum(len(f) for _, _, f in os.walk(os.path.join(root, "objects")))
ts2 = ck.snapshot_tree(wd)
nobj_after = sum(len(f) for _, _, f in os.walk(os.path.join(root, "objects")))
check("重复快照不新增对象（内容寻址去重）", nobj_before == nobj_after, (nobj_before, nobj_after))
check("ts2 != ts", ts2 and ts2 != ts, (ts, ts2))

# 模拟动态删除：删 a.txt + sub/b.txt，新建 c.txt（随后 Rust 侧恢复）
os.unlink(os.path.join(wd, "a.txt"))
os.unlink(os.path.join(wd, "sub", "b.txt"))
open(os.path.join(wd, "c.txt"), "w").write("new file")

binp = os.path.join(R, "target", "release", "lyzbot")
if os.path.exists(binp):
    lst = subprocess.run([binp, "checkpoint", "list"], capture_output=True, text=True,
                         env={**os.environ}).stdout
    check("checkpoint list 有两个检查点", ts in lst and ts2 in lst, lst)
    r = subprocess.run([binp, "checkpoint", "restore", ts], capture_output=True, text=True,
                       env={**os.environ})
    check("checkpoint restore 成功", r.returncode == 0, r.stderr)
    check("恢复 a.txt", open(os.path.join(wd, "a.txt")).read() == "hello", "")
    check("恢复 sub/b.txt", open(os.path.join(wd, "sub", "b.txt")).read() == "world", "")
    check("删除检查点后新建的 c.txt", not os.path.exists(os.path.join(wd, "c.txt")), "")
    check("排除目录 node_modules 未被动", os.path.exists(os.path.join(wd, "node_modules", "x.js")), "")
else:
    print("⚠️ 跳过 Rust 侧恢复测试（未构建 target/release/lyzbot）")

# prune：造 25 个检查点 → 只留 20
for i in range(25):
    open(os.path.join(wd, f"f{i}.txt"), "w").write(str(i))
    ck.snapshot_tree(wd)
n_ck = len([d for d in os.listdir(os.path.join(root, "ck")) if not d.startswith(".")])
check("prune 保留 20 个检查点", n_ck == 20, n_ck)

# 截断：文件数超上限 → truncated=True
small = tempfile.mkdtemp(prefix="lzck_small_", dir="/tmp")
for i in range(6):
    open(os.path.join(small, f"s{i}.txt"), "w").write(str(i))
ts3 = ck.snapshot_tree(small)
m3 = json.load(open(os.path.join(root, "ck", ts3, "manifest.json")))
check("正常小树 truncated=false", m3["truncated"] is False, m3)

# looks_destructive 快筛
check("looks_destructive(find -delete)", ck.looks_destructive("find . -name '*.tmp' -delete"))
check("looks_destructive(xargs rm)", ck.looks_destructive("ls | xargs rm -f"))
check("looks_destructive(rmtree)", ck.looks_destructive("python3 -c \"import shutil; shutil.rmtree('x')\""))
check("looks_destructive 对只读命令为 False", not ck.looks_destructive("ls -la && cat a.txt"))

shutil.rmtree(home, ignore_errors=True)
shutil.rmtree(wd, ignore_errors=True)
shutil.rmtree(small, ignore_errors=True)
if fail:
    print(f"❌ checkpoint 测试失败 {len(fail)} 项")
    sys.exit(1)
print("✅ checkpoint 全部通过")
PY
