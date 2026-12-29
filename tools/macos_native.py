#!/usr/bin/env python3
"""macos: macOS 原生能力工具（仅 macOS 可用；其它系统返回明确错误）。

actions:
  clipboard_get / clipboard_set  读/写系统剪贴板（pbpaste / pbcopy）
  notify                         系统通知（osascript display notification；可选 subtitle/sound）
  say                            离线语音合成 → aiff 文件（say，可配 voice/rate；给 send_media 发语音）
  mdfind                         Spotlight 全文/文件名搜索（mdfind；可选 only_in/limit）
  open                           用默认程序打开文件/URL（open；可选 app 指定程序名）

args 例子: {"action": "notify", "title": "lyzbot", "message": "任务完成"}
结果 text 为文本结果 / 生成文件路径 / 简短确认。
"""
import json
import os
import platform
import shutil
import subprocess
import sys
import time

OUTDIR = os.path.expanduser("~/.lyzbot/media/say")


def _err(msg):
    return {"type": "result", "ok": False, "text": msg}


def _need(name):
    if not shutil.which(name):
        return _err(f"找不到系统命令 {name}（macOS 自带；请确认 PATH 含 /usr/bin）")
    return None


def _main(req, sysname=None):
    args = req.get("args", {}) if isinstance(req, dict) else {}
    action = (args.get("action") or "").strip().lower()
    if action not in ("clipboard_get", "clipboard_set", "notify", "say", "mdfind", "open"):
        return _err("action 必须是 clipboard_get / clipboard_set / notify / say / mdfind / open")
    sysname = sysname or platform.system()
    if sysname != "Darwin":
        return _err(f"macos 工具仅支持 macOS（当前系统: {sysname}）")

    if action == "clipboard_get":
        if e := _need("pbpaste"):
            return e
        try:
            p = subprocess.run(["pbpaste"], capture_output=True, text=True, timeout=10)
        except Exception as ex:
            return _err(f"pbpaste 失败: {ex}")
        if p.returncode != 0:
            return _err(f"pbpaste 退出码 {p.returncode}: {p.stderr.strip()}")
        txt = p.stdout
        return {"type": "result", "ok": True, "text": txt if txt.strip() else "（剪贴板为空）"}

    if action == "clipboard_set":
        text = args.get("text")
        if text is None or str(text) == "":
            return _err("clipboard_set 需要 text")
        if e := _need("pbcopy"):
            return e
        try:
            p = subprocess.run(["pbcopy"], input=str(text), text=True, capture_output=True, timeout=10)
        except Exception as ex:
            return _err(f"pbcopy 失败: {ex}")
        if p.returncode != 0:
            return _err(f"pbcopy 退出码 {p.returncode}: {p.stderr.strip()}")
        return {"type": "result", "ok": True, "text": f"✅ 已写入剪贴板（{len(str(text))} 字符）"}

    if action == "notify":
        msg = (args.get("message") or "").strip()
        if not msg:
            return _err("notify 需要 message")
        title = (args.get("title") or "lyzbot").strip()
        subtitle = (args.get("subtitle") or "").strip()
        sound = (args.get("sound") or "").strip()
        if e := _need("osascript"):
            return e
        script = "on run argv\n"
        script += "set m to item 1 of argv\nset t to item 2 of argv\n"
        if subtitle:
            script += "set s to item 3 of argv\n"
            if sound:
                script += "display notification m with title t subtitle s sound name (item 4 of argv)\n"
            else:
                script += "display notification m with title t subtitle s\n"
        else:
            if sound:
                script += "display notification m with title t sound name (item 3 of argv)\n"
            else:
                script += "display notification m with title t\n"
        script += "end run\n"
        argv = ["osascript", "-e", script, "--", msg, title]
        if subtitle:
            argv.append(subtitle)
        if sound:
            argv.append(sound)
        try:
            p = subprocess.run(argv, capture_output=True, text=True, timeout=10)
        except Exception as ex:
            return _err(f"osascript 失败: {ex}")
        if p.returncode != 0:
            return _err(f"通知失败（首次可能需要在 系统设置→隐私与安全性→自动化 授权）: {p.stderr.strip()}")
        return {"type": "result", "ok": True, "text": "✅ 通知已发送"}

    if action == "say":
        text = (args.get("text") or "").strip()
        if not text:
            return _err("say 需要 text")
        if e := _need("say"):
            return e
        os.makedirs(OUTDIR, exist_ok=True)
        out = os.path.join(OUTDIR, f"say_{int(time.time() * 1000)}.aiff")
        cmd = ["say"]
        voice = (args.get("voice") or "").strip()
        if voice:
            cmd += ["-v", voice]
        rate = args.get("rate")
        if rate:
            try:
                cmd += ["-r", str(int(rate))]
            except (TypeError, ValueError):
                return _err(f"rate 必须是整数: {rate}")
        cmd += ["-o", out, "--", text]
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
        except Exception as ex:
            return _err(f"say 失败: {ex}")
        if p.returncode != 0:
            return _err(f"say 退出码 {p.returncode}: {p.stderr.strip()}")
        if not os.path.isfile(out) or os.path.getsize(out) == 0:
            return _err("say 生成的音频为空")
        return {"type": "result", "ok": True, "text": out}

    if action == "mdfind":
        query = (args.get("query") or "").strip()
        if not query:
            return _err("mdfind 需要 query")
        if e := _need("mdfind"):
            return e
        limit = max(1, min(int(args.get("limit") or 20), 200))
        cmd = ["mdfind"]
        only_in = (args.get("only_in") or "").strip()
        if only_in:
            cmd += ["-onlyin", os.path.expanduser(only_in)]
        cmd.append(query)
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        except Exception as ex:
            return _err(f"mdfind 失败: {ex}")
        if p.returncode != 0:
            return _err(f"mdfind 退出码 {p.returncode}: {p.stderr.strip()}")
        lines = [l for l in p.stdout.splitlines() if l.strip()]
        if not lines:
            return {"type": "result", "ok": True, "text": "（无匹配）"}
        extra = f"\n…[共 {len(lines)} 条，仅显示前 {limit}]" if len(lines) > limit else ""
        return {"type": "result", "ok": True, "text": "\n".join(lines[:limit]) + extra}

    if action == "open":
        target = (args.get("target") or "").strip()
        if not target:
            return _err("open 需要 target（文件路径或 URL）")
        if e := _need("open"):
            return e
        cmd = ["open"]
        app = (args.get("app") or "").strip()
        if app:
            cmd += ["-a", app]
        if target.startswith("~"):
            target = os.path.expanduser(target)
        cmd.append(target)
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
        except Exception as ex:
            return _err(f"open 失败: {ex}")
        if p.returncode != 0:
            return _err(f"open 退出码 {p.returncode}: {p.stderr.strip()}")
        return {"type": "result", "ok": True, "text": f"✅ 已打开 {target}"}

    return _err(f"未知 action: {action}")


def main():
    return _main(json.loads(sys.stdin.readline()))


if __name__ == "__main__":
    print(json.dumps(main(), ensure_ascii=False))
