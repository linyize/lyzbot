#requires -Version 5.1
<#
lyzbot Windows 安装脚本（解压 release zip 后运行）
用法（PowerShell）：
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-windows.ps1
步骤：复制 lyzbot.exe 到 %USERPROFILE%\.local\bin → 加用户 PATH
     → 复制工具脚本 tools/*.py → 从 templates/tools/*.json 生成 %USERPROFILE%\.lyzbot\tools\*.json
       （替换 {PYTHON}=本机 Python 解释器名、{LYZBOT_TOOLS}=.lyzbot\tools 绝对路径）
     → 复制 smart approval 规则 hooks/approve/rules.py 与 examples/
     → lyzbot init（建 ~/.lyzbot 与示例 config）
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
Write-Host "[1/5] 已安装 $target"

# 2) 用户 PATH（直接改注册表，不用 setx，避免截断）
$p = [Environment]::GetEnvironmentVariable('Path','User')
if ($p -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ";$InstallDir"), 'User')
    Write-Host "[2/5] 已把 $InstallDir 加入用户 PATH（新开终端生效）"
} else {
    Write-Host "[2/5] PATH 已含 $InstallDir"
}

# 3) 数据目录 + 工具脚本 + 工具 JSON + 钩子 + 示例
$data = "$env:USERPROFILE\.lyzbot"
$tools = Join-Path $data "tools"
New-Item -ItemType Directory -Force -Path $tools, (Join-Path $data "skills"), (Join-Path $data "hooks\approve"), (Join-Path $data "examples") | Out-Null

# 3a) 拷贝 Python 工具脚本（tools/*.py）
Copy-Item (Join-Path $here "tools\*.py") $tools -Force
Write-Host "[3/5] 已复制工具脚本 $((Get-ChildItem $tools\*.py).Count) 个 → $tools"

# 3b) 探测 Python（模板 command 里 {PYTHON} 要换成解析后的**绝对路径**：
#     不能只写命令名——启动脚本的 shell PATH 和 lyzbot 运行环境（vbs/任务计划/WinSW）的 PATH 不一定一样。
#     优先 py（C:\Windows\py.exe，系统级 launcher，各环境恒可见），其次 python / python3。）
$py = $null
foreach ($c in @('py','python','python3')) {
    $cmd = Get-Command $c -ErrorAction SilentlyContinue | Where-Object { $_.CommandType -eq 'Application' -or $_.Source } | Select-Object -First 1
    if ($cmd) {
        $src = $null
        if ($cmd.PSObject.Properties.Name -contains 'Source' -and $cmd.Source) { $src = $cmd.Source }
        elseif ($cmd.PSObject.Properties.Name -contains 'Path' -and $cmd.Path) { $src = $cmd.Path }
        if ($src) { $py = $src } else { $py = $c }
        break
    }
}
if ($py) { $py = $py -replace '\\','/' }   # JSON 里用正斜杠路径
$tmplDir = Join-Path $here "templates\tools"
if ($null -eq $py) {
    Write-Warning "未找到 python / py —— 请先装 Python 3（勾 Add to PATH）后重跑本脚本，否则工具定义不会生成"
} else {
    $toolsFwd = $tools -replace '\\','/'   # JSON 里用正斜杠路径
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)   # 5.1 的 -Encoding 没有无 BOM 的 UTF8 枚举值（pwsh 6+ 才有），用 .NET 写无 BOM UTF-8
    $n = 0
    foreach ($f in Get-ChildItem (Join-Path $tmplDir "*.json")) {
        $txt = Get-Content -Raw -Encoding UTF8 $f.FullName
        $txt = $txt.Replace('{PYTHON}', $py).Replace('{LYZBOT_TOOLS}', $toolsFwd)
        $dst = Join-Path $tools $f.Name
        [System.IO.File]::WriteAllText($dst, $txt, $utf8NoBom)
        $n++
    }
    Write-Host "[3/5] 已生成工具定义 $n 个（解释器=$py，工具目录=$toolsFwd）"
    if (-not (Test-Path $py)) {
        Write-Warning "解释器路径 $py 当前不存在（PATH 探测异常？）—— 请检查 lyzbot doctor / 手工修正 $tools\*.json 的 command"
    }
}

# 3c) smart approval 默认规则 + 示例
Copy-Item (Join-Path $here "templates\hooks\approve\rules.py") (Join-Path $data "hooks\approve\rules.py") -Force
if (Test-Path (Join-Path $here "examples")) {
    Copy-Item (Join-Path $here "examples\*") (Join-Path $data "examples") -Force -Recurse
}
Write-Host "[4/5] 已复制 hooks/approve/rules.py 与 examples/"

# 4) 初始化数据目录与示例配置
& $target init
Write-Host "[5/5] lyzbot init 完成"
# 5) 体检（非阻断：工具 JSON 合法性/缺依赖提示；doctor 未配置 model key 时提示属正常）
try { & $target doctor } catch { Write-Warning "doctor 运行失败（不影响安装）: $_" }

Write-Host ""
Write-Host "下一步："
Write-Host "  1) 编辑 $data\config.toml（填 [model] api_key 与各通道凭据；QQ 可跑 lyzbot qq bind 扫码绑定）"
Write-Host "  2) lyzbot doctor        # 体检（应显示工具 JSON 合法、schema 版本最新）"
Write-Host "  3) lyzbot qq           # 起 QQ 通道（常驻按 INSTALL-windows.md 用任务计划 / WinSW 注册服务）"
Write-Host "必需依赖：Python 3（工具层是 Python 脚本）；可选：browser 需 pip install playwright + 本机 Chrome；语音(tts/voice_asr)需 ffmpeg + pilk + edge-tts"
