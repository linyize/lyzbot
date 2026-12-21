#!/usr/bin/env python3
"""server_check: 对 ~/.lyzbot/machines.json 里登记的每台机器做只读巡检。

用途：`lyzbot cron add --script server_check.py ...` 的脚本前缀（stdout 会拼进 prompt），
也可以用 `python3 server_check.py` 直接跑。只执行只读命令，不会改动远端。
"""
import json
import os
import subprocess
import sys
from pathlib import Path

TIMEOUT = 25
CMD = (
    "echo \"== uptime ==\"; uptime; "
    "echo \"== disk ==\"; df -h / | tail -1; "
    "echo \"== mem ==\"; free -m | sed -n 2p; "
    "echo \"== failed units ==\"; systemctl --failed --no-pager --plain 2>/dev/null | head -10"
)


def registry():
    if os.environ.get("LYZBOT_MACHINES"):
        p = Path(os.environ["LYZBOT_MACHINES"])
    else:
        base = os.environ.get("LYZBOT_HOME") or str(Path.home() / ".lyzbot")
        p = Path(base) / "machines.json"
    if not p.is_file():
        return [], p
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
    except Exception:
        return [], p
    rows = data.get("machines") if isinstance(data, dict) else data
    return [r for r in rows if isinstance(r, dict) and r.get("id") and r.get("host")], p


def ssh_argv(m):
    user = m.get("user") or os.environ.get("USER") or ""
    host = str(m["host"])
    target = f"{user}@{host}" if user else host
    cmd = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "StrictHostKeyChecking=accept-new"]
    if m.get("port"):
        cmd += ["-p", str(m["port"])]
    if m.get("key"):
        cmd += ["-i", os.path.expanduser(str(m["key"]))]
    return cmd + [target, CMD]


def main():
    machines, p = registry()
    if not machines:
        print(f"（{p} 里没有登记任何机器，跳过巡检；登记方式见 server-ops 技能）")
        return 0
    bad = 0
    for m in machines:
        mid = m["id"]
        try:
            r = subprocess.run(ssh_argv(m), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, timeout=TIMEOUT)
            out = r.stdout.decode("utf-8", "replace").strip()
            if r.returncode != 0:
                bad += 1
                print(f"### {mid} ❌ ssh exit={r.returncode}\n{out[-2000:]}")
            else:
                print(f"### {mid} ✅\n{out}")
        except subprocess.TimeoutExpired:
            bad += 1
            print(f"### {mid} ❌ 超时 {TIMEOUT}s")
        except FileNotFoundError:
            print("（本机缺 ssh 命令，跳过巡检）")
            return 0
        except Exception as e:
            bad += 1
            print(f"### {mid} ❌ {e}")
    print(f"\n巡检完成：{len(machines)} 台，异常 {bad} 台")
    return 0


if __name__ == "__main__":
    sys.exit(main())
