# lyzbot macOS 环境差异功能测试指南

> 目标：在 macOS（12+，Intel/Apple Silicon 通用包）上按「与 Linux 的差异」过一遍功能，收集测试报告。
> 版本：**lyzbot 0.7.6**（`lyzbot --version` 核实）。先读 §0 红线，再动手。

---

## 0. 安全红线（先读！不能误删文件）

**总原则：只用沙盒数据目录测；真实数据只读、只备份，不动。**

```bash
# ① 先备份真实数据（只读拷贝，别动原件）
df -h ~ | tail -1                       # 先看空间够（~/.lyzbot 通常几十 MB～几百 MB）
cp -a ~/.lyzbot ~/.lyzbot.bak-$(date +%Y%m%d-%H%M) && echo "备份 OK"
cp -a ~/.local/bin/lyzbot ~/.local/bin/lyzbot.bak-$(date +%Y%m%d-%H%M) && echo "二进制备份 OK"

# ② 建沙盒数据目录（全程用这个 LYZBOT_HOME；不要用 ~/.lyzbot）
export LYZBOT_HOME="$HOME/lz-mac-test/home"
mkdir -p "$LYZBOT_HOME" "$HOME/lz-mac-test/out"
echo "$LYZBOT_HOME"                    # 后面每条命令都要确认这个变量还在（新开终端要重新 export）
```

**禁止在真实数据上执行（要测就只对沙盒目录 / 测试专用名字做）**

| 禁止 | 原因 |
|---|---|
| `rm -rf ~/.lyzbot` 或任何对 `~/.lyzbot` 的删除 | 真实数据 |
| `lyzbot profile delete …`、`lyzbot profile use` | 写粘性默认/删 profile 目录 |
| `lyzbot service uninstall --name wecom` 等**真实 label** | 会停掉并删 `~/Library/LaunchAgents/com.lyzbot.wecom.plist` |
| `lyzbot optimize` | 对真实 DB 做 VACUUM，要求先停服务；沙盒外别跑 |
| `lyzbot memory --delete`、`lyzbot cron … delete`、`lyzbot snapshot restore`、`lyzbot checkpoint restore` | 删改真实数据 |
| `lyzbot totp init --force`、`lyzbot token rotate` | 重置密钥/token，会让现用登录全部失效 |
| `lyzbot update --rollback`、`bash scripts/upgrade-macos.sh`（默认会盖 `~/.local/bin/lyzbot`） | 覆盖生产二进制；测升级必须 `LYZBOT_BIN=` 指到沙盒（见 §6） |
| `sudo` 任何命令 | 全程不需要 root；不需要就不加 |

**清理规则**：只用 `mv` 挪走或 `trash`（装了的话）代替 `rm`；真要 `rm`，先 `echo "$LYZBOT_HOME"` 核对前缀是 `$HOME/lz-mac-test`，再删**整个沙盒父目录**（`rm -rf "$HOME/lz-mac-test"`），绝对不删别的路径。
**LaunchAgent 例外**：plist 固定写 `~/Library/LaunchAgents/com.lyzbot.<name>.plist`（`LYZBOT_HOME` 管不到它）——所以测试 service 永远用**测试专用名**，例如 `--name mactest`（label = `com.lyzbot.mactest`），收尾用 `lyzbot service uninstall --name mactest` 精确删这一份。

---

## 1. 环境信息（先收集，写进报告）

```bash
sw_vers; uname -m                        # macOS 版本 / arm64 还是 x86_64
lyzbot --version
which -a python3; python3 -V            # 可能是系统 3.9 或 brew/conda 的
sw_vers -productVersion | awk -F. '{print ($1>=13)?"Ventura+":"older"}'
codesign -dv ~/.local/bin/lyzbot 2>&1 | head -6   # 是否已 ad-hoc 签名
xattr -l ~/.local/bin/lyzbot 2>/dev/null || echo "无扩展属性"
ls -l ~/.lyzbot/dashboard_token ~/.lyzbot/link_node_id ~/.lyzbot/nodes.toml 2>/dev/null
```

---

## 2. 安装 / 签名 / Gatekeeper 差异

| # | 检查项 | 做法 | 预期 |
|---|---|---|---|
| M1 | 下载的 zip 带隔离标记 | `xattr -l lyzbot`（解压出来的那个文件）| 浏览器下载的带 `com.apple.quarantine`；**curl 下载的不带**（只有 `com.apple.provenance`），可用 `xattr -w com.apple.quarantine 0083 ./lyzbot` 模拟；`xattr -d com.apple.quarantine ./lyzbot` 去掉后能运行 |
| M2 | ad-hoc 签名 | `codesign --force --sign - <拷贝到沙盒的 lyzbot>` 再 `codesign --verify --verbose=1 <它>` | `valid on disk / satisfies its Designated Requirement` |
| M3 | 未签名二进制被 Gatekeeper 拦 | 在沙盒里直接运行未去 quarantine 的副本（**别动 ~/.local/bin/lyzbot**）| 弹「无法验证开发者」/被拦，属预期 |
| M4 | 替换后旧服务还能跑 | 见 §6（升级流程） | 重启后 `--version` 一致 |

---

## 3. `lyzbot doctor`（macOS 专项）

```bash
LYZBOT_HOME="$LYZBOT_HOME" lyzbot doctor
```

macOS 下 doctor 额外检查：LaunchAgent 状态 / 二进制签名 / PATH（含 `/opt/homebrew/bin`、`/usr/local/bin`）/ 日志目录 `~/Library/Logs/lyzbot`。

| # | 检查项 | 预期 |
|---|---|---|
| D1 | 已装 LaunchAgent 是否 running | 列出 `com.lyzbot.*` 及其 state/pid；未安装应明确说未安装，不报错 |
| D2 | 二进制签名 | 未签名会有 ⚠️ 提示（并提示权限会反复弹窗）；已签名 ✅ |
| D3 | PATH | 终端里 PATH 缺 Homebrew 目录时有 ⚠️ 提示 |
| D4 | 日志目录存在 | `~/Library/Logs/lyzbot` 可写 |

---

## 4. LaunchAgent 常驻（**用测试专用名 `mactest`**）

```bash
# —— 全程 LYZBOT_HOME=沙盒 ——
LYZBOT_HOME="$LYZBOT_HOME" lyzbot service install --channel wecom --name mactest 2>&1
# 看生成的 plist（只读！不要手工改/另写一份）
cat ~/Library/LaunchAgents/com.lyzbot.mactest.plist
LYZBOT_HOME="$LYZBOT_HOME" lyzbot service status
LYZBOT_HOME="$LYZBOT_HOME" lyzbot service logs --name mactest --lines 40
ls ~/Library/Logs/lyzbot/                     # mactest.out.log / mactest.err.log
```

| # | 检查项 | 预期 |
|---|---|---|
| S1 | plist 内容 | 含 `<key>PATH</key>`（带 `/opt/homebrew/bin`、`/usr/local/bin`）、`LANG=en_US.UTF-8`、`ProcessType=Background`、`KeepAlive{SuccessfulExit=false}`、`ThrottleInterval=10`；`ProgramArguments` 是 lyzbot 绝对路径 + 参数；**安装时 shell 里有非默认 `LYZBOT_HOME` 的话 plist 会带 `LYZBOT_HOME`**（0.7.7+；老版本不带 → launchd 落回 `~/.lyzbot`，沙盒安装会串到真数据，先 `lyzbot --version` ≥0.7.7 再按本节做） |
| S2 | `launchctl print gui/$(id -u)/com.lyzbot.mactest` | state = running，pid 与 `service status` 一致 |
| S3 | 配置/换二进制生效方式 | `launchctl kickstart -k gui/$(id -u)/com.lyzbot.mactest` 后进程重启、状态仍 running（**改 config.toml 或换二进制后必须 kickstart，launchd 自己不会重读**） |
| S4 | KeepAlive：异常退出才拉回 | `kill -9 <pid>` → 约 10s 后被拉回（ThrottleInterval）；正常 `launchctl bootout` 不拉回 |
| S5 | 日志落盘 | `~/Library/Logs/lyzbot/mactest.{out,err}.log` 有输出；Console.app 可看到 |
| S6 | launchd 不读 `~/.zshrc` | 把某个 PATH 项只写在 `.zshrc`（不进 plist）→ 服务里 `echo $PATH` 不包含它（预期行为，说明必须在 plist/`lyzbot service install` 里带）|
| S7 | 卸载只删自己的 | `LYZBOT_HOME=... lyzbot service uninstall --name mactest` → 只删 `com.lyzbot.mactest.plist`，其它 `com.lyzbot.*` 不受影响；日志保留 |
| S8 | 重复 install（幂等） | 再 install 一次不报 already loaded；报 `already loaded / 5: Input/output error` 时按提示先 uninstall 再 install |

> 收尾一定 `lyzbot service uninstall --name mactest` 把测试 plist 清掉。

---

## 5. 工具层环境差异（最容易挂的一块）

### 5.1 shell 环境 & 解释器
| # | 检查项 | 做法 / 预期 |
|---|---|---|
| T1 | terminal 默认登录 shell | `terminal` 工具跑 `echo $PATH`：应是 `$SHELL -lc` 的登录环境（含 `.zprofile` 里的目录），不是 launchd 的极简 PATH；`login_shell=false` 参数可退化成 `-c` |
| T2 | shell_env 快照 | 首次调用 terminal 后 `~/.lyzbot/shell_env.json` 生成（7 天过期）；把 conda/brew 的 python 放 PATH，服务里再跑 terminal `which python3` 能看到它（说明快照生效） |
| T3 | python3 来源 | `lyzbot tools` / `lyzbot doctor` 显示工具 JSON 里的 `{PYTHON}` 是**绝对路径**（安装时用 `command -v python3` 替换），不是靠 PATH 找 |
| T4 | 内置 vs Python 工具 | `read_file/find_files/search_files/web_search/ssh_exec` 与 macOS 原生 `macos` 工具（clipboard_get/set、notify、say、mdfind、open）是内置的（无需 Python）；`terminal/execute_code/parse_doc/tts/voice_asr/browser` 是 Python 子进程，缺依赖要报错不崩 |
| T5 | 缺依赖降级 | 在无 `rg` 的机器上 `search_files` 回退 BSD `grep -rn`/`find -name` 仍可用；`parse_doc` 缺 `pdftotext` 报清晰提示（`brew install poppler`）；`ffmpeg` 缺时 tts/voice_asr 给出 `brew install ffmpeg` |
| T6 | macOS 原生 `macos` 工具 | `macos action=clipboard_set text=hello` → `clipboard_get` 读回 hello；`notify` 弹通知；`mdfind` 搜一个已知文件名；`open` 打开一个**沙盒里的**文件；首次 `osascript` 可能弹「自动化/控制」授权，属正常（在系统设置里允许） |

### 5.2 BSD coreutils 写法坑（GNU 写法在 mac 上会挂）
用 terminal 工具实测（**只在沙盒里**）：

| # | 命令 | 预期 |
|---|---|---|
| B1 | `sed -i 's/a/b/' file`（缺 `''`）| 报错或产生意外后缀文件（典型差异）；改 `sed -i '' 's/a/b/' file` 或 Python 改 |
| B2 | `timeout 5 sleep 10` | `timeout: command not found`（除非 brew coreutils 的 `gtimeout`）；工具内部超时用 Python `subprocess(timeout=)` |
| B3 | `date -d '2020-01-01'` | GNU date 写法报错；BSD 是 `date -v` |
| B4 | `stat -c '%s' f` | 报错；BSD 用 `stat -f '%z'` |
| B5 | `grep -P '\d+' f` | 报错（BSD grep 无 -P）；用 `grep -E` 或 `rg` |
| B6 | `find . -printf '%s'` / `xargs -r` | `find -printf` 报错（用 `-exec`）；`xargs -r` 旧系统无、**macOS 26 实测可用**（别依赖，去掉 `-r` 更稳） |
| B7 | `sort -V`、`tac`、`env -0` | `tac` 不可用；`sort -V`/`env -0` 旧系统无、**macOS 26 实测可用**（跨版本脚本别依赖）|
| B8 | `readlink -f /tmp` | **macOS 26 实测可用**（返回 `/private/tmp`）；旧系统无，稳妥用 `python3 -c 'os.path.realpath'` |

> 这些是给「在 mac 上写/改工具脚本」的人看的：自检清单 = 路径用 pathlib、超时用 Python 参数、只用 POSIX 公共命令集、外部命令先 `which`、不依赖 GNU 专属 flag。

---

## 6. 自升级（macOS 路径差异：xattr + ad-hoc 签名 + `launchctl kickstart`）

**先备份 + 用沙盒路（别覆盖生产二进制）**

```bash
# 只看有没有新版（安全，不改任何东西）
LYZBOT_HOME="$LYZBOT_HOME" lyzbot update --check

# 真跑更新：升级脚本用 LYZBOT_BIN 指到沙盒，不碰 ~/.local/bin/lyzbot
LYZBOT_BIN="$HOME/lz-mac-test/bin/lyzbot" bash scripts/upgrade-macos.sh --no-build   # 用现有 target/release/lyzbot
```

| # | 检查项 | 预期 |
|---|---|---|
| U1 | `update --check` | 显示 当前→最新，不改文件 |
| U2 | 替换前做 ad-hoc 签名 | 日志里出现「ad-hoc 签名完成」或代码路径 `adhoc_sign_macos`：先 `xattr -d com.apple.quarantine` 再 `codesign --force --options runtime --timestamp=none --sign -`（失败回退 `--sign -`）；`codesign --verify` 通过 |
| U3 | 原子替换 | 备份 `lyzbot.prev`（或 `.bak-时间戳`）；替换后 `--version` 一致；`rename` 换 inode，运行中进程无感 |
| U4 | 重启方式 | 通过 `launchctl kickstart -k gui/$(id -u)/com.lyzbot.<name>`（或 `lyzbot service uninstall && install`）生效，**不是** `systemctl` |
| U5 | 失效提醒 | 若签名失效/被 Gatekeeper 拒，新二进制 `--version` 干跑应被 `apply_release` 拦下（校验不过就不装）——可构造一个假 zip 观察是否拒绝 |

---

## 7. 数据目录 / 文件系统差异

| # | 检查项 | 做法 / 预期 |
|---|---|---|
| P1 | `~` 展开 & `LYZBOT_HOME` | 设 `LYZBOT_HOME=$HOME/lz-mac-test/home` 后 `lyzbot status` 显示的数据目录在这个路径（不读 `~/.lyzbot`）|
| P2 | **/tmp → /private/tmp** | `mktemp -d` 得 `/var/folders/...`，`cd /tmp && pwd -P` 是 `/private/tmp`——工具里出现「两个路径不一样」时按 `realpath` 归一（`read_file`/`snapshot` 用原样路径，别自己拼）|
| P3 | 大小写不敏感 APFS | 在沙盒建 `Profiles/Test` 与 `profiles/test` 视为同一目录：`lyzbot profile list` 的 profile 名也按大小写做唯一性检查（若源码按小写归一就是对的；发现重复可记一条）|
| P4 | 路径含空格/中文 | 把沙盒目录名换成带空格/中文（如 `$HOME/lz-mac test/home`），`lyzbot status/dashboard` 正常工作、没有引号/编码炸掉 |
| P5 | 权限位 | mac 有 0600：`dashboard_token` / `link_node_id` / `nodes.toml` 应为 `-rw-------`（`ls -l` 看）|

---

## 8. 定时 / 睡眠差异

| # | 检查项 | 做法 / 预期 |
|---|---|---|
| C1 | lessons 草稿 LaunchAgent | 跑一次任意常驻角色会装 `com.lyzbot.lessons-draft.plist`（`~/Library/LaunchAgents/`）——**测完可 `launchctl bootout gui/$(id -u)/com.lyzbot.lessons-draft` + 删该 plist**（这是测试副作用，报告里写明；不确定是不是生产服务就先问）|
| C2 | cron 本地时区 | 配一条 2 分钟后的 cron，`lyzbot cron list` 看到的时间是按本地时区解析（不是 UTC）|
| C3 | 睡眠/合盖不执行 | 合盖/睡眠跨过 cron 触发点 → 唤醒后按「latest-only」补跑最近一次（0.5.9+，回看窗口 7 天，更早的**不**补）——观察日志确认行为一致 |
| C4 | 崩溃报告位置 | 出过真崩时崩溃报告在 `~/Library/Logs/DiagnosticReports/`（可在报告里注明有没有）|

---

## 9. dashboard / link（本地回环，无需公网）

```bash
# 用沙盒 HOME + 自定义端口，别占用生产 8787
LYZBOT_HOME="$LYZBOT_HOME" lyzbot dashboard --bind 127.0.0.1:18787 &
TOK=$(cat "$LYZBOT_HOME/dashboard_token")
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:18787/api/status | head -c 200; echo
curl -N -s -H "Authorization: Bearer $TOK" http://127.0.0.1:18787/api/events | head -3   # SSE 不断
```

| # | 检查项 | 预期 |
|---|---|---|
| W1 | 非回环 bind 默认拒绝 | `--bind 0.0.0.0:18787` 不带 `--insecure-plain-http` → 启动即报错拒绝 |
| W2 | 启动 banner 不回显 token 明文 | 0.7.7+ 修复：`?t=<dashboard_token>` 提示 token 文件路径（0.7.6 及更早会明文）|
| W3 | 远程/链路（可选）| 两台 mac 之间 `serve --link-to` 或 mac↔Linux hub 跨平台互连（TLS1.3+指纹固定，无平台差异）；预期与 Linux 指南一致 |

---

## 10. 测试报告（每台 mac 交一份）

```bash
D="$HOME/lz-mac-test/out/REPORT-$(date +%m%d)"; mkdir -p "$D"
sw_vers > "$D/env.txt"; uname -m >> "$D/env.txt"; lyzbot --version >> "$D/env.txt"
which -a python3 >> "$D/env.txt" 2>&1; python3 -V >> "$D/env.txt" 2>&1
LYZBOT_HOME="$LYZBOT_HOME" lyzbot doctor > "$D/doctor.txt" 2>&1
codesign -dv ~/.local/bin/lyzbot > "$D/codesign.txt" 2>&1
cp ~/Library/LaunchAgents/com.lyzbot.mactest.plist "$D/" 2>/dev/null || true
tail -200 ~/Library/Logs/lyzbot/mactest.out.log > "$D/mactest.out.log" 2>/dev/null || true
tail -200 ~/Library/Logs/lyzbot/mactest.err.log > "$D/mactest.err.log" 2>/dev/null || true
```

报告正文 `$D/REPORT.md`：

```
# lyzbot macOS 环境差异测试报告（机型/版本/日期）
环境：macOS __ / 架构 __ / lyzbot __ / python3 来源 __
| 编号 | 结果 ✅/❌ | 备注（现象/日志/文件） |
（按 §2–§9 的 M/D/S/T/B/U/P/C/W 编号逐行填）
失败项详情：编号 / 复现步骤 / 实际 / 期望 / 相关日志原文
测试产物：doctor.txt、codesign.txt、plist、*.log、（截图）
```

**交付物**：`REPORT.md` + `env.txt`、`doctor.txt`、`codesign.txt`、plist 副本、日志；**不要**交真实 `~/.lyzbot/dashboard_token` 原文（脱敏）。

**收尾清理（确认路径后再删）**：
```bash
echo "$LYZBOT_HOME"                       # 必须是 $HOME/lz-mac-test/home
LYZBOT_HOME="$LYZBOT_HOME" lyzbot service uninstall --name mactest
rm -rf "$HOME/lz-mac-test"                # 只删沙盒父目录
# 备份保留：~/.lyzbot.bak-* / lyzbot.bak-*（确认无问题后再自己决定留不留）
```

---

## 11. 常见坑速查

| 现象 | 原因/处理 |
|---|---|
| `timeout`/`sed -i`/`grep -P` 报错 | BSD coreutils，见 §5.2 |
| 服务里 `python3` 版本和终端不一样 | launchd 不读 `.zshrc`；把 PATH 写进 plist 重装；terminal 首次调用抓 `~/.lyzbot/shell_env.json` |
| 换了二进制/改了 config 没生效 | launchd 要 `launchctl kickstart -k gui/$(id -u)/com.lyzbot.<name>`（不是 systemctl）|
| `bootstrap 失败: 5: Input/output error` | plist 已加载：先 `lyzbot service uninstall --name X` 再 install |
| 反复弹「信任/权限」弹窗 | 二进制未签名/ad-hoc 签名每次重编 hash 变 → `codesign --force --sign -` |
| 访问 `~/Library/Mail` 等被拒 | TCC 完全磁盘访问（系统设置→隐私与安全性）授权 |
| `osascript` 弹自动化授权 | 正常，允许即可；`tccutil reset All com.lyzbot` 可重置 |
| 路径 `/tmp` vs `/private/tmp` 对不上 | 用 `pwd -P`/realpath 归一 |
