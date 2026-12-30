#!/usr/bin/env python3
"""write_text_file: 写入一个文本文件（用于生成文件后配合 send_media 发送）。
协议: stdin 一行 JSON {"id":..., "args":{"path":"/abs/path", "content":"..."}}
允许写入 /tmp 或主目录下，但拒绝敏感目录。
"""
import sys, os, json, tempfile, re
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _syntax import check_file_syntax  # noqa: E402

SENSITIVE = (".ssh", ".hermes", ".config", ".local", ".gnupg", ".lyzbot", ".bashrc", ".profile")


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    path = args.get("path", "")
    content = args.get("content", "")
    if not path or not os.path.isabs(path):
        return {"type": "result", "ok": False, "text": "path 必须是绝对路径"}
    real = os.path.realpath(path)
    home = os.path.realpath(os.path.expanduser("~"))
    tmp = os.path.realpath(tempfile.gettempdir())
    # 约定就是「/tmp 或主目录」（见文件头注释）：TMPDIR 被外部环境（如 Hermes 终端）改写时
    # gettempdir() 会变成别的目录，/tmp 应始终允许（仅 POSIX；Windows 的 /tmp 会解析成 C:\tmp）
    sys_tmp = os.path.realpath("/tmp") if os.name != "nt" else None

    def _under(child, parent):
        try:
            return os.path.commonpath([os.path.normcase(child), os.path.normcase(parent)]) == os.path.normcase(parent)
        except ValueError:  # 不同盘符
            return False

    if not (_under(real, tmp) or (sys_tmp is not None and _under(real, sys_tmp)) or _under(real, home)):
        return {"type": "result", "ok": False,
                "text": f"只允许写临时目录({tmp})或主目录({home})下，收到: {path}（改到这两个目录内再写）"}
    parts = re.split(r"[\\/]", real)
    if any(p in SENSITIVE for p in parts):
        return {"type": "result", "ok": False,
                "text": f"该路径属于敏感目录（{('/'.join(x for x in parts if x in SENSITIVE))}），拒绝写入；换到 /tmp 或主目录下普通路径"}
    # 先编码校验：content 含非法代理字符时直接失败，绝不动目标文件（旧版会先截断再崩溃留下 0 字节文件）
    try:
        data = content.encode("utf-8")
    except UnicodeEncodeError as e:
        return {"type": "result", "ok": False,
                "text": f"content 不是合法 Unicode（{e}），未写入任何内容；请检查输入编码"}
    os.makedirs(os.path.dirname(real), exist_ok=True)
    if os.path.isdir(real):
        return {"type": "result", "ok": False, "text": "目标是目录，不能写"}
    with open(real, "wb") as f:
        f.write(data)
    warn = check_file_syntax(real)
    if warn:
        return {"type": "result", "ok": False,
                "text": f"已写入 {real}（{len(data)} 字节）\n⚠️ 语法检查未通过（文件已写入，请修复）: {warn}"}
    return {"type": "result", "ok": True,
            "text": f"已写入 {real}（{len(data)} 字节）"}


print(json.dumps(main(), ensure_ascii=False))
