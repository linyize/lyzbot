#!/usr/bin/env python3
"""共享：文本文件语法检查（patch_file / write_text_file 用）。
check_file_syntax(path) -> None 表示 OK；否则返回错误描述（字符串）。
只做轻量、无副作用的检查：.py compile / .json / .yaml / .toml / .sh(bash -n)。"""
import os
import subprocess


def check_file_syntax(path):
    ext = os.path.splitext(path)[1].lower()
    try:
        if ext in (".py", ".pyw"):
            src = open(path, "r", encoding="utf-8").read()
            try:
                compile(src, path, "exec")
            except SyntaxError as e:
                return f"Python 语法错误: {e.msg}（第 {e.lineno} 行）"
        elif ext == ".json":
            import json
            try:
                json.loads(open(path, "r", encoding="utf-8").read())
            except Exception as e:
                return f"JSON 语法错误: {e}"
        elif ext in (".yaml", ".yml"):
            try:
                import yaml  # noqa
            except ImportError:
                return None
            try:
                yaml.safe_load(open(path, "r", encoding="utf-8").read())
            except Exception as e:
                return f"YAML 语法错误: {e}"
        elif ext == ".toml":
            try:
                import _toml as tomllib  # noqa
            except Exception:
                return None
            try:
                tomllib.loads(open(path, "r", encoding="utf-8").read())
            except Exception as e:
                return f"TOML 语法错误: {e}"
        elif ext == ".sh":
            import shutil
            if not shutil.which("bash"):
                return None  # Windows 无 bash：跳过 shell 语法检查
            r = subprocess.run(["bash", "-n", path], capture_output=True, text=True, timeout=10)
            if r.returncode != 0:
                msg = (r.stderr.strip().splitlines() or ["bash -n 失败"])[-1]
                return f"Shell 语法错误: {msg}"
    except Exception:
        return None
    return None
