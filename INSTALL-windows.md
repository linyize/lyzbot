# lyzbot Windows 适配指南

> 适用：Windows 10 / 11 (x64)，原生运行 `lyzbot.exe`（非 WSL）。
> 目标：让 lyzbot 在一台 Windows 机器上**装得起来、跑得稳、接得上现有工具与通道**。
> 文中 `<USER>` = 本机 Windows 用户名，`<LYZBOT_HOME>` = `C:\Users\<USER>\.lyzbot`。

---

## 0. 前置

| 需要 | 说明 |
|---|---|
| Windows 10 / 11 x64 | 原生 exe，不依赖 WSL |
| Rust（MSVC） | `rustup-init.exe` 装 `stable-x86_64-pc-windows-msvc`（见 1.1） |
| C/C++ 编译工具 | VS Build Tools 勾「使用 C++ 的桌面开发」（rusqlite 的 bundled SQLite 要 MSVC 编译） |
| Python 3 | 工具层是 Python 脚本；`python3` 在 Windows 上通常不存在，用 `py` 或 `python` |
| 网络 | 出站 443：GitHub / crates.io / 模型 API / 各通道网关 |

---

## 1. 安装

### 1.0 最快：Release zip + 安装脚本（不用编 Rust）

从 [Releases](https://github.com/linyize/lyzbot/releases) 下载 `lyzbot-windows-x64-<ver>.zip`，解压后在解压目录里跑：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-windows.ps1
```

脚本会：装 `lyzbot.exe` 到 `%USERPROFILE%\.local\bin` 并加 PATH → 把 `tools\*.py` 复制到 `%USERPROFILE%\.lyzbot\tools\` → 按模板生成 14 个工具 JSON（写入**解析后的解释器绝对路径**与工具绝对路径；探测优先 `py`，其次 `python`/`python3`）→ 复制 `hooks\approve\rules.py` 与 `examples\` → `lyzbot init` → `lyzbot doctor` 体检。
> 解释器写绝对路径是因为安装 shell 的 PATH 与 lyzbot 运行环境（启动文件夹 vbs / 任务计划 / WinSW 服务）的 PATH 不一定相同——只写 `python` 命令名在运行环境里可能找不到。可同时用 `powershell` 5.1 或 `pwsh` 7 运行本脚本。
跑前请先装好 **Python 3**（勾 Add to PATH）——工具层是 Python 脚本；`browser` 需 `pip install playwright` + 本机 Chrome，语音（tts/voice_asr）需 ffmpeg + pilk + edge-tts（可选）。
装完 `lyzbot doctor` 应显示：工具 JSON 14 个合法、schema 版本最新。

### 1.1 Rust 工具链（没装过才要）

```powershell
# 下载 https://win.rustup.rs/x86_64 为 rustup-init.exe 后：
.\rustup-init.exe -y --profile minimal --default-toolchain stable-x86_64-pc-windows-msvc
# 新开终端
cargo --version
```

### 1.2 先配 crates 镜像（国内网络必做）

直连 crates.io 常卡在 `Updating crates.io index` 很久甚至超时。写 `%USERPROFILE%\.cargo\config.toml`：

```toml
[source.crates-io]
replace-with = "rsproxy-sparse"
[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"
```

### 1.3 构建、安装

```powershell
git clone --depth 1 https://github.com/linyize/lyzbot.git  $env:USERPROFILE\lyzbot
cd $env:USERPROFILE\lyzbot
cargo build --release          # 首次约几分钟（含 bundled SQLite）
mkdir "$env:USERPROFILE\.local\bin" -Force
copy target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"
```

把 `%USERPROFILE%\.local\bin` 加入**用户 PATH**（PowerShell 改注册表，别用 `setx`，有截断/合并风险）：

```powershell
$p = [Environment]::GetEnvironmentVariable('Path','User')
if ($p -notlike '*\.local\bin*') {
  [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ";$env:USERPROFILE\.local\bin"), 'User')
}
# 新开终端后：
lyzbot --version
```

---

## 2. 配置（`<LYZBOT_HOME>\config.toml`）

```powershell
lyzbot init        # 生成 <LYZBOT_HOME> 与示例 config.toml
```

> **顶层键（`owners` 等）必须写在所有 `[section]` 之前**——写在 `[model]` 之后会被 TOML 归进该 section 而静默失效。

最小可用：

```toml
owners = ["<你的 QQ openid 或企微 userid>"]   # 主人白名单；空 = 不限制

[model]
api_base = "https://api.deepseek.com/v1"
api_key  = "sk-..."
model    = "deepseek-flash"
reasoning_effort = "low"
web_tools = true
```

- `owners` **不要留空**：lyzbot 的 `terminal` 工具会以运行用户权限执行命令，`owners` 为空 = 谁给 bot 发消息谁就能跑命令。第一次不知道自己的 id，可先留空启动，看日志里 `session=…:<你的id>` 再填回去。
- 模型兜底（主模型失败自动切）：
  ```toml
  [[model.fallback]]
  api_base = "https://api.deepseek.com/v1"
  api_key  = "<备用 key>"
  model    = "deepseek-chat"
  ```
- 验证：`lyzbot chat "你好"` 能回；`lyzbot balance` 看余额；`lyzbot usage` 看 token。
- **密钥保护**：
  ```powershell
  icacls "$env:USERPROFILE\.lyzbot\config.toml" /inheritance:r /grant:r "$env:USERNAME:(R,W)"
  ```

---

## 3. 工具层（`<LYZBOT_HOME>\tools\*.json`）

工具 = `tools/<name>.json` 描述的任意可执行程序（stdin/stdout JSONL 协议）。

**Windows 必须改的三处**（相对 Linux 版文档）：

| 项 | Linux 写法 | Windows 写法 |
|---|---|---|
| 可执行名 | `"python3"` | `"py"` 或 `"python"` |
| 路径 | `{{HOME}}/lyzbot/...` | `C:/Users/<USER>/lyzbot/...`（正斜杠最省事） |
| shell 脚本 | `bash xxx.sh` | 需要 Git Bash 的绝对路径，或改写成 PowerShell/Python |

校验：`lyzbot tools` 应列出全部工具；为空 = JSON 没放对或 `command[0]` 不是有效命令。

### 3.1 `terminal` 工具的 shell 行为（Windows 已原生化）

仓库里的 `tools/terminal.py` **已带 Windows 分支**：
- 前台：`powershell -NoProfile -Command <cmd>`（Linux 才是 `bash -c`），stdout/stderr 合并返回、超 8000 字裁中段、退出码附末；
- 后台：脱离会话进程跑 PowerShell，输出写 `%TEMP%\lyzbot_bg\<id>.log`、退出码写 `<id>.rc`（Linux 是 `/tmp/lyzbot_bg`）；
- 差异：**Windows 不持久化 cwd/环境变量会话状态**（Linux 下 `cd`/`export` 跨调用保留；Windows 每次从 `cwd` 参数或 `~` 开始，需要就在命令里自己 `Set-Location`）。

> 从旧版拷过去的 `terminal.py` 若还是 bash 版：直接覆盖成本仓库新版的即可；或按旧文档做法把 `terminal.json` 的 `command[0]` 写 Git Bash 的 bash.exe 绝对路径。
> 服务/SYSTEM 身份跑时 PATH 很干净——`terminal.json` 里 `command[0]` 写 `py`/`python` 可能也找不到，写**绝对路径**（如 `C:/Users/<USER>/AppData/Local/Programs/Python/Python312/python.exe`）最稳。

### 3.2 可选依赖（不装不影响核心对话）

| 工具 | 依赖 | 备注 |
|---|---|---|
| `parse_doc` | `pymupdf`、`openpyxl`（PDF/XLSX 需要；txt/md/csv/json/docx/pptx 只需标准库） | `py -m pip install pymupdf openpyxl` |
| `browser` | `playwright` + Chromium | `py -m pip install playwright && py -m playwright install chromium`；也可用本机 Chrome |
| `send_voice`（TTS） | `edge-tts`、`pilk` + 系统 `ffmpeg` | `py -m pip install edge-tts pilk` |
| `voice_asr` | 本地 ASR 服务（如 llama-server 跑语音模型） | 很重，按需 |

> Python 版本：建议 3.11+（`tomllib` 是标准库）。3.9/3.10 也能跑——`web_search` / `web_fetch` / `vision_analyze` 现在走工具自带的 `_toml.py` 兼容层（3.11+ 用标准库，老版本用内置迷你解析器），不再因为缺 `tomllib` 读不到 `config.toml` 的 key。

> `send_media` / `send_voice` / `ask_user` / `delegate_task` / `cron_manage` / `skill_view` / `skill_manage` / `tool_search` 等是**内置工具**（编译进 exe），不在 `tools/*.json` 里。

> **磁盘占用 · browser_profile**：`browser` 工具用持久 profile 保留登录态——首次运行会建约 **10 MB** 的 Chromium 用户数据（`%USERPROFILE%\.lyzbot\browser_profile`），每个 `session` 各一份（`browser_profile_<name>`），长期用会累积。确认不再需要浏览器登录态时可直接删（下次运行自动重建，只丢登录态/缓存）：
> ```powershell
> Get-ChildItem "$env:USERPROFILE\.lyzbot\browser_profile*" | Measure-Object Length -Sum   # 看占用
> Remove-Item "$env:USERPROFILE\.lyzbot\browser_profile*" -Recurse -Force                 # 全清
> Remove-Item "$env:USERPROFILE\.lyzbot\browser_profile_某session" -Recurse -Force          # 只清某个 session
> ```

---

## 4. 通道

| 通道 | 绑定 | 启动 |
|---|---|---|
| QQ | `lyzbot qq bind`（终端打印授权链接 → 手机 QQ 授权） | `lyzbot qq` |
| 个人微信 | `lyzbot weixin login`（打印登录链接或 `%USERPROFILE%\.lyzbot\weixin_login_url.txt` → 手机微信确认） | `lyzbot weixin` |
| 企业微信 | 后台建「智能机器人 → API 模式（长连接）」→ 填 `[wecom] bot_id / secret` | `lyzbot wecom` |

- **一个 bot 凭据同一时间只能一处在线**（长连接互踢）：同一台机器不要起两个同通道实例；也别和别的工具（如另一个 agent 网关）共用同一个 bot。
- **凭据用复制粘贴的纯文本**：截图 OCR 常把 `I`/`l`、`0`/`O` 认错，订阅会报 `errcode 853000 invalid bot_id or secret`；该接口有频率保护，**不要连着反复重试**。
- 多通道并行：每个通道一个 `--profile`（数据目录 `%USERPROFILE%\.lyzbot\profiles\<name>\`，里面要有自己的 `config.toml`，`tools\`、`skills\` 可复制或设同一目录）。
- 成功标志：企微日志 `企微长连接订阅成功 ✅`；QQ 看到「QQ 网关就绪」。

---

## 5. 常驻运行与开机自启

> **推荐：`lyzbot supervise` 多角色监督器**（跨平台、免管理员、自升级可自动重启）：
> 一个 supervisor 进程包办全部角色（serve/qq/wecom/weixin），子进程 stdout/stderr 落
> `<data>\logs\<role>.log`，异常退出按 1/5/15/30/60 秒退避重启，事件写
> `<data>\logs\supervise.events.jsonl`，状态写 `<data>\supervise.json`；`lyzbot update`
> 装完新版会通过 `supervise.ctrl` 让监督器重启全部子进程（见 5.0）。vbs/任务计划/WinSW 方案仍可用（见下）。

### 5.0 lyzbot supervise（推荐）

```toml
# %USERPROFILE%\.lyzbot\config.toml
[supervise]
roles = ["serve --bind 127.0.0.1:8820", "wecom"]   # 每条 = lyzbot 子命令（可带参数）
# 不写 roles 则自动按已配置的通道（[qq]/[wecom]/[weixin]）推导
```

```powershell
lyzbot supervise            # 前台跑（下面任务计划/启动文件夹就用这个）
lyzbot supervise start      # 分离启动（后台无窗口，装完就退）
lyzbot supervise status     # 看 supervisor pid / 各角色 pid / 重启次数 / 最近事件
lyzbot supervise restart    # 重启全部子进程（升级换 exe 后生效，不动 supervisor）
lyzbot supervise stop       # 停全部子进程并退出
```

开机自启只需拉起 **supervisor 一个进程**（启动文件夹放一个快捷方式跑 `lyzbot.exe supervise`，
或任务计划 `schtasks /create /tn lyzbot-supervise /tr "\"C:\Users\<USER>\.local\bin\lyzbot.exe\" supervise" /sc onlogon /f`）。
自升级（`lyzbot update` / auto_apply）时：Windows 上 exe 以“改名旧版 → 放入新版”方式替换，
随后写 `supervise.ctrl=restart`，监督器把各角色用新 exe 重新拉起——不再依赖 vbs→powershell→cmd 多层链。

| 方式 | 登录后起 | 开机未登录也起 | 崩溃自动重启 | 日志 | 要管理员 |
|---|---|---|---|---|---|
| `lyzbot supervise` | ✅（一个入口管全部角色） | ✅（任务计划 `/sc onstart` 也行） | ✅（退避重启 + 状态/事件） | 内置落盘 `<data>\logs\*.log` | 不用 |
| 启动文件夹 vbs | ✅ | ❌ | ❌ | 靠重定向 | 不用 |
| 任务计划程序 | ✅ | ✅（`/ru SYSTEM` + `/sc onstart`） | 勾「失败时重启」 | 靠重定向 | **要** |
| WinSW 服务 | ✅ | ✅ | ✅ | 自带滚动 | **要** |

### 5.1 轻量法：启动文件夹 + 单实例守卫（免管理员）

`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\lyzbot-wecom.vbs`：

```vbs
Set ws = CreateObject("WScript.Shell")
ws.Run "powershell -NoProfile -ExecutionPolicy Bypass -File ""%USERPROFILE%\.lyzbot\launch-wecom.ps1""", 0, False
```

`%USERPROFILE%\.lyzbot\launch-wecom.ps1`（先查重、再起、带日志）：

```powershell
$exe = "$env:USERPROFILE\.local\bin\lyzbot.exe"
$log = "$env:USERPROFILE\.lyzbot\logs\wecom.log"
$have = Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'" |
        Where-Object { $_.CommandLine -match 'wecom' }
if ($have) { exit 0 }                                  # 已有实例，不起第二个
New-Item -ItemType Directory -Force -Path (Split-Path $log) | Out-Null
if ((Test-Path $log) -and ((Get-Item $log).Length -gt 20MB)) {
    Move-Item $log "$log.1" -Force                     # 20MB 轮转一份
}
Start-Process -WindowStyle Hidden -FilePath "cmd.exe" `
  -ArgumentList "/c `"`"$exe`" wecom >> `"$log`" 2>&1`""
```

> 其它通道把 `wecom` 换成 `qq` / `weixin`，各建一份 vbs + ps1。
> **只能有一个 lyzbot.exe**（同 bot 多实例互踢）：
> ```powershell
> Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'" | Select ProcessId,CreationDate,CommandLine
> Stop-Process -Id <多余pid> -Force
> ```
> 在 Git Bash（MSYS）里 `taskkill //PID`、`schtasks //create` 会被路径转换弄坏 —— 用 PowerShell 调。

### 5.2 正式法：任务计划 / WinSW（管理员）

```powershell
# 任务计划（开机即起，SYSTEM 身份）
schtasks /create /tn lyzbot-wecom /tr "\"C:\Users\<USER>\.local\bin\lyzbot.exe\" wecom" `
  /sc onstart /ru SYSTEM /rl HIGHEST /f
```

WinSW（把 exe 包成服务，`<onfailure action="restart" delay="5 sec"/>`）：

```xml
<service>
  <id>lyzbot-wecom</id>
  <name>lyzbot WeCom</name>
  <executable>C:\Users\<USER>\.local\bin\lyzbot.exe</executable>
  <arguments>wecom</arguments>
  <workingdirectory>C:\Users\<USER></workingdirectory>
  <env name="RUST_LOG" value="lyzbot=info"/>
  <log mode="roll-by-size"/>
  <onfailure action="restart" delay="5 sec"/>
</service>
```

```powershell
.\lyzbot-wecom.exe install
.\lyzbot-wecom.exe start
```

> 用 SYSTEM / 服务身份跑时，注意第 3.1 条的 `bash` 问题（服务环境 PATH 很干净）。

---

## 6. 日志与排障

- lyzbot 用 tracing 写 **stdout**，没有文件模式 → 用启动器的重定向落盘（5.1），或 WinSW 的 `<log>`。
- 常用命令：`lyzbot --version` / `tools` / `models` / `balance` / `usage` / `sessions` / `cron list`。
- 常见报错：

| 现象 | 处理 |
|---|---|
| `cargo build` 卡在 `Updating crates.io index` | 配 crates 镜像（1.2） |
| `link.exe not found` / 提示需要 C++ | 装 MSVC Build Tools 的 C++ workload |
| `lyzbot tools` 为空 | JSON 不在 `%USERPROFILE%\.lyzbot\tools\`，或 `command[0]` 写了 `python3` |
| `企微订阅失败 853000` | `bot_id`/`secret` 错（常因 OCR 认错字符）→ 重新粘贴纯文本；**稍后再试**，别连刷 |
| 发消息无反应 | 看日志有无「收到」；`owners` 是否把发信人拦了；模型是否报 401/超时 |
| 同 bot 频繁掉线 | 是不是有第二个 lyzbot 实例 / 另一个工具也用这个 bot |
| 覆盖 exe 报占用 | 先停进程/服务（通道进程会锁 exe）再 copy |
| `terminal` 报找不到 bash | 见 3.1 |
| `web_search` 报 `401 Authentication Fails` | 老版工具在 Python<3.11 下读不到 `config.toml` 的 api_key：升级 `tools/*.py`（新版带 `_toml.py` 兼容层）或装 Python 3.11+ |
| `browser` 报 `No module named 'fcntl'` | 老版 `browser.py` 只支持 POSIX 文件锁：升级新版（Windows 走 `msvcrt` 锁）且需 `pip install playwright && playwright install chromium` |
| `send_media` 报「文件不存在或不是绝对路径」 | 老版代码只认 Linux `/` 开头路径：升级新版（`Path::is_absolute()`，`C:\…` 也可） |
| `/restart` 报重启失败 | Windows 无 systemd-run，正常；用服务/任务重启 |
| cron 不触发 | cron 只在对应通道进程里 tick：`lyzbot wecom` 只跑 `wecom:` 前缀，`lyzbot qq` 只跑 `qq:` |
| hooks / cron `--script` 里的 `.sh` 没生效 | Windows 不支持 `.sh`（会打 warn 跳过）：改写为 `.py`（用 `py -3`/`python` 跑）或 `.ps1`（用 `powershell -NoProfile -ExecutionPolicy Bypass -File` 跑），都不需要 bash |
| 会话里 `cd` / `export` 不保留 | Windows 版 `terminal.py` 不持久化会话状态，命令内自己 `Set-Location`/设环境变量 |

---

## 7. 升级与备份

> 升级 = 换掉 `lyzbot.exe` + 重启通道进程；`%USERPROFILE%\.lyzbot\` 里的配置/数据库/工具不用动（新版本若改了库结构会自动迁移，仍建议先备份）。

### 7.1 一句话流程（脚本，推荐）

仓库自带 `scripts\upgrade-windows.ps1`：**备份数据 → 停服务/杀进程 → git pull → cargo build --release → 覆盖 exe → 重启服务** 一键完成：

```powershell
# 有 WinSW 服务时（服务名按你注册的来，可多个）：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -Services lyzbot-qq,lyzbot-wecom,lyzbot-weixin

# 没有服务（vbs 启动文件夹 / 任务计划 / 手动跑）时：只装不启，装完自己启动
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1
```

- 维护者直接发你编译好的 `lyzbot.exe`/zip（没装 Rust 环境时）：停进程 → 覆盖 `%USERPROFILE%\.local\bin\lyzbot.exe` → 启动即可，跳过脚本里的 git/cargo 步骤（或 `-NoBuild` 复用已有 `target\release\lyzbot.exe`）。
- 产物的备份目录是 `%USERPROFILE%\.lyzbot.backup-<时间戳>`，旧 exe 备份在 `%USERPROFILE%\.local\bin\lyzbot.exe.bak-<时间戳>`，确认新版本正常后可删。
- 脚本为 UTF-8 with BOM（PowerShell 5.1 可解析）；若仍报 ParserError 用 PowerShell 7：`pwsh -File scripts\upgrade-windows.ps1 ...`。
- `-NoBuild` 会校验 `target\release\lyzbot.exe` 不早于最新提交，过期会报错提示重编。

### 7.2 手工步骤（逐步）

```powershell
# 1) 备份数据目录（含 config.toml 密钥，放本机，别外传）
Copy-Item "$env:USERPROFILE\.lyzbot" "$env:USERPROFILE\.lyzbot.backup-$(Get-Date -Format yyyyMMdd-HHmmss)" -Recurse

# 2) 停所有 lyzbot 进程（通道进程会锁住 exe，不先停 copy 会报“文件被占用”）
#    有 WinSW 服务：先停服务
#    .\lyzbot-qq.exe stop ; .\lyzbot-wecom.exe stop ; .\lyzbot-weixin.exe stop
#    再确认没有残留：
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }
Get-Process lyzbot -ErrorAction SilentlyContinue      # 应该没有任何输出
#    （任务计划注册的：schtasks /end /tn lyzbot-qq 也可以）

# 3) 拉新代码并构建
cd $env:USERPROFILE\lyzbot
git pull --ff-only            # 报错说明本地有改动：git stash 或 git checkout . 后重试
cargo build --release

# 4) 覆盖可执行文件
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"

# 5) 验证版本再启动
lyzbot --version             # 显示新版本号
# 按你的常驻方式启动：WinSW → .\lyzbot-qq.exe start；任务计划 → schtasks /run /tn lyzbot-qq；
# vbs → 双击 %APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup 下的 vbs（或重登录）
```

### 7.3 升级后验证

1. `lyzbot --version` 是预期版本（形如 `lyzbot 0.1.1 (git <短哈希>)`，短哈希可与 `git rev-parse --short HEAD` 对照）
2. `lyzbot tools` 仍能列出工具（tools JSON 没动过应该还在）；再真调一次：`lyzbot chat "用 terminal 跑 echo hi，把输出告诉我"` 应回 `hi`
3. 通道日志有「收到[微信]/QQ 网关就绪/企微订阅成功」之类启动行，手机发一条消息能正常回复
4. `Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'"` 每个通道**各 1 条**（没有多余实例）
5. 会话历史还在（`%USERPROFILE%\.lyzbot\lyzbot.db` 未被动过）

### 7.4 回滚

```powershell
Get-Process lyzbot -ErrorAction SilentlyContinue | Stop-Process -Force   # 或停服务
# 数据回退：必须先删目标目录，否则 Copy-Item 会把备份嵌套拷进去而不是覆盖
Remove-Item "$env:USERPROFILE\.lyzbot" -Recurse -Force
Copy-Item "$env:USERPROFILE\.lyzbot.backup-<时间戳>" "$env:USERPROFILE\.lyzbot" -Recurse -Force
# exe 回退：用升级脚本留的旧 exe 备份（lyzbot.exe.bak-<时间戳>）
copy /Y "$env:USERPROFILE\.local\bin\lyzbot.exe.bak-<时间戳>" "$env:USERPROFILE\.local\bin\lyzbot.exe"
# 或源码回退到旧提交再构建（有 git 的情况）：
cd $env:USERPROFILE\lyzbot ; git log --oneline -5 ; git checkout <旧commit> ; cargo build --release
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"
```

- **备份**：整个 `%USERPROFILE%\.lyzbot\`（`lyzbot.db` 存会话/记忆/cron；`config.toml` 含密钥，别进 git / 别传公共网盘）。
- **迁移**：停两边服务 → `scp -r` / 拷目录 → 新机再起。
- 数据文件：`lyzbot.db`（messages / summaries / memories / cron / bg_jobs / usage）、`tools\`、`skills\`、`media\`、`context\`。

---

## 8. MCP（可选）

lyzbot 只支持 **stdio** 型 MCP：

```toml
[[mcp_servers]]
name = "xxx"
command = "py"
args = ["C:/path/to/bridge.py"]
[mcp_servers.env]
KEY = "V"
```

- 工具注册名：`mcp__<server>__<tool>`；是 deferred 的，模型按需 `tool_search`/`tool_call`。
- 只有 HTTP/SSE 的 MCP 服务 → 需要一个 **stdio→HTTP 桥**（stdio 每行一条 JSON-RPC 2.0；`initialize` → `notifications/initialized` → `tools/list` → `tools/call`；HTTP 端处理 `Mcp-Session-Id` 头与 `data: {json}` SSE 行）。
- 建议：先只暴露**只读**工具；写库类工具确认过行为再加。

---

## 9. 技能（`<LYZBOT_HOME>\skills\`）

- 格式与常见 agent 技能一致（SKILL.md + frontmatter）；`lyzbot` 有 `skill_view` / `skill_manage`。
- 从别的 agent（如 Hermes）搬技能时：只搬**不依赖原框架专属工具**的流程型技能；`config.toml` 有 `skills_dir` 可改目录，但别直接指到会变的框架目录，先拷过来试。
- 验证：`lyzbot chat "列出你的技能"`。

---

## 10. 与其它 agent 框架共存

- **通道凭据绝对不共用**：每个机器人只给一个运行体（长连接互踢）。要并行就再建一个 bot。
- **端口/文件不冲突**：lyzbot 没有监听端口（出站长连接），但两者都写 `~/.lyzbot` / 自己的数据目录，不要混。
- 如果同一机器上还有别的常驻 agent，各自做各自的启动器；不要让两个启动器互相拉起同名进程。

---

## 11. 验收清单

- [ ] `lyzbot --version` 正常
- [ ] `lyzbot tools` 列出全部工具
- [ ] `lyzbot chat "用 terminal 跑 echo hi，把输出告诉我"` 回 `hi`
- [ ] 通道日志：企微 `企微长连接订阅成功 ✅`；QQ「QQ 网关就绪」
- [ ] 发消息能收到并回复
- [ ] `Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'"` 只有 **1** 条
- [ ] 重启 / 重登录后进程能自动起来
- [ ] `config.toml` ACL 仅本人可读
- [ ] 日志文件在 `%USERPROFILE%\.lyzbot\logs\` 且会轮转
