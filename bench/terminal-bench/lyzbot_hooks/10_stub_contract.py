#!/usr/bin/env python3
# lyzbot pre_verify 钩子(1)：stub 公开声明保留检查。
# 只对「快照里已有真实实现」的文件生效；纯占位 stub（???、panic/todo/pass 占位体、空命名空间）
# 不施加约束（占位 stub 的签名往往正是要被补全/修正的）。
# 发现原声明被改/删 -> stdout 输出打回消息（钩子输出非空 = 打回继续）；无问题 -> 静默放行。
import json
import os
import re
import sys

SNAP = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    "stub_snapshot",
)
FILES = os.path.join(SNAP, "files")

PAT = {
    "py": [re.compile(r"^\s*(?:async\s+)?def\s+\w+\s*\("), re.compile(r"^\s*class\s+\w+")],
    "go": [re.compile(r"^func\s"), re.compile(r"^type\s"), re.compile(r"^var\s"), re.compile(r"^const\s")],
    "rs": [re.compile(r"^\s*pub\s+(?:fn|struct|enum|trait|type|mod|const|use)\b")],
    "cpp": [
        re.compile(r"^\s*(?:namespace|enum|struct|class|using|typedef)\b"),
        re.compile(
            r"^\s*(?:static\s+|inline\s+|virtual\s+|constexpr\s+|explicit\s+|const\s+)*"
            r"[\w:<>,*&\s]+\s+~?\w+\s*\([^;{}]*\)\s*(?:const)?\s*(?:noexcept)?\s*(?:;|\{)"
        ),
    ],
    "js": [
        re.compile(r"^\s*(?:export\s+)?(?:async\s+)?function\s+\w+"),
        re.compile(r"^\s*(?:export\s+)?class\s+\w+"),
        re.compile(r"^\s*(?:export\s+)?(?:const|let|var)\s+\w+\s*="),
    ],
}
PAT["ts"] = PAT["js"]
EXT2LANG = {".py": "py", ".go": "go", ".rs": "rs", ".h": "cpp", ".hpp": "cpp",
            ".hh": "cpp", ".cc": "cpp", ".cpp": "cpp", ".cxx": "cpp", ".c": "cpp",
            ".js": "js", ".ts": "ts"}

PLACEHOLDER_MARKS = ("panic(", "todo!(", "unimplemented!(", "throw new Error",
                     "NotImplemented", "not implemented", "Please implement")
IGNORE_PREFIX = ("//", "#", "/*", "*", "'", "import ", "package ", "use ", "#pragma",
                 "#if", "#define", "#endif", "namespace ", "return ", "}", "{", ")", "]")
DECL_PREFIX = re.compile(
    r"^(?:export\s+)?(?:pub\s+)?(?:async\s+)?"
    r"(?:def|func|fn|class|struct|enum|namespace|type|template|using|typedef)\b"
)
CPP_DECL_OR_DEF = re.compile(
    r"^[\w:<>,*&\s]+~?\w+\s*\([^;{}]*\)\s*(?:const)?\s*(?:noexcept)?\s*(?:;|\{|=>)\s*$"
)


def is_placeholder(text):
    """纯占位 stub：没有任何真实逻辑行（全是声明/注释/占位体）。"""
    if "???" in text:
        return True
    for ln in text.splitlines():
        s = ln.strip()
        if not s or s.startswith(IGNORE_PREFIX):
            continue
        if any(m in s for m in PLACEHOLDER_MARKS):
            continue
        if s in ("pass", "..."):
            continue
        if DECL_PREFIX.match(s):
            continue
        if CPP_DECL_OR_DEF.match(s):
            continue
        if s.endswith(";") and "(" not in s and "=" not in s:
            continue  # 字段/变量声明
        return False  # 有真实逻辑行 -> 不是占位
    return True  # 全是声明/注释/占位体 -> 占位 stub


def norm(lang, line):
    l = line.rstrip()
    if lang == "py" and ("def " in l or l.lstrip().startswith("class ")):
        # 签名核心：取到参数表右括号为止（忽略返回注解/尾冒号差异）
        depth, seen, in_str, q = 0, False, False, ""
        for i, ch in enumerate(l):
            if in_str:
                if ch == q:
                    in_str = False
                continue
            if ch in "\"'":
                in_str, q = True, ch
                continue
            if ch == "(":
                depth += 1
                seen = True
            elif ch == ")":
                depth -= 1
                if seen and depth == 0:
                    return l[: i + 1].strip()
    # 其他语言：截到第一个 '{' 为止——声明行和同一行的实现体解耦，避免改写函数体误报
    if "{" in l:
        l = l[: l.index("{")]
    return l.strip()


def sigs(lang, text):
    return [norm(lang, ln) for ln in text.splitlines() if any(p.search(ln) for p in PAT[lang])]


def main():
    try:
        json.load(sys.stdin)
    except Exception:
        pass
    if not os.path.isdir(FILES):
        return
    try:
        root = open(os.path.join(SNAP, "root.txt"), encoding="utf-8").read().strip()
    except Exception:
        return
    problems = []
    for dirpath, _dirnames, filenames in os.walk(FILES):
        for fn in filenames:
            snap = os.path.join(dirpath, fn)
            rel = os.path.relpath(snap, FILES)
            lang = EXT2LANG.get(os.path.splitext(fn)[1].lower())
            if not lang:
                continue
            try:
                old = open(snap, encoding="utf-8", errors="replace").read()
            except Exception:
                continue
            if is_placeholder(old):
                continue
            old_sigs = sigs(lang, old)
            if not old_sigs:
                continue
            cur_path = os.path.join(root, rel)
            if not os.path.exists(cur_path):
                problems.append("原有文件被删除：%s" % rel)
                continue
            try:
                cur = open(cur_path, encoding="utf-8", errors="replace").read()
            except Exception:
                continue
            cur_sigs = set(sigs(lang, cur))
            for x in old_sigs:
                if x not in cur_sigs:
                    problems.append("%s：原有声明被改/删了 -> `%s`" % (rel, x))
    if not problems:
        return
    msg = ["原代码里已有的公开声明应保持原样（只填实现，不改函数名/参数/返回类型/命名空间/枚举作用域/导出名）："]
    msg += ["- " + p for p in problems[:10]]
    if len(problems) > 10:
        msg.append("- ...另有 %d 处" % (len(problems) - 10))
    msg.append("请把这些声明逐字改回原样（新增辅助函数可以，起新名字放私有），改完再给最终答复。")
    print("\n".join(msg))


if __name__ == "__main__":
    main()
