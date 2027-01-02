#!/usr/bin/env python3
"""terminal: 执行一条 shell 命令，返回合并输出；支持后台执行。
- Linux/macOS: 默认用登录 shell（$SHELL -lc，加载 .zprofile/.bash_profile 里的 PATH）；
  args.login_shell=false 时退化为 -c（更快，不加载 profile）。
- Windows: powershell -NoProfile -Command。
args: {"command": "ls -l", "timeout": 30, "cwd": "~"(可选), "background": false(可选), "login_shell": true(可选)}
- 前台：stdout+stderr 合并返回；超 8000 字符裁剪中段；非零退出码附在末尾。
- 会话状态持久化（POSIX）：每次前台调用结束时保存 cwd 与导出的环境变量到 <data_dir>/terminal_state.json，
  下次调用沿用（cd/export 跨调用保留）。Windows 下不持久化状态（每次从 cwd/~ 开始）。
- 环境快照（POSIX）：首次运行时跑一次 `$SHELL -lic` 抓用户登录环境（PATH 等）缓存到 shell_env.json（7 天），
  解决 launchd/systemd 服务里 PATH 极简（python3 指到系统版而非 conda 等）的问题。
- background=true：脱离会话后台跑，输出写 /tmp/lyzbot_bg/<id>.log（Windows: %TEMP%\\lyzbot_bg\\），
  立即返回 pid+日志路径；退出码在 <id>.rc（进程结束才出现）。
- 超时：SIGTERM → 等 3s → SIGKILL（杀整个进程组，避免 bash -c 的子进程残留）。
"""
import sys, json, subprocess, shlex, os, time, tempfile, signal
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

WIN = os.name == "nt"
MAX = 8000
BGDIR = os.path.join(tempfile.gettempdir(), "lyzbot_bg") if WIN else "/tmp/lyzbot_bg"
_INTERNAL_ENV = ("LYZ_DUMP_TMP", "LYZ_SNAP_TMP")


def state_path():
    """会话状态文件（cwd + 环境变量），跨调用保持；按 profile 隔离"""
    prof = os.environ.get("LYZBOT_PROFILE", "").strip()
    base = os.environ.get("LYZBOT_HOME", "").strip() or os.path.expanduser("~/.lyzbot")
    if prof and prof != "default":
        base = os.path.join(base, "profiles", prof)
    return os.path.join(base, "terminal_state.json")


def load_state():
    try:
        with open(state_path(), "r", encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return {}


def save_state(tmp_path):
    """解析退出时 dump 的状态文件（JSON，或旧版 NUL 分隔格式）并落盘"""
    try:
        with open(tmp_path, "rb") as f:
            raw = f.read()
        st = None
        if raw.lstrip().startswith(b"{"):
            try:
                st = json.loads(raw.decode("utf-8", "replace"))
            except Exception:
                st = None
        if st is None:
            parts = raw.split(b"\0")
            cwd_new = parts[0].decode("utf-8", "replace").strip()
            env_new = {}
            for rec in parts[1:]:
                if b"=" in rec:
                    k, v = rec.split(b"=", 1)
                    env_new[k.decode("utf-8", "replace")] = v.decode("utf-8", "replace")
            st = {"cwd": cwd_new, "env": env_new}
        env_new = {k: v for k, v in (st.get("env") or {}).items() if k not in _INTERNAL_ENV}
        st = {"cwd": st.get("cwd") or "", "env": env_new}
        os.makedirs(os.path.dirname(state_path()), exist_ok=True)
        with open(state_path(), "w", encoding="utf-8") as f:
            json.dump(st, f)
        os.unlink(tmp_path)
    except Exception:
        pass


def default_shell():
    """POSIX 默认 shell：$SHELL（限常见 POSIX shell）→ /bin/zsh → /bin/bash → /bin/sh"""
    allowed = ("bash", "zsh", "sh", "dash", "ksh")
    sh = os.environ.get("SHELL", "").strip()
    if sh and os.path.basename(sh) in allowed and os.path.exists(sh):
        return sh
    for c in ("/bin/zsh", "/bin/bash", "/bin/sh"):
        if os.path.exists(c):
            return c
    return "/bin/sh"


def shell_argv(cmd, login=True):
    """把一条命令包装成对应平台的 shell 调用"""
    if WIN:
        # PowerShell 会把原生命令的退出码吞成 0：显式把 $LASTEXITCODE 带出来（$null 时 exit 0）
        wrapped = cmd + "\n; exit $LASTEXITCODE"
        return ["powershell", "-NoProfile", "-Command", wrapped]
    return [default_shell(), "-lc" if login else "-c", cmd]


def snapshot_path():
    return os.path.join(os.path.dirname(state_path()), "shell_env.json")


def load_snapshot():
    """登录 shell 环境快照（PATH 等）。首次调用跑 `$SHELL -lic` 抓环境落盘，缓存 7 天；失败返回 {}。
    注意必须在 spawn 前做（-i 交互 shell 可能有噪声/延迟，最多等 8 秒）。"""
    p = snapshot_path()
    try:
        if os.path.exists(p):
            try:  # 老版本落盘的 0644 快照：读到就收紧权限
                os.chmod(p, 0o600)
            except Exception:
                pass
        if os.path.exists(p) and time.time() - os.path.getmtime(p) < 7 * 86400:
            with open(p, "r", encoding="utf-8") as f:
                d = json.load(f)
            if isinstance(d, dict):
                return d
    except Exception:
        pass
    try:
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = f"{p}.tmp.{os.getpid()}"
        envc = dict(os.environ)
        envc["LYZ_SNAP_TMP"] = tmp
        script = (
            'import os,json;open(os.environ["LYZ_SNAP_TMP"],"w",encoding="utf-8")'
            '.write(json.dumps(dict(os.environ)))'
        )
        argv = [default_shell(), "-lic", f"exec {shlex.quote(sys.executable)} -c {shlex.quote(script)}"]
        subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=8, env=envc)
        if os.path.exists(tmp):
            # 快照含登录环境全部变量（可能有 OPENAI_API_KEY 等）：只让本人可读（0600）
            try:
                os.chmod(tmp, 0o600)
            except Exception:
                pass
            with open(tmp, "r", encoding="utf-8") as f:
                d = json.load(f)
            os.replace(tmp, p)
            try:
                os.chmod(p, 0o600)
            except Exception:
                pass
            return d if isinstance(d, dict) else {}
    except Exception:
        pass
    return {}


def _kill_group(p, sig):
    try:
        os.killpg(p.pid, sig)
    except Exception:
        try:
            p.send_signal(sig)
        except Exception:
            pass


def run_capture(argv, timeout, cwd, env):
    """跑命令并收输出；超时按 SIGTERM → 3s → SIGKILL 杀整个进程组。返回 (rc, out, err, timed_out, partial)"""
    p = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                         start_new_session=True)
    try:
        out, err = p.communicate(timeout=timeout)
        return p.returncode, out or "", err or "", False, ""
    except subprocess.TimeoutExpired:
        _kill_group(p, signal.SIGTERM)
        try:
            out, err = p.communicate(timeout=3)
        except subprocess.TimeoutExpired:
            _kill_group(p, signal.SIGKILL)
            try:
                out, err = p.communicate(timeout=5)
            except Exception:
                out, err = "", ""
        return p.returncode, out or "", err or "", True, out or ""


# Windows 后台执行器：独立进程里跑 powershell，输出落日志，结束后写 rc 文件
WIN_BG_RUNNER = (
    "import subprocess,sys\n"
    "cmd,log,rc,cwd=sys.argv[1:5]\n"
    "with open(log,'wb') as f:\n"
    "    r=subprocess.run(['powershell','-NoProfile','-Command',cmd+\\'\\n; exit $LASTEXITCODE\\'],cwd=cwd,stdin=subprocess.DEVNULL,"
    "stdout=f,stderr=subprocess.STDOUT)\n"
    "open(rc,'w').write(str(r.returncode))\n"
)


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    cmd = args.get("command", "").strip()
    if not cmd:
        return {"type": "result", "ok": False, "text": "command 不能为空"}
    timeout = int(args.get("timeout") or 30)
    timeout = max(1, min(timeout, 600))
    login = args.get("login_shell", True) is not False
    st = load_state()
    cwd = args.get("cwd") or (st.get("cwd") if not WIN else None) or os.path.expanduser("~")
    if not os.path.isdir(cwd):
        cwd = os.path.expanduser("~")
    # 系统路径删除守卫（0.5.16）：硬拒绝删除/改写受保护系统目录的命令（含脚本内容、内嵌删除）
    try:
        _d = os.path.dirname(os.path.abspath(__file__))
        if _d not in sys.path:
            sys.path.insert(0, _d)
        import terminal_guard
        _deny = terminal_guard.check_command(cmd, cwd)
        if _deny:
            return {"type": "result", "ok": False, "text": (
                f"⛔ terminal 已拒绝：{_deny}。删除请写明工作区/临时目录下的具体子目录；"
                "受保护系统路径不可删/改（无旁路，审批通过也不会执行）")}
    except ImportError:
        pass
    except Exception as _e:  # fail-closed：守卫自身出错也不放行（对齐 Hermes：无法审查就拒绝）
        return {"type": "result", "ok": False, "text": (
            f"⛔ terminal 已拒绝：安全守卫内部错误，无法完成审查（fail-closed）：{_e}")}
    # 删除/改写前快照（P1）：rm/mv/truncate/sed -i/重定向 的目标先备份，/rollback 可恢复（尽力而为，失败不阻断）
    _snap_n = 0
    try:
        _d = os.path.dirname(os.path.abspath(__file__))
        if _d not in sys.path:
            sys.path.insert(0, _d)
        import terminal_undo
        _snap_n = terminal_undo.snapshot_command(cmd, cwd)
    except Exception:
        _snap_n = 0
    # 整树检查点（shadow-style）：删除类命令对 cwd 整棵树做内容寻址检查点 → 动态删除也能 /rollback
    _ck_ts = None
    try:
        import shadow_checkpoint
        if shadow_checkpoint.looks_destructive(cmd):
            _ck_ts = shadow_checkpoint.snapshot_tree(cwd)
    except Exception:
        _ck_ts = None
    _snap_parts = []
    if _snap_n:
        _snap_parts.append(f"已快照 {_snap_n} 个路径")
    if _ck_ts:
        _snap_parts.append(f"整树检查点 {_ck_ts}")
    _snap_note = ("\n[" + " / ".join(_snap_parts) + " → /rollback list 查看，/rollback <ts> 恢复]") if _snap_parts else ""
    snap = {} if WIN else load_snapshot()
    env = dict(os.environ)
    if snap.get("PATH"):
        env["PATH"] = snap["PATH"]  # 登录环境 PATH 优先（覆盖 launchd/systemd 的极简 PATH）
    if snap.get("LANG"):
        env.setdefault("LANG", snap["LANG"])
    if not env.get("LANG") and not env.get("LC_ALL"):
        env["LANG"] = "en_US.UTF-8"
    for k, v in (st.get("env") or {}).items():
        env[k] = v  # 上次 cd/export 的状态最后覆盖

    if args.get("background"):
        os.makedirs(BGDIR, exist_ok=True)
        jid = f"{int(time.time())}_{os.getpid()}"
        log = os.path.join(BGDIR, f"{jid}.log")
        rc = os.path.join(BGDIR, f"{jid}.rc")
        try:
            if WIN:
                # DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP：与父进程/会话完全脱离
                flags = 0x00000008 | 0x00000200
                p = subprocess.Popen(
                    [sys.executable, "-c", WIN_BG_RUNNER, cmd, log, rc, cwd],
                    cwd=cwd, stdin=subprocess.DEVNULL, creationflags=flags, close_fds=True,
                )
            else:
                # 外层把 stdout+stderr 重定向到日志，结束后写退出码文件
                script = f"( {cmd} ) > {shlex.quote(log)} 2>&1; echo $? > {shlex.quote(rc)}"
                p = subprocess.Popen(shell_argv(script, login=login), cwd=cwd,
                                     start_new_session=True, stdin=subprocess.DEVNULL)
        except Exception as e:
            return {"type": "result", "ok": False, "text": f"后台启动失败: {e}"}
        if WIN:
            hint = f"查看进度: terminal 执行 `Get-Content {log} -Tail 50`；存活检查 `Get-Process -Id {p.pid}`。"
        else:
            hint = f"查看进度: terminal 执行 `tail -n 50 {log}`；存活检查 `ps -p {p.pid}`。"
        return {"type": "result", "ok": True, "text": (
            f"已后台启动 pid={p.pid}\n"
            f"日志文件: {log}\n"
            f"退出码文件: {rc}（进程结束才出现）\n"
            f"{hint}"
            "任务跑完不会自动通知——需要结果时主动来查。") + _snap_note}

    if WIN:
        # Windows：powershell 执行，不持久化 cwd/env 状态
        try:
            p = subprocess.run(shell_argv(cmd), capture_output=True, text=True,
                               timeout=timeout, cwd=cwd, env=env)
            out = (p.stdout or "") + (("\n[stderr]\n" + p.stderr) if p.stderr else "")
            rc = p.returncode
        except subprocess.TimeoutExpired as e:
            out = (e.stdout or "") if isinstance(e.stdout, str) else ""
            return {"type": "result", "ok": False,
                    "text": f"超时 {timeout}s。部分输出:\n{out[-2000:]}"}
        except Exception as e:
            return {"type": "result", "ok": False, "text": f"执行失败: {e}"}
    else:
        # 状态持久化：命令结束时 EXIT trap 把 cwd 和全量 env dump 到 tmp（python 写 JSON，跨 bash/zsh，不依赖 GNU env -0）
        try:
            os.makedirs(os.path.dirname(state_path()), exist_ok=True)
        except Exception:
            pass
        tmp = f"{state_path()}.tmp.{os.getpid()}"
        dumpscript = (
            'import os,json;open(os.environ["LYZ_DUMP_TMP"],"w",encoding="utf-8")'
            '.write(json.dumps({"cwd":os.getcwd(),"env":dict(os.environ)},ensure_ascii=False))'
        )
        dump = (
            "__lyz_dump() { "
            + shlex.quote(sys.executable) + " -c " + shlex.quote(dumpscript)
            + " 2>/dev/null; }; trap __lyz_dump EXIT; "
        )
        env["LYZ_DUMP_TMP"] = tmp
        try:
            rc, out, err, timed_out, partial = run_capture(shell_argv(dump + cmd, login=login), timeout, cwd, env)
            if timed_out:
                try:
                    os.unlink(tmp)
                except Exception:
                    pass
                return {"type": "result", "ok": False,
                        "text": f"超时 {timeout}s。部分输出:\n{partial[-2000:]}"}
            out = out + (("\n[stderr]\n" + err) if err else "")
            save_state(tmp)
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
    out += _snap_note
    return {"type": "result", "ok": True, "text": out}


print(json.dumps(main(), ensure_ascii=False))
