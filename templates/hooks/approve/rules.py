#!/usr/bin/env python3
# lyzbot smart approval 默认规则：hooks/approve/rules.py
# stdin: {"tool": "...", "arguments": {...}}；env TOOL_NAME
# stdout: {"decision": "ask"|"allow"|"deny", "reason": "..."}；不输出 = 不表态（走原有审批/白名单流程）
#
# 当前策略：只对 terminal 命令里的危险模式表态 "ask"（弹确认卡片，带理由）；其余不干涉。
# 想更严格可把 "ask" 改 "deny"（直接拒绝）；想放行某些危险操作可加 allow 规则。
import sys, json, re

req = json.loads(sys.stdin.read() or "{}")
tool = req.get("tool", "")
args = req.get("arguments") or {}
if tool != "terminal":
    sys.exit(0)
cmd = args.get("command", "") or ""

RULES = [
    (r"\brm\s+(-\w+\s+)*-\w*[rf]\w*", "递归/强制删除（rm -rf）"),
    (r"\bdd\b[^;|&]*\bof=/dev/", "dd 直接写设备"),
    (r"\b(mkfs(\.\w+)?|fdisk|parted|wipefs|losetup)\b", "磁盘格式化/分区操作"),
    (r"\b(shutdown|reboot|poweroff|halt|init\s+[06])\b", "关机/重启"),
    (r"\bkill\s+-9\b|\bkillall\b|\bpkill\b.*-9", "强制杀进程"),
    (r"\bsystemctl\b.*\b(stop|restart|disable|mask|daemon-reload|enable)\b", "启停/改动系统服务"),
    (r"\b(curl|wget)\b[^|]*\|\s*(ba|z)?sh\b", "下载脚本直接执行"),
    (r"\bchmod\s+-[a-zA-Z]*R[a-zA-Z]*\b|\bchown\s+-[a-zA-Z]*R[a-zA-Z]*\b", "递归改权限/属主"),
    (r"(^|[;&|]\s*)sudo\b", "sudo 提权"),
    (r"\bgit\s+(push\s+(-\w*f\w*|--force)\b|reset\s+--hard\b|clean\s+-\w*f)", "git 强推/硬重置/强制清理"),
    (r">\s*/dev/sd|>\s*/etc/|>\s*/usr/|>\s*/boot/|>\s*/var/lib/", "重定向覆盖系统路径"),
    (r"\bmv\b[^;|&]*\s(/etc|/usr|/var|/boot)/", "移动/覆盖系统目录"),
    (r"\bmkfs|\bformat\b", "格式化"),
    # —— Windows（PowerShell / cmd）——
    (r"(?i)\bRemove-Item\b[^|;]*\s-(?:Recurse|r)\b", "递归删除（Remove-Item -Recurse）"),
    (r"(?i)\b(?:Remove-Item|del|erase)\b[^|;]*\s-Force\b", "强制删除（Remove-Item -Force）"),
    (r"(?i)\b(?:del|erase)\s+[^|;]*\s/[sfq]\b", "cmd 删除（del /s /q）"),
    (r"(?i)\b(?:rmdir|rd)\s+[^|;]*\s/[sq]\b", "cmd 递归删目录（rmdir /s）"),
    (r"(?i)\b(?:Stop-Process|taskkill)\b[^|;]*\s(?:-Force|/f)\b", "强制杀进程（Stop-Process/taskkill）"),
    (r"(?i)\b(?:Format-Volume|Clear-Disk|Initialize-Disk|diskpart)\b", "磁盘格式化/分区（Windows）"),
    (r"(?i)\breg\s+delete\b|\bsc(?:\.exe)?\s+delete\b|\bRemove-Service\b", "删除注册表项/系统服务"),
    (r"(?i)\bInvoke-Expression\b|\biex\b\s|-EncodedCommand\b", "动态执行/编码命令（Invoke-Expression/-EncodedCommand）"),
    (r"(?i)\b(?:Stop-Computer|Restart-Computer)\b|\bshutdown\s+/[rs]\b", "关机/重启（Windows）"),
]
for pat, desc in RULES:
    if re.search(pat, cmd):
        print(json.dumps({"decision": "ask", "reason": f"命中危险规则：{desc}"}, ensure_ascii=False))
        sys.exit(0)
sys.exit(0)
