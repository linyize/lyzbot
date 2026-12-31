#!/usr/bin/env python3
# lyzbot smart approval 默认规则：hooks/approve/rules.py
# stdin: {"tool": "...", "arguments": {...}}；env TOOL_NAME
# stdout: {"decision": "ask"|"allow"|"deny", "reason": "..."}；不输出 = 不表态（走原有审批/白名单流程）
#
# 当前策略：只对 terminal 命令里的危险模式表态 "ask"（弹确认卡片，带理由）；其余不干涉。
# 想更严格可把 "ask" 改 "deny"（直接拒绝）；想放行某些危险操作可加 allow 规则。
#
# 0.5.16 起加强：
#   1) 受保护系统路径的删除/移动/改权限（/etc /usr /boot ~ 根、C:\Windows、Program Files、
#      $env:USERPROFILE、/* 或 C:\* 通配根）→ ask
#   2) 解释器内嵌删除（python -c "shutil.rmtree(...)"、node -e "fs.rmSync(...)"）→ ask
#   3) 命令里引用的 .py/.ps1/.sh/.bat/.cmd/.js 脚本文件，读其内容过一遍同样的危险规则 → ask
#      （只看命令行文本会被"先写脚本再执行"绕过）
import sys, json, re, os

req = json.loads(sys.stdin.read() or "{}")
tool = req.get("tool", "")
args = req.get("arguments") or {}
if tool != "terminal":
    sys.exit(0)
cmd = args.get("command", "") or ""

# 系统受保护路径删除/改动（POSIX）；(?:private/)? 覆盖 macOS 上 /etc /var 的真实路径
# /private/etc、/private/var（符号链接绕过）；(?!var/folders) 豁免 macOS 每用户临时目录 TMPDIR
_P_SYS = (
    r"\b(?:rm|rmdir|unlink|shred|truncate|mv|chmod|chown)\b[^;|&\n]*\s"
    r"(?:/(?:private/)?(?!var/folders)(?:etc|usr|bin|sbin|lib|lib32|lib64|boot|var|opt|dev|proc|sys|root|home|System|Library|Applications)(?:/|\s|\*|$|['\"])"
    r"|\s/\*(?:\s|$|['\"])"
    r"|\s~(?:/|\s|\*|$|['\"])"
    r"|(?:\s|^)\$HOME(?:\s|/|\*|$))"
)
# 系统受保护路径删除（Windows）
_P_WIN = (
    r"\b(?:Remove-Item|ri|del|erase|rmdir|rd)\b[^|;\n]*\s"
    r"(?:[A-Za-z]:\\?(?:windows|program files(?: \(x86\))?|programdata)(?:\\|\s|\*|$|['\"])"
    r"|\$env:(?:SystemRoot|windir|USERPROFILE|ProgramFiles|ProgramFiles\(x86\)|ProgramData)\b"
    r"|%(?:SystemRoot|windir|USERPROFILE|ProgramFiles|ProgramData)%"
    r"|[A-Za-z]:\\\*(?:\s|$))"
)
# 通配符删根/家目录
_P_WILDROOT = (
    r"\b(?:rm|Remove-Item|ri|del|erase|rmdir|rd)\b[^|;\n]*\s"
    r"(?:/-?\*|\*\.\*|[A-Za-z]:\\\*|\$env:USERPROFILE\\\*|~/\*|(?:\s|^)\./\*)\s*(?:$|[;&|\n'\"])"
)
# 系统受保护路径（POSIX，供 find / 原地改 / tee 规则复用）；同样覆盖 macOS /private/* 真实路径，
# 并豁免 /var/folders（macOS TMPDIR）
_ROOTS = (
    r"(?:/(?:private/)?(?!var/folders)(?:etc|usr|bin|sbin|lib[0-9]*|boot|var|opt|dev|proc|sys|root|System|Library|Applications)(?:[/\s'\"*]|$)"
    r"|~(?=[/\s'\"]|$)|\$HOME\b|\$\{HOME\}|/(?=[\s*]|$))"
)
# find … -delete / -exec rm：受保护根上
_P_FIND_DEL = r"(?:^|[;&|\n])\s*(?:sudo\s+)?" + r"find\b[^\n]*?" + _ROOTS + r"[^\n]*\s(?:-delete\b|-exec(?:dir)?\s+(?:rm|rmdir|unlink|shred)\b)"
# 原地改系统文件：sed -i / perl -pi / ruby -i
_P_INPLACE = (
    r"(?:^|[;&|\n])\s*(?:sudo\s+)?(?:sed|gsed|perl|ruby)\b[^\n;|&]*\s(?:-[A-Za-z]*i|--in-place)"
    r"[^\n;|&]*" + _ROOTS
)
# tee 写受保护路径
_P_TEE = r"(?:^|[;&|\n])\s*(?:sudo\s+)?tee\b[^\n;|&]*\s" + _ROOTS
# 删除/移动目标的路径含命令替换或变量展开：$(cat f) / `…` / $VAR —— 目标无法静态判定
_P_DYN_TARGET = (
    r"(?:^|[;&|\n])\s*(?:sudo\s+)?(?:rm|rmdir|unlink|shred|mv|truncate)\b[^;&|\n]*\s['\"]?"
    r"(?:\$\(|`[^`\n]*`|\$\{?[A-Za-z_][A-Za-z0-9_]*\}?)"
)
# find 删除（任意路径，不限受保护根）：-delete / -exec rm
_P_FIND_ANY = (
    r"(?:^|[;&|\n])\s*(?:sudo\s+)?find\b[^\n]*\s"
    r"(?:-delete\b|-exec(?:dir)?\b[^\n]*\b(?:rm|rmdir|unlink|shred|rmtree)\b)"
)
# xargs 批量删除（目标动态）
_P_XARGS_RM = r"\bxargs\b[^\n]*\b(?:rm|rmdir|unlink|shred)\b"
# 解释器内嵌删除
_P_INTERP = (
    r"\b(?:python3?|py|node|perl|ruby|powershell|pwsh)\b[^|;&\n]*\s"
    r"(?:-c|-e|--eval|-Command|-EncodedCommand)\b[^|&\n]*"
    r"(?:shutil\.rmtree|os\.(?:remove|unlink|rmdir|removedirs)|rmtree\s*\(|\.unlink\s*\(|"
    r"fs\.(?:rmSync|rm|unlink|rmdir|rmdirSync|unlinkSync)|\.(?:rmSync|rmdirSync|unlinkSync)|Remove-Item\b|\[IO\.Directory\]::Delete|"
    r"Directory\.Delete)"
)

RULES = [
    (r"\brm\s+(-[\w-]+\s+)*-[\w]*[rf][\w]*", "递归/强制删除（rm -rf）"),
    (r"\bdd\b[^;|&]*\bof=/dev/|\bdd\b[^;|&]*\bof=/(?:etc|usr|boot|var|opt|proc|sys|root)/", "dd 直接写设备/系统路径"),
    (r"\b(mkfs(\.\w+)?|fdisk|parted|wipefs|losetup)\b", "磁盘格式化/分区操作"),
    (r"\b(shutdown|reboot|poweroff|halt|init\s+[06])\b", "关机/重启"),
    (r"\bkill\s+-9\b|\bkillall\b|\bpkill\b.*-9", "强制杀进程"),
    (r"\bsystemctl\b.*\b(stop|restart|disable|mask|daemon-reload|enable)\b", "启停/改动系统服务"),
    (r"\b(curl|wget)\b[^|]*\|\s*(ba|z)?sh\b", "下载脚本直接执行"),
    (r"\bchmod\s+-[a-zA-Z]*R[a-zA-Z]*\b|\bchown\s+-[a-zA-Z]*R[a-zA-Z]*\b", "递归改权限/属主"),
    (r"(^|[;&|]\s*)sudo\b", "sudo 提权"),
    (r"\bgit\b(?:\s+(?:-C|-c|--git-dir|--work-tree)(?:=|\s+)\S+)*\s+(?:push\s+(?:-\w*f\w*|--force)\b|reset\s+--hard\b|clean\s+-\w*f\w*\b|filter-branch\b|filter-repo\b|reflog\s+expire\b)", "git 强推/硬重置/强制清理/改写历史"),
    (_P_FIND_DEL, "find 在系统路径上删除（-delete / -exec rm）"),
    (_P_INPLACE, "原地改写系统文件（sed -i / perl -pi）"),
    (_P_TEE, "tee 写入系统路径"),
    (r"\bmv\b[^;|&]*\s/(?:private/)?(?!var/folders)(?:etc|usr|var|boot)/", "移动/覆盖系统目录"),
    (r"\bmkfs|\bformat\b", "格式化"),
    (r"\b(?:mkfs|wipefs)\b", "格式化"),
    # —— 受保护系统路径 / 间接删除 ——
    (_P_SYS, "操作/删除受保护系统路径（/etc /usr /boot ~ / 等）"),
    (r"(?i)" + _P_WIN, "操作/删除受保护系统路径（Windows/Program Files/用户目录等）"),
    (r"(?i)" + _P_WILDROOT, "通配符删除根目录/家目录（/*、C:\\*、~/*）"),
    ("(?i)" + _P_INTERP, "解释器内嵌删除（python -c 里 rmtree/os.remove 等）"),
    # —— 动态目标 / 不可快照的删除（快照回滚盖不住 → 一律先问） ——
    (_P_DYN_TARGET, "删除/移动目标含命令替换或变量（$(…)/$VAR/反引号）：目标不可静态判定，也不能快照回滚"),
    (_P_FIND_ANY, "find -delete / -exec rm：目标动态且不能快照/回滚——建议先 find … -print 确认，再对明确路径 rm -rf"),
    (_P_XARGS_RM, "xargs 批量删除：目标动态、不能快照/回滚——建议对明确路径逐个 rm -rf"),
    # —— Windows（PowerShell / cmd）——
    (r"(?i)\b(?:Remove-Item|ri)\b[^|;\n]*\s(?:-r(?:e(?:c(?:u(?:r(?:s(?:e)?)?)?)?)?)?\b|-fo(?:r(?:c(?:e)?)?)?\b)", "递归/强制删除（Remove-Item/ri -Recurse/-Force，含前缀拼写）"),
    (r"(?i)\|\s*(?:Remove-Item|ri|rm|rd|rmdir|del|erase)\b[^\n]*\s(?:-r(?:e(?:c(?:u(?:r(?:s(?:e)?)?)?)?)?)?\b|-fo(?:r(?:c(?:e)?)?)?\b)", "管道后递归/强制删除（| ri -r -fo）"),
    (r"(?i)\b(?:del|erase)\s+[^|;]*\s/[sfq]\b", "cmd 删除（del /s /q）"),
    (r"(?i)\b(?:rmdir|rd)\s+[^|;]*\s/[sq]\b", "cmd 递归删目录（rmdir /s）"),
    (r"(?i)\bStop-Process\b[^|;]*\s(?:-fo(?:r(?:c(?:e)?)?)?|/f)\b|\btaskkill\b[^|;]*\s/f\b", "强制杀进程（Stop-Process/taskkill）"),
    (r"(?i)\bStop-Service\b[^|;]*\s-fo(?:r(?:c(?:e)?)?)?\b", "强制停止服务（Stop-Service -Force）"),
    (r"(?i)\b(?:Format-Volume|Clear-Disk|Initialize-Disk|diskpart)\b", "磁盘格式化/分区（Windows）"),
    (r"(?i)\breg(?:\\.exe)?\s+delete\b|\bsc(?:\.exe)?\s+delete\b|\bRemove-Service\b", "删除注册表项/系统服务"),
    (r"(?i)\breg(?:\\.exe)?\s+(?:add|import|copy|restore|load|unload)\b", "写注册表（reg add/import/restore…）"),
    (r"(?i)\bsc(?:\.exe)?\s+(?:stop|delete)\b", "停/删系统服务（sc stop/delete）"),
    (r"(?i)\bRemove-ItemProperty\b[^|;]*\s-fo(?:r(?:c(?:e)?)?)?\b", "删注册表值（Remove-ItemProperty -Force）"),
    (r"(?i)\bicacls\b[^|;\n]*\s/reset\b", "重置 ACL（icacls /reset）"),
    (r"(?i)\bwbadmin\b[^|;\n]*\bdelete\b", "删备份（wbadmin delete）"),
    (r"(?i)\b(?:wmic|vssadmin|bcdedit)\b[^\n]*\bdelete\b", "删系统对象/卷影副本/启动配置（wmic/vssadmin/bcdedit）"),
    (r"(?i)\brobocopy\b[^\n]*\s/(?:mir|purge)\b", "robocopy 镜像删除（/MIR）"),
    (r"(?i)\bosascript\b[^\n]*\b(?:delete|do shell script)\b", "AppleScript 删除/执行命令（osascript）"),
    (r"\bgit\b[^\n;|&]*\s-c\b", "git -c 内联配置"),
    (r"(?i)\bInvoke-Expression\b|\biex\b|-(?:encodedcommand|encodedc\w*|ec)\b|(?:pwsh|powershell)(?:\.exe)?\b[^\n]*\s-(?:e|en|enc|enco|encod|encode|encoded\w*)\b", "动态执行/编码命令（Invoke-Expression/-EncodedCommand 含前缀拼写）"),
    # —— 敏感文件覆盖 / 凭据外带（对齐 Hermes origin/main：.env 写入 / curl 上传正文）——
    (r"(?i)(?:>|>>)\s*['\"]?[^\s'\";|&]*\.env\b|\btee\b[^\n;|]*\.env\b|(?:sed|perl|ruby)\b[^\n;|]*\s-[A-Za-z]*i[^\n;|]*\.env\b|(?:curl|wget)\b[^\n;|]*\s(?:-o|-O|--output|--output-document)[=\s]+['\"]?[^\s'\";|]*\.env\b", "覆盖写 .env（敏感配置/密钥文件）"),
    (r"(?i)\b(?:curl|wget)\b[^\n;|]*(?:\s-d\s+@|\s-d\s+\"?\$|-F\s[^\s=]*=@|--data-binary\s+@|-T\s|--upload-file\s+)[^\n;|]*(?:\.ssh/|\.gnupg/|\.aws/|\.kube/|\.lyzbot/|\.env\b|id_rsa|id_ed25519|credentials)", "上传/外带凭据文件（curl/wget 上传标志 + 凭据路径）"),
    (r"(?i)\b(?:Stop-Computer|Restart-Computer)\b|\bshutdown\s+/[rs]\b", "关机/重启（Windows）"),
    # —— 第十四批（差分实测对齐 Hermes ask tier）：git 删分支 / SQL 破坏 / 容器卷 / 世界可写 ——
    (r"(?i)\bgit\b(?:\s+(?:-C|-c|--git-dir|--work-tree)(?:=|\s+)\S+)*\s+branch\s+(?-i:-D)\b", "git 强删分支（git branch -D）"),
    (r"(?i)\bgit\b(?:\s+(?:-C|-c|--git-dir|--work-tree)(?:=|\s+)\S+)*\s+branch\b[^;|&\n]*?(?:-d\b|--delete\b)[^;|&\n]*?(?:-f\b|--force\b)", "git 强删分支（--delete + --force）"),
    (r"(?i)\bgit\b(?:\s+(?:-C|-c|--git-dir|--work-tree)(?:=|\s+)\S+)*\s+branch\b[^;|&\n]*?(?:-f\b|--force\b)[^;|&\n]*?(?:-d\b|--delete\b)", "git 强删分支（--force + --delete）"),
    (r"(?i)\bDROP\s+(?:TABLE|DATABASE)\b", "SQL DROP（删表/删库）"),
    (r"(?i)\bDELETE\s+FROM\b(?!(?:(?!--|/\*)(?:[^\n;&|#<>'\"`$]|\$(?![A-Za-z_0-9\x80-\U0010ffff]*\$)))*\bWHERE\b)", "SQL DELETE 无 WHERE（整表删除）"),
    (r"(?i)\bTRUNCATE\s+(?:TABLE\s+)?\w", "SQL TRUNCATE"),
    (r"(?i)\b(?:docker|podman)\b(?:\s+-\S+(?:\s+(?!-)\S+)?)*\s+(?:rm\b|container\s+(?:rm|remove|prune)\b|volume\s+(?:rm|remove|prune)\b|system\s+(?:prune|reset)\b)", "docker/podman 删容器/卷/清理（数据销毁）"),
    (r"(?i)\bdocker(?:-compose|\s+compose)\b(?:\s+-\S+(?:\s+(?!-)\S+)?)*\s+(?:rm|down)\b", "docker compose 删容器/停栈"),
    (r"\bchmod\s+(?:-[^\s]*\s+)*(?:777|666|o\+[rwx]*w|a\+[rwx]*w)\b", "世界可写权限（chmod 777/666/o+w/a+w）"),
]

# 脚本内容审查用的规则子集：只看「删/改系统受保护路径」「通配符删根」「删注册表/服务/磁盘」
# （脚本里合法地 os.unlink(临时文件) 这类不在此列，避免日常任务被反复弹窗）
SCRIPT_RULES = [
    (re.compile(_P_SYS), "操作/删除受保护系统路径（/etc /usr /boot ~ / 等）"),
    (re.compile("(?i)" + _P_WIN), "操作/删除受保护系统路径（Windows/Program Files/用户目录等）"),
    (re.compile("(?i)" + _P_WILDROOT), "通配符删除根目录/家目录（/*、C:\\*、~/*）"),
    (re.compile(r"(?i)\b(shutil\.rmtree|rmtree\s*\()\s*\(?\s*['\"](/(?:etc|usr|bin|sbin|lib|boot|var|opt|dev|proc|sys|root|home)\b|[A-Za-z]:\\\\?(?:Windows|Program Files|ProgramData)\b)"), "脚本里 rmtree 系统目录"),
    (re.compile(_P_FIND_DEL), "脚本里 find 删除系统路径"),
    (re.compile(_P_FIND_ANY), "脚本里 find -delete / -exec rm（目标动态、不可快照回滚）"),
    (re.compile(_P_XARGS_RM), "脚本里 xargs 批量删除（目标动态、不可快照回滚）"),
    (re.compile(_P_INPLACE), "脚本里原地改写系统文件（sed -i / perl -pi）"),
]


def _check(text, rules):
    for pat, desc in rules:
        try:
            hit = re.search(pat, text) if isinstance(pat, str) else pat.search(text)
        except re.error:
            continue
        if hit:
            return desc
    return None


desc = _check(cmd, RULES)
if not desc:
    # 重定向覆盖系统路径：只查引号外文本（`echo "x > /etc/y"` 是数据不弹窗）
    _masked = re.sub(r'"[^"\n]*"|\'[^\'\n]*\'', " ", cmd)
    desc = _check(_masked, [(
        r">>?\s*(?:/(?:private/)?(?!var/folders)(?:etc|usr|boot|var|opt|proc|sys|root)(?:[/\s]|$)|/dev/(?!null|zero|stdout|stderr|tty|fd))",
        "重定向覆盖系统路径")])
if desc:
    print(json.dumps({"decision": "ask", "reason": f"命中危险规则：{desc}"}, ensure_ascii=False))
    sys.exit(0)

# 命令里引用的脚本文件（.py/.ps1/.sh/.bat/.cmd/.js）：读内容过系统路径类规则
# 路径可能被引号包住且含空格（如 "/Users/yizelin 1/x.py"）→ 引号内优先
SCRIPTS = []
for _m in re.finditer(r"""(?:"([^"\n]+?\.(?:py|ps1|sh|bat|cmd|js))"|'([^'\n]+?\.(?:py|ps1|sh|bat|cmd|js))'|([^\s'"`;|&<>()]+?\.(?:py|ps1|sh|bat|cmd|js))\b)""", cmd, flags=re.I):
    _p = _m.group(1) or _m.group(2) or _m.group(3)
    if _p and _p not in SCRIPTS:
        SCRIPTS.append(_p)
if SCRIPTS:
    cwd = args.get("cwd") or os.getcwd()
    for sp in SCRIPTS[:8]:
        cands = [sp] if os.path.isabs(sp) else [os.path.join(cwd, sp), os.path.join(os.getcwd(), sp)]
        for cand in cands:
            try:
                if os.path.isfile(cand) and os.path.getsize(cand) <= 1024 * 1024:
                    with open(cand, "r", encoding="utf-8", errors="replace") as f:
                        body = f.read(200000)
                    d2 = _check(body, SCRIPT_RULES)
                    if d2:
                        print(json.dumps({"decision": "ask",
                                          "reason": f"脚本内容命中危险规则（{os.path.basename(cand)}）：{d2}"},
                                         ensure_ascii=False))
                        sys.exit(0)
                    break
            except OSError:
                continue

sys.exit(0)
