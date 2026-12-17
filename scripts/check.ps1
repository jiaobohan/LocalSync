# LocalSync 门禁入口（Windows 原生 PowerShell），按 doc/Dev.md 第三节执行四条门禁。
. (Join-Path $PSScriptRoot 'common.ps1')

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Show-Usage {
@'
用法：scripts\check.ps1 [选项] [阶段...]

按 doc/Dev.md 第三节执行门禁（默认四条全跑，且默认离线）。

阶段：
  fmt       cargo fmt --all -- --check
  clippy    cargo clippy --workspace --all-targets -- -D warnings
  test      cargo test --workspace
  build     cargo build --workspace --all-targets

选项：
      --online     不传 --offline（首次拉取依赖时使用）
      --offline    显式启用离线模式（默认）
  -h, --help       显示本条帮助

示例：
  scripts\check.ps1                  # 四条门禁
  scripts\check.ps1 clippy test      # 只跑指定阶段
  scripts\check.ps1 --online         # 联网解析依赖
'@ | Write-Host
}

$offline = $true
$stages = @()
$index = 0

while ($index -lt $args.Count) {
    $arg = [string]$args[$index]
    if ($arg -eq 'fmt' -or $arg -eq 'clippy' -or $arg -eq 'test' -or $arg -eq 'build') {
        $stages += $arg
    }
    elseif ($arg -eq '--online') {
        $offline = $false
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

if ($stages.Count -eq 0) {
    $stages = @('fmt', 'clippy', 'test', 'build')
}

Push-Location $repoRoot
try {
    foreach ($stage in $stages) {
        switch ($stage) {
            'fmt' {
                $cargoArgs = @('fmt', '--all', '--', '--check')
                Write-Log "cargo $($cargoArgs -join ' ')"
                Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
            }
            'clippy' {
                $cargoArgs = @('clippy', '--workspace', '--all-targets')
                if ($offline) {
                    $cargoArgs += '--offline'
                }
                $cargoArgs += @('--', '-D', 'warnings')
                Write-Log "cargo $($cargoArgs -join ' ')"
                Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
            }
            'test' {
                $cargoArgs = @('test', '--workspace')
                if ($offline) {
                    $cargoArgs += '--offline'
                }
                Write-Log "cargo $($cargoArgs -join ' ')"
                Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
            }
            'build' {
                $cargoArgs = @('build', '--workspace', '--all-targets')
                if ($offline) {
                    $cargoArgs += '--offline'
                }
                Write-Log "cargo $($cargoArgs -join ' ')"
                Invoke-Native -FilePath 'cargo' -ArgumentList $cargoArgs
            }
        }
    }
}
finally {
    Pop-Location
}

Write-Log "门禁通过：$($stages -join ' ')"
exit 0
