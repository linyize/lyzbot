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
```

脚本做的事：
1. 备份 `%USERPROFILE%\.lyzbot` → `%USERPROFILE%\.lyzbot.backup-<时间戳>`
2. 停止 `-Services` 里列出的服务 + 强制结束所有残留 `lyzbot.exe`
3. `git pull --ff-only` → `cargo build --release`
4. 覆盖 `%USERPROFILE%\.local\bin\lyzbot.exe`，打印新版本号
5. 重新启动 `-Services` 里列出的服务

可选参数：
- `-NoBuild`：不重新编译，直接用已有的 `target\release\lyzbot.exe`
- `-Repo <路径>` / `-InstallDir <路径>`：源码目录 / 安装目录不是默认值时指定

> `git pull` 报错通常是本地有未提交改动：`git stash` 或 `git checkout .` 后重试。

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

- [ ] `lyzbot --version` 显示新版本号
- [ ] `lyzbot tools` 能列出工具（和升级前一样，没变空）
- [ ] 通道启动日志正常（QQ「QQ 网关就绪」/ 企微「长连接订阅成功 ✅」/ 微信收到消息即正常）
- [ ] 手机发一条消息，能收到回复
- [ ] `Get-CimInstance Win32_Process -Filter "name='lyzbot.exe'"` 每个通道**只有 1 条**（没有重复实例，同 bot 多实例会互踢）
- [ ] 历史会话还在（`lyzbot sessions`，或直接看 `%USERPROFILE%\.lyzbot\lyzbot.db` 文件大小正常）

## 6. 回滚（升级后有问题时）

```powershell
# 1) 停进程/服务（同上）
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }

# 2) 数据回退（如果新版本改过数据）
Copy-Item "$env:USERPROFILE\.lyzbot.backup-<时间戳>" "$env:USERPROFILE\.lyzbot" -Recurse -Force

# 3a) 有源码：回退到旧提交重新构建
cd $env:USERPROFILE\lyzbot
git log --oneline -5                 # 找到升级前的 commit
git checkout <旧commit>
cargo build --release
copy /Y target\release\lyzbot.exe "$env:USERPROFILE\.local\bin\lyzbot.exe"

# 3b) 或直接把手头旧的 lyzbot.exe 拷回安装目录，然后重新启动服务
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
