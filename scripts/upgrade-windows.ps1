#requires -Version 5.1
<#
lyzbot Windows 升级脚本
用法（在仓库根目录或任意位置）：
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -Services lyzbot-qq,lyzbot-weixin
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -NoBuild   # 只用已有产物
说明：本文件保存为 UTF-8 with BOM（Windows PowerShell 5.1 才能正确解析中文，勿改存成无 BOM）。
步骤：备份数据目录 + 备份旧 exe → 停服务/杀进程（解锁 exe）→ git pull → cargo build --release
      → 校验产物不旧于最新提交 → 覆盖 lyzbot.exe → 重启服务。
不指定 -Services 时只装不启，由你按自己的常驻方式手动启动。
#>
param(
    [string]$Repo = "$env:USERPROFILE\lyzbot",
    [string]$InstallDir = "$env:USERPROFILE\.local\bin",
    [string[]]$Services = @(),
    [switch]$NoBuild,
    # 用 `lyzbot supervise` 常驻的机器加这个开关：停/启都走监督器（不用杀进程/管 vbs）
    [switch]$Supervised
)
$ErrorActionPreference = "Stop"

# 0) 备份数据目录（config/db/skills/tools；备份放在同级，含密钥勿外传）
$data = "$env:USERPROFILE\.lyzbot"
if (Test-Path $data) {
    $bk = "$env:USERPROFILE\.lyzbot.backup-$(Get-Date -Format yyyyMMdd-HHmmss)"
    Copy-Item $data $bk -Recurse
    Write-Host "[1/5] 已备份数据目录 → $bk"
} else {
    Write-Host "[1/5] 未发现 $data（跳过数据备份）"
}
# 备份当前安装的旧 exe（回滚直接拷回）
$cur = Join-Path $InstallDir "lyzbot.exe"
if (Test-Path $cur) {
    $bakName = "lyzbot.exe.bak-$(Get-Date -Format yyyyMMdd-HHmmss)"
    Copy-Item $cur (Join-Path $InstallDir $bakName) -Force
    Write-Host "[1/5] 已备份旧 exe → $(Join-Path $InstallDir $bakName)"
}

# 1) 停：监督器模式 → `lyzbot supervise stop`（会停掉全部子进程）；否则停 WinSW/Windows 服务再杀残留 lyzbot.exe
if ($Supervised) {
    $curExe = Join-Path $InstallDir "lyzbot.exe"
    if (Test-Path $curExe) { & $curExe supervise stop }
}
foreach ($svc in $Services) {
    $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
    if ($s) { Stop-Service -Name $svc -Force; Write-Host "[2/5] 已停服务 $svc" }
    else { Write-Warning "未找到服务 $svc（跳过）" }
}
if (-not $Supervised) {
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force
    Write-Host "[2/5] 已结束进程 pid=$($_.Id)"
}
}
Start-Sleep -Milliseconds 800

# 2) 拉代码 + 构建
Push-Location $Repo
try {
    Write-Host "[3/5] git pull & build ..."
    git pull --ff-only
    if ($LASTEXITCODE -ne 0) { throw "git pull 失败（本地有未提交改动？先 git stash 或 git checkout . 再试）" }
    if (-not $NoBuild) {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }
    }
    $exe = Join-Path $Repo "target\release\lyzbot.exe"
    if (-not (Test-Path $exe)) { throw "找不到构建产物 $exe（可去掉 -NoBuild 重新构建）" }

    # 3) 校验产物不比最新提交旧（-NoBuild 时防装到老产物）
    $headTs = [int64](git log -1 --format=%ct)
    $exeUtc = (Get-Item $exe).LastWriteTimeUtc
    $exeTs = [int64](($exeUtc - [datetime]'1970-01-01T00:00:00Z').TotalSeconds)
    if ($exeTs -lt $headTs) {
        throw ("构建产物早于最新提交（产物 {0:yyyy-MM-dd HH:mm:ss} UTC < 提交 {1}）——可能刚 git pull 过，去掉 -NoBuild 重新构建" -f $exeUtc, (git log -1 --format='%h %ci'))
    }

    # 4) 覆盖并打印版本
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item $exe (Join-Path $InstallDir "lyzbot.exe") -Force
    $v = & (Join-Path $InstallDir "lyzbot.exe") --version
    Write-Host "[4/5] 已安装：$v"
} finally {
    Pop-Location
}

# 5) 启：重启指定服务；未指定则提示手动启动
if ($Services.Count -gt 0) {
    foreach ($svc in $Services) {
        if (Get-Service -Name $svc -ErrorAction SilentlyContinue) {
            Start-Service -Name $svc
            Write-Host "[5/5] 已启动服务 $svc"
        }
    }
} elseif ($Supervised) {
    & (Join-Path $InstallDir "lyzbot.exe") supervise start
    Write-Host "[5/5] 已通过 supervise 启动全部角色"
} else {
    Write-Host "[5/5] 未指定 -Services：请按你的常驻方式启动（WinSW 服务 / 任务计划 / 启动文件夹 vbs / lyzbot supervise）。"
}
