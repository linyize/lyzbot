#!/usr/bin/env python3
"""terminal 删除/改写前快照（P1）：让 rm/mv/truncate/sed -i/重定向 也能 /rollback 恢复。

与 write_text_file / patch_file 共用同一 snapshots 目录和 manifest 格式（src/snapshot.rs 读取）：
  <data_dir>/snapshots/<ts_millis>/{manifest.json, files/<n>.bin}
manifest 条目：{"path": 绝对路径, "existed": bool, "backup": "files/n.bin"|"", "kind": "file"|"dir"}
- kind=dir 条目（existed=true）：恢复时重建目录；目录里的每个文件另有自己的 kind=file 条目。
- 删除类动词（rm/mv/truncate）只记录「已存在」的路径；重定向目标不存在时记 existed=false
  （恢复 = 删除新建文件，语义与写文件工具一致）。
- 上限：单文件 20MB / 总量 200MB / 文件数 20000，超限跳过（快照是尽力而为的兜底，不阻断执行）。
- 入口 snapshot_command(cmd, cwd) -> 条目数；任何异常都吞掉（快照失败不影响命令执行）。
"""
import json
import os
import re
import tempfile
import time

import terminal_guard as g

MAX_FILE = 20 * 1024 * 1024
MAX_TOTAL = 200 * 1024 * 1024
MAX_FILES = 20000
KEEP = 20

_DEL_VERBS = {"rm", "rmdir", "unlink", "shred", "del", "erase", "rd", "remove-item", "ri", "deltree", "srm"}
_REDIR_RE = re.compile(r">{1,2}\s*(?:\"([^\"\n]+)\"|'([^'\n]+)'|([^\s;&|<>()]+))")
# 内联代码/脚本正文里的删除语境（出现才去抽取路径字面量）
_INLINE_DEL_WORDS = re.compile(
    r"(?i)(?:rmtree|os\.remove|os\.unlink|os\.rmdir|\.unlink\(|rmSync|unlinkSync|Remove-Item|Directory\.Delete"
    r"|\brm\s+-[a-z]*[rf]|\brd\s+/s|\bdel\s+/[sq]|\brmdir\s+/s)"
)
_PATH_LIT_RE = re.compile(r"'([^'\n]{1,300})'|\"([^\"\n]{1,300})\"")
_PATH_SHAPE_RE = re.compile(r"(?i)^(?:~?/|\.{1,2}/|[a-z]:[\\/])")


def _inline_literal_paths(text):
    """从内联代码/脚本正文里抽「删除语境下的路径字面量」（只取看起来像路径的；不存在/不在范围会被后续过滤）"""
    if not _INLINE_DEL_WORDS.search(text):
        return []
    out = []
    for m in g._API_CALL.finditer(text):
        out.append(m.group(1))
    for m in _PATH_LIT_RE.finditer(text):
        lit = (m.group(1) or m.group(2) or "").strip()
        if lit and _PATH_SHAPE_RE.match(lit) and " " not in lit and len(lit) <= 200:
            out.append(lit)
    return out


def _snap_root():
    prof = (os.environ.get("LYZBOT_PROFILE") or "").strip()
    base = (os.environ.get("LYZBOT_HOME") or "").strip() or os.path.join(os.path.expanduser("~"), ".lyzbot")
    if prof and prof != "default":
        base = os.path.join(base, "profiles", prof)
    return os.path.join(base, "snapshots")


def _collect_targets(cmd, cwd):
    """从命令里抽可能被删/改的本地路径 → (paths, redirect_paths)。
    只做静态抽取：认识的删除/写入动词 + 段内重定向；解析不出的宁可漏也不误报（快照失败不拦命令）。"""
    paths, redirects = [], []
    for seg in g._split_segments(cmd):
        seg = seg.strip()
        if not seg:
            continue
        toks = g._shell_tokens(seg)
        ci = g._cmd_index(toks) if toks else None
        if ci is not None:
            base = g._base_name(toks[ci])
            args = toks[ci + 1:]
            if base in _DEL_VERBS or base in ("mv", "truncate"):
                # PowerShell -WhatIf 预览不执行
                if any(t.lower() in ("-whatif", "-whatif:true", "-whatif:$true") for t in args):
                    continue
                for t in args:
                    if t.lower() == "-whatif" or t.lower() == "-whatif:true" or t.lower() == "-whatif:$true":
                        continue
                    if t.startswith("-") or g._CMD_FLAG.match(t) or t in (".", "./"):
                        continue
                    paths.append(t)
            elif base in ("sed", "gsed", "perl", "ruby"):
                if any(re.match(r"(?i)^(?:-[A-Za-z]*i|--in-place)", t) for t in args):
                    for t in args:
                        if t.startswith("-"):
                            continue
                        paths.append(t)
        for m in _REDIR_RE.finditer(seg):
            p = m.group(1) or m.group(2) or m.group(3)
            if p:
                redirects.append(p)
    return paths, redirects


def _inline_and_script_paths(cmd, cwd):
    """内联解释器代码（python -c / node -e / bash -c / powershell -Command…）与命令引用的脚本文件
    内容里的删除目标 —— 让「脚本内删除」也能用 /rollback 恢复（相对路径按脚本所在目录解析）。"""
    out = []
    for seg in g._split_segments(cmd):
        seg = seg.strip()
        if seg:
            out += _inline_literal_paths(seg)
            # bash -c '…' / powershell -Command '…' / eval '…' 的载荷：当命令再解析一遍
            toks = g._shell_tokens(seg)
            ci = g._cmd_index(toks) if toks else None
            if ci is not None:
                base = g._base_name(toks[ci])
                args = toks[ci + 1:]
                payload = None
                if base == "eval" and args:
                    payload = args[0]
                elif base in ("bash", "sh", "zsh", "dash", "ksh", "powershell", "pwsh", "cmd"):
                    for i2, t in enumerate(args):
                        if t in ("-c", "-Command", "--command") and i2 + 1 < len(args):
                            payload = args[i2 + 1]
                            break
                if payload:
                    p2, _ = _collect_targets(payload, cwd)
                    out += p2 + _inline_literal_paths(payload)
    for sp in g._script_paths(cmd)[:8]:
        if sp.startswith("~"):
            cands = [os.path.expanduser(sp)]
        elif os.path.isabs(sp) or re.match(r"^[A-Za-z]:[\\/]", sp):
            cands = [sp]
        else:
            cands = [os.path.join(cwd, sp)]
        for cand in cands:
            try:
                if os.path.isfile(cand) and os.path.getsize(cand) <= 1024 * 1024:
                    with open(cand, "r", encoding="utf-8", errors="replace") as f:
                        body = f.read(200000)
                    base_dir = os.path.dirname(os.path.abspath(cand)) or cwd
                    sub_paths, _ = _collect_targets(body, base_dir)
                    out += sub_paths + _inline_literal_paths(body)
                    break
            except OSError:
                continue
    return out


def _usable(p, root):
    """过滤掉不能快照的：空、设备汇、通配符、快照目录自己、/proc /dev 之类伪文件系统"""
    if not p or p == "-" or g._is_dev_sink(p):
        return False
    if any(c in p for c in "*?[]"):
        return False
    if p == "/" or p.startswith(("/proc", "/sys", "/dev")):
        return False
    if p == root or p.startswith(root + os.sep):
        return False
    return True


def _in_scope(p, cwd, home):
    """只快照用户可写范围（cwd / 家目录 / 临时目录）内的路径；系统目录交给守卫硬拒，不在快照里碰"""
    bounds = [cwd, home, "/tmp", tempfile.gettempdir()]
    for b in bounds:
        if not b:
            continue
        b = os.path.normpath(b)
        if p == b or p.startswith(b + os.sep):
            return True
    return False


def _new_snap_dir(root):
    os.makedirs(root, exist_ok=True)
    ts = int(time.time() * 1000)
    d = os.path.join(root, str(ts))
    i = 0
    while os.path.isdir(d):
        i += 1
        if i > 100:
            return None
        d = os.path.join(root, f"{ts}-{i}")
    os.makedirs(os.path.join(d, "files"))
    return d


def _prune(root):
    try:
        dirs = sorted(
            (x for x in os.listdir(root) if not x.startswith(".") and os.path.isdir(os.path.join(root, x)))
        )
        for old in dirs[:-KEEP] if len(dirs) > KEEP else []:
            for dp, dn, fn in os.walk(os.path.join(root, old), topdown=False):
                for f in fn:
                    try:
                        os.unlink(os.path.join(dp, f))
                    except OSError:
                        pass
                for dd in dn:
                    try:
                        os.rmdir(os.path.join(dp, dd))
                    except OSError:
                        pass
            try:
                os.rmdir(os.path.join(root, old))
            except OSError:
                pass
    except OSError:
        pass


def snapshot_command(cmd, cwd=""):
    """快照命令可能删/改的本地路径；返回写进 manifest 的条目数（0 = 无需快照/失败）。"""
    try:
        cwd = cwd or os.getcwd()
        paths, redirects = _collect_targets(cmd, cwd)
        # 内联解释器代码 / 引用脚本文件内容里的删除目标（脚本内删除快照）
        paths += _inline_and_script_paths(cmd, cwd)
        if not paths and not redirects:
            return 0
        root = _snap_root()
        if os.path.normpath(cwd).startswith(root + os.sep) or os.path.normpath(cwd) == root:
            return 0
        # 解析 + 去重（保序）；删除类只留存在的，重定向额外允许「不存在」（existed=false）
        home = os.path.expanduser("~")
        seen, norm_paths, new_files = set(), [], set()
        for t in paths:
            p = os.path.normpath(g._norm(t, cwd))
            if not _usable(p, root) or p in seen or p == home or not _in_scope(p, cwd, home):
                continue
            if os.path.lexists(p) and not os.path.islink(p):
                seen.add(p)
                norm_paths.append(p)
        for t in redirects:
            p = os.path.normpath(g._norm(t, cwd))
            if not _usable(p, root) or p in seen or not _in_scope(p, cwd, home):
                continue
            seen.add(p)
            norm_paths.append(p)
            if not os.path.lexists(p):
                new_files.add(p)
        if not norm_paths:
            return 0
        snap = _new_snap_dir(root)
        if not snap:
            return 0
        entries, nfile, total = [], 0, 0

        def add_file(p):
            nonlocal nfile, total
            try:
                size = os.path.getsize(p)
            except OSError:
                return
            if nfile >= MAX_FILES or size > MAX_FILE or total + size > MAX_TOTAL:
                return
            try:
                with open(p, "rb") as f:
                    blob = f.read()
            except OSError:
                return
            name = f"files/{nfile}.bin"
            try:
                with open(os.path.join(snap, name), "wb") as f:
                    f.write(blob)
            except OSError:
                return
            entries.append({"path": p, "existed": True, "backup": name, "kind": "file"})
            nfile += 1
            total += size

        for p in norm_paths:
            if p in new_files:
                entries.append({"path": p, "existed": False, "backup": "", "kind": "file"})
            elif os.path.isdir(p):
                entries.append({"path": p, "existed": True, "backup": "", "kind": "dir"})
                for dp, dns, fns in os.walk(p, followlinks=False):
                    dns[:] = [d for d in dns if not os.path.islink(os.path.join(dp, d))]
                    for fn in fns:
                        fp = os.path.join(dp, fn)
                        if not os.path.islink(fp):
                            add_file(fp)
            elif os.path.isfile(p):
                add_file(p)
        if not entries:
            try:
                os.rmdir(os.path.join(snap, "files"))
                os.rmdir(snap)
            except OSError:
                pass
            return 0
        with open(os.path.join(snap, "manifest.json"), "w", encoding="utf-8") as f:
            json.dump(entries, f, ensure_ascii=False)
        _prune(root)
        return len(entries)
    except Exception:
        return 0
