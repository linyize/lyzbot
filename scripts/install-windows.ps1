#requires -Version 5.1
<#
lyzbot Windows 安装脚本（解压 release zip 后运行）
用法（PowerShell）：
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-windows.ps1
步骤：复制 lyzbot.exe 到 %USERPROFILE%\.local\bin → 加用户 PATH → lyzbot init（建 ~/.lyzbot 与示例 config）
     → 可选立刻绑定 QQ（-BindQq 时提示 `lyzbot qq bind`）。
说明：本文件保存为 UTF-8 with BOM（Windows PowerShell 5.1 才能正确解析中文，勿改存成无 BOM）。
#>
param(
    [string]$InstallDir = "$env:USERPROFILE\.local\bin"
)
$ErrorActionPreference = "Stop"
$here = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $here "lyzbot.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe —— 请先把 release zip 解压后在本目录运行本脚本" }

# 1) 安装 exe
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$target = Join-Path $InstallDir "lyzbot.exe"
if (Test-Path $target) {
    try { Copy-Item $exe $target -Force }
    catch { throw "覆盖 $target 失败（lyzbot 正在运行？先停服务/杀进程再试）: $_" }
} else {
    Copy-Item $exe $target
}
Write-Host "[1/3] 已安装 $target"

# 2) 用户 PATH（直接改注册表，不用 setx，避免截断）
$p = [Environment]::GetEnvironmentVariable('Path','User')
if ($p -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ";$InstallDir"), 'User')
    Write-Host "[2/3] 已把 $InstallDir 加入用户 PATH（新开终端生效）"
} else {
    Write-Host "[2/3] PATH 已含 $InstallDir"
}

# 3) 初始化数据目录与示例配置
& $target init
Write-Host "[3/3] lyzbot init 完成"
Write-Host ""
Write-Host "下一步："
Write-Host "  1) 编辑 $env:USERPROFILE\.lyzbot\config.toml（填 [model] api_key 与各通道凭据；QQ 可直接跑 lyzbot qq bind 扫码绑定）"
Write-Host "  2) lyzbot doctor        # 体检"
Write-Host "  3) lyzbot qq           # 起 QQ 通道（常驻请按 INSTALL-windows.md 用任务计划 / WinSW 注册服务）"
Write-Host "首次运行 lyzbot 需要 Python 3（工具层是 Python 脚本）：装 https://www.python.org/downloads/ 并勾 Add to PATH"
