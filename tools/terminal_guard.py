#!/usr/bin/env python3
"""terminal 系统路径删除守卫（0.5.16）：在命令执行前硬拦截「删除/移动受保护系统路径」。

审批钩子（hooks/approve/rules.py）是"问一句"的策略层；本守卫是执行前硬拒绝，即使没有审批通道、
被 auto-approve 或用户误点确认也不会执行。覆盖：
  - 删除动词（rm/rmdir/unlink/shred/del/erase/rd/Remove-Item/ri/deltree）的目标落在受保护根
    （POSIX: / /etc /usr /bin /sbin /lib* /boot /var /opt /dev /proc /sys /root /System /Library /Applications、
     以及 $HOME / ~ 本身；Windows: SystemRoot、Program Files(×86)、ProgramData、盘符根、%USERPROFILE% 本身）
  - 解释器内嵌删除（python -c / node -e / powershell -Command / bash -c 里的 rmtree/os.remove/Remove-Item/rm -rf…）
    且文本含受保护路径字面量
  - 命令引用的 .py/.ps1/.sh/.bat/.cmd/.js 脚本文件内容存在上述删除目标（防「先写脚本再执行」绕过）
合法场景（删临时目录/工作区/测试沙盒/Downloads 子目录）不受影响。
0.5.16 加强：抗混淆（ANSI-C $'…' 展开 / 去引号 / 去反斜杠 / 行继续折叠后重扫），
且 hardline 无法绕过（无环境变量旁路，审批通过也不会执行）。
"""
import ntpath
import os
import re
import shlex

_DELETE_VERBS = {"rm", "rmdir", "unlink", "shred", "del", "erase", "rd", "remove-item", "ri", "deltree", "srm",
                 "mv", "truncate", "chmod", "chown"}

# 注意：不含 /home（用户工作区都在 /home 下）；用户家目录本身由 home 精确相等判定
_POSIX_PROTECTED = (
    "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/boot", "/var", "/opt",
    "/dev", "/proc", "/sys", "/root", "/System", "/Library", "/Applications",
)

_CMD_FLAG = re.compile(r"(?i)^/(?:[sfqiy])$|^/(?:a[rhs]*)$")
_WIN_PATH = re.compile(r"(?i)^(?:[a-z]:[\\/]|\\\\)")
_WIN_ENV = re.compile(r"(?i)\$env:(USERPROFILE|SystemRoot|windir|ProgramFiles|ProgramData)|%(USERPROFILE|SystemRoot|windir|ProgramFiles|ProgramData)%")
_WRAPPERS = {"sudo", "env", "nohup", "exec", "nice", "time", "command", "stdbuf", "doas", "xargs", "timeout"}
_INTERP = re.compile(r"(?i)\b(?:python3?|py|node|perl|ruby|powershell|pwsh|bash|sh|zsh|dash|cmd|wscript|cscript)\b")
_DEL_INLINE = re.compile(
    r"(?i)(shutil\.rmtree|os\.(?:remove|unlink|rmdir|removedirs)|rmtree\s*\(|\.unlink\s*\(|"
    r"fs\.(?:rmSync|rm|unlink|rmdir|unlinkSync|rmdirSync)|Remove-Item\b|"
    r"\[IO\.Directory\]::Delete|Directory\.Delete\b|\brm\s+-[a-z]*[rf][a-z]*\s|\brd\s+/s|\bdel\s+/[sq])"
)


def _home():
    return os.path.expanduser("~")


def _win_roots():
    return [
        os.environ.get("SystemRoot", r"C:\Windows"),
        r"C:\Windows",
        os.environ.get("ProgramFiles", r"C:\Program Files"),
        os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)"),
        os.environ.get("ProgramData", r"C:\ProgramData"),
    ]


def _expand_win_env(p, home):
    def rep(m):
        k = (m.group(1) or m.group(2) or "").lower()
        if k == "userprofile":
            return home
        if k in ("systemroot", "windir"):
            return r"C:\Windows"
        if k == "programfiles":
            return r"C:\Program Files"
        if k == "programdata":
            return r"C:\ProgramData"
        return m.group(0)

    return _WIN_ENV.sub(rep, p)


def _norm(p, cwd):
    """规范化成绝对路径；Windows 风格路径（C:\… / \\server…）在任意宿主上按 ntpath 处理"""
    p = p.strip().strip("'\"")
    if not p:
        return ""
    home = _home()
    p = _expand_win_env(p, home)
    if _WIN_PATH.match(p):
        p = os.path.expandvars(p)
        return ntpath.normpath(p)
    if os.name == "nt":
        p = os.path.expandvars(p).replace("/", "\\")
        if not re.match(r"(?i)^[a-z]:\\", p):
            p = ntpath.join(cwd, p)
        return ntpath.normpath(p)
    p = os.path.expandvars(os.path.expanduser(p))
    if not os.path.isabs(p):
        p = os.path.join(cwd, p)
    try:
        p = os.path.normpath(p)
    except Exception:
        pass
    return p


def _is_protected(p, home):
    if not p:
        return False
    if _WIN_PATH.match(p) or os.name == "nt":
        low = p.lower().rstrip("\\")
        if low == "" or re.fullmatch(r"[a-z]:", low):
            return True  # 盘符根 C:\ 或裸根
        for r in _win_roots():
            rl = r.lower().rstrip("\\")
            if re.fullmatch(r"[a-z]:", rl) or not rl:
                continue
            if low == rl or low.startswith(rl + "\\"):
                return True
        return low == home.lower().rstrip("\\")
    if p == "/":
        return True
    for r in _POSIX_PROTECTED:
        if p == r or p.startswith(r + "/"):
            return True
    return p == home.rstrip("/")


def _wildcard_base(tok):
    """'/*' → '/'；'~/Downloads/*' → '~/Downloads'；无通配 → 原样"""
    for i, ch in enumerate(tok):
        if ch in "*?[":
            return tok[:i] or "/"
    return tok


def _cmd_index(toks):
    """段内真正命令的位置：跳过 FOO=1 赋值与 sudo/env/nohup 等包装器及其开关"""
    i = 0
    while i < len(toks):
        t = toks[i]
        if re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", t) or t.startswith("-"):
            i += 1
            continue
        base = t.replace("\\", "/").rsplit("/", 1)[-1].lower()
        if base in _WRAPPERS:
            i += 1
            continue
        return i
    return None


def _check_delete_targets(toks, cwd, home):
    ci = _cmd_index(toks)
    if ci is None:
        return None
    verb = toks[ci]
    base = verb.replace("\\", "/").rsplit("/", 1)[-1].lower()
    if base not in _DELETE_VERBS and verb.lower() not in ("remove-item", "ri"):
        return None
    for t in toks[ci + 1:]:
        if t.startswith("-") or _CMD_FLAG.match(t) or t in (".", "./"):
            continue
        cand = _norm(_wildcard_base(t), cwd)
        if _is_protected(cand, home):
            return f"{verb} {t} → {cand}"
    return None


_API_CALL = re.compile(
    r"(?i)(?:shutil\.rmtree|os\.(?:remove|unlink|rmdir|removedirs)|fs\.(?:rmSync|rm|unlink|rmdir|rmdirSync|unlinkSync)"
    r"|\.(?:rmSync|rmdirSync|unlinkSync)|\[IO\.Directory\]::Delete|Directory\.Delete)\s*\(\s*['\"]([^'\"]{1,300})['\"]"
)


def _split_tokens(seg):
    """轻量分词：引号内保留原文（不丢 Windows 反斜杠），否则按空白切"""
    raw = re.findall(r'"[^"]*"|\'[^\']*\'|\S+', seg)
    return [t[1:-1] if len(t) >= 2 and t[0] == t[-1] and t[0] in "\"'" else t for t in raw]


def _danger_in_text(text, cwd, depth=0):
    """从一段命令/脚本文本里找删除受保护路径；返回命中的描述字符串或 None"""
    if not text:
        return None
    home = _home()
    # 0) 直接的删除 API 调用：shutil.rmtree('/etc/x')、os.remove('C:\Windows\x')、[IO.Directory]::Delete(...)
    for m in _API_CALL.finditer(text):
        cand = _norm(_wildcard_base(m.group(1)), cwd)
        if _is_protected(cand, home):
            return f"{m.group(0)[:60]} → {cand}"
    # 1) 逐段检查直接删除命令（按操作符切段；引号内的 ; | 属于内嵌代码，交给第 2 步）
    for seg in re.split(r"[;&|\n]+|\$\(", text):
        seg = seg.strip()
        if not seg:
            continue
        hit = _check_delete_targets(_split_tokens(seg), cwd, home)
        if hit:
            return hit
    # 2) 解释器内嵌删除：整段文本看「解释器 + 删除 API + 受保护路径字面量」
    if _INTERP.search(text) and _DEL_INLINE.search(text):
        lits = re.findall(r'"([^"]{1,400})"', text) + re.findall(r"'([^']{1,400})'", text)
        for lit in lits:
            if depth < 2 and re.search(r"(?i)(shutil|os\.|rmtree|unlink|Remove-Item|rm\s+-|rd\s+|del\s+|Directory\.Delete)", lit):
                h = _danger_in_text(lit, cwd, depth + 1)
                if h:
                    return f"内嵌删除 {h}"
            if re.match(r"(?i)(?:[a-z]:[\\/]|/|~|\\\\|\$env:|%[A-Za-z]+%)", lit):
                cand = _norm(_wildcard_base(lit), cwd)
                if _is_protected(cand, home):
                    return f"内嵌删除 {lit} → {cand}"
    return None


_ANSI_C = re.compile(r"\$'((?:[^\'\\]|\\.)*)'")
_ESCAPED_WORD = re.compile(r"\\(?=[A-Za-z0-9$`\"'])")

# 硬性底线（hardline）目标：根/系统目录/家目录的删除——任何情况都不执行（无 env 旁路）。
# 其他受保护路径（/var /opt 等子路径）命中同样硬拒，理由文案区分。
def _expand_ansi_c(s):
    def rep(m):
        try:
            return bytes(m.group(1), "utf-8").decode("unicode_escape")
        except Exception:
            return m.group(0)

    return _ANSI_C.sub(rep, s)


def _variants(cmd):
    """抗混淆变体（去重保序）：原文 / ANSI-C 展开 / 行继续折叠 / 去引号 / 去反斜杠转义，及组合"""
    ans = _expand_ansi_c(cmd)
    out = [
        cmd,
        ans,
        cmd.replace("\\\n", "").replace("\\\r\n", ""),
        cmd.replace("'", "").replace('"', ""),
        _ESCAPED_WORD.sub("", cmd),
        ans.replace("'", "").replace('"', ""),
        _ESCAPED_WORD.sub("", ans),
    ]
    seen, res = set(), []
    for v in out:
        if v and v not in seen:
            seen.add(v)
            res.append(v)
    return res


def _scan(text, cwd):
    for v in _variants(text):
        h = _danger_in_text(v, cwd)
        if h:
            return h
    return None


_SCRIPT_PATH_RE = re.compile(
    r"""(?:"([^"\n]+?\.(?:py|ps1|sh|bat|cmd|js))"|'([^'\n]+?\.(?:py|ps1|sh|bat|cmd|js))'|([^\s'"`;|&<>()]+?\.(?:py|ps1|sh|bat|cmd|js))\b)""",
    re.I,
)


def _script_paths(cmd):
    """命令里引用的脚本文件路径：先取引号内（可含空格，如 "/Users/yizelin 1/x.py"），再把裸 token 也加上"""
    out = []
    for m in _SCRIPT_PATH_RE.finditer(cmd):
        p = m.group(1) or m.group(2) or m.group(3)
        if p and p not in out:
            out.append(p)
    return out


def check_command(cmd, cwd=""):
    """返回拒绝理由（str）或 None。抗混淆重扫 + 读命令引用的脚本文件内容再查一层（防「先写脚本再执行」）。
    不可被环境变量/审批旁路（hardline 永不豁免）。"""
    cwd = cwd or os.getcwd()
    hit = _scan(cmd, cwd)
    if hit:
        return f"试图删除受保护系统路径（{hit}）"
    for sp in _script_paths(cmd)[:8]:
        cands = [sp] if re.match(r"(?i)(?:[a-z]:[\\/]|/|~|\\\\|\.)", sp) else [os.path.join(cwd, sp), os.path.join(os.getcwd(), sp)]
        for cand in cands:
            try:
                if os.path.isfile(cand) and os.path.getsize(cand) <= 1024 * 1024:
                    with open(cand, "r", encoding="utf-8", errors="replace") as f:
                        body = f.read(200000)
                    h2 = _scan(body, cwd)
                    if h2:
                        return f"脚本 {os.path.basename(cand)} 内容会删除受保护系统路径（{h2}）"
                    break
            except OSError:
                continue
    return None
