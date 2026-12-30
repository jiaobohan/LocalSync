# Android APK 组装的 Windows 原生实现（PowerShell 5.1+，不依赖 bash）。
# 与 tools/android/build-apk.sh 保持同一流程：cargo ndk 出 .so，build-tools 组包。
#
# 用法：powershell -ExecutionPolicy Bypass -File tools\android\build-apk.ps1 [--release] [--offline]
#   - 需要 ANDROID_HOME 与 ANDROID_NDK_HOME（或 ANDROID_NDK）；
#   - 调试签名默认用 %USERPROFILE%\.android\debug.keystore，可用 ANDROID_DEBUG_KEYSTORE 覆盖；
#   - release 签名必须设置 ANDROID_KEYSTORE、ANDROID_KEY_ALIAS、ANDROID_KEYSTORE_PASS
#     （ANDROID_KEY_PASS 可选，默认与 KeyStore 密码相同）；
#   - 产物 target\apk\localsync.apk（不入库）。
Set-StrictMode -Version Latest

. (Join-Path (Join-Path $PSScriptRoot '..\..') 'scripts\common.ps1')

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

function Show-Usage {
@'
用法：tools\android\build-apk.ps1 [选项]

选项：
  -r, --release        使用 release 配置
      --offline        设置 CARGO_NET_OFFLINE=true
  -h, --help           显示本条帮助
'@ | Write-Host
}

$profileDir = 'debug'
$offline = $false
$index = 0
while ($index -lt $args.Count) {
    $arg = [string]$args[$index]
    if ($arg -eq '-r' -or $arg -eq '--release') {
        $profileDir = 'release'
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
        exit 2
    }
    $index++
}

if ($offline) {
    $env:CARGO_NET_OFFLINE = 'true'
}

$sdk = $env:ANDROID_HOME
if ([string]::IsNullOrEmpty($sdk)) {
    Fail '请设置 ANDROID_HOME 指向 Android SDK'
}
$ndk = $env:ANDROID_NDK_HOME
if ([string]::IsNullOrEmpty($ndk)) {
    $ndk = $env:ANDROID_NDK
}
if ([string]::IsNullOrEmpty($ndk)) {
    Fail '请设置 ANDROID_NDK_HOME（skia-bindings 也依赖 ANDROID_NDK）'
}

$buildTools = Join-Path $sdk 'build-tools\35.0.0'
$jar = Join-Path $sdk 'platforms\android-35\android.jar'
$d8Jar = Join-Path $buildTools 'lib\d8.jar'
$aapt2 = Join-Path $buildTools 'aapt2.exe'
$zipalign = Join-Path $buildTools 'zipalign.exe'
$d8 = Join-Path $buildTools 'd8.bat'
$apksigner = Join-Path $buildTools 'apksigner.bat'
if (-not (Test-Path -LiteralPath $aapt2 -PathType Leaf)) {
    Fail "缺少 aapt2：$aapt2"
}
if (-not (Test-Path -LiteralPath $zipalign -PathType Leaf)) {
    Fail "缺少 zipalign：$zipalign"
}
if (-not (Test-Path -LiteralPath $d8 -PathType Leaf)) {
    Fail "缺少 d8：$d8"
}
if (-not (Test-Path -LiteralPath $apksigner -PathType Leaf)) {
    Fail "缺少 apksigner：$apksigner"
}
if (-not (Test-Path -LiteralPath $jar -PathType Leaf)) {
    Fail "缺少 android.jar：$jar"
}
if (-not (Test-Path -LiteralPath $d8Jar -PathType Leaf)) {
    Fail "缺少 d8.jar：$d8Jar"
}

$javac = 'javac'
if (-not [string]::IsNullOrEmpty($env:JAVA_HOME)) {
    $candidate = Join-Path $env:JAVA_HOME 'bin\javac.exe'
    if (Test-Path -LiteralPath $candidate -PathType Leaf) {
        $javac = $candidate
    }
}

if ($profileDir -eq 'release') {
    $keystore = $env:ANDROID_KEYSTORE
    if ([string]::IsNullOrEmpty($keystore)) {
        Fail 'release 签名需要设置 ANDROID_KEYSTORE（release 签名库路径，不得使用调试签名库）'
    }
    $keyAlias = $env:ANDROID_KEY_ALIAS
    if ([string]::IsNullOrEmpty($keyAlias)) {
        Fail 'release 签名需要设置 ANDROID_KEY_ALIAS'
    }
    if ([string]::IsNullOrEmpty($env:ANDROID_KEYSTORE_PASS)) {
        Fail 'release 签名需要设置 ANDROID_KEYSTORE_PASS'
    }
    if ([string]::IsNullOrEmpty($env:ANDROID_KEY_PASS)) {
        $env:ANDROID_KEY_PASS = $env:ANDROID_KEYSTORE_PASS
    }
    $ksPassArg = 'env:ANDROID_KEYSTORE_PASS'
    $keyPassArg = 'env:ANDROID_KEY_PASS'
    if (-not (Test-Path -LiteralPath $keystore -PathType Leaf)) {
        Fail "缺少 release 签名库：$keystore（检查 ANDROID_KEYSTORE）"
    }
}
else {
    $homeDir = $HOME
    if ([string]::IsNullOrEmpty($homeDir)) {
        $homeDir = [Environment]::GetFolderPath('UserProfile')
    }
    $keystore = $env:ANDROID_DEBUG_KEYSTORE
    if ([string]::IsNullOrEmpty($keystore)) {
        $keystore = Join-Path $homeDir '.android\debug.keystore'
    }
    $keyAlias = 'androiddebugkey'
    $ksPassArg = 'pass:android'
    $keyPassArg = 'pass:android'
    if (-not (Test-Path -LiteralPath $keystore -PathType Leaf)) {
        Fail "缺少调试签名库：$keystore（或用 ANDROID_DEBUG_KEYSTORE 指定）"
    }
}

$outDir = Join-Path $repoRoot 'target\apk'
$classesDir = Join-Path $outDir 'classes'
$dexDir = Join-Path $outDir 'dex'
$jniDir = Join-Path $outDir 'jniLibs\arm64-v8a'
$assetsDir = Join-Path $outDir 'assets'
if (Test-Path -LiteralPath $outDir) {
    Remove-Item -LiteralPath $outDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $classesDir, $dexDir, $jniDir, $assetsDir | Out-Null
Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE') -Destination (Join-Path $assetsDir 'LICENSE')
Copy-Item -LiteralPath (Join-Path $repoRoot 'THIRD-PARTY-NOTICES.md') -Destination (Join-Path $assetsDir 'THIRD-PARTY-NOTICES.md')
Copy-Item -LiteralPath (Join-Path $repoRoot 'README.md') -Destination (Join-Path $assetsDir 'README.md')
Copy-Item -LiteralPath (Join-Path $repoRoot 'README.en.md') -Destination (Join-Path $assetsDir 'README.en.md')
Copy-Item -LiteralPath (Join-Path $repoRoot 'AGENTS.md') -Destination (Join-Path $assetsDir 'AGENTS.md')
Copy-Item -LiteralPath (Join-Path $repoRoot 'CHANGELOG.md') -Destination (Join-Path $assetsDir 'CHANGELOG.md')
Copy-Item -LiteralPath (Join-Path $repoRoot 'doc') -Destination $assetsDir -Recurse -Force

$env:ANDROID_NDK_HOME = $ndk
$env:ANDROID_NDK = $ndk
$env:ANDROID_PLATFORM = 'android-35'
$env:ANDROID_JAR = $jar
$env:ANDROID_D8_JAR = $d8Jar
$pageFlag = '-C link-arg=-Wl,-z,max-page-size=16384'
if ([string]::IsNullOrEmpty($env:RUSTFLAGS)) {
    $env:RUSTFLAGS = $pageFlag
}
elseif ($env:RUSTFLAGS -notmatch 'max-page-size=16384') {
    $env:RUSTFLAGS = "$($env:RUSTFLAGS.TrimEnd()) $pageFlag"
}

if ([string]::IsNullOrEmpty($env:SKIA_BINARIES_URL) -and -not [string]::IsNullOrEmpty($env:LOCALSYNC_SKIA_CACHE_DIR)) {
    $cacheDir = $env:LOCALSYNC_SKIA_CACHE_DIR.TrimEnd([char[]]@('\', '/'))
    $env:SKIA_BINARIES_URL = "file://$cacheDir/{tag}/skia-binaries-{key}.tar.gz"
}

Write-Log 'cargo ndk build'
$cargoArgs = @('ndk', '-t', 'arm64-v8a', '--platform', '30', 'build', '-p', 'localsync-ui', '--lib')
if ($profileDir -eq 'release') {
    $cargoArgs += '--release'
}
Push-Location $repoRoot
try {
    Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
}
finally {
    Pop-Location
}

$soSource = Join-Path $repoRoot "target\aarch64-linux-android\$profileDir\liblocalsync_ui_app.so"
if (-not (Test-Path -LiteralPath $soSource -PathType Leaf)) {
    Fail "缺少 Android 动态库：$soSource"
}
Copy-Item -LiteralPath $soSource -Destination (Join-Path $jniDir 'liblocalsync_ui_app.so')

Write-Log 'javac + d8'
$javaRoot = Join-Path $repoRoot 'crates\platform\android\java'
$javaSources = @(Get-ChildItem -LiteralPath $javaRoot -Recurse -File -Filter '*.java' | ForEach-Object { $_.FullName })
if ($javaSources.Count -eq 0) {
    Fail "未找到 Java 胶水源码：$javaRoot"
}
$javacArgs = @('-encoding', 'UTF-8', '-source', '8', '-target', '8', '-Xlint:-options', '-classpath', $jar, '-d', $classesDir) + $javaSources
Invoke-Native -FilePath $javac -ArgumentList $javacArgs

$classFiles = @(Get-ChildItem -LiteralPath $classesDir -Recurse -File -Filter '*.class' | ForEach-Object { $_.FullName })
$d8Args = @('--lib', $jar, '--min-api', '30', '--output', $dexDir) + $classFiles
Invoke-Native -FilePath $d8 -ArgumentList $d8Args

Write-Log 'aapt2 compile'
$resDir = Join-Path $repoRoot 'crates\ui\android\res'
if (-not (Test-Path -LiteralPath $resDir -PathType Container)) {
    Fail "缺少 Android 资源目录：$resDir"
}
$resZip = Join-Path $outDir 'resources.zip'
Invoke-Native -FilePath $aapt2 -ArgumentList @('compile', '--dir', $resDir, '-o', $resZip)

Write-Log 'aapt2 link'
$baseApk = Join-Path $outDir 'base.apk'
$aapt2Args = @(
    'link', '-o', $baseApk, '-I', $jar,
    '--manifest', (Join-Path $repoRoot 'crates\ui\android\AndroidManifest.xml'),
    '--min-sdk-version', '30', '--target-sdk-version', '35',
    '-A', $assetsDir
)
if ($profileDir -eq 'debug') {
    $aapt2Args += '--debug-mode'
}
$aapt2Args += $resZip
Invoke-Native -FilePath $aapt2 -ArgumentList $aapt2Args

Write-Log '组装 classes.dex 与 jniLibs'
$unsignedApk = Join-Path $outDir 'unsigned.apk'
Copy-Item -LiteralPath $baseApk -Destination $unsignedApk
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::Open($unsignedApk, [System.IO.Compression.ZipArchiveMode]::Update)
try {
    [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
        $archive,
        (Join-Path $dexDir 'classes.dex'),
        'classes.dex',
        [System.IO.Compression.CompressionLevel]::NoCompression
    )
    [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
        $archive,
        (Join-Path $jniDir 'liblocalsync_ui_app.so'),
        'lib/arm64-v8a/liblocalsync_ui_app.so',
        [System.IO.Compression.CompressionLevel]::NoCompression
    )
}
finally {
    $archive.Dispose()
}

Write-Log 'zipalign + apksigner'
$alignedApk = Join-Path $outDir 'aligned.apk'
$zipalignArgs = @('-f', '-P', '16', '4', $unsignedApk, $alignedApk)
Invoke-Native -FilePath $zipalign -ArgumentList $zipalignArgs

$signedApk = Join-Path $outDir 'localsync.apk'
$apksignerArgs = @(
    'sign', '--ks', $keystore, '--ks-pass', $ksPassArg, '--key-pass', $keyPassArg,
    '--ks-key-alias', $keyAlias, '--out', $signedApk, $alignedApk
)
Invoke-Native -FilePath $apksigner -ArgumentList $apksignerArgs
Invoke-Native -FilePath $apksigner -ArgumentList @('verify', $signedApk)

Write-Host 'APK: target\apk\localsync.apk'
exit 0
