# lyzbot Windows 版升级指导

> 适用：已在 Windows 上原生跑起 lyzbot（`%USERPROFILE%\.local\bin\lyzbot.exe`），要升级到新版本。
> 核心：**升级 = 换掉 `lyzbot.exe` + 重启通道进程**。`%USERPROFILE%\.lyzbot\` 里的配置、数据库、工具、技能不动（新版如改库结构会自动迁移，仍建议先备份）。
> 仓库：<https://github.com/linyize/lyzbot>

---

## 1. 升级前先看

- 升级前**一定要停掉所有 `lyzbot.exe` 进程**（通道进程运行时会锁住 exe 文件，不停掉直接覆盖会报「文件被占用/拒绝访问」）
- 本机有多个通道进程（qq / wecom / weixin）时**全部都要停**，换完 exe 再全部拉起
- 备份一下数据目录（复制一份即可，几 MB）：`%USERPROFILE%\.lyzbot\`
  - `config.toml` 含 API key / bot 凭据，**备份别传到公共网盘**

## 2. 方式 A：一键脚本（推荐，本机有源码和 Rust 环境）

仓库自带 `scripts\upgrade-windows.ps1`，把「备份数据 → 停服务/杀进程 → git pull → cargo build --release → 覆盖 exe → 重启服务」全做完：

```powershell
cd $env:USERPROFILE\lyzbot

# 有 WinSW 服务（服务名按你注册时的来，可写多个）：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -Services lyzbot-qq,lyzbot-wecom,lyzbot-weixin

# 没有注册服务（vbs 启动文件夹 / 任务计划 / 手动启动）：只装不启，装完按平时方式启动
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1

# 用 `lyzbot supervise` 常驻（推荐）：停/启都走监督器
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -Supervised
```

> `lyzbot supervise` 常驻时也可以直接 `lyzbot update --yes`：新版装完后（Windows 上自动用
> “改名旧版 → 放入新版”换 exe，不会被运行中的进程锁住）写 `supervise.ctrl=restart`，
> 监督器把各角色用新 exe 重新拉起；升级后若没有任何进程以新版本确认启动，ticker 会主动提醒。

脚本做的事：
1. 备份 `%USERPROFILE%\.lyzbot` → `%USERPROFILE%\.lyzbot.backup-<时间戳>`；**并备份当前安装的旧 exe** → `lyzbot.exe.bak-<时间戳>`（回滚直接拷回，不用重编）
2. 停止 `-Services` 里列出的服务 + 强制结束所有残留 `lyzbot.exe`
3. `git pull --ff-only` → `cargo build --release`
4. 校验构建产物不早于最新提交（`-NoBuild` 时防止把上次构建的老产物当新版装上）
5. 覆盖 `%USERPROFILE%\.local\bin\lyzbot.exe`，打印新版本号（形如 `lyzbot 0.1.1 (git 912e972)`，括号里是源码 git 短哈希，可用于确认装的是哪次提交）
6. 重新启动 `-Services` 里列出的服务

可选参数：
- `-NoBuild`：不重新编译，直接用已有的 `target\release\lyzbot.exe`（产物早于最新提交会报错）
- `-Repo <路径>` / `-InstallDir <路径>`：源码目录 / 安装目录不是默认值时指定

> `git pull` 报错通常是本地有未提交改动：`git stash` 或 `git checkout .` 后重试。  
> 脚本文件是 **UTF-8 with BOM**，Windows 自带的 PowerShell 5.1 也能正常解析中文；若你的环境仍报 `ParserError`，改用 PowerShell 7（`pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 ...`）。

## 3. 方式 B：手工升级（逐步，最通用）

```powershell
# 1) 备份数据目录
Copy-Item "$env:USERPROFILE\.lyzbot" "$env:USERPROFILE\.lyzbot.backup-$(Get-Date -Format yyyyMMdd-HHmmss)" -Recurse

# 2) 停所有 lyzbot 进程（有 WinSW 服务先停服务）
#    .\lyzbot-qq.exe stop ; .\lyzbot-wecom.exe stop ; .\lyzbot-weixin.exe stop
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }
Get-Process lyzbot -ErrorAction SilentlyContinue        # 应无输出 = 已全停

# 3) 拉代码并构建
cd $env:USERPROFILE\lyzbot
git pull --ff-only
cargo build --release

# 4) 覆盖可执行文件
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"

# 5) 确认版本，然后按你的常驻方式启动
lyzbot --version
#    WinSW 服务：      .\lyzbot-qq.exe start（或 Start-Service lyzbot-qq）
#    任务计划程序：    schtasks /run /tn lyzbot-qq
#    启动文件夹 vbs：  双击/重登录，或手工执行启动脚本
```

## 4. 方式 C：没有 Rust 环境 / 只拿到了编译好的 exe

维护者直接发你编译好的 `lyzbot.exe`（或 zip）时，**不需要 Git 和 Rust**：

```powershell
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }
# 有 WinSW 服务先：.\lyzbot-xxx.exe stop
copy /Y <新 exe 所在路径>\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"
lyzbot --version
# 重新启动你的服务 / 启动脚本
```

## 5. 升级后验证清单

- [ ] `lyzbot --version` 显示 `0.1.1 (git <短哈希>)`：版本号随发版递增，括号里是源码提交哈希（可与 `git -C %USERPROFILE%\lyzbot rev-parse --short HEAD` 对照）
- [ ] `lyzbot tools` 能列出工具（和升级前一样，没变空）
- [ ] **真调一次工具**：`lyzbot chat "用 terminal 跑 echo hi，把输出告诉我"` 应回 `hi`（只列 JSON 不算，要证明工具跑得起来）
- [ ] 通道启动日志正常（QQ「QQ 网关就绪」/ 企微「长连接订阅成功 ✅」/ 微信收到消息即正常）
- [ ] 手机发一条消息，能收到回复
- [ ] `Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'"` 每个通道**只有 1 条**（没有重复实例，同 bot 多实例会互踢）
- [ ] 历史会话还在（`lyzbot sessions`，或直接看 `%USERPROFILE%\.lyzbot\lyzbot.db` 文件大小正常）

## 6. 回滚（升级后有问题时）

```powershell
# 1) 停进程/服务（同上）
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }

# 2) 数据回退（如果新版本改过数据）——注意：目标已存在时直接 Copy-Item 目录会“嵌套”进去而不是覆盖！
Remove-Item "$env:USERPROFILE\.lyzbot" -Recurse -Force
Copy-Item "$env:USERPROFILE\.lyzbot.backup-<时间戳>" "$env:USERPROFILE\.lyzbot" -Recurse -Force

# 3a) 回退 exe（最省事）：用升级脚本留下的旧 exe 备份
Get-ChildItem "$env:USERPROFILE\.local\bin\lyzbot.exe.bak-*" | Sort-Object LastWriteTime -Descending | Select-Object -First 3
copy /Y "$env:USERPROFILE\.local\bin\lyzbot.exe.bak-<时间戳>" "$env:USERPROFILE\.local\bin\lyzbot.exe"

# 3b) 或源码回退到旧提交重新构建（没有 exe 备份时）
cd $env:USERPROFILE\lyzbot
git log --oneline -5                 # 找到升级前的 commit
git checkout <旧commit>
cargo build --release
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"

# 4) 重新启动服务 / 启动脚本
```

## 7. 常见问题（升级相关）

| 现象 | 处理 |
|---|---|
| 覆盖 exe 报「文件被占用 / 拒绝访问」 | 有 lyzbot 进程没停干净：`Get-Process lyzbot` 确认，全部 `Stop-Process -Force` 后重试（WinSW 服务要先 `stop`） |
| `git pull` 失败 | 本地有未提交改动：`git stash` 或 `git checkout .` 再 pull；或 `git fetch origin && git reset --hard origin/main`（会丢弃本地改动） |
| `cargo build` 卡在 `Updating crates.io index` | 配 crates 镜像（`%USERPROFILE%\.cargo\config.toml` 用 rsproxy-sparse），见 Windows 安装指南 §1.2 |
| 升级后通道进程起不来 / 反复重启 | 看日志（WinSW 日志文件或 vbs 重定向的 `%USERPROFILE%\.lyzbot\logs\*.log`）；先确认旧进程没残留抢占同一 bot |
| 升级后 `/restart` 报重启失败 | Windows 无 systemd，用服务/任务计划重启（与升级无关） |
| 换的是 Windows 版新功能（如 personal 微信通道） | 记得配对应 profile：`%USERPROFILE%\.lyzbot\profiles\<name>\config.toml` |

## 8. 相关文档

- Windows 原生安装：`INSTALL-windows.md`（仓库根目录）
- 升级脚本源码：`scripts/upgrade-windows.ps1`
