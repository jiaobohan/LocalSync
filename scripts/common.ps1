# Windows 原生脚本共享函数（PowerShell 5.1+），不依赖 bash。
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Write-Log {
    param([Parameter(Mandatory = $true)][string]$Message)
    Write-Host "==> $Message"
}

function Fail {
    param([Parameter(Mandatory = $true)][string]$Message)
    [Console]::Error.WriteLine("错误：$Message")
    exit 1
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$ArgumentList = @()
    )
    & $FilePath @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        Fail "$FilePath 退出码 $LASTEXITCODE"
    }
}

function Invoke-Script {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$ArgumentList = @()
    )
    & $FilePath @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        Fail "$FilePath 退出码 $LASTEXITCODE"
    }
}

function Get-WorkspaceVersion {
    param([Parameter(Mandatory = $true)][string]$RepoRoot)
    $inPackage = $false
    foreach ($line in Get-Content -LiteralPath (Join-Path $RepoRoot 'Cargo.toml') -Encoding UTF8) {
        if ($line -match '^\[workspace\.package\]') {
            $inPackage = $true
            continue
        }
        if ($inPackage -and $line -match '^\s*\[') {
            break
        }
        if ($inPackage -and $line -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    Fail '无法从 Cargo.toml 读取 workspace.package.version'
}
