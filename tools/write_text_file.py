#!/usr/bin/env python3
"""write_text_file: 写入一个文本文件（用于生成文件后配合 send_media 发送）。
协议: stdin 一行 JSON {"id":..., "args":{"path":"/abs/path", "content":"..."}}
允许写入 /tmp 或主目录下，但拒绝敏感目录。
"""
import sys, os, json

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
    real = os.path.realpath(os.path.dirname(path) or "/") + "/" + os.path.basename(path)
    home = os.path.expanduser("~")
    if not (real.startswith("/tmp/") or real.startswith(home + "/")):
        return {"type": "result", "ok": False, "text": "只允许写 /tmp 或主目录下"}
    parts = real.split("/")
    if any(p in SENSITIVE for p in parts):
        return {"type": "result", "ok": False, "text": "该路径属于敏感目录，拒绝写入"}
    os.makedirs(os.path.dirname(real), exist_ok=True)
    if os.path.isdir(real):
        return {"type": "result", "ok": False, "text": "目标是目录，不能写"}
    with open(real, "w", encoding="utf-8") as f:
        f.write(content)
    warn = check_file_syntax(real)
    if warn:
        return {"type": "result", "ok": False,
                "text": f"已写入 {real}（{len(content.encode())} 字节）\n⚠️ 语法检查未通过（文件已写入，请修复）: {warn}"}
    return {"type": "result", "ok": True,
            "text": f"已写入 {real}（{len(content.encode())} 字节）"}


print(json.dumps(main(), ensure_ascii=False))
