#!/usr/bin/env python3
"""整树检查点（shadow-style checkpoint）：动态删除（find -delete / xargs rm / $() 展开 / 脚本内
循环删除）的回滚兜底（对齐 Hermes agent/checkpoints 的 shadow-git 思路，纯内容寻址实现，无 git 依赖）。

与逐路径 pre-image 快照（terminal_undo.py → snapshots/）互补：
- terminal_undo：删除前按「命令里能静态解析出的目标路径」备份 → 精确、便宜、只盖静态目标
- 本模块：删除类命令执行前对 cwd 整棵树做检查点 → 盖住动态目标，但受上限所限

存储：<data_dir>/checkpoints/
  objects/<sha[:2]>/<sha256hex>   内容寻址 blob（跨检查点/跨工作区去重）
  ck/<ts_millis>/manifest.json    {"ts", "workdir", "created", "truncated", "files": [{"p" 相对路径, "h" sha256, "s" 大小}]}
  state/<sha1(workdir)[:16]>.json {"workdir", "files": {rel: [mtime_ns, size, sha]}}  stat 缓存：
      mtime+size 未变 → 复用上次 hash，不重读文件（连续检查点近乎零成本）
限制：单文件 20MB / 总量 200MB / 文件数 20000（超限 truncated=true：恢复只补文件、不删多余）；
      保留最近 20 个检查点、对象库总量近似上限 2GB（超了丢最旧检查点）。
恢复：Rust 侧 src/checkpoint.rs（/rollback <ts> 或 lyzbot checkpoint restore <ts>）。
入口：snapshot_tree(cwd) -> ts 或 None（尽力而为，异常吞掉，绝不阻断命令执行）。
"""
import hashlib
import json
import re
import os
import tempfile
import time

MAX_FILE = 20 * 1024 * 1024
MAX_TOTAL = 200 * 1024 * 1024
MAX_FILES = 20000
KEEP = 20
MAX_STORE = 2 * 1024 * 1024 * 1024

# 对齐 Hermes agent/checkpoints DEFAULT_EXCLUDES（大/可再生/非用户资产）
EXCLUDED_DIRS = {
    "node_modules", "dist", "build", "target", "out", ".next", ".nuxt", "__pycache__",
    ".cache", ".pytest_cache", ".mypy_cache", ".ruff_cache", "coverage", ".venv", "venv",
    "env", ".git", ".hg", ".svn", ".worktrees", ".lyzbot", ".hermes", ".tox",
    "snapshots", "checkpoints",
}
EXCLUDED_FILE_SUFFIXES = (
    ".pyc", ".pyo", ".so", ".dylib", ".dll", ".o", ".a", ".jar", ".class", ".exe", ".obj",
    ".mp4", ".mov", ".mkv", ".avi", ".webm", ".mp3", ".wav", ".flac",
    ".zip", ".tar", ".gz", ".bz2", ".xz", ".7z", ".rar", ".iso", ".img",
    ".bam", ".bai", ".cram", ".vcf", ".bcf", ".fastq", ".fq", ".fasta", ".fa", ".sra",
)
EXCLUDED_FILES = {".coverage"}


_DESTRUCTIVE_RE = re.compile(
    r"(?i)(?:^|[\s;|&(`])(?:rm|rmdir|unlink|shred|del|erase|rd|remove-item|ri|deltree|srm|mv|truncate)\b"
    r"|\bfind\b[^\n;|&]*(?:\s-delete\b|\s-exec\b)"
    r"|\bxargs\b[^\n;|&]*\b(?:rm|rmdir|unlink|shred)\b"
    r"|os\.(?:remove|unlink|rmdir|rename|replace)\b|shutil\.(?:rmtree|move)\b|rmtree\(|\.unlink\(|rmSync|unlinkSync|Directory\.Delete"
    r"|Remove-Item\b|Set-Content\b|Out-File\b|>\s*[^&\s\d]"
)


def looks_destructive(cmd):
    """命令是否可能删/改文件（静态快照解析不到动态目标也要整树检查点兜底）"""
    return bool(_DESTRUCTIVE_RE.search(cmd or ""))


def _data_dir():
    prof = (os.environ.get("LYZBOT_PROFILE") or "").strip()
    base = (os.environ.get("LYZBOT_HOME") or "").strip() or os.path.join(os.path.expanduser("~"), ".lyzbot")
    if prof and prof != "default":
        base = os.path.join(base, "profiles", prof)
    return base


def root():
    return os.path.join(_data_dir(), "checkpoints")


def _excluded_file(name):
    if name in EXCLUDED_FILES:
        return True
    low = name.lower()
    return any(low.endswith(s) for s in EXCLUDED_FILE_SUFFIXES)


def _sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def _object_path(root_dir, sha):
    return os.path.join(root_dir, "objects", sha[:2], sha)


def _store_object(root_dir, sha, path):
    dst = _object_path(root_dir, sha)
    if os.path.exists(dst):
        return True
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = f"{dst}.tmp.{os.getpid()}"
    try:
        with open(path, "rb") as src, open(tmp, "wb") as out:
            while True:
                b = src.read(1024 * 1024)
                if not b:
                    break
                out.write(b)
        os.replace(tmp, dst)
        return True
    except OSError:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        return False


def _state_path(root_dir, workdir):
    key = hashlib.sha1(workdir.encode("utf-8", "replace")).hexdigest()[:16]
    return os.path.join(root_dir, "state", key + ".json")


def _load_state(root_dir, workdir):
    try:
        with open(_state_path(root_dir, workdir), "r", encoding="utf-8") as f:
            d = json.load(f)
        if d.get("workdir") == workdir and isinstance(d.get("files"), dict):
            return d["files"]
    except Exception:
        pass
    return {}


def _save_state(root_dir, workdir, files):
    p = _state_path(root_dir, workdir)
    try:
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w", encoding="utf-8") as f:
            json.dump({"workdir": workdir, "files": files}, f)
    except OSError:
        pass


def _ck_dirs(root_dir):
    ck = os.path.join(root_dir, "ck")
    try:
        names = [n for n in os.listdir(ck) if not n.startswith(".") and os.path.isdir(os.path.join(ck, n))]
    except OSError:
        return []
    names.sort()
    return [os.path.join(ck, n) for n in names]


def _prune(root_dir):
    dirs = _ck_dirs(root_dir)
    drop = dirs[:-KEEP] if len(dirs) > KEEP else []
    # 对象库近似体积上限：按 manifest 里文件大小求和（去重前近似），超了继续丢最旧
    def approx_size(d):
        try:
            with open(os.path.join(d, "manifest.json"), "r", encoding="utf-8") as f:
                m = json.load(f)
            return sum(e.get("s", 0) for e in m.get("files", []))
        except Exception:
            return 0
    keep = dirs[-KEEP:] if len(dirs) > KEEP else dirs
    total = sum(approx_size(d) for d in keep)
    while keep and total > MAX_STORE:
        old = keep.pop(0)
        total -= approx_size(old)
        drop.append(old)
    if not drop:
        return
    for d in drop:
        try:
            import shutil
            shutil.rmtree(d)
        except OSError:
            pass
    # GC：删掉不再被任何检查点引用的对象
    live = set()
    for d in _ck_dirs(root_dir):
        try:
            with open(os.path.join(d, "manifest.json"), "r", encoding="utf-8") as f:
                for e in json.load(f).get("files", []):
                    live.add(e.get("h"))
        except Exception:
            continue
    obj_root = os.path.join(root_dir, "objects")
    try:
        for sub in os.listdir(obj_root):
            subp = os.path.join(obj_root, sub)
            if not os.path.isdir(subp):
                continue
            for name in os.listdir(subp):
                if name not in live:
                    try:
                        os.unlink(os.path.join(subp, name))
                    except OSError:
                        pass
    except OSError:
        pass


def snapshot_tree(cwd, root_dir=None):
    """对 cwd 整棵树做检查点；返回 ts（字符串）或 None（被排除/空/失败）。尽力而为。"""
    try:
        cwd = os.path.normpath(os.path.abspath(cwd or os.getcwd()))
        root_dir = root_dir or root()
        if not os.path.isdir(cwd):
            return None
        rn = os.path.normpath(root_dir)
        if cwd == rn or cwd.startswith(rn + os.sep):
            return None
        home = os.path.normpath(os.path.expanduser("~"))
        if cwd == home:
            # 家目录整树太大且几乎全是无关目录：不整树快照（静态 pre-image 仍覆盖具体目标）
            return None
        prev = _load_state(root_dir, cwd)
        new_state = {}
        files = []
        nfile = 0
        total = 0
        truncated = False

        def walk(dirpath, rel):
            nonlocal nfile, total, truncated
            try:
                it = os.scandir(dirpath)
            except OSError:
                return
            with it:
                entries = list(it)
            for de in entries:
                if truncated:
                    return
                name = de.name
                r = f"{rel}/{name}" if rel else name
                try:
                    if de.is_symlink():
                        continue
                    if de.is_dir(follow_symlinks=False):
                        if name in EXCLUDED_DIRS:
                            continue
                        walk(de.path, r)
                        continue
                    if not de.is_file(follow_symlinks=False):
                        continue
                    if _excluded_file(name):
                        continue
                    st = de.stat(follow_symlinks=False)
                    size = st.st_size
                    if size > MAX_FILE:
                        continue
                    if nfile >= MAX_FILES or total + size > MAX_TOTAL:
                        truncated = True
                        return
                    key = (st.st_mtime_ns, size)
                    pv = prev.get(r)
                    if pv and pv[0] == key[0] and pv[1] == key[1] and pv[2]:
                        sha = pv[2]
                        if not os.path.exists(_object_path(root_dir, sha)):
                            sha = None
                    else:
                        sha = None
                    if sha is None:
                        sha = _sha256_file(de.path)
                        if not _store_object(root_dir, sha, de.path):
                            continue
                    files.append({"p": r, "h": sha, "s": size})
                    new_state[r] = [key[0], key[1], sha]
                    nfile += 1
                    total += size
                except OSError:
                    continue

        walk(cwd, "")
        if not files:
            return None
        ts = str(int(time.time() * 1000))
        ckdir = os.path.join(root_dir, "ck", ts)
        i = 0
        while os.path.exists(ckdir):
            i += 1
            if i > 100:
                return None
            ts = f"{int(time.time() * 1000)}-{i}"
            ckdir = os.path.join(root_dir, "ck", ts)
        os.makedirs(ckdir, exist_ok=True)
        manifest = {"ts": ts, "workdir": cwd, "created": int(time.time()), "truncated": truncated, "files": files}
        with open(os.path.join(ckdir, "manifest.json"), "w", encoding="utf-8") as f:
            json.dump(manifest, f, ensure_ascii=False)
        _save_state(root_dir, cwd, new_state)
        _prune(root_dir)
        return ts
    except Exception:
        return None


if __name__ == "__main__":
    import sys
    if len(sys.argv) >= 2 and sys.argv[1] == "snapshot":
        print(snapshot_tree(sys.argv[2] if len(sys.argv) > 2 else os.getcwd()) or "")
