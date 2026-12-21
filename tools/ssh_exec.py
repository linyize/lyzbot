#!/usr/bin/env python3
"""ssh_exec: 在「已登记」的远端机器上执行一条 shell 命令。

安全性：只允许连 ~/.lyzbot/machines.json（或 $LYZBOT_MACHINES）里登记过的机器 id，
未登记的 host 一律拒绝 —— 等效 Hermes 的 machines allow/deny 门控。
识别不到任何登记机器时，错误信息会直接给出登记示例。

machines.json 格式（顶层 list 或 {"machines": [...]} 都行）：
[
  {"id": "vps1", "host": "1.2.3.4", "user": "root", "port": 22, "key": "~/.ssh/id_ed25519"},
  {"id": "nas",  "host": "nas.lan"}          # host 也可以是 ~/.ssh/config 里的别名
]

args: {host: <机器id>, command: <shell 命令>, timeout?: 秒(默认60,上限600), cwd?: 远端工作目录}
"""
import json
import os
import shlex
import subprocess
import sys
import time
from pathlib import Path

try:
    import getpass
except Exception:  # pragma: no cover
    getpass = None

MAX_CHARS = 55000
DEFAULT_TIMEOUT = 60
MAX_TIMEOUT = 600

EXAMPLE = [
    {"id": "vps1", "host": "1.2.3.4", "user": "root", "port": 22, "key": "~/.ssh/id_ed25519"},
    {"id": "nas", "host": "nas.lan"},
]


def registry_path() -> Path:
    """$LYZBOT_MACHINES 显式覆盖；否则 <LYZBOT_HOME 或 ~/.lyzbot>/machines.json"""
    if os.environ.get("LYZBOT_MACHINES"):
        return Path(os.environ["LYZBOT_MACHINES"])
    base = os.environ.get("LYZBOT_HOME") or str(Path.home() / ".lyzbot")
    return Path(base) / "machines.json"


def load_machines():
    """返回 (id -> entry dict, error_str)"""
    p = registry_path()
    if not p.is_file():
        return None, (
            f"机器登记表不存在: {p}\n"
            "先登记（只允许连这里列出的机器），例如写入：\n"
            + json.dumps(EXAMPLE, ensure_ascii=False, indent=2)
        )
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
    except Exception as e:
        return None, f"machines.json 解析失败: {e}"
    rows = data.get("machines") if isinstance(data, dict) else data
    if not isinstance(rows, list):
        return None, "machines.json 顶层应为 [{...}] 或 {\"machines\": [{...}]}"
    out = {}
    for r in rows:
        if isinstance(r, dict) and r.get("id") and r.get("host"):
            out[str(r["id"])] = r
    return out, ""


def decode(data: bytes) -> str:
    """Windows OpenSSH/本地化报错可能是 GBK/OEM 而非 UTF-8：先试 UTF-8，再试 GBK，最后带替换解码。"""
    if not data:
        return ""
    for enc in ("utf-8", "gbk"):
        try:
            return data.decode(enc)
        except UnicodeDecodeError:
            continue
    return data.decode("utf-8", "replace")


def current_user(m) -> str:
    u = m.get("user") or os.environ.get("USER") or os.environ.get("USERNAME") or ""
    if not u and getpass is not None:
        try:
            u = getpass.getuser()
        except Exception:
            u = ""
    return u


def truncate(text: str, limit: int = MAX_CHARS) -> str:
    if len(text) <= limit:
        return text
    head = limit * 2 // 3
    tail = limit - head - 80
    return (
        text[:head]
        + f"\n…[输出过长 {len(text)} 字符，中间已裁剪；缩小命令输出或分段查]…\n"
        + text[-tail:]
    )


def main(req):
    args = req.get("args") or {}
    mid = str(args.get("host") or "").strip()
    command = str(args.get("command") or "").strip()
    if not mid or not command:
        return {"type": "result", "ok": False, "text": "需要参数 host(机器id) 和 command"}
    try:
        timeout = int(args.get("timeout") or DEFAULT_TIMEOUT)
    except (TypeError, ValueError):
        timeout = DEFAULT_TIMEOUT
    timeout = max(1, min(timeout, MAX_TIMEOUT))

    machines, err = load_machines()
    if machines is None:
        return {"type": "result", "ok": False, "text": err}
    m = machines.get(mid)
    if m is None:
        known = ", ".join(sorted(machines)) or "（空）"
        return {
            "type": "result",
            "ok": False,
            "text": f"机器「{mid}」未登记，拒绝连接。已登记: {known}。登记方式见 {registry_path()}",
        }

    user = current_user(m)
    host = str(m["host"])
    target = f"{user}@{host}" if user else host

    ssh_cmd = [
        "ssh",
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10",
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=3",
    ]
    if m.get("port"):
        ssh_cmd += ["-p", str(m["port"])]
    if m.get("key"):
        ssh_cmd += ["-i", os.path.expanduser(str(m["key"]))]

    remote = command
    cwd = str(args.get("cwd") or m.get("cwd") or "").strip()
    if cwd:
        remote = f"cd {shlex.quote(cwd)} && {command}"

    ssh_cmd += [target, remote]
    t0 = time.time()
    try:
        p = subprocess.run(
            ssh_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout,
        )
        out = decode(p.stdout)
        dt = time.time() - t0
        text = truncate(out.rstrip("\n"))
        head = f"[{mid}@ssh exit={p.returncode} {dt:.1f}s]"
        body = (head + "\n" + text).strip() if text else head
        return {"type": "result", "ok": p.returncode == 0, "text": body}
    except subprocess.TimeoutExpired as e:
        out = decode(e.output or b"")
        return {
            "type": "result",
            "ok": False,
            "text": f"[{mid}@ssh 超时 {timeout}s，进程已终止]\n{truncate(out.rstrip())}".strip(),
        }
    except FileNotFoundError:
        return {"type": "result", "ok": False, "text": "本机没有 ssh 命令（装 openssh-client）"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"ssh_exec 失败: {e}"}


if __name__ == "__main__":
    line = sys.stdin.readline()
    try:
        req = json.loads(line) if line.strip() else {}
    except Exception:
        req = {}
    print(json.dumps(main(req), ensure_ascii=False))
