# LocalSync 构建入口（Windows 原生 PowerShell）：桌面端走 Cargo，
# Android 调用 tools/android/build-apk.ps1；不依赖 bash。
. (Join-Path $PSScriptRoot 'common.ps1')

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Show-Usage {
@'
用法：scripts\build.ps1 [选项]

构建 Windows 桌面端或 Android 包（默认桌面 debug）。

选项：
  -r, --release        release 构建
  -d, --debug          debug 构建（默认）
  -t, --target <目标>  desktop（默认）| android | all
      --offline        设置 CARGO_NET_OFFLINE=true，禁止 cargo 访问网络
  -h, --help           显示本条帮助

说明：
  - desktop：构建 localsync-ui 与 localsync-cli，产物在 target\<profile>\；
  - android：调用 tools\android\build-apk.ps1 组装 APK，产物在 target\apk\localsync.apk，
    需要 ANDROID_HOME、ANDROID_NDK_HOME、Android build-tools 35.0.0 与 JDK 17。
'@ | Write-Host
}

$profileName = 'debug'
$target = 'desktop'
$offline = $false
$index = 0

while ($index -lt $args.Count) {
    $arg = [string]$args[$index]
    if ($arg -eq '-r' -or $arg -eq '--release') {
        $profileName = 'release'
    }
    elseif ($arg -eq '-d' -or $arg -eq '--debug') {
        $profileName = 'debug'
    }
    elseif ($arg -eq '-t' -or $arg -eq '--target') {
        if ($index + 1 -ge $args.Count) {
            Fail '--target 需要参数'
        }
        $index++
        $target = [string]$args[$index]
    }
    elseif ($arg -like '--target=*') {
        $target = $arg.Substring('--target='.Length)
    }
    elseif ($arg -eq '--offline') {
        $offline = $true
    }
    elseif ($arg -eq '-h' -or $arg -eq '--help') {
        Show-Usage
        exit 0
    }
    else {
        [Console]::Error.WriteLine("未知参数：$arg")
        Show-Usage
        exit 2
    }
    $index++
}

if ($target -notin @('desktop', 'android', 'all')) {
    Fail "未知目标：$target（可选：desktop、android、all）"
}

if ($offline) {
    $env:CARGO_NET_OFFLINE = 'true'
}

function Build-Desktop {
    $cargoArgs = @('build', '--package', 'localsync-ui', '--package', 'localsync-cli', '--bins')
    if ($profileName -eq 'release') {
        $cargoArgs += '--release'
    }
    Write-Log "构建桌面端（$profileName）"
    Push-Location $repoRoot
    try {
        Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
    }
    finally {
        Pop-Location
    }
}

function Build-Android {
    $androidArgs = @()
    if ($profileName -eq 'release') {
        $androidArgs += '--release'
    }
    if ($offline) {
        $androidArgs += '--offline'
    }
    Write-Log "构建 Android APK（$profileName）"
    Invoke-Script -FilePath (Join-Path $repoRoot 'tools\android\build-apk.ps1') -ArgumentList $androidArgs
}

if ($target -eq 'desktop' -or $target -eq 'all') {
    Build-Desktop
}
if ($target -eq 'android' -or $target -eq 'all') {
    Build-Android
}

exit 0
