# LocalSync 打包入口（Windows 原生 PowerShell）：构建并把 Windows 产物放进 dist\；
# 不依赖 bash。
. (Join-Path $PSScriptRoot 'common.ps1')

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Show-Usage {
@'
用法：scripts\package.ps1 [选项]

构建并打包 Windows 桌面端（默认 release）或 Android APK 到 dist\。

选项：
  -r, --release        release 构建（默认）
  -d, --debug          debug 构建，产物文件名带 -debug
  -t, --target <目标>  desktop（默认）| android | all
      --no-build       跳过构建，直接打包已有产物
      --offline        设置 CARGO_NET_OFFLINE=true，禁止 cargo 访问网络
  -h, --help           显示本条帮助

产物：
  - 桌面：dist\localsync-<版本>-windows-<arch>.zip（含两个 exe、setup-firewall.ps1、LICENSE、
          THIRD-PARTY-NOTICES.md、README.md / README.en.md、AGENTS.md、CHANGELOG.md 与 doc/ 全部文档）
  - Android：dist\localsync-<版本>-android-arm64-v8a.apk

环境变量：
  DIST_DIR             覆盖输出目录（默认 <仓库>\dist）
'@ | Write-Host
}

$profileName = 'release'
$target = 'desktop'
$doBuild = $true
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
    elseif ($arg -eq '--no-build') {
        $doBuild = $false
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

if ($profileName -eq 'release') {
    $profileDir = 'release'
    $profileArg = '--release'
    $profileSuffix = ''
}
else {
    $profileDir = 'debug'
    $profileArg = '--debug'
    $profileSuffix = '-debug'
}

$version = Get-WorkspaceVersion -RepoRoot $repoRoot

if ($doBuild) {
    $buildArgs = @('--target', $target, $profileArg)
    if ($offline) {
        $buildArgs += '--offline'
    }
    Invoke-Script -FilePath (Join-Path $PSScriptRoot 'build.ps1') -ArgumentList $buildArgs
}

$distDir = $env:DIST_DIR
if ([string]::IsNullOrEmpty($distDir)) {
    $distDir = Join-Path $repoRoot 'dist'
}
elseif (-not [System.IO.Path]::IsPathRooted($distDir)) {
    $distDir = Join-Path $repoRoot $distDir
}
$distDir = [System.IO.Path]::GetFullPath($distDir)

function Assert-File {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        Fail "缺少构建产物：$Path（先去掉 --no-build 重新构建）"
    }
}

function Format-RepoPath {
    param([Parameter(Mandatory = $true)][string]$Path)
    if ($Path.StartsWith($repoRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
        return ($Path.Substring($repoRoot.Length).TrimStart('\', '/') -replace '\\', '/')
    }
    return $Path
}

function Package-Desktop {
    $uiBin = Join-Path $repoRoot "target\$profileDir\localsync-ui.exe"
    $cliBin = Join-Path $repoRoot "target\$profileDir\localsync.exe"
    $license = Join-Path $repoRoot 'LICENSE'
    $notices = Join-Path $repoRoot 'THIRD-PARTY-NOTICES.md'
    $readme = Join-Path $repoRoot 'README.md'
    $readmeEn = Join-Path $repoRoot 'README.en.md'
    $agents = Join-Path $repoRoot 'AGENTS.md'
    $changelog = Join-Path $repoRoot 'CHANGELOG.md'
    $userGuide = Join-Path $repoRoot 'doc\UserGuide.md'
    $firewall = Join-Path $repoRoot 'scripts\windows\setup-firewall.ps1'
    Assert-File $uiBin
    Assert-File $cliBin
    Assert-File $license
    Assert-File $notices
    Assert-File $readme
    Assert-File $readmeEn
    Assert-File $agents
    Assert-File $changelog
    Assert-File $userGuide
    Assert-File $firewall

    $arch = switch ($env:PROCESSOR_ARCHITECTURE) {
        'AMD64' { 'x86_64' }
        'ARM64' { 'aarch64' }
        default { $env:PROCESSOR_ARCHITECTURE }
    }
    $packageName = "localsync-$version-windows-$arch$profileSuffix"
    $stageRoot = Join-Path $repoRoot 'target\package'
    $stage = Join-Path $stageRoot $packageName

    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    Copy-Item -LiteralPath $uiBin -Destination (Join-Path $stage 'localsync-ui.exe')
    Copy-Item -LiteralPath $cliBin -Destination (Join-Path $stage 'localsync.exe')
    Copy-Item -LiteralPath $license -Destination (Join-Path $stage 'LICENSE')
    Copy-Item -LiteralPath $notices -Destination (Join-Path $stage 'THIRD-PARTY-NOTICES.md')
    Copy-Item -LiteralPath $readme -Destination (Join-Path $stage 'README.md')
    Copy-Item -LiteralPath $readmeEn -Destination (Join-Path $stage 'README.en.md')
    Copy-Item -LiteralPath $agents -Destination (Join-Path $stage 'AGENTS.md')
    Copy-Item -LiteralPath $changelog -Destination (Join-Path $stage 'CHANGELOG.md')
    Copy-Item -LiteralPath (Join-Path $repoRoot 'doc') -Destination $stage -Recurse -Force
    Copy-Item -LiteralPath $firewall -Destination (Join-Path $stage 'setup-firewall.ps1')

    New-Item -ItemType Directory -Force -Path $distDir | Out-Null
    $archive = Join-Path $distDir "$packageName.zip"
    if (Test-Path -LiteralPath $archive) {
        Remove-Item -LiteralPath $archive -Force
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $stage,
        $archive,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $true
    )
    Write-Log "已打包：$(Format-RepoPath $archive)"
}

function Package-Android {
    $apk = Join-Path $repoRoot 'target\apk\localsync.apk'
    Assert-File $apk
    $name = "localsync-$version-android-arm64-v8a$profileSuffix.apk"
    New-Item -ItemType Directory -Force -Path $distDir | Out-Null
    $destination = Join-Path $distDir $name
    Copy-Item -LiteralPath $apk -Destination $destination -Force
    Write-Log "已打包：$(Format-RepoPath $destination)"
}

if ($target -eq 'desktop' -or $target -eq 'all') {
    Package-Desktop
}
if ($target -eq 'android' -or $target -eq 'all') {
    Package-Android
}

exit 0
