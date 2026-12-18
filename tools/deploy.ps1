# 安全部署 mcx.exe —— 绝不杀进程
#
# 为什么需要这个脚本：
#   模型自己可能就跑在 `mcx.exe` 里。一句 `Get-Process mcx | Stop-Process -Force`
#   会把承载当前对话的进程一起杀掉，对话直接消失。这不是理论问题，发生过。
#
# 做法：
#   Windows 不允许删除/覆盖正在运行的 exe，**但允许重命名**。
#   所以：旧 exe 改名成 .old-时间戳 → 新 exe 就位 → 下次启动自然生效。
#   当前会话继续用内存里的代码，完全不受影响。
#
# 用法：
#   powershell -File deploy.ps1 -Source <你的路径>\mcx.exe
#   不带 -Source 时，默认读取 $env:CARGO_TARGET_DIR\release\mcx.exe；
#   若未设置 CARGO_TARGET_DIR，则回退到 .\target\release\mcx.exe（需先 cargo build --release）

param(
    [string]$Source = "",
    [string]$Dest = "$env:LOCALAPPDATA\McxRust\mcx.exe"
)

$ErrorActionPreference = 'Stop'

if (-not $Source) {
    if ($env:CARGO_TARGET_DIR) {
        $Source = Join-Path $env:CARGO_TARGET_DIR 'release\mcx.exe'
    } else {
        $Source = Join-Path (Get-Location) 'target\release\mcx.exe'
    }
}

if (-not (Test-Path -LiteralPath $Source)) {
    Write-Host "找不到源文件：$Source" -ForegroundColor Red
    Write-Host "先跑 cargo build --release" -ForegroundColor DarkGray
    exit 1
}

$destDir = Split-Path -Parent $Dest
if ($destDir -and -not (Test-Path -LiteralPath $destDir)) {
    New-Item -ItemType Directory -Path $destDir -Force | Out-Null
}

$srcInfo = Get-Item -LiteralPath $Source
Write-Host ("源文件 : {0}  {1:N1} MB  {2}" -f $srcInfo.Name, ($srcInfo.Length / 1MB), $srcInfo.LastWriteTime) -ForegroundColor Gray

# 谁是承载我的那个进程（永远不会去动它）
$ancestors = @()
$cur = $PID
for ($i = 0; $i -lt 10; $i++) {
    $p = Get-CimInstance Win32_Process -Filter "ProcessId=$cur" -ErrorAction SilentlyContinue
    if (-not $p) { break }
    $ancestors += $p.ProcessId
    $cur = $p.ParentProcessId
    if ($cur -le 0) { break }
}

# 目标 exe 是否被占用（存在且无法独占打开）
$running = $false
if (Test-Path -LiteralPath $Dest) {
    try {
        $fs = [IO.File]::Open($Dest, 'Open', 'ReadWrite', 'None')
        $fs.Close()
        $fs.Dispose()
    } catch {
        $running = $true
    }
}

if (-not $running) {
    Copy-Item -LiteralPath $Source -Destination $Dest -Force
    Write-Host "目标未运行 -> 直接覆盖完成" -ForegroundColor Green
    Write-Host "  下次启动生效。" -ForegroundColor DarkGray
    exit 0
}

# 正在运行：重命名法
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$old = "$Dest.old-$stamp"
try {
    Move-Item -LiteralPath $Dest -Destination $old -Force
} catch {
    # 极少数情况连重命名都拿不到句柄：退一步，放成 .next.exe 并提示
    $next = "$Dest.next.exe"
    Copy-Item -LiteralPath $Source -Destination $next -Force
    Write-Host "目标被占用且无法重命名。" -ForegroundColor Yellow
    Write-Host "  已放到：$next" -ForegroundColor Yellow
    Write-Host "  退出 mcx 后把 .next.exe 改名成 mcx.exe 即可。" -ForegroundColor Yellow
    exit 0
}

Copy-Item -LiteralPath $Source -Destination $Dest -Force
Write-Host "目标正在运行 -> 已用重命名法替换（未杀任何进程）" -ForegroundColor Green
Write-Host "  旧文件：$old" -ForegroundColor DarkGray
Write-Host "  当前会话不受影响，下次启动用新版本。" -ForegroundColor DarkGray

# 只留最近一个 .old，其余尽力清理（删不掉的会自动跳过）
Get-ChildItem -Path "$Dest.old-*" -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending |
    Select-Object -Skip 1 |
    ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }

exit 0
