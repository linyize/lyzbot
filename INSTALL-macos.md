# lyzbot macOS 安装与常驻指南

> 适用于 macOS 12+（Intel x86_64 与 Apple Silicon arm64 通用二进制）。
> 数据目录默认 `~/.lyzbot`（可用 `LYZBOT_HOME` 指定别的目录，见文末）。

## 1. 安装

**方式 A：release 包（推荐）**

1. 从 GitHub Releases 下载 `lyzbot-macos-universal-<版本>.zip` 并解压。
2. **一键脚本（推荐）**：解压目录里 `bash scripts/install-macos.sh`
   （去 quarantine → 装二进制到 `~/.local/bin`（旧的先备份）→ ad-hoc 签名 → 拷工具脚本+渲染模板 → PATH 提示 → 首次 `init` → `doctor`；不动已有 `~/.lyzbot` 配置）
3. 或按下面手工步骤：

```bash
xattr -d com.apple.quarantine ./lyzbot 2>/dev/null || true   # 去掉联网下载隔离标记
mkdir -p ~/.local/bin ~/.lyzbot/tools
cp lyzbot ~/.local/bin/ && chmod 755 ~/.local/bin/lyzbot
codesign --force --sign - ~/.local/bin/lyzbot 2>/dev/null || true   # ad-hoc 签名（见 §4 TCC）
# 把 PATH 加上 ~/.local/bin（zsh；bash 写 ~/.bash_profile）
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile
# 工具脚本 + 工具 JSON 模板替换（{PYTHON}=解释器绝对路径、{LYZBOT_TOOLS}=工具目录）
cp tools/*.py ~/.lyzbot/tools/
PY="$(command -v python3)"
for f in templates/tools/*.json; do
  sed -e "s|{PYTHON}|$PY|g" -e "s|{LYZBOT_TOOLS}|$HOME/.lyzbot/tools|g" "$f" > ~/.lyzbot/tools/$(basename "$f")
done
lyzbot init
lyzbot doctor
```

**方式 B：源码构建**

```bash
git clone git@github.com:linyize/lyzbot.git && cd lyzbot
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo build --release    # 单架构；universal: 两个 target 各编一次再 lipo -create
install -m755 target/release/lyzbot ~/.local/bin/lyzbot
```

依赖：**Python 3**（工具层是 Python 脚本；macOS 自带 `/usr/bin/python3` 通常可用，conda 环境更好）。浏览器工具推荐建专用 venv：`python3 -m venv ~/lyzbot/.venv-browser && ~/lyzbot/.venv-browser/bin/pip install playwright`（`web_fetch` 的渲染降级默认用这个 venv；装在当前 Python 里也能被探测到）+ Chrome；语音需 `ffmpeg`。

## 2. 常驻服务（LaunchAgent）

内置 `lyzbot service` 子命令，帮你生成 plist 并 `launchctl` 管理（用户级，**无需 sudo**）：

```bash
lyzbot service install --channel wecom          # 生成 ~/Library/LaunchAgents/com.lyzbot.wecom.plist 并启动
lyzbot service install --channel weixin --profile weixin   # profile 通道（服务名 weixin-weixin）
lyzbot service status                            # 列出全部 com.lyzbot.* 的状态（state= / pid=）
lyzbot service logs --name wecom --lines 80      # 看 stdout/stderr 日志尾部
lyzbot service uninstall --name wecom           # 停掉并删除 plist（日志保留）
```

- 日志：`~/Library/Logs/lyzbot/<name>.out.log` 与 `.err.log`（Console.app 也能翻）
- plist 里已内置：`PATH`（含 `/opt/homebrew/bin`、`/usr/local/bin`）、`LANG=en_US.UTF-8`、`ProcessType=Background`、`KeepAlive{SuccessfulExit=false}`（异常崩溃才重启 + `ThrottleInterval=10` 防死循环）
- **改完配置或换了二进制**：`launchctl kickstart -k gui/$(id -u)/com.lyzbot.wecom`（或 `lyzbot service uninstall && install`）
- 不要手工再写一份 plist，否则两份 label 冲突

> launchd **不读 `~/.zshrc`**：所有环境变量必须写进 plist（`lyzbot service install` 已把当前 PATH 固化进去；`terminal` 工具还会在首次调用时跑一次 `$SHELL -lic` 抓你的登录环境 PATH 快照——见 §3）。

## 3. shell 环境一致性

- `terminal` 工具在 macOS/Linux 默认用 **登录 shell**（`$SHELL -lc`，加载 `.zprofile`/`.bash_profile` 里的 PATH）；传 `login_shell=false` 可退化成 `-c` 提速
- 首次调用会缓存一份登录环境快照（`~/.lyzbot/shell_env.json`，7 天过期）：把你在交互终端里的 PATH 应用到服务进程，解决「服务里 `python3` 是系统 3.9、不是 conda」这类问题
- 超时杀进程用 SIGTERM → 3s → SIGKILL（整组，避免 `bash -c` 的子进程残留）
- `LYZBOT_HOME=/some/dir` 可改数据目录（默认 `~/.lyzbot`）

## 4. 权限（TCC）与签名

TCC（隐私与安全性）按 **二进制路径 + 签名身份** 记权限：

| 能力 | 何时需要 | 授权入口 |
|---|---|---|
| 完全磁盘访问（Full Disk Access） | 读 `~/Library/Mail`、`~/Library/Messages` 等 | 系统设置 → 隐私与安全性 → 完全磁盘访问 |
| 自动化（Apple Events） | 首次 `osascript` 控制别的 App 时弹窗 | 同上 → 自动化 |
| 录屏（Screen Recording） | `screencapture` | 同上 → 录屏与系统录音 |
| 辅助功能（Accessibility） | GUI 自动化（键鼠模拟） | 同上 → 辅助功能 |

- **未签名的二进制每次重编 hash 都变 → 权限反复失效**。本地用 `codesign --force --sign - ~/.local/bin/lyzbot`（ad-hoc）后，重编仍会变；正式分发用 Developer ID + 公证（见下）
- 首次被弹窗拒绝后，可到 系统设置 → 隐私与安全性 手动勾选；重置用 `tccutil reset All com.lyzbot`
- `lyzbot doctor` 在 macOS 上会检查：LaunchAgent 状态、二进制签名、PATH、日志目录

**Developer ID 正式签名 + 公证**（有证书时）：

```bash
codesign --force --options runtime --timestamp \
  --sign "Developer ID Application: <Name> (<TEAMID>)" ~/.local/bin/lyzbot
xcrun notarytool submit lyzbot.zip --keychain-profile <profile> --wait
xcrun stapler staple ~/.local/bin/lyzbot
```
顺序：`strip`（cargo profile 已做）→ `codesign` → 公证。签名后再 strip 会破坏签名。

## 5. 升级

```bash
bash scripts/upgrade-macos.sh            # cargo build → 停服务 → 备份旧 exe(.bak-时间戳) → 替换 → ad-hoc 签名 → 重启 → --version 校验
bash scripts/upgrade-macos.sh --no-build # 用现成 target/release/lyzbot
bash scripts/upgrade-macos.sh --service com.lyzbot.weixin
```

- 手动升级最简版：停 `launchctl bootout gui/$(id -u)/com.lyzbot.wecom` → 覆盖 `~/.local/bin/lyzbot` → `xattr -d com.apple.quarantine` → `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.lyzbot.wecom.plist`
- 升级前确认没有在途回复（restart 会打断正在生成的回复）

## 6. 已知限制

- **睡眠/合盖期间 cron 不执行**；唤醒后会按「latest-only 补跑」把停机期间错过的**最近一次**补发一次（0.5.9+，回看窗口 7 天，更早的不补）
- 定时用本地时区（不硬编码 UTC），符合预期
- Apple Silicon 与 Intel 用同一个 universal 二进制；不要混用 `x86_64` 专版
- 崩溃报告在 `~/Library/Logs/DiagnosticReports/`（升级/重签瞬间旧进程可能被系统杀出 `Code Signature Invalid` 报告，属预期）
- LaunchAgent 的 `~/Library/Logs/lyzbot/*.out/err.log` 只追加、**不轮转**，长期跑定期看大小/自行清空
- release 包现为 ad-hoc 签名（不是 Developer ID + 公证）：首次运行若仍被 Gatekeeper 拦，去 系统设置→隐私与安全性 允许一次

## 7. 工具层环境适配（写/改工具与脚本前先看）

**① 工具进程的环境从哪来**（launchd 不读 `~/.zshrc`，环境要自己搭）

| 环节 | 机制 |
|---|---|
| 服务进程 PATH | `lyzbot service install` 生成的 plist 内置 `PATH`（含 `/opt/homebrew/bin`、`/usr/local/bin`）和 `LANG=en_US.UTF-8`；改 PATH 要重装/改 plist 后 `launchctl kickstart -k` |
| 交互终端的环境 | `terminal.py` 首次调用跑一次 `$SHELL -lic` 抓登录环境，缓存到 `~/.lyzbot/shell_env.json`（7 天过期）——解决「服务里 python3 是系统 3.9 不是 conda」；命令自身的 env 优先级最后覆盖快照 |
| 解释器 / 工具目录 | 工具 JSON 模板里的 `{PYTHON}`、`{LYZBOT_TOOLS}` 占位符安装时替换成**绝对路径**（`command -v python3`）；不靠 shebang、不靠 PATH |
| 默认 shell | `terminal` 默认登录 shell `$SHELL -lc`（白名单 bash/zsh/sh/dash/ksh）；`login_shell=false` 退化 `-c` 提速 |
| 环境持久化 | 工具状态用 `sys.executable -c` 写 JSON，**不用 GNU `env -0`**（BSD env 没有 `-0`） |

read_file / find_files / search_files / web_search / ssh_exec / approve_echo 和 macOS 原生 `macos`（clipboard/notify/say/mdfind/open）已内置进二进制，无需 Python。（本版起 macOS 上自动注册 `macos` 工具，旧 `templates/tools-macos/` 安装步骤已删。）

其余工具本体是纯 Python 的 JSONL 子进程（`tools/*.py`），只要机器有 `python3` 就能跑；外部依赖都先 `shutil.which` 探测、缺了报错不崩：

| 工具 | 外部依赖 | 安装 |
|---|---|---|
| `search_files`（内置） | 优先 `rg`；没有回退 `grep -rn` / `find -name`（BSD 都有） | `brew install ripgrep`（可选） |
| `parse_doc.py` | `pdftotext` | `brew install poppler` |
| `browser.py` | playwright + Chrome | `python3 -m venv ~/lyzbot/.venv-browser && ~/lyzbot/.venv-browser/bin/pip install playwright`（或 `pip install playwright`，web_fetch 会回退到当前解释器） |
| `tts.py` / `voice_asr.py` | `ffmpeg` | `brew install ffmpeg` |
| `vision_analyze.py` / `web_fetch.py` | 无（纯 Python + HTTP） | — |

**② 系统命令差异（BSD coreutils）——GNU 写法在 mac 上会挂**

| 别写（GNU） | 改法 |
|---|---|
| `sed -i 's/a/b/' f` | `sed -i '' 's/a/b/' f`（或 Python 改文件） |
| `timeout 10 cmd` | Python `subprocess.run(..., timeout=10)` 或 `gtimeout`（coreutils） |
| `date -d '…'` | Python `datetime` / BSD `date -v` |
| `stat -c '%s'` | `stat -f '%z'` / Python `os.stat` |
| `grep -P` | 普通 grep / `rg` / Python `re` |
| `find -printf` / `xargs -r` | `-exec` / 去掉 `-r`（BSD xargs 旧系统没这选项；macOS 26 实测可用） |
| `sort -V` / `tac` / `env -0` | Python 排序 / 反转 / `env` 逐行解析（macOS 26 已支持 sort -V / env -0，但旧系统没有，别依赖）|
| `readlink -f` / `realpath` | 新系统才有（macOS 26 实测有）；用 Python `os.path.realpath` 更稳 |

**新工具自检清单**：路径用 `pathlib`/`os.path.expanduser`；命令超时用 Python 参数不用 `timeout` 命令；shell 片段只用 POSIX 公共集；外部命令先 `which` 并给 `brew install xxx` 提示；不依赖 GNU 专属 flag。
