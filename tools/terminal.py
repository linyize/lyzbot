#!/usr/bin/env python3
"""terminal: 执行一条 shell 命令（bash -c），返回合并输出；支持后台执行。
args: {"command": "ls -l", "timeout": 30, "cwd": "~"(可选), "background": false(可选)}
- 前台：stdout+stderr 合并返回；超 8000 字符裁剪中段；非零退出码附在末尾。
- 会话状态持久化（同 Hermes）：每次前台调用结束时保存 cwd 与导出的环境变量到 <data_dir>/terminal_state.json，下次调用沿用（cd/export 跨调用保留）。
- background=true：setsid 后台跑，输出写 /tmp/lyzbot_bg/<id>.log，立即返回 pid+日志路径；
  稍后用 terminal 执行 `tail -n 50 <log>` 看进度、`ps -p <pid>` 看存活，退出码在 <id>.rc。
"""
import sys, json, subprocess, shlex, os, time


MAX = 8000
BGDIR = "/tmp/lyzbot_bg"


def state_path():
    """会话状态文件（cwd + 环境变量），跨调用保持；按 profile 隔离"""
    prof = os.environ.get("LYZBOT_PROFILE", "").strip()
    base = os.path.expanduser("~/.lyzbot")
    if prof and prof != "default":
        base = os.path.join(base, "profiles", prof)
    return os.path.join(base, "terminal_state.json")


def load_state():
    try:
        with open(state_path(), "r") as f:
            return json.load(f)
    except Exception:
        return {}


def save_state(tmp_path):
    """解析 bash 退出时 dump 的 cwd\0ENV=..\0... 文件并落盘"""
    try:
        with open(tmp_path, "rb") as f:
            raw = f.read()
        parts = raw.split(b"\0")
        cwd_new = parts[0].decode("utf-8", "replace").strip()
        env_new = {}
        for rec in parts[1:]:
            if b"=" in rec:
                k, v = rec.split(b"=", 1)
                env_new[k.decode("utf-8", "replace")] = v.decode("utf-8", "replace")
        st = {"cwd": cwd_new, "env": env_new}
        os.makedirs(os.path.dirname(state_path()), exist_ok=True)
        with open(state_path(), "w") as f:
            json.dump(st, f)
        os.unlink(tmp_path)
    except Exception:
        pass


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    cmd = args.get("command", "").strip()
    if not cmd:
        return {"type": "result", "ok": False, "text": "command 不能为空"}
    timeout = int(args.get("timeout") or 30)
    timeout = max(1, min(timeout, 600))
    st = load_state()
    cwd = args.get("cwd") or st.get("cwd") or os.path.expanduser("~")
    if not os.path.isdir(cwd):
        cwd = os.path.expanduser("~")
    env = dict(os.environ)
    for k, v in (st.get("env") or {}).items():
        env[k] = v

    if args.get("background"):
        os.makedirs(BGDIR, exist_ok=True)
        jid = f"{int(time.time())}_{os.getpid()}"
        log = f"{BGDIR}/{jid}.log"
        rc = f"{BGDIR}/{jid}.rc"
        # 外层把 stdout+stderr 重定向到日志，结束后写退出码文件
        script = f"( {cmd} ) > {shlex.quote(log)} 2>&1; echo $? > {shlex.quote(rc)}"
        try:
            p = subprocess.Popen(["bash", "-c", script], cwd=cwd,
                                 start_new_session=True, stdin=subprocess.DEVNULL)
        except Exception as e:
            return {"type": "result", "ok": False, "text": f"后台启动失败: {e}"}
        return {"type": "result", "ok": True, "text": (
            f"已后台启动 pid={p.pid}\n"
            f"日志文件: {log}\n"
            f"退出码文件: {rc}（进程结束才出现）\n"
            f"查看进度: terminal 执行 `tail -n 50 {log}`；存活检查 `ps -p {p.pid}`。"
            "任务跑完不会自动通知——需要结果时主动来查。")}

    # 状态持久化：命令结束时 EXIT trap 把 pwd 和全量 env（NUL 分隔）dump 到 tmp，再落盘
    try:
        os.makedirs(os.path.dirname(state_path()), exist_ok=True)
    except Exception:
        pass
    tmp = f"{state_path()}.tmp.{os.getpid()}"
    dump = (
        "__lyz_dump() { ( cd -P . >/dev/null 2>&1; pwd | tr -d '\\n'; printf '\\0'; env -0 ) > "
        + shlex.quote(tmp)
        + " 2>/dev/null; }; trap __lyz_dump EXIT; "
    )
    try:
        p = subprocess.run(["bash", "-c", dump + cmd], capture_output=True, text=True,
                           timeout=timeout, cwd=cwd, env=env)
        out = (p.stdout or "") + (("\n[stderr]\n" + p.stderr) if p.stderr else "")
        rc = p.returncode
        save_state(tmp)
    except subprocess.TimeoutExpired as e:
        try:
            os.unlink(tmp)
        except Exception:
            pass
        out = (e.stdout or "") if isinstance(e.stdout, str) else ""
        return {"type": "result", "ok": False,
                "text": f"超时 {timeout}s。部分输出:\n{out[-2000:]}"}
    except Exception as e:
        try:
            os.unlink(tmp)
        except Exception:
            pass
        return {"type": "result", "ok": False, "text": f"执行失败: {e}"}
    out = out.rstrip("\n")
    if len(out) > MAX:
        half = MAX // 2
        out = out[:half] + f"\n…[中间省略 {len(out) - MAX} 字符]…\n" + out[-half:]
    if not out:
        out = "（无输出）"
    if rc != 0:
        out += f"\n[exit code {rc}]"
    return {"type": "result", "ok": True, "text": out}


print(json.dumps(main(), ensure_ascii=False))
