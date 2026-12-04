# Server-side install of the ue_asset_sanitizer service (hf-services daemon ue-asset-sanitizer, or scheduled
# task HFUeAssetSanitizer on a machine without the hf-services host).
# Run on scott-server (through ssh or locally); idempotent, safe to re-run.
# Source of truth: this file; the live copy is U:\ue_assets_library\_deploy\install.ps1 next to
# ue_asset_sanitizer.exe, libwinpthread-1.dll, the first-time sanitizer.json and hf_services.ps1 (repo
# windows\hf_services.ps1).
# hf-services host present (WI-1947): the service is a daemon manifest (restart with 5 s..5 min backoff) and
# the old HFUeAssetSanitizer task is retired; the service log stays logs\sanitizer.log (its own --log-file).
$ErrorActionPreference = 'Stop'
$dst = 'C:\HF\ue_asset_sanitizer'
$logs = Join-Path $dst 'logs'
$logFile = 'C:/HF/ue_asset_sanitizer/logs/sanitizer.log'
New-Item -ItemType Directory -Force $dst | Out-Null
New-Item -ItemType Directory -Force $logs | Out-Null

# next to this script (the _deploy copy), else <repo>\windows\ (run from crates\ue_asset_library\deploy)
$cands = @(Join-Path $PSScriptRoot 'hf_services.ps1')
$up = $PSScriptRoot
foreach ($i in 1..3) { if ($up) { $up = Split-Path $up } }
if ($up) { $cands += Join-Path $up 'windows\hf_services.ps1' }
$hfs = $cands | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if ($hfs) { . $hfs } elseif (Get-ScheduledTask -TaskName 'HF-Services' -ErrorAction SilentlyContinue) {
    throw "hf-services host present but hf_services.ps1 is missing next to $PSCommandPath (copy windows\hf_services.ps1 there)"
}
$hosted = [bool]$hfs -and (Test-HfServicesHost)
$wasHosted = $hosted -and (Test-HfServiceHosted 'ue-asset-sanitizer')

if ($wasHosted) {
    # the host would restart a killed exe within seconds: park the running files, copy, then restart below
    Get-ChildItem U:/ue_assets_library/_deploy/*.exe, U:/ue_assets_library/_deploy/*.dll | ForEach-Object { Move-HfLockedFile (Join-Path $dst $_.Name) }
} else {
    Get-Process ue_asset_sanitizer -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep 1
}
Copy-Item U:/ue_assets_library/_deploy/*.exe,U:/ue_assets_library/_deploy/*.dll $dst -Force
if (-not (Test-Path "$dst\sanitizer.json")) { Copy-Item U:\ue_assets_library\_deploy\sanitizer.json $dst }

# The service rotates its own log (5 MiB x 6 files by default, rotated files older than 30 days are
# removed). Belt and braces: drop any stray log file in that folder not touched for 30 days.
Get-ChildItem -LiteralPath $logs -File -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -like '*.log' -or $_.Name -like '*.log.*' } |
    Where-Object { $_.LastWriteTime -lt (Get-Date).AddDays(-30) } |
    Remove-Item -Force -ErrorAction SilentlyContinue

if ($hosted) {
    $conf = @{ kind = 'daemon'; description = 'ue_asset_sanitizer --watch (asset library). Managed by Ue-Asset-Manager crates/ue_asset_library/deploy/install.ps1.'
        argv = @("$dst\ue_asset_sanitizer.exe", '--watch', '--config', "$dst\sanitizer.json", '--log-file', $logFile)
        cwd = $dst; restart = 'always'; backoff_s = 5; backoff_max_s = 300; stop_timeout_s = 20 }
    $stop = if ($wasHosted) { '' } else { 'Get-Process ue_asset_sanitizer -ErrorAction SilentlyContinue | Stop-Process -Force' }
    Register-HfService -Name 'ue-asset-sanitizer' -Conf $conf -RetireTask 'HFUeAssetSanitizer' -StopPs1 $stop
    if ($wasHosted) { Restart-HfService 'ue-asset-sanitizer' }
} else {
    $a = New-ScheduledTaskAction -Execute "$dst\ue_asset_sanitizer.exe" -Argument "--watch --config `"$dst\sanitizer.json`" --log-file `"$logFile`"" -WorkingDirectory $dst
    $t = New-ScheduledTaskTrigger -AtLogOn -User "$env:COMPUTERNAME\$env:USERNAME"
    $s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -RestartCount 5 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit ([TimeSpan]::Zero)
    Register-ScheduledTask -TaskName 'HFUeAssetSanitizer' -Action $a -Trigger $t -Settings $s -Force | Out-Null
    Start-ScheduledTask -TaskName 'HFUeAssetSanitizer'
    Start-Sleep 3
    Get-ScheduledTask -TaskName 'HFUeAssetSanitizer' | Get-ScheduledTaskInfo | Select LastRunTime,LastTaskResult | Format-List
}
Get-Process ue_asset_sanitizer | Select Id,Path | Format-List
if (Test-Path "$logs\sanitizer.log") { Get-Content "$logs\sanitizer.log" -Tail 8 }
