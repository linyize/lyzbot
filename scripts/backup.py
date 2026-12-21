#!/usr/bin/env python3
"""backup: 打包 ~/.lyzbot 关键数据到 ~/.lyzbot/backups/lyzbot-<日期>.tar.gz，并只保留最近 N 份。

包含：config.toml / lyzbot.db(+wal) / tools / skills / scripts / plugins / hooks / memories / soul.md
排除：backups / media / browser_profile* / profiles/*/browser_profile*（大且可重建）
"""
import os
import shutil
import sys
import tarfile
import time
from pathlib import Path

KEEP = 8
INCLUDE_IF_EXIST = [
    "config.toml", "lyzbot.db", "lyzbot.db-wal", "lyzbot.db-shm", "soul.md",
    "tools", "skills", "scripts", "plugins", "hooks", "memories", "cron",
]


def data_dir() -> Path:
    home = Path(os.environ.get("HOME") or str(Path.home()))
    base = Path(os.environ.get("LYZBOT_HOME") or (home / ".lyzbot"))
    prof = os.environ.get("LYZBOT_PROFILE") or ""
    return base / "profiles" / prof if prof and prof != "default" else base


def main():
    d = data_dir()
    bdir = d / "backups"
    bdir.mkdir(parents=True, exist_ok=True)
    out = bdir / f"lyzbot-{time.strftime('%Y%m%d-%H%M%S')}.tar.gz"

    def keep(ti: tarfile.TarInfo):
        # 只排除明显可重建/大体积的目录
        parts = Path(ti.name).parts
        if any(p == "backups" or p == "media" or p.startswith("browser_profile") for p in parts):
            return None
        return ti

    n = 0
    with tarfile.open(out, "w:gz") as tf:
        for name in INCLUDE_IF_EXIST:
            p = d / name
            if not p.exists():
                continue
            tf.add(p, arcname=name, filter=keep)
            n += 1
    size = out.stat().st_size
    print(f"✅ 备份 {out}（{size/1024/1024:.1f} MB，{n} 项）")

    # 只保留最近 KEEP 份
    olds = sorted(bdir.glob("lyzbot-*.tar.gz"), key=lambda x: x.stat().st_mtime)
    for old in olds[:-KEEP]:
        old.unlink(missing_ok=True)
        print(f"   清理旧备份 {old.name}")
    left = len(list(bdir.glob("lyzbot-*.tar.gz")))
    print(f"当前保留 {left} 份备份在 {bdir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
