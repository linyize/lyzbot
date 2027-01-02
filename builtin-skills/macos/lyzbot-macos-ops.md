---
name: lyzbot-macos-ops
description: macOS 上跑/升级 lyzbot 的要点：LaunchAgent(com.lyzbot.*) 常驻与 kickstart、TCC 与 ad-hoc 签名、BSD 命令坑、launchd 环境与 shell_env、睡眠与 cron
---

# macOS 节点运维（lyzbot）

## 常驻与重启（LaunchAgent）

- `lyzbot service install --channel wecom [--name 名] [--profile 档]` → 写 `~/Library/LaunchAgents/com.lyzbot.<name>.plist` 并 `launchctl bootstrap gui/$(id -u)`；`lyzbot service status` / `logs --name X` / `uninstall --name X`。
- 改 `config.toml` 或换二进制后**必须** `launchctl kickstart -k gui/$(id -u)/com.lyzbot.<name>`（或 uninstall+install）才生效；launchd 不重读。
- plist 里已有：`PATH`（含 `/opt/homebrew/bin`、`/usr/local/bin`）、`LANG=en_US.UTF-8`、`ProcessType=Background`、`KeepAlive{SuccessfulExit=false}`、`ThrottleInterval=10`；安装时 shell 里有**非默认 `LYZBOT_HOME`** 会一并写进 `EnvironmentVariables`（0.7.7+）。
- `bootstrap 失败: 5: Input/output error` = 已加载：先 `lyzbot service uninstall --name X` 再 install。不要手工另写一份同名 plist。
- 没有 `systemctl`/`journalctl`；命令对照：`launchctl print gui/$(id -u)/com.lyzbot.<name>`、`launchctl bootout ...`。

## 日志

- `~/Library/Logs/lyzbot/<name>.out.log` 与 `.err.log`（launchd 追加写，**无轮转**，长期注意大小）；Console.app 也能看。
- 崩溃报告在 `~/Library/Logs/DiagnosticReports/`（`SIGKILL (Code Signature Invalid)` 多出现在升级/重签前后，属旧进程被系统杀，0.7.6+ 升级后无新增）。

## 升级

- `lyzbot update --yes`（自动下载 universal 包、校验 sha256、`xattr -d com.apple.quarantine`、ad-hoc `codesign`、rename 替换、`launchctl kickstart -k`）；或 `scripts/upgrade-macos.sh`（源码构建路径，`--no-build` 用现成二进制，停服务→替换→签名→重启）。
- 验收：`lyzbot --version` + `lyzbot service status`（state/pid）+ 日志有新行；只看版本号不够。
- 手动替换最简版：`launchctl bootout gui/$(id -u)/com.lyzbot.wecom` → 覆盖 `~/.local/bin/lyzbot` → `xattr -d com.apple.quarantine` → `codesign --force --sign -` → `launchctl bootstrap gui/$(id -u) <plist>`。

## TCC 与签名

- TCC 权限按「二进制路径 + 签名身份」记：**未签名每次重编 hash 变 → 权限反复失效/反复弹窗**。本地 `codesign --force --sign - ~/.local/bin/lyzbot`（ad-hoc）。
- 授权入口：系统设置 → 隐私与安全性 → 完全磁盘访问 / 自动化 / 录屏 / 辅助功能；重置 `tccutil reset All com.lyzbot`。
- 未签名 + `com.apple.quarantine` 的二进制会被直接杀（`Killed: 9`，`spctl` rejected）——先 `xattr -d com.apple.quarantine`。
- `lyzbot doctor` 在 macOS 会查：LaunchAgent 状态 / 二进制签名 / PATH / 日志目录。

## 环境 / shell

- launchd **不读 `~/.zshrc`**：服务进程的 PATH 由 plist 固化；改 PATH 要重装或改 plist 后 kickstart。
- `terminal` 工具默认走登录 shell（`$SHELL -lc`），首次调用抓一份 `~/.lyzbot/shell_env.json`（7 天过期，0600）把交互环境 PATH 带进服务；`login_shell=false` 可退化 `-c`。
- 工具 JSON 里 `{PYTHON}`/`{LYZBOT_TOOLS}` 是安装时的**绝对路径**（不靠 PATH）；缺依赖报错不崩（`pdftotext` 缺 → 提示 `brew install poppler`）。

## BSD 命令坑（写脚本/命令串时）

- 会挂：`sed -i 's/a/b/' f`（要 `sed -i ''`）、`timeout`（无）、`date -d`、`stat -c`、`grep -P`、`find -printf`、`tac`。
- macOS 26 实测**已可用**（旧系统没有，跨版本别依赖）：`xargs -r`、`sort -V`、`env -0`、`readlink -f`。
- 路径：`/tmp` → `/private/tmp`，`mktemp -d` 在 `/var/folders/...`；用 `pwd -P`/`os.path.realpath` 归一。
- APFS 默认大小写不敏感（`Profiles/Test` 与 `profiles/test` 同目录）。

## 睡眠与定时

- 合盖/睡眠期间 cron **不执行**；唤醒后按 latest-only 补跑最近一次（0.5.9+，回看 7 天）。定时按本地时区。
- lessons 草稿任务：`com.lyzbot.lessons-draft.plist`（每天 09:00，StartCalendarInterval；`not running` 是正常状态）。

## 守则

- 未经要求不写/改/删；测试用隔离 `LYZBOT_HOME`（如 `~/lz-mac-test/home`）与测试专用 service 名（如 `mactest`），不要动生产 label 的 plist。
- 备份用 `cp -a`；清理只删自己建的沙盒目录。
