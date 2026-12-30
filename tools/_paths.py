#!/usr/bin/env python3
"""数据目录 / 配置路径解析（与 Rust 侧 config::data_dir / config_path 一致）：
  默认 <HOME>/.lyzbot；设了 LYZBOT_HOME 用 LYZBOT_HOME；
  设了 LYZBOT_PROFILE（非空且非 default）则数据目录为 <root>/profiles/<name>。
"""
import os


def root_dir():
    return os.environ.get("LYZBOT_HOME", "").strip() or os.path.expanduser("~/.lyzbot")


def data_dir():
    prof = (os.environ.get("LYZBOT_PROFILE") or "").strip()
    base = root_dir()
    if prof and prof != "default":
        return os.path.join(base, "profiles", prof)
    return base


def config_path():
    return os.path.join(data_dir(), "config.toml")
