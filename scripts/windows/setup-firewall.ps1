# LocalSync Windows 防火墙规则脚本（随便携 zip 分发，管理员身份运行）。
# 为当前解压目录下的 localsync-ui.exe 与 localsync.exe 添加 UDP 入站放行规则，
# 覆盖 QUIC 文件传输与 UDP 5354 广播发现；程序路径变化后重新运行即可覆盖旧规则。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File .\setup-firewall.ps1
#   powershell -ExecutionPolicy Bypass -File .\setup-firewall.ps1 -Remove
param(
    [switch]$Remove
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    [Console]::Error.WriteLine('错误：请以管理员身份运行 PowerShell 后再执行本脚本')
    exit 1
}

$root = $PSScriptRoot
$targets = @(
    @{ Name = 'LocalSync (localsync-ui.exe)'; Path = (Join-Path $root 'localsync-ui.exe') },
    @{ Name = 'LocalSync (localsync.exe)'; Path = (Join-Path $root 'localsync.exe') }
)

foreach ($target in $targets) {
    Get-NetFirewallRule -DisplayName $target.Name -ErrorAction SilentlyContinue |
        Remove-NetFirewallRule
    if ($Remove) {
        Write-Host "已移除防火墙规则：$($target.Name)"
        continue
    }
    if (-not (Test-Path -LiteralPath $target.Path -PathType Leaf)) {
        Write-Warning "未找到程序，跳过：$($target.Path)"
        continue
    }
    New-NetFirewallRule -DisplayName $target.Name `
        -Direction Inbound -Action Allow -Protocol UDP -Program $target.Path `
        -Profile Any -Enabled True | Out-Null
    Write-Host "已添加防火墙规则：$($target.Name) -> $($target.Path)"
}
