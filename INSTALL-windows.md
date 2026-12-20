# lyzbot Windows 原生安装指南

> 适用：Windows 10 / 11 (x64)，原生运行 `lyzbot.exe`（非 WSL）。  
> 核心功能与 Linux 完全一致：agent loop、QQ / 企业微信 / 个人微信（ClawBot 官方通道）、工具 JSONL 协议、SQLite 会话、cron、审批、子代理。  
> 与 Linux 的差异和限制见文末第 8 节。

## 0. 前置条件

- Windows 10/11 x64
- **Rust 工具链（MSVC）**：<https://rustup.rs> 下载 `rustup-init.exe` 安装，默认 `stable-x86_64-pc-windows-msvc`
- **C/C++ 编译工具**：安装 [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) 并勾选「使用 C++ 的桌面开发」（rusqlite 自带的 SQLite 是 C 代码，需要用 MSVC 编译）
- **Python 3**（可选）：<https://python.org> 安装时勾选 *Add python.exe to PATH*。工具层（terminal / read_file 等）是 Python 脚本，需要它
- 网络：出站 443 即可（QQ 开放平台 / 企业微信 / 微信 iLink / DeepSeek API）

## 1. 获取源码并构建

```powershell
git clone https://github.com/linyize/lyzbot.git
cd lyzbot
cargo build --release
```

产物：`target\release\lyzbot.exe`（约 10 MB 单文件，无运行时依赖）。

首次编译会下载 crates 并编译 bundled SQLite，需几分钟。  
建议拷到一个固定位置并加入 PATH：

```powershell
mkdir "$env:USERPROFILE\.local\bin" -Force
copy target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"
# 把 %USERPROFILE%\.local\bin 加进用户环境变量 PATH（系统属性→环境变量），新开终端后生效
```

验证：

```powershell
lyzbot --help
lyzbot --version
```

## 2. 初始化与配置

数据目录：`%USERPROFILE%\.lyzbot`（代码取 `HOME`，Windows 上一般未设置，回退到 `USERPROFILE`）。

```powershell
lyzbot init
notepad "$env:USERPROFILE\.lyzbot\config.toml"
```

最小配置示例（`config.toml`）：

```toml
owners = ["<你的QQ openid 或企微 userid>"]   # 主人白名单；空 = 不限制

[model]
api_base = "https://api.deepseek.com/v1"
api_key  = "sk-..."
model    = "deepseek-chat"
```

> 顶层键（`owners` 等）必须写在所有 `[section]` 之前，这是 TOML 语法要求。

先本地自测对话（不需要任何通道凭据之外的东西）：

```powershell
lyzbot chat "你好，做个自我介绍"
```

## 3. 工具层（可选但强烈建议）

把工具描述 JSON 放到 `%USERPROFILE%\.lyzbot\tools\`，例如 `terminal.json`：

```json
{
  "name": "terminal",
  "description": "执行 shell 命令（Windows 下是 PowerShell）",
  "input_schema": {
    "type": "object",
    "properties": { "command": { "type": "string" } },
    "required": ["command"]
  },
  "command": ["py", "C:\\Users\\<你>\\.lyzbot\\tools\\terminal.py"]
}
```

**Windows 上必须注意**：JSON 的 `command` 里写的可执行名要与 Windows 匹配——
- Python 脚本：用 `"py"` 或 `"python"`（Linux 文档里的 `python3` 在 Windows 通常不是命令）
- `.sh` / bash 脚本：需要 Git Bash 或 WSL，并且 JSON 里写 `"bash"` + 脚本绝对路径
- 路径统一用 `\\` 或正斜杠 `C:/Users/...`
- 从 Linux 机器拷来的工具 JSON 里若出现 `python3`、`/home/...` 路径，都要改

`lyzbot tools` 可列出当前被识别到的工具。

## 4. 通道凭据

### 4.1 QQ（扫码绑定）

```powershell
lyzbot qq bind
```

终端会打印一条 `q.qq.com` 授权链接；用手机 QQ 打开 → 授权/创建机器人，成功后自动把 `[qq] app_id / client_secret / user_openid` 写入 `config.toml`。

### 4.2 个人微信（微信 ClawBot 官方通道 / 腾讯 iLink Bot API）

```powershell
lyzbot weixin login
```

终端打印一条微信登录链接（也可在 `%USERPROFILE%\.lyzbot\weixin_login_url.txt` 里找到）。
**用手机微信打开该链接并确认**即可绑定（iOS 微信需 8.0.70+，安卓逐步灰度中）。
凭据自动保存为 `weixin_session.json`，之后 `lyzbot weixin` 常驻即可；不需要公网 IP / 端口映射。

如果要用独立 profile（与 QQ 分开的数据目录，推荐）：

```powershell
lyzbot --profile weixin weixin login
lyzbot --profile weixin weixin
```

profile 目录：`%USERPROFILE%\.lyzbot\profiles\weixin\`，里面需要一份自己的 `config.toml`（可复制 default 的），`tools\`、`skills\` 可直接复制过去。

### 4.3 企业微信

企微管理后台建「智能机器人 → API 模式（长连接）」，拿到 `bot_id` + `secret` 写进 `config.toml`：

```toml
[wecom]
bot_id = "<bot_id>"
secret = "<secret>"
```

然后 `lyzbot wecom`（或 `lyzbot --profile wecom wecom`）。

## 5. 常驻运行（开机自启 / 崩溃重启）

Windows 没有 systemd，推荐用 **WinSW**（把 exe 包装成 Windows 服务，支持自动重启）。

### 5.1 用 WinSW 注册为服务（推荐）

1. 下载 [WinSW v2 发行版](https://github.com/winsw/winsw/releases)（如 `WinSW-x64.exe`），改名为 `lyzbot-qq.exe` 放同一目录
2. 写 `lyzbot-qq.xml`：

```xml
<service>
  <id>lyzbot-qq</id>
  <name>lyzbot QQ Channel</name>
  <description>lyzbot QQ agent harness</description>
  <executable>C:\Users\你\.local\bin\lyzbot.exe</executable>
  <arguments>qq</arguments>
  <workingdirectory>C:\Users\你</workingdirectory>
  <env name="RUST_LOG" value="lyzbot=info"/>
  <log mode="roll-by-size"/>
  <onfailure action="restart" delay="5 sec"/>
</service>
```

3. 以**管理员** PowerShell 注册并启动：

```powershell
.\lyzbot-qq.exe install
.\lyzbot-qq.exe start
```

同理可以做一个 `lyzbot-weixin`（`<arguments>--profile weixin weixin</arguments>`）和 `lyzbot-wecom`。

> 备注：`lyzbot --profile weixin weixin` 两个参数之间的空格——WinSW `<arguments>` 里写成
> `--profile weixin weixin` 即可。

### 5.2 轻量替代：任务计划程序

任务计划程序 → 创建任务 → 触发器「登录时」→ 操作 `lyzbot.exe`，
参数 `qq`（或 `weixin` / `wecom`），勾选「如果任务失败，按以下频率重启」。
简单但不如 WinSW 好用（没有日志管理）。

## 6. 升级

```powershell
cd lyzbot
git pull
cargo build --release
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"
```

然后重启对应服务：`lyzbot-qq.exe restart`（或在任务计划程序里手动运行）——注意 Windows 上**通道进程在跑时会锁住 exe**，要先停服务再覆盖。

## 7. 验证清单

1. `lyzbot --version` 正常
2. `lyzbot chat "你好"` 返回模型回复（说明 model 配置正确、出站 443 正常）
3. `lyzbot tools` 能列出工具（说明 tools JSON 的 Windows 路径/可执行名正确）
4. `lyzbot qq` / `lyzbot weixin` 启动后，在 QQ / 微信里发消息能收到回复
5. 退出服务进程（Ctrl+C）后重新启动，会话历史仍在（SQLite 在 `%USERPROFILE%\.lyzbot\lyzbot.db`）

## 8. 与 Linux 的差异 / 已知限制

- **`/restart` 会话命令**：Linux 版依赖 `systemd-run` 触发自重启；Windows 下该命令会失败（返回「重启失败: systemd-run 不可用」）。用 WinSW / 服务管理器重启进程即可。其余会话命令（`/stop`、`/model`、`/new`、`/retry`、`/compress`、`/status` 等）不受影响
- **后台任务终止**：Linux 用进程组信号；Windows 改走 `taskkill /PID <pid> /T /F`（已实现，终止整个进程树）
- **cron 本地时间**：Linux 用 libc localtime_r；Windows 用 `chrono::Local`（已做 `#[cfg(windows)]` 支持，Cargo.toml 里只有 Windows 目标会拉 chrono 依赖）
- **工具脚本语言**：`tools/*.json` 指向的脚本必须是 Windows 能执行的；原来的 bash 脚本要有 Git Bash/WSL，Python 脚本用 `py`/`python`
- **自动重启不适用**：`/compress`、hooks 等若涉及外部 bash 脚本同样需要 Git Bash
- **测试**：`cargo test` 里少数用例与 `tests/verify_*.sh`、`tests/e2e.sh` 是 Linux/macOS 专用（依赖 `setsid` / `bash` / `/tmp`），Windows 上不保证通过；`cargo build --release` 与全部运行时功能不受影响
- **原生构建校验**：Linux 上做过 Windows 代码路径审校（`#[cfg(windows)]` 分支、`chrono` 依赖），**尚未在真实 Windows 机器上实测**——首次在 Windows 上 `cargo build` 若报错，把报错贴出来即可修复
- **托盘/桌面版**：lyzbot 是后台 CLI + 常驻通道进程，没有 GUI 托盘；QQ/微信通道对端是手机 App

## 9. 常见问题

| 现象 | 原因 / 解决 |
|---|---|
| `cargo build` 报 `link.exe not found` / `cargo` 提示需要 C++ | 没装 MSVC Build Tools C++ workload，装完重开终端 |
| 启动后日志说模型 401 / 超时 | 检查 `config.toml` 的 `api_base` / `api_key`；公司网络可能需要设置 `HTTPS_PROXY` 环境变量 |
| `lyzbot tools` 为空 | tools JSON 不在 `%USERPROFILE%\.lyzbot\tools\`，或者 JSON 里的 command 第一项不是可执行命令（如写了 `python3`） |
| 微信通道不回复 | 看服务日志（WinSW 的 `lyzbot-qq.log*` 同目录）：能否看到「收到[微信]」→「sendmessage 应答」；能收到消息但回复不到就先确认 bot 是否还在微信侧在线（重新 `lyzbot weixin login`） |
| 覆盖 exe 时报「文件被占用」 | 先停服务（`lyzbot-qq.exe stop`），再 copy，再 start |
| cron 任务不触发 | 定时任务只在对应通道进程里 tick（`lyzbot qq` 只跑 `qq:` 前缀、`lyzbot weixin` 只跑 `weixin:` 前缀），确认目标进程在跑 |
