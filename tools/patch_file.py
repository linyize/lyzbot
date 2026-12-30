#!/usr/bin/env python3
"""patch_file: 对文件做替换（默认旧文本唯一命中，replace_all=true 全替换）。

- 先精确字面匹配；未命中时走模糊匹配（逐行归一化：空白折叠/首尾空白/引号横线全角变体），
  命中的行区间整段替换（new_string 首行无缩进时沿用原首行缩进）。
- 成功后返回 unified diff（前 40 行/2500 字截断）并自动语法检查（.py/.json/.yaml/.toml/.sh）。
args: {path, old_string, new_string, replace_all?}"""
import sys
import os
import re
import json
import difflib
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _syntax import check_file_syntax  # noqa: E402

_TRANS = str.maketrans({
    "\u2018": "'", "\u2019": "'", "\u201c": '"', "\u201d": '"',
    "\u2013": "-", "\u2014": "-", "\u00a0": " ",
})


def norm_line(l):
    l = l.translate(_TRANS)
    return " ".join(l.split())


def fuzzy_find(text, old):
    """把 old 按行归一化后在 text 中找连续行命中，返回 [(start_char, end_char), ...]（非重叠）"""
    olines = [norm_line(l) for l in old.splitlines()]
    while olines and not olines[0]:
        olines.pop(0)
    while olines and not olines[-1]:
        olines.pop()
    if not olines:
        return []
    tlines = text.splitlines(keepends=True)
    offs = []
    pos = 0
    for l in tlines:
        offs.append((pos, pos + len(l)))
        pos += len(l)
    nlines = [norm_line(l) for l in tlines]
    n = len(olines)
    spans = []
    i = 0
    while i <= len(nlines) - n:
        if all(nlines[i + j] == olines[j] for j in range(n)):
            spans.append((offs[i][0], offs[i + n - 1][1]))
            i += n
        else:
            i += 1
    return spans


def first_indent(s):
    for l in s.splitlines():
        if l.strip():
            return l[: len(l) - len(l.lstrip())]
    return ""


def diff_text(old, new, max_lines=40, max_chars=2500):
    d = list(difflib.unified_diff(
        old.splitlines(keepends=True), new.splitlines(keepends=True),
        fromfile="before", tofile="after", n=1,
    ))
    s = "".join(d)
    if not s:
        return ""
    lines = s.splitlines()
    trunc = ""
    if len(lines) > max_lines:
        lines = lines[:max_lines]
        trunc = f"\n...（diff 已截断，共 {len(s.splitlines())} 行）"
    s = "\n".join(lines) + trunc
    if len(s) > max_chars:
        s = s[:max_chars] + "\n...（truncated）"
    return s


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    path = args.get("path", "")
    old = args.get("old_string", "")
    new = args.get("new_string", "")
    rep_all = bool(args.get("replace_all"))
    if not old:
        return {"type": "result", "ok": False, "text": "old_string 不能为空"}
    # 敏感目录保护（与 write_text_file.py 对齐）：凭据/agent 存储/shell rc 不允许改写
    SENSITIVE = (".ssh", ".hermes", ".config", ".local", ".gnupg", ".lyzbot", ".bashrc", ".profile")
    if path:
        parts = re.split(r"[\\/]", os.path.realpath(path))
        if any(p in SENSITIVE for p in parts):
            return {"type": "result", "ok": False,
                    "text": f"该路径属于敏感目录（{('/'.join(x for x in parts if x in SENSITIVE))}），拒绝修改；换到 /tmp 或主目录下普通路径"}
    try:
        s = open(path, "r", encoding="utf-8").read()
    except FileNotFoundError:
        return {"type": "result", "ok": False, "text": f"文件不存在: {path}"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"读取失败: {e}"}

    how = ""
    n = s.count(old)
    if n >= 1:
        if n > 1 and not rep_all:
            return {"type": "result", "ok": False,
                    "text": f"old_string 出现 {n} 次，不唯一；加 replace_all=true 或扩上下文"}
        s2 = s.replace(old, new) if rep_all else s.replace(old, new, 1)
        how = f"精确匹配，替换 {n if rep_all else 1} 处"
    else:
        spans = fuzzy_find(s, old)
        if not spans:
            return {"type": "result", "ok": False,
                    "text": "old_string 未找到（精确与模糊都不匹配）。请检查内容或改用 write_text_file 整体重写"}
        if len(spans) > 1 and not rep_all:
            return {"type": "result", "ok": False,
                    "text": f"模糊匹配命中 {len(spans)} 处，不唯一；加 replace_all=true 或给更长的 old_string"}
        # 倒序替换，保持偏移有效
        s2 = s
        for (a, b) in reversed(spans):
            seg = s2[a:b]
            # 原匹配段末尾的换行符必须保留，否则新内容会和下一行粘连（one\nTWOthree）
            seg_eol = "\r\n" if seg.endswith("\r\n") else ("\n" if seg.endswith("\n") else "")
            rep = new
            if new.splitlines() and not new.splitlines()[0][:1].isspace():
                ind = first_indent(seg)
                if ind:
                    rep = "\n".join((ind + ln if ln.strip() else ln) for ln in new.splitlines())
                    if new.endswith("\n"):
                        rep += "\n"
            if seg_eol:
                if not rep.endswith("\n"):
                    rep += seg_eol
                elif seg_eol == "\r\n" and not rep.endswith("\r\n"):
                    rep = rep[:-1] + "\r\n"
            s2 = s2[:a] + rep + s2[b:]
        how = f"模糊匹配（忽略空白/引号差异），替换 {len(spans) if rep_all else 1} 处"

    open(path, "w", encoding="utf-8").write(s2)
    out = f"已修改 {path}（{how}）"
    d = diff_text(s, s2)
    if d:
        out += "\n" + d
    warn = check_file_syntax(path)
    if warn:
        out += f"\n⚠️ 语法检查未通过（文件已写入，请修复）: {warn}"
        return {"type": "result", "ok": False, "text": out}
    return {"type": "result", "ok": True, "text": out}


print(json.dumps(main(), ensure_ascii=False))
