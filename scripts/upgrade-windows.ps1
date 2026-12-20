#requires -Version 5.1
<#
lyzbot Windows 升级脚本
用法（在仓库根目录或任意位置）：
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -Services lyzbot-qq,lyzbot-weixin
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upgrade-windows.ps1 -NoBuild   # 只用已有产物
步骤：备份数据目录 → 停服务/杀进程（解锁 exe）→ git pull → cargo build --release → 覆盖 lyzbot.exe → 重启服务。
不指定 -Services 时只装不启，由你按自己的常驻方式手动启动。
#>
param(
    [string]$Repo = "$env:USERPROFILE\lyzbot",
    [string]$InstallDir = "$env:USERPROFILE\.local\bin",
    [string[]]$Services = @(),
    [switch]$NoBuild
)
$ErrorActionPreference = "Stop"

# 0) 备份数据目录（config/db/skills/tools；备份放在同级，含密钥勿外传）
$data = "$env:USERPROFILE\.lyzbot"
if (Test-Path $data) {
    $bk = "$env:USERPROFILE\.lyzbot.backup-$(Get-Date -Format yyyyMMdd-HHmmss)"
    Copy-Item $data $bk -Recurse
    Write-Host "[1/4] 已备份数据目录 → $bk"
} else {
    Write-Host "[1/4] 未发现 $data（跳过备份）"
}

# 1) 停：先停 WinSW/Windows 服务，再杀掉残留 lyzbot.exe（否则覆盖 exe 会报“文件被占用”）
foreach ($svc in $Services) {
    $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
    if ($s) { Stop-Service -Name $svc -Force; Write-Host "[2/4] 已停服务 $svc" }
    else { Write-Warning "未找到服务 $svc（跳过）" }
}
Get-Process lyzbot -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force
    Write-Host "[2/4] 已结束进程 pid=$($_.Id)"
}
Start-Sleep -Milliseconds 800

# 2) 拉代码 + 构建
Push-Location $Repo
try {
    Write-Host "[3/4] git pull & build ..."
    git pull --ff-only
    if ($LASTEXITCODE -ne 0) { throw "git pull 失败（本地有未提交改动？先 git stash 或 git checkout . 再试）" }
    if (-not $NoBuild) {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }
    }
    $exe = Join-Path $Repo "target\release\lyzbot.exe"
    if (-not (Test-Path $exe)) { throw "找不到构建产物 $exe（可去掉 -NoBuild 重新构建）" }

    # 3) 覆盖
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item $exe (Join-Path $InstallDir "lyzbot.exe") -Force
    $v = & (Join-Path $InstallDir "lyzbot.exe") --version
    Write-Host "[4/4] 已安装：$v"
} finally {
    Pop-Location
}

# 4) 启：重启指定服务；未指定则提示手动启动
if ($Services.Count -gt 0) {
    foreach ($svc in $Services) {
        if (Get-Service -Name $svc -ErrorAction SilentlyContinue) {
            Start-Service -Name $svc
            Write-Host "已启动服务 $svc"
        }
    }
} else {
    Write-Host "未指定 -Services：请按你的常驻方式启动（WinSW 服务 / 任务计划 / 启动文件夹 vbs）。"
}
