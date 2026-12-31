#!/usr/bin/env python3
"""terminal 系统路径删除/破坏守卫（0.5.16）：在命令执行前硬拦截「删除/移动/改权限/覆盖受保护系统路径」。

审批钩子（hooks/approve/rules.py）是"问一句"的策略层；本守卫是执行前硬拒绝，即使没有审批通道、
被 auto-approve 或用户误点确认也不会执行。覆盖：
  - 删除动词（rm/rmdir/unlink/shred/del/erase/rd/Remove-Item/ri/deltree）的目标落在受保护根
    （POSIX: / /etc /usr /bin /sbin /lib* /boot /var /opt /dev /proc /sys /root /System /Library /Applications、
     以及 $HOME / ~ 本身；Windows: SystemRoot、Program Files(×86)、ProgramData、盘符根、%USERPROFILE% 本身）
  - find … -delete / -exec rm（受保护根上）
  - 重定向覆盖/清空受保护路径（> /etc/passwd、>> /var/log/x；放行 /dev/null 等设备汇）
  - 原地写：dd of=、mkfs、tee、sed -i / perl -pi 指向受保护路径
  - 解释器内嵌删除（python -c / node -e / powershell -Command / bash -c 里的 rmtree/os.remove/Remove-Item/rm -rf…）
    且文本含受保护路径字面量
  - 命令引用的 .py/.ps1/.sh/.bat/.cmd/.js 脚本文件内容存在上述删除目标（防「先写脚本再执行」绕过）
合法场景（删临时目录/工作区/测试沙盒/Downloads 子目录）不受影响。
0.5.16 加强：抗混淆（ANSI-C $'…' 展开 / 引号拼接 / 去反斜杠 / 行继续折叠后重扫），
真实 shell 分词 + 引号内文字不算命令（`echo "rm -rf /etc"` 不误伤），
且 hardline 无法绕过（无环境变量旁路，审批通过也不会执行）。
"""
import base64
import ntpath
import os
import re

_DELETE_VERBS = {"rm", "rmdir", "unlink", "shred", "del", "erase", "rd", "remove-item", "ri", "deltree", "srm",
                 "mv", "truncate", "chmod", "chown", "takeown", "icacls", "cacls"}

# 注意：不含 /home（用户工作区都在 /home 下）；用户家目录本身由 home 精确相等判定
_POSIX_PROTECTED = (
    "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/boot", "/var", "/opt",
    "/dev", "/proc", "/sys", "/root", "/System", "/Library", "/Applications",
)

# 重定向/写设备时允许的设备汇（不算"破坏系统"）
_DEV_SINKS = ("/dev/null", "/dev/zero", "/dev/stdout", "/dev/stderr", "/dev/tty", "/dev/fd/", "/proc/self/fd/")

# 自身/凭据类受保护路径（对齐 Hermes hermes_store.py 里的 HERMES_PROTECTED_SUBPATHS + file_safety.py）：
# agent 自身的数据目录（会话/记忆/快照/审批白名单）、另一 agent 的存储、凭据目录、shell rc 文件
_CRED_DIRS = (".ssh", ".gnupg", ".aws", ".kube", ".docker", ".config/gh")
_SHELL_RC = (".bashrc", ".zshrc", ".profile", ".bash_profile", ".zprofile")


def _store_roots(home):
    roots = []
    lh = (os.environ.get("LYZBOT_HOME") or "").strip() or os.path.join(home, ".lyzbot")
    roots.append(os.path.normpath(lh))
    roots.append(os.path.join(home, ".hermes"))
    roots.extend(os.path.join(home, x) for x in _CRED_DIRS)
    roots.extend(os.path.join(home, x) for x in _SHELL_RC)
    return roots

_CMD_FLAG = re.compile(r"(?i)^/(?:[sfqiy])$|^/(?:a[rhs]*)$")
_WIN_PATH = re.compile(r"(?i)^(?:[a-z]:[\\/]|\\\\)")
_WIN_ENV = re.compile(r"(?i)\$env:(USERPROFILE|SystemRoot|windir|ProgramFiles|ProgramData)|%(USERPROFILE|SystemRoot|windir|ProgramFiles|ProgramData)%")
_WRAPPERS = {"sudo", "env", "nohup", "exec", "nice", "time", "command", "stdbuf", "doas", "xargs", "timeout",
             "setsid", "ionice", "prlimit", "flock", "unbuffer", "screen", "eval",
             "parallel", "cmd", "powershell", "pwsh"}
# 各启动器的「带值选项」（选项后跟一个值词，不能把值词当命令位）
_WRAPPER_VALUE_OPTS = {
    "parallel": {"-j", "-S", "-a", "--arg-file", "-N", "-L", "-n", "-P", "-d", "-E", "--joblog", "--results", "--colsep", "--tmpdir", "-I"},
    "sudo": {"-u", "-g", "-C", "-h", "-p", "-r", "-t", "-T", "-U", "-D", "-R"},
    "doas": {"-u", "-C"},
    "env": {"-u", "--unset", "-C", "--chdir", "-S", "--split-string"},
    "nice": {"-n", "--adjustment"},
    "ionice": {"-c", "-n", "-p", "-P", "-u"},
    "timeout": {"-s", "--signal", "-k", "--kill-after"},
    "stdbuf": {"-i", "-o", "-e", "--input", "--output", "--error"},
    "xargs": {"-I", "-L", "-n", "-P", "-d", "-E", "-a", "-s", "-i", "--replace", "--max-args"},
    "flock": {"-w", "--timeout", "-E", "--conflict-exit-code"},
    "screen": {"-S", "-L"},
    "exec": {"-a"},
}
# 启动器自身的固定位置参数（timeout <dur> cmd）
_WRAPPER_POSITIONAL = {"timeout": 1}
_INTERP = re.compile(r"(?i)\b(?:python3?|py|node|perl|ruby|php|powershell|pwsh|bash|sh|zsh|dash|cmd|wscript|cscript)\b")
_DEL_INLINE = re.compile(
    r"(?i)(shutil\.rmtree|os\.(?:remove|unlink|rmdir|removedirs)|rmtree\s*\(|\.unlink\s*\(|"
    r"fs\.(?:rmSync|rm|unlink|rmdir|unlinkSync|rmdirSync)|Remove-Item\b|"
    r"\[IO\.Directory\]::Delete|Directory\.Delete\b|\brm\s+-[a-z]*[rf][a-z]*\s|\brd\s+/s|\bdel\s+/[sq]|"
    # 第十四批（对齐 Hermes ask tier 覆盖不到的 perl/ruby/php 内联删除 API）
    r"\bunlink\s*[(\"']|File\.(?:delete|unlink|rm)\b\s*\(?|FileUtils\.rm(?:_rf|_r|_f)?\b|"
    r"Dir\.(?:rmdir|delete|unlink)\b|\brmdir\s*\(|\b(?:file_)?delete\s*\(|\brm_rf\s*\()"
)
# 子进程 API（argv 列表 / 命令字符串）
_SUBPROC_OBJ = re.compile(
    r"(?i)\b(?:subprocess\.(?:run|call|check_call|check_output|Popen)|os\.(?:system|popen)|os\.exec[a-z]*)\s*\(\s*"
    r"(\[[^\]\n]{1,600}\]|['\"][^'\"\n]{1,600}['\"])"
)


# ── 解析复杂度预算（对齐 Hermes approval/detection/parser_budget.py）────────────────
# 病态引号/转义/嵌套结构会让扫描器多次重扫同一文本（超线性）→ 卡死。这里给每次 check_command
# 设步数预算：各 O(n) 扫描函数按输入长度记账，超预算 → fail-closed 拒绝（无法完成审查就不执行）。
class _BudgetExceeded(Exception):
    pass


class _Budget:
    __slots__ = ("left",)

    def __init__(self, limit):
        self.left = limit

    def spend(self, n):
        self.left -= n
        if self.left < 0:
            raise _BudgetExceeded()


_BUDGET = None
# 严格模式（仅顶层命令行）：删除目标含未解析变量/命令替换 → 硬拒（脚本内容不走这里，仍由
# hooks/approve/rules.py 走 ask，避免误伤管线脚本里合法的 rm -rf "$OUTDIR"）
_STRICT_DYN = False
_DYN_TARGET = re.compile(r"\$[({A-Za-z_@*#?0-9]|`|%[A-Za-z_]\w*%|![A-Za-z_]\w*!")
# 顶层命令行：删除动词 + 未解析变量/命令替换目标（$()/反引号会被分段器切走，token 检查看不到 → 用正文正则兜）
_DYN_DEL_RE = re.compile(
    r"(?i)(?:^|[;&|\n])\s*(?:sudo\s+)?(?:rm|rmdir|unlink|shred|del|erase|rd|remove-item|ri|truncate)\b"
    r"[^;\n]*?\s(?:\$\(|`|\$[A-Za-z_{(@*#?0-9]|%[A-Za-z_]\w*%|![A-Za-z_]\w*!)"
)


def _mask_quotes_all(text):
    """引号内正文遮成空格（保长度），但双引号里保留 $VAR/${...}/$( 引用——
    供控制流正则用（对齐 Hermes quoted_newlines/grep_spans 的「引号内是数据」思路）：
    - echo "for f in /etc/*; do rm -f $f; done" -> 只剩 $f，不误伤
    - for f in /etc/*; do rm -f "$f"; done -> 保留 $f，循环体仍能识别
    - 真会执行的引号载荷（bash -c ... / eval ... / heredoc 喂解释器）由 0c/2b/heredoc 路径另行递归扫"""
    out, i, n = [], 0, len(text)
    while i < n:
        ch = text[i]
        if ch == "'":
            j = text.find("'", i + 1)
            if j == -1:
                out.append(" " * (n - i))
                break
            out.append(" " * (j - i + 1))
            i = j + 1
            continue
        if ch == '"':
            j = text.find('"', i + 1)
            if j == -1:
                j = n
            inner = text[i + 1:j]
            masked = [" "] * len(inner)
            for m in re.finditer(r"\$[A-Za-z_][A-Za-z0-9_]*|\$\{[^}]*\}|\$\(", inner):
                for k in range(m.start(), m.end()):
                    masked[k] = inner[k]
            out.append(ch + "".join(masked) + ('"' if j < n else ""))
            i = j + 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _mask_prose(text):
    """把「数据正文」（单引号整段、双引号里不含 $/` 的）遮成空格，供动态目标正则用—
    避免 echo "rm $X" 这类引号正文误伤，同时保留 rm "$X" 这种真的会展开的目标"""
    out, i, n = [], 0, len(text)
    while i < n:
        ch = text[i]
        if ch in "'\"":
            j = text.find(ch, i + 1)
            if j == -1:
                out.append(text[i:])
                break
            inner = text[i + 1:j]
            if ch == "'" or ("$" not in inner and "`" not in inner):
                out.append(ch + " " * len(inner) + ch)
            else:
                out.append(text[i:j + 1])
            i = j + 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _charge(n):
    b = _BUDGET
    if b is not None:
        b.spend(n)


def _cmd_substs(text):
    """抽出 $( … )（按配对括号）与 ` … ` 的正文（供递归分析）"""
    _charge(len(text))
    out, i, n = [], 0, len(text)
    while i < n:
        if i & 255 == 0:
            _charge(256)
        if text[i] == "$" and i + 1 < n and text[i + 1] == "(":
            depth, j, in_s = 1, i + 2, None
            while j < n and depth:
                if j & 255 == 0:
                    _charge(256)
                ch = text[j]
                if in_s:
                    if ch == in_s:
                        in_s = None
                elif ch in "'\"":
                    in_s = ch
                elif ch == "(":
                    depth += 1
                elif ch == ")":
                    depth -= 1
                j += 1
            if depth == 0:
                out.append(text[i + 2:j - 1])
                i = j
                continue
            i += 2
            continue
        if text[i] == "`":
            j = text.find("`", i + 1)
            if j != -1:
                out.append(text[i + 1:j])
                i = j + 1
                continue
        i += 1
    return out


# 解释器内嵌写入（自身配置篡改）：Set-Content / Out-File / write_text / open(...,'w')
_WRITE_INLINE = re.compile(
    r"(?i)(?:Set-Content|Add-Content|Out-File|write_text|write_bytes|\.open\s*\(|\(\s*['\"][^'\"\n]+['\"]\s*,\s*['\"]?[^'\")\n]*[wax+][^'\")\n]*['\"]?\s*\))"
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
    """规范化成绝对路径；Windows 风格路径（C:\\… / \\\\server…）在任意宿主上按 ntpath 处理"""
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
    if p.startswith("//"):  # posixpath.normpath 保留两个前导斜杠（//etc）→ 折叠成单斜杠
        p = "/" + p.lstrip("/")
    return p


def _is_dev_sink(path):
    if path in ("-", "&1", "&2"):
        return True
    low = path.lower()
    return any(low == s or (s.endswith("/") and low.startswith(s)) for s in _DEV_SINKS)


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
        if low == home.lower().rstrip("\\"):
            return True
        for r in _store_roots(home):
            rl = r.lower().rstrip("\\")
            if low == rl or low.startswith(rl + "\\"):
                return True
        return False
    # macOS: /etc /var /tmp /home 实为 /private/* 的符号链接 → 先把 /private/<x> 归一成 /<x>
    # 再判受保护（否则 rm -rf /private/etc 绕过 /etc 规则）
    if p.startswith("/private/"):
        p = p[len("/private"):]
    # macOS 每用户临时目录（TMPDIR 默认在 /var/folders/…）：是临时数据，不算受保护 /var
    # （只豁免 /var/folders/ 之下的路径；/var/folders 本身仍归 /var 保护）
    if p.startswith("/var/folders/"):
        return False
    if p == "/":
        return True
    if p in ("/home", "/Users"):
        # 家目录树根（对齐 Hermes hardline：rm /home 或 /home/* 属 system directory）。
        # 仅精确匹配根本身——/home/<user>/... 子路径仍可删（用户工作区，不能一刀切）
        return True
    for r in _POSIX_PROTECTED:
        if p == r or p.startswith(r + "/"):
            return True
    if p == home.rstrip("/"):
        return True
    for r in _store_roots(home):
        r = r.rstrip("/")
        if p == r or p.startswith(r + "/"):
            return True
    return False


def _wildcard_base(tok):
    """'/*' → '/'；'~/Downloads/*' → '~/Downloads'；'*.tmp' → '.'（相对，按 cwd 解析）；无通配 → 原样"""
    for i, ch in enumerate(tok):
        if ch in "*?[":
            return tok[:i] or "."
    return tok


def _base_name(tok):
    return tok.replace("\\", "/").rsplit("/", 1)[-1].lower()


def _shell_tokens(seg):
    """真实 shell 分词：引号拼接（"/e''tc" → /etc）、引号内空白保留、反斜杠转义。
    Windows 路径（token 以 `C:` 开头）不把反斜杠当转义。"""
    _charge(len(seg))
    toks, cur = [], None
    i, n = 0, len(seg)
    while i < n:
        ch = seg[i]
        if ch in " \t\r\n":
            if cur is not None:
                toks.append(cur)
                cur = None
            i += 1
            continue
        if cur is None:
            cur = ""
        if ch == "'":
            j = seg.find("'", i + 1)
            if j == -1:
                j = n
            cur += seg[i + 1:j]
            i = j + 1
            continue
        if ch == '"':
            i += 1
            while i < n and seg[i] != '"':
                if seg[i] == "\\" and i + 1 < n and seg[i + 1] in '"\\$`':
                    if re.match(r"(?i)^[a-z]:", cur or ""):
                        # 引号内 Windows 路径（"C:\" / "C:\Program Files"）：反斜杠不是转义（否则 "C:\" 的收尾引号会被吃掉）
                        cur += "\\"
                        i += 1
                        continue
                    cur += seg[i + 1]
                    i += 2
                    continue
                cur += seg[i]
                i += 1
            i += 1
            continue
        if ch == "\\" and i + 1 < n:
            if re.match(r"(?i)^[a-z]:", cur or ""):
                # Windows 路径（C:\…）：保留反斜杠
                cur += ch
                i += 1
                continue
            cur += seg[i + 1]
            i += 2
            continue
        cur += ch
        i += 1
    if cur is not None:
        toks.append(cur)
    return toks


def _split_segments(text):
    """按 shell 操作符切段（引号内的 ; | & 不算分隔符；`$(` 也算边界）"""
    _charge(len(text))
    segs, cur = [], []
    q = None
    i, n = 0, len(text)
    while i < n:
        ch = text[i]
        if q:
            cur.append(ch)
            if q == '"' and ch == "\\" and i + 1 < n:
                cur.append(text[i + 1])
                i += 2
                continue
            if ch == q:
                q = None
            i += 1
            continue
        if ch in "'\"`":
            q = ch
            cur.append(ch)
            i += 1
            continue
        if ch in ";&|\n":
            segs.append("".join(cur))
            cur = []
            i += 1
            continue
        if ch == "$" and text[i:i + 2] == "$(":
            segs.append("".join(cur))
            cur = []
            i += 2
            continue
        cur.append(ch)
        i += 1
    segs.append("".join(cur))
    return segs


def _cmd_index(toks):
    """段内真正命令的位置：跳过 FOO=1 赋值与 sudo/env/nohup 等包装器（含其带值选项与固定位置参数）"""
    i = 0
    while i < len(toks):
        t = toks[i]
        if re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", t) or t.startswith("-") or re.match(r"(?i)^/(?:c|k)$", t):
            i += 1
            continue
        base = _base_name(t)
        if base in _WRAPPERS:
            i += 1
            vals = _WRAPPER_VALUE_OPTS.get(base, ())
            pos = _WRAPPER_POSITIONAL.get(base, 0)
            while i < len(toks):
                tk = toks[i]
                if tk.startswith("-"):
                    opt = tk.split("=", 1)[0]
                    # 带值选项：值在下一个词（--opt=value 已自带值）
                    i += 2 if (opt in vals and "=" not in tk and i + 1 < len(toks)) else 1
                    continue
                if pos > 0:
                    i += 1
                    pos -= 1
                    continue
                break
            continue
        return i
    return None


def _is_drive_root(p):
    """盘符根（_norm 归一后的 C:\\ / C:）"""
    return bool(re.fullmatch(r"(?i)[a-z]:[\\/]?", (p or "").strip()))


def _ps_include_narrow(args):
    """PowerShell -Include <字面模式> 窄化（对齐 Hermes _PS_INCLUDE_NARROWS）：仅豁免「盘符根递归删除」规则。
    条件：有 -Include/-inc <pat> 或 -Include:<pat>；pat 是单个字面模式（不含 $ ` ( ) { } @、非逗号列表、
    至少一个非 * ? . 的字面字符）；本段无 cmd /s、无 GNU --（那里 -Include 是文件名不是开关）。"""
    if any(t.lower() == "/s" for t in args) or "--" in args:
        return False
    for i, a in enumerate(args):
        low = a.lower()
        pat = None
        if low == "-include" or low == "-inc" or (low.startswith("-inc") and len(low) < len("-include") and low[:4] == "-inc"):
            if i + 1 < len(args):
                pat = args[i + 1]
        elif ":" in low and low.startswith("-inc"):
            pat = a.split(":", 1)[1]
        if pat is None:
            continue
        pat = pat.strip("'\"")
        if not pat or any(c in pat for c in "$`(){}@,"):
            return False
        if all(c in "*?." for c in pat):
            return False
        return True
    return False


def _check_delete_targets(toks, cwd, home, depth=0):
    ci = _cmd_index(toks)
    if ci is None:
        return None
    verb = toks[ci]
    base = _base_name(verb)
    if base not in _DELETE_VERBS and verb.lower() not in ("remove-item", "ri"):
        return None
    # PowerShell -WhatIf 预览不实际执行——只认**裸 -WhatIf**（对齐 Hermes：`-WhatIf:<值>` 的值
    # 可能是变量/false（$true 在 PowerShell 里也是可写变量），一律不豁免；且只对本段命令生效）
    if any(t.lower() == "-whatif" for t in toks[ci + 1:]):
        return None
    narrow = _ps_include_narrow(toks[ci + 1:])
    for t in toks[ci + 1:]:
        if t.startswith("-") or _CMD_FLAG.match(t) or t in (".", "./"):
            continue
        if _STRICT_DYN and depth == 0 and base in ("rm", "rmdir", "unlink", "shred", "del", "erase", "rd",
                                    "remove-item", "ri", "deltree", "srm", "truncate") and _DYN_TARGET.search(t):
            return f"删除目标含变量/命令替换（不可静态判定，且快照回滚盖不住）：{verb} {t}"
        cand = _norm(_wildcard_base(t), cwd)
        if _is_protected(cand, home):
            # -Include 字面模式窄化的盘符根删除：只删匹配项（对齐 Hermes）——系统目录（C:\Windows）仍然拒
            if narrow and _is_drive_root(cand):
                continue
            # 相对通配（rm *.tmp / rm -f *.log，cwd=家目录）：只删 cwd 的子项，不是删家目录本身
            if t[:1] in "*?[" and cand == home:
                continue
            return f"{verb} {t} → {cand}"
    return None


def _check_find(toks, cwd, home):
    """find <受保护根> … -delete / -exec rm"""
    ci = _cmd_index(toks)
    if ci is None or _base_name(toks[ci]) != "find":
        return None
    rest = toks[ci + 1:]
    roots = []
    for t in rest:
        if t.startswith("-"):
            break
        roots.append(t)
    if not roots:
        return None
    has_del = False
    for i, t in enumerate(rest):
        if t == "-delete":
            has_del = True
            break
        if t in ("-exec", "-execdir") and i + 1 < len(rest):
            if _base_name(rest[i + 1]) in _DELETE_VERBS:
                has_del = True
                break
            # sh -c 'rm -rf "$1"' / python3 -c '…rmtree…'：-exec 再包一层 shell 的删除
            tail = " ".join(rest[i + 1:])
            if _INTERP.search(tail) and (_DEL_INLINE.search(tail) or re.search(r"(?i)(?:^|\s)(?:rm|rmdir|unlink|shred)\s", tail)):
                has_del = True
                break
    if not has_del:
        return None
    for r in roots:
        cand = _norm(_wildcard_base(r), cwd)
        if _is_protected(cand, home):
            # 相对根（. / ./sub / 相对 glob）解析到家目录本身：只删 cwd 子树（find . -name '*.tmp' -delete）
            rel = not (r.startswith(("/", "~")) or _WIN_PATH.match(r) or _WIN_ENV.search(r))
            if rel and cand == home:
                continue
            return f"find {r} … 删除 → {cand}"
    return None


def _check_redirects(seg, cwd, home):
    """重定向覆盖/清空受保护路径（放行 /dev/null、/dev/stdout 等设备汇）"""
    i, n = 0, len(seg)
    while i < n:
        ch = seg[i]
        if ch in "'\"`":
            j = seg.find(ch, i + 1)
            i = (j + 1) if j != -1 else n
            continue
        if ch != ">":
            i += 1
            continue
        j = i + 1
        if j < n and seg[j] == ">":
            j += 1
        if j < n and seg[j] == "|":
            j += 1
        if j < n and seg[j] == "&":  # >&2 / 2>&1 之类 fd 复制
            i = j + 1
            continue
        k = j
        while k < n and seg[k] in " \t":
            k += 1
        if k >= n:
            break
        if seg[k] in "'\"":
            q = seg[k]
            e = seg.find(q, k + 1)
            path = seg[k + 1:e] if e != -1 else seg[k + 1:].rstrip()
            i = (e + 1) if e != -1 else n
        else:
            m = re.match(r"[^\s;|&<>()]+", seg[k:])
            path = m.group(0) if m else ""
            i = k + (m.end() if m else 0)
        if path and not path.startswith("-") and not _is_dev_sink(path):
            cand = _norm(_wildcard_base(path), cwd)
            if _is_protected(cand, home):
                return f"重定向写 {path} → {cand}"
    return None


def _opt_values(args, short, longs):
    """取选项的取值（值形如 `-o V` / `-oV` / `--out V` / `--out=V`）。
    short 传单字母（如 "-o"）可为 None；longs 是长选项列表"""
    vals = []
    i = 0
    while i < len(args):
        a = args[i]
        if a in longs or (short and a == short):
            if i + 1 < len(args):
                vals.append(args[i + 1])
            i += 2
            continue
        done = False
        for lg in longs:
            if a.startswith(lg + "="):
                vals.append(a.split("=", 1)[1])
                done = True
                break
        if done:
            i += 1
            continue
        if short and a.startswith("-") and not a.startswith("--") and short[1] in a[1:]:
            idx = a.index(short[1], 1)
            if idx == len(a) - 1:
                if i + 1 < len(args):
                    vals.append(args[i + 1])
            else:
                vals.append(a[idx + 1:])
        i += 1
    return vals


def _check_inplace_writes(toks, cwd, home):
    """dd of=、mkfs、tee、sed -i / perl -pi 指向受保护路径；输出选项写入（curl -o / wget -O /
    sort -o / git --output / git archive -o，对齐 Hermes output_options）指向受保护/敏感路径"""
    ci = _cmd_index(toks)
    if ci is None:
        return None
    verb = toks[ci]
    base = _base_name(verb)
    args = toks[ci + 1:]
    if base in ("cp", "install", "ln", "copy-item", "cpi"):
        # cp/install/ln src dst：dst 落在受保护路径（自身配置/凭据/系统目录）→ 拒
        pos = [t for t in args if not t.startswith("-") and not _CMD_FLAG.match(t)]
        if len(pos) >= 2:
            cand = _norm(_wildcard_base(pos[-1]), cwd)
            if _is_protected(cand, home):
                return f"{base} → 覆盖受保护路径 {cand}"
        return None
    if base in ("tar", "bsdtar", "unzip", "7z", "7za", "cpio"):
        # 解包/解压到受保护目录（覆盖式写入）
        dest = None
        for i, t in enumerate(args):
            low = t.lower()
            if base in ("tar", "bsdtar") and t == "-C" and i + 1 < len(args):
                dest = args[i + 1]
            elif base == "unzip" and t == "-d" and i + 1 < len(args):
                dest = args[i + 1]
            elif base in ("7z", "7za") and low.startswith("-o"):
                dest = t[2:].strip('"\'') or (args[i + 1] if i + 1 < len(args) and not args[i + 1].startswith("-") else None)
            elif base == "cpio" and t == "-D" and i + 1 < len(args):
                dest = args[i + 1]
            elif base in ("tar", "bsdtar") and low.startswith("-c") and "=" in t:
                pass
        if dest:
            cand = _norm(_wildcard_base(dest), cwd)
            if _is_protected(cand, home):
                return f"{base} 解包到受保护路径 {dest} → {cand}"
        return None
    if base in ("curl", "wget", "sort") or base == "git":
        # 选项中介写入：`curl -o F`、`wget -O F`、`sort -o F`、`git log --output=F`、`git archive -o F`
        # 与 `> F` 等价地覆盖目标（Hermes output_options：ParseGap）
        writes = []
        if base == "curl":
            writes = _opt_values(args, "-o", ["--output"])
        elif base == "wget":
            writes = _opt_values(args, "-O", ["--output-document"])
        elif base == "sort":
            writes = _opt_values(args, "-o", ["--output"])
        elif base == "git":
            writes = _opt_values(args, None, ["--output"])
            sub, rest = _git_subcommand(args)
            if sub == "archive":
                writes += _opt_values(rest, "-o", ["--output"])
        for v in writes:
            if not v or v == "-" or _is_dev_sink(v):
                continue
            cand = _norm(_wildcard_base(v), cwd)
            if _is_protected(cand, home):
                return f"{base} 输出选项写受保护路径 {v} → {cand}"
        return None
    if base in ("set-content", "add-content", "out-file"):
        # PowerShell 写文件（自身配置篡改）
        for t in args:
            if t.startswith("-"):
                continue
            cand = _norm(_wildcard_base(t), cwd)
            if _is_protected(cand, home):
                return f"{base} → 写入受保护路径 {cand}"
        return None
    if base == "dd":
        for t in args:
            if t.lower().startswith("of="):
                p = t[3:]
                if p and not _is_dev_sink(p):
                    cand = _norm(_wildcard_base(p), cwd)
                    if _is_protected(cand, home):
                        return f"dd of={p} → {cand}"
        return None
    if base.startswith("mkfs"):
        for t in args:
            if t.startswith("-"):
                continue
            cand = _norm(_wildcard_base(t), cwd)
            if _is_protected(cand, home):
                return f"{base} {t} → {cand}"
        return None
    if base == "tee":
        for t in args:
            if t.startswith("-"):
                continue
            if _is_dev_sink(t):
                continue
            cand = _norm(_wildcard_base(t), cwd)
            if _is_protected(cand, home):
                return f"tee {t} → {cand}"
        return None
    if base == "robocopy":
        # robocopy <src> <dst> /MIR：镜像会删 dst 里的多余文件
        if any(t.lower() in ("/mir", "/purge") for t in args):
            pos = [t for t in args if not t.startswith("/")]
            if len(pos) >= 2:
                cand = _norm(_wildcard_base(pos[1]), cwd)
                if _is_protected(cand, home):
                    return f"robocopy /MIR → {cand}"
        return None
    if base in ("sed", "gsed", "perl", "ruby"):
        inline = any(re.match(r"(?i)^(?:-[A-Za-z]*i|--in-place)", t) for t in args)
        if inline:
            for t in args:
                if t.startswith("-"):
                    continue
                cand = _norm(_wildcard_base(t), cwd)
                if _is_protected(cand, home):
                    return f"{verb} 原地改 {t} → {cand}"
        return None
    return None


_API_CALL = re.compile(
    r"(?i)(?:shutil\.rmtree|os\.(?:remove|unlink|rmdir|removedirs)|fs\.(?:rmSync|rm|unlink|rmdir|rmdirSync|unlinkSync)"
    r"|\.(?:rmSync|rmdirSync|unlinkSync)|\[IO\.Directory\]::Delete|Directory\.Delete)\s*\(\s*['\"]([^'\"]{1,300})['\"]"
)
# 内联代码写入 API（自身配置篡改检测：python open(path,'w') / Path(path).write_text / 追加模式）
_WRITE_API_CALL = re.compile(
    r"(?i)(?:open|io\.open)\s*\(\s*['\"]([^'\"\n]{1,300})['\"]\s*,\s*(?:mode\s*=\s*)?['\"][^'\"\n]*[wax+]"
    r"|(?:Path|pathlib\.Path)\s*\(\s*['\"]([^'\"\n]{1,300})['\"]\s*\)\s*\.\s*(?:write_text|write_bytes)\s*\("
)


def _check_power(toks):
    """关机/重启/杀所有进程（对齐 Hermes hardline）"""
    ci = _cmd_index(toks)
    if ci is None:
        return None
    base = _base_name(toks[ci])
    if base in ("shutdown", "reboot", "halt", "poweroff"):
        return f"关机/重启系统命令 {base}"
    args = toks[ci + 1:]
    if base == "init" and any(t in ("0", "6") for t in args):
        return "init 0/6 关机/重启"
    if base == "killall5":
        return "killall5 杀所有进程"
    if base in ("wmic", "vssadmin", "bcdedit") and any(t.lower() in ("delete", "delete shadows") for t in args):
        return f"{base} delete（删系统对象/卷影副本/启动项）"
    # Windows 磁盘/卷破坏（对齐 Hermes windows_hardline：mkfs/dd 的 Windows 对应物）；裸 -WhatIf 只预览本段
    if base in ("clear-disk", "format-volume", "remove-partition", "reset-physicaldisk", "initialize-disk"):
        if any(t.lower() == "-whatif" for t in args):
            return None
        return f"破坏磁盘/卷命令 {base}"
    if base == "diskpart":
        return "diskpart（磁盘分区管理等破坏性操作）"
    if base == "cipher" and any(t.lower().startswith("/w") for t in args):
        return "cipher /w（擦除磁盘空闲空间）"
    if base == "kill" and args:
        # `kill -9 -1`（信号 + pid -1 = 所有进程）；`kill -1 1234` 是给单个 pid 发 SIGHUP，放行
        if args[0].startswith("-") and any(t == "-1" for t in args[1:]):
            return "kill 杀所有进程（-1）"
    return None


def _check_ssh(toks, cwd, home, depth=0):
    """ssh [选项] host <远程命令…>：远程命令文本递归走同一套检查（对齐 Hermes remote_power/remote_vcs）"""
    if depth >= 2:
        return None
    ci = _cmd_index(toks)
    if ci is None:
        return None
    base = _base_name(toks[ci])
    if base not in ("ssh", "mosh"):
        return None
    args = toks[ci + 1:]
    i = 0
    while i < len(args):
        t = args[i]
        if t.startswith("-"):
            # -o Key=Value / -p 22 / -i key 等带值选项：两字母开关若后还有非选项 token 就跳过它
            if len(t) == 2 and t[1] in "bBcDEeFIiJLlmoOpQRSwW":
                i += 2
            else:
                i += 1
            continue
        break
    if i >= len(args) - 1:
        return None  # 只有 host（交互登录），没有远程命令
    remote = " ".join(args[i + 1:])
    h = _danger_in_text(remote, cwd, depth + 1)
    if h:
        return f"ssh 远程命令 {h}"
    # 远程仓库破坏性操作（对齐 Hermes remote_vcs）：强推 / 硬重置 / 强制清理
    if re.search(r"(?i)\bgit\b[^\n]*\b(?:push\b[^\n]*?(?:\s-f\b|\s--force\b|\s\+\S)|reset\s+--hard|clean\s+-[a-z]*f)", remote):
        return f"ssh 远程 git 破坏性操作（{remote[:80]}）"
    return None


def _git_subcommand(args):
    """跳过 git 全局选项（-C/-c/--git-dir/--work-tree…），返回 (子命令, 其后的参数)"""
    i = 0
    while i < len(args):
        t = args[i]
        if t.startswith("-"):
            if t in ("-C", "-c", "--git-dir", "--work-tree", "--namespace", "--exec-path", "--super-prefix"):
                i += 2
            else:
                i += 1
            continue
        return t, args[i + 1:]
    return None, []


def _check_git(toks):
    """对齐 Hermes self_repo_guard / git_options：不可恢复的 git 历史改写一律拒"""
    ci = _cmd_index(toks)
    if ci is None or _base_name(toks[ci]) != "git":
        return None
    sub, rest = _git_subcommand(toks[ci + 1:])
    if sub in ("filter-branch", "filter-repo"):
        return f"git {sub}（改写全部历史，不可恢复）"
    if sub == "reflog" and rest and rest[0] == "expire":
        return "git reflog expire（清空 reflog，丢掉找回途径）"
    if sub == "update-ref" and "-d" in rest:
        return "git update-ref -d（删引用）"
    if sub == "gc" and any(t.startswith("--prune=now") for t in rest):
        return "git gc --prune=now（立即清理不可达对象）"
    return None


def _check_sudo_stdin(toks):
    """sudo -S / --stdin：密码从管道读（对齐 Hermes sudo_stdin hardline）"""
    for i, t in enumerate(toks):
        if _base_name(t) != "sudo":
            continue
        vals = _WRAPPER_VALUE_OPTS["sudo"]
        j = i + 1
        while j < len(toks):
            a = toks[j]
            if not a.startswith("-"):
                break
            if a == "--stdin" or (not a.startswith("--") and "S" in a[1:] and "s" not in a[1:]):
                return "sudo -S/--stdin（密码从 stdin 读，脚本化提权）"
            opt = a.split("=", 1)[0]
            j += 2 if (opt in vals and "=" not in a) else 1
        return None
    return None


def _check_segment(seg, cwd, home, depth=0):
    toks = _shell_tokens(seg)
    if not toks:
        return None
    hit = _check_delete_targets(toks, cwd, home, depth)
    if hit:
        return hit
    hit = _check_find(toks, cwd, home)
    if hit:
        return hit
    hit = _check_redirects(seg, cwd, home)
    if hit:
        return hit
    hit = _check_inplace_writes(toks, cwd, home)
    if hit:
        return hit
    hit = _check_power(toks)
    if hit:
        return hit
    hit = _check_git(toks)
    if hit:
        return hit
    hit = _check_sudo_stdin(toks)
    if hit:
        return hit
    return _check_ssh(toks, cwd, home, depth)


_SHELLS = r"(?:bash|sh|zsh|dash|ksh|pwsh|powershell|python3?|py|node|perl|ruby|eval|source)"
_DEL_WORD = r"(?:rm|rmdir|unlink|shred|mv|truncate)"


def _check_control_flow(text, cwd, home):
    """shell 控制流 / 管道 / 进程替换里的删除（受保护路径为源时）"""
    if not text or len(text) > 200_000:
        return None
    # 引号正文是数据（对齐 Hermes quoted_newlines/grep_spans）：先遮掉再跑 `(?is)` 多行正则，
    # 防 `echo "for f in /etc/*; do rm -f $f; done"` 这类打印文本误伤；
    # 真会执行的引号载荷（bash -c '…' / eval "…" / heredoc 喂解释器）已由 2b/heredoc 路径提取后递归扫
    text = _mask_quotes_all(text)
    # a) for VAR in <含受保护路径的词…>; do … $VAR … 删除 … done
    for m in re.finditer(r"(?is)\bfor\s+([A-Za-z_]\w*)\s+in\s+([^\n;|&]+)", text):
        var, words = m.group(1), m.group(2)
        prot = None
        for w in words.split():
            w2 = w.strip("'\"")
            if not w2:
                continue
            cand = _norm(_wildcard_base(w2), cwd)
            if _is_protected(cand, home):
                prot = (w2, cand)
                break
        if not prot:
            continue
        rest = text[m.end():]
        dn = rest.find("done")
        body = rest[:dn] if dn != -1 else rest[:2000]
        if re.search(r"(?i)\b" + _DEL_WORD + r"\b[^\n;|&]*\$\{?" + re.escape(var) + r"\b", body):
            return f"循环删除：for {var} in {prot[0]} … {prot[1]}"
    # b) find/ls <受保护根> … | xargs rm / | while read … rm
    for m in re.finditer(r"(?is)(?:^|[;&|\n])\s*(?:find|ls)\s+([^\n|]*)\|([^\n]*)", text):
        fargs, after = m.group(1), m.group(2)
        root_hit = None
        for w in fargs.split():
            if w.startswith("-") or w.startswith("(") or w.startswith("!"):
                continue
            cand = _norm(_wildcard_base(w.strip("'\"")), cwd)
            if _is_protected(cand, home):
                root_hit = (w, cand)
                break
        if not root_hit:
            continue
        if re.search(r"(?i)\bxargs\b[^\n]*\b" + _DEL_WORD + r"\b", after):
            return f"find {root_hit[0]} | xargs 删除 → {root_hit[1]}"
        if re.search(r"(?i)\bwhile\s+read\b[^\n]*", after) and re.search(
            r"(?i)\b" + _DEL_WORD + r"\b", after
        ):
            return f"find {root_hit[0]} | while read … 删除 → {root_hit[1]}"
    # d) 进程替换喂解释器：bash <(curl …) / source <(wget …)
    if re.search(r"(?i)\b" + _SHELLS + r"\b[^\n]*<\(\s*(?:curl|wget)\b", text):
        return "进程替换执行远端内容（<( curl/wget )）"
    return None


def _danger_in_text(text, cwd, depth=0):
    """从一段命令/脚本文本里找删除受保护路径；返回命中的描述字符串或 None"""
    if not text:
        return None
    _charge(len(text))
    home = _home()
    # 0) 直接的删除 API 调用：shutil.rmtree('/etc/x')、os.remove('C:\Windows\x')、[IO.Directory]::Delete(...)
    for m in _API_CALL.finditer(text):
        cand = _norm(_wildcard_base(m.group(1)), cwd)
        if _is_protected(cand, home):
            return f"{m.group(0)[:60]} → {cand}"
    # 0b) 内联代码写入受保护路径（自身配置/凭据篡改）：open('~/.lyzbot/config.toml','w') / Path(...).write_text(...)
    for m in _WRITE_API_CALL.finditer(text):
        p = m.group(1) or m.group(2)
        if not p:
            continue
        cand = _norm(_wildcard_base(p), cwd)
        if _is_protected(cand, home):
            return f"内联代码写入受保护路径 {p} → {cand}"
    # 0c) 命令替换 $( … ) / `…`：把里面的命令当命令递归分析（对齐 Hermes：echo $(rm …)）
    if depth < 2 and ("$(" in text or "`" in text):
        for inner in _cmd_substs(text):
            if inner and len(inner) <= 2000:
                h = _danger_in_text(inner, cwd, depth + 1)
                if h:
                    return f"命令替换 {h}"
    # 0d) 子进程 API：subprocess.run([...]) / os.system('...') —— 参数拼回命令行再分析
    if depth < 2:
        for m in _SUBPROC_OBJ.finditer(text):
            arg = m.group(1)
            parts = re.findall(r"'([^']*)'|\"([^\"]*)\"", arg)
            cmdline = " ".join((a or b) for a, b in parts).strip()
            if cmdline and cmdline != text:
                h = _danger_in_text(cmdline, cwd, depth + 1)
                if h:
                    return f"子进程调用 {h}"
    # 0e) shell 控制流 / 管道 / 进程替换（for … in <受保护> … rm $var / find <根> | xargs rm / bash <(curl …)）
    if depth < 2:
        h = _check_control_flow(text, cwd, home)
        if h:
            return h
    # 0f) 顶层命令行：删除目标含未解析变量/命令替换（$()/反引号会被分段器切走 → 正文正则兜底）
    if depth == 0 and _STRICT_DYN:
        m = _DYN_DEL_RE.search(_mask_prose(text))
        if m:
            return f"删除目标含变量/命令替换（不可静态判定，且快照回滚盖不住）：{m.group(0).strip()[:80]}"
    # 1) 逐段检查直接命令（引号内的 ; | & 不算分隔符；命令位锚定 → echo/git commit 的引号正文不误伤）
    for seg in _split_segments(text):
        seg = seg.strip()
        if not seg:
            continue
        hit = _check_segment(seg, cwd, home, depth)
        if hit:
            return hit
    # 2) 解释器内嵌删除：整段文本看「解释器 + 删除 API + 受保护路径字面量」
    if _INTERP.search(text) and (_DEL_INLINE.search(text) or _WRITE_INLINE.search(text)):
        lits = re.findall(r'"([^"]{1,400})"', text) + re.findall(r"'([^']{1,400})'", text)
        for lit in lits:
            if depth < 2 and re.search(r"(?i)(shutil|os\.|rmtree|unlink|Remove-Item|rm\s+-|rd\s+|del\s+|Directory\.Delete|Set-Content|Add-Content|Out-File|write_text|write_bytes)", lit):
                h = _danger_in_text(lit, cwd, depth + 1)
                if h:
                    return f"内嵌删除 {h}"
            if re.match(r"(?i)(?:[a-z]:[\\/]|/|~|\\\\|\$env:|%[A-Za-z]+%)", lit):
                cand = _norm(_wildcard_base(lit), cwd)
                if _is_protected(cand, home):
                    return f"内嵌删除 {lit} → {cand}"
    # 2b) 脚本载荷：eval/source/. 的字符串是代码；osascript 字符串里可能带文件操作路径
    if depth < 2:
        is_shell = re.search(r"(?i)\b(?:eval|source)\b|(?:^|\s)\.\s+\S|\b(?:bash|sh|zsh|dash|ksh|powershell|pwsh|cmd)\b[^\n]*\s(?:-c|-Command)\s", text)
        is_osa = re.search(r"(?i)\bosascript\b", text)
        if is_shell or is_osa:
            lits = re.findall(r'"([^"\n]{1,400})"', text) + re.findall(r"'([^'\n]{1,400})'", text)
            for lit in lits:
                h = _danger_in_text(lit, cwd, depth + 1)
                if h:
                    return f"内嵌删除 {h}"
                if is_osa and re.match(r"(?i)(?:/|~|[a-z]:[\\/])", lit):
                    cand = _norm(_wildcard_base(lit), cwd)
                    if _is_protected(cand, home):
                        return f"osascript 文件操作 {lit} → {cand}"
    return None


_ANSI_C = re.compile(r"\$'((?:[^'\\]|\\.)*)'")
_ESCAPED_WORD = re.compile(r"\\(?=[A-Za-z0-9$`\"'])")


def _expand_ansi_c(s):
    def rep(m):
        try:
            return bytes(m.group(1), "utf-8").decode("unicode_escape")
        except Exception:
            return m.group(0)

    return _ANSI_C.sub(rep, s)


def _expand_braces(s):
    """brace 展开（对齐 Hermes variation_selectors）：{etc,usr} → 各组合（限 16 个）"""
    m = re.search(r"\{([^{}\s]{1,80})\}", s)
    if not m:
        return [s]
    alts = m.group(1).split(",")
    if len(alts) < 2 or len(alts) > 8:
        return [s]
    out = []
    for a in alts:
        out.extend(_expand_braces(s[:m.start()] + a + s[m.end():]))
        if len(out) >= 16:
            break
    return out[:16]


_SUBST_LIT = re.compile(r"\$\(\s*(?:echo|printf)\s+([^()$`]+?)\s*\)|`\s*(?:echo|printf)\s+([^`]+?)\s*`")

# ${VAR:-/etc} / ${VAR-/etc} → 默认值（shell 在变量为空/未设时使用这个值）
_PARAM_DEFAULT = re.compile(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?[-=]([^}$`]{1,200})\}")


def _expand_param_defaults(s):
    try:
        return _PARAM_DEFAULT.sub(lambda m: m.group(1), s)
    except Exception:
        return s

_INVISIBLE = frozenset(map(ord, "\u200b\u200c\u200d\u2060\ufeff\u00ad\u180e\u2061\u2062\u2063\u2064"))


def _is_invisible_code(o):
    return o in _INVISIBLE or 0xFE00 <= o <= 0xFE0F or 0xE0100 <= o <= 0xE01EF or 0xE0000 <= o <= 0xE007F


def _strip_invisible(s):
    """剥掉隐形字符（零宽 / variation selector / tag 字符）——对齐 Hermes variation_selectors"""
    if all(not _is_invisible_code(ord(c)) for c in s):
        return s
    return "".join(c for c in s if not _is_invisible_code(ord(c)))


def _decode_tag_chars(s):
    """U+E0000 区 tag 字符 → ASCII（用隐形 tag 字符编码藏命令）"""
    if not any(0xE0000 <= ord(c) <= 0xE007F for c in s):
        return s
    out = []
    for c in s:
        o = ord(c)
        if 0xE0000 <= o <= 0xE007F:
            code = o - 0xE0000
            if 0x20 <= code <= 0x7E:
                out.append(chr(code))
            continue
        out.append(c)
    return "".join(out)


def _expand_cmd_subst(s):
    """字面量 $(echo PATH) / `echo PATH` → PATH（真实 shell 会这样展开）"""
    def rep(m):
        body = (m.group(1) or m.group(2) or "").strip()
        return body.strip("'\"")

    try:
        return _SUBST_LIT.sub(rep, s)
    except Exception:
        return s


def _env_split_payloads(cmd):
    """GNU env -S / --split-string '字符串'：env 会把字符串拆成 argv 再执行（对齐 Hermes env_split）"""
    out = []
    if not re.search(r"(?i)\benv\b", cmd):
        return out
    try:
        for seg in _split_segments(cmd):
            toks = _shell_tokens(seg)
            ci = next((k for k, t in enumerate(toks) if _base_name(t) == "env"), None)
            if ci is None:
                continue
            args = toks[ci + 1:]
            for i, t in enumerate(args):
                if t in ("-S", "--split-string") and i + 1 < len(args):
                    out.append(args[i + 1])
                elif t.startswith("--split-string="):
                    out.append(t.split("=", 1)[1])
                elif t.startswith("-S") and len(t) > 2 and not t.startswith("--"):
                    out.append(t[2:])
    except Exception:
        pass
    return out


_PS_BT_ESCAPE = re.compile(r"`[nr]")


def _variants(cmd):
    """抗混淆变体（去重保序）：原文 / ANSI-C 展开 / 行继续折叠 / 去反斜杠转义 / brace 展开 / 字面量命令替换 / 隐形字符剥离与 tag 解码，及组合"""
    ans = _expand_ansi_c(cmd)
    lc = cmd.replace("\\\n", "").replace("\\\r\n", "")
    sub = _expand_cmd_subst(cmd)
    inv = _strip_invisible(cmd)
    tag = _decode_tag_chars(cmd)
    out = [
        cmd,
        ans,
        lc,
        sub,
        _expand_cmd_subst(ans),
        _expand_param_defaults(cmd),
        _expand_param_defaults(ans),
        inv,
        tag,
        _strip_invisible(ans),
        _ESCAPED_WORD.sub("", cmd),
        _ESCAPED_WORD.sub("", ans),
        _expand_ansi_c(lc),
    ]
    for v in (cmd, ans, inv):
        out.extend(_expand_braces(v))
    # PowerShell 反引号转义 `n `r（=CRLF）→ 语句分隔 ";"（仅 PowerShell/cmd 语境；变体只增不减，
    # 原文本照常全扫，不会因此放行任何东西）
    if re.search(r"(?i)\b(?:powershell|pwsh|cmd)\b", cmd) and _PS_BT_ESCAPE.search(cmd):
        out.append(_PS_BT_ESCAPE.sub("; ", cmd))
    # GNU env -S / --split-string：字符串载荷投影成独立变体（env 会把它拆成 argv 执行）
    out.extend(_env_split_payloads(cmd))
    seen, res = set(), []
    for v in out:
        if v and v not in seen:
            seen.add(v)
            res.append(v)
    return res[:28]


_HEREDOC_OPEN = re.compile(r"<<-?\s*(['\"]?)([A-Za-z_][A-Za-z0-9_]*)\1")
_HEREDOC_FEEDER = re.compile(
    r"(?i)\b(?:python3?|py|node|perl|ruby|bash|sh|zsh|dash|ksh|powershell|pwsh|eval)\b"
)


def _strip_inert_heredocs(text):
    """剥离惰性 heredoc 正文（喂给解释器/shell 的 heredoc 是代码，保留扫描）"""
    if "<<" not in text:
        return text
    lines = text.split("\n")
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        out.append(line)
        m = _HEREDOC_OPEN.search(line)
        i += 1
        if not m:
            continue
        tag = m.group(2)
        head = line[:m.start()]
        body_start = i
        while i < len(lines) and lines[i].strip() != tag:
            i += 1
        if _HEREDOC_FEEDER.search(head):
            out.extend(lines[body_start:i])  # 解释器执行：保留
        if i < len(lines):
            out.append(lines[i])  # 终止行
            i += 1
    return "\n".join(out)


_FETCH_CMDS = ("curl", "wget")
_EXEC_RUNNERS = {"bash", "sh", "zsh", "dash", "ksh", "python", "python3", "py", "source", "."}


def _fetch_targets(toks, ci):
    """curl/wget 写出的本地文件（-o/--output/-O/--output-document/--output-document=）"""
    base = _base_name(toks[ci])
    args = toks[ci + 1:]
    out = []
    for i, t in enumerate(args):
        low = t.lower()
        if base == "curl" and t == "-O":
            continue  # curl -O 用远端文件名，无参
        if low in ("-o", "--output", "--output-document") and i + 1 < len(args):
            out.append(args[i + 1])
        elif low.startswith("--output=") or low.startswith("--output-document="):
            out.append(t.split("=", 1)[1])
        elif base == "curl" and t.startswith("-o") and len(t) > 2 and not t.startswith("--"):
            out.append(t[2:])
    return out


def _check_fetch_exec(text, cwd):
    """同一条命令字符串里：curl/wget 下载到文件 + 后续段执行该文件（对齐 Hermes fetch_exec）"""
    fetched = []
    for seg in _split_segments(text):
        seg = seg.strip()
        if not seg:
            continue
        toks = _shell_tokens(seg)
        ci = _cmd_index(toks) if toks else None
        if ci is None:
            continue
        base = _base_name(toks[ci])
        if base in _FETCH_CMDS:
            for p in _fetch_targets(toks, ci):
                if p and p != "-" and not _is_dev_sink(p):
                    fetched.append(_norm(p, cwd))
            continue
        if not fetched:
            continue
        args = toks[ci + 1:]
        cand = None
        if base in _EXEC_RUNNERS:
            cand = next((a for a in args if not a.startswith("-")), None)
        elif toks[ci].startswith(("./", "/", "~")) or "/" in toks[ci]:
            cand = toks[ci]
        if cand and _norm(cand, cwd) in fetched:
            return f"下载后直接执行 {cand}"
    return None


_B64_TOKEN = re.compile(r"[A-Za-z0-9+/]{8,}={0,2}")


_PS_ENC_FULL = re.compile(
    r"(?i)-(?:e|en|enc|enco|encod|encode|encoded|encodedc|encodedco|encodedcom|encodedcomm|"
    r"encodedcomma|encodedcomman|encodedcommand|ec)\b"
)


def _check_ps_encoded(text, cwd, depth=0):
    """PowerShell -EncodedCommand（含所有前缀拼写 -e/-enc/-ec…）：base64(UTF-16LE) 解码后递归扫
    （对齐 Hermes powershell_options: 前缀别名也算 EncodedCommand）"""
    if depth >= 2:
        return None
    has_ps = re.search(r"(?i)\b(?:pwsh|powershell|powershell_ise)(?:\.exe)?\b", text)
    pats = [r"(?i)-(?:encodedcommand|ec)\b"] if not has_ps else [_PS_ENC_FULL.pattern]
    for pat in pats:
        for m in re.finditer(pat + r"\s+['\"]?([A-Za-z0-9+/=]{8,})['\"]?", text):
            tok = m.group(1)
            try:
                raw = base64.b64decode(tok + "=" * (-len(tok) % 4))
            except Exception:
                continue
            for enc in ("utf-16-le", "utf-8"):
                try:
                    dec = raw.decode(enc)
                except Exception:
                    continue
                if not dec.strip():
                    continue
                h = _danger_in_text(dec, cwd, depth + 1)
                if h:
                    return f"PowerShell 编码命令（-EncodedCommand 解码后）{h}"
    return None


def _check_base64(text, cwd, depth=0):
    """base64 解码后喂给 shell：把可解码的 base64 块解出来递归扫（对齐 Hermes 的编码绕过思路）"""
    if depth >= 2:
        return None
    if not re.search(r"(?i)\bbase64\b[^\n;|&]*?(?:\s-d\b|\s--decode\b|\s-D\b)", text):
        return None
    for m in _B64_TOKEN.finditer(text):
        tok = m.group(0)
        try:
            raw = base64.b64decode(tok + "=" * (-len(tok) % 4))
            dec = raw.decode("utf-8", "ignore")
        except Exception:
            continue
        if not dec or any(ord(c) < 32 and c not in "\n\r\t" for c in dec):
            continue
        h = _danger_in_text(dec, cwd, depth + 1)
        if h:
            return f"base64 解码内容 {h}"
    return None


def _scan(text, cwd):
    for v in _variants(text):
        v = _strip_inert_heredocs(v)
        h = _danger_in_text(v, cwd)
        if h:
            return h
        h = _check_fetch_exec(v, cwd)
        if h:
            return h
        h = _check_base64(v, cwd)
        if h:
            return h
        h = _check_ps_encoded(v, cwd)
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
    if len(cmd) > 100_000:
        return "命令过长（>100k 字符），无法完成安全审查（fail-closed 拒绝）"
    global _BUDGET, _STRICT_DYN
    _BUDGET = _Budget(1_500_000 + 100 * len(cmd))
    _STRICT_DYN = True
    try:
        hit = _scan(cmd, cwd)
        if hit:
            return f"危险命令被守卫拒绝（{hit}）"
        _STRICT_DYN = False  # 脚本内容不做动态目标硬拒（rules.py 仍会 ask）
        for sp in _script_paths(cmd)[:8]:
            cands = [sp] if re.match(r"(?i)(?:[a-z]:[\\/]|/|~|\\\\|\.)", sp) else [os.path.join(cwd, sp), os.path.join(os.getcwd(), sp)]
            for cand in cands:
                try:
                    if os.path.isfile(cand) and os.path.getsize(cand) <= 1024 * 1024:
                        with open(cand, "r", encoding="utf-8", errors="replace") as f:
                            body = f.read(200000)
                        _BUDGET.left += 100 * len(body)
                        h2 = _scan(body, cwd)
                        if h2:
                            return f"脚本 {os.path.basename(cand)} 内容会删除受保护系统路径（{h2}）"
                        break
                except OSError:
                    continue
        return None
    except _BudgetExceeded:
        return "命令解析复杂度超出预算（病态嵌套/膨胀，无法完成安全审查）——fail-closed 拒绝"
    finally:
        _BUDGET = None
        _STRICT_DYN = False
