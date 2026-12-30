# Server-side install of the throttled vision-tag enrichment task HFUeAssetEnrich (per-user logon task).
# Run on scott-server (WSL ssh route or locally); idempotent, safe to re-run. ASCII only (PowerShell 5.1).
# Source files: U:\ue_assets_library\_deploy\mcp\ (run_enrich.ps1). Needs install.ps1 to have staged
# ue_asset_enrich.exe into C:\HF\ue_asset_mcp\ first. An existing enrich.json is kept.
# -NoStart registers the task without starting it (task path only).
# hf-services host present (WI-1947): the wrapper is a daemon manifest ue-asset-enrich with restart
# on-failure (a stop-file exit is exit 0 and stays down; a crash restarts with 5 s..5 min backoff) and the old
# HFUeAssetEnrich task is retired. Needs hf_services.ps1 next to this script (repo windows\hf_services.ps1).
param([switch]$NoStart)
$ErrorActionPreference = 'Stop'
$src = 'U:\ue_assets_library\_deploy\mcp'
$dst = 'C:\HF\ue_asset_mcp'
$cfg = Join-Path $dst 'enrich.json'
if (-not (Test-Path -LiteralPath "$dst\ue_asset_enrich.exe")) { throw "missing $dst\ue_asset_enrich.exe: run install.ps1 first" }
New-Item -ItemType Directory -Force (Join-Path $dst 'logs') | Out-Null
$hfs = @($PSScriptRoot, (Split-Path $PSScriptRoot)) | ForEach-Object { Join-Path $_ 'hf_services.ps1' } |
    Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if ($hfs) { . $hfs } elseif (Get-ScheduledTask -TaskName 'HF-Services' -ErrorAction SilentlyContinue) {
    throw "hf-services host present but hf_services.ps1 is missing next to $PSCommandPath (copy windows\hf_services.ps1 there)"
}
$hosted = [bool]$hfs -and (Test-HfServicesHost)
if ($hosted -and $NoStart) { throw '-NoStart is task-only: with the hf-services host, create enrich.stop to keep the wrapper idle' }
$wasHosted = $hosted -and (Test-HfServiceHosted 'ue-asset-enrich')

# Stop a running wrapper through its stop file before replacing it.
$stop = Join-Path $dst 'enrich.stop'
# Match only a wrapper started with -File <dst>\run_enrich.ps1: a caller whose command text merely mentions
# the script name (an ssh -Command probe) must not be killed. The hf-services host starts it with forward slashes.
function Get-EnrichWrapper {
    Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
        Where-Object { $_.ProcessId -ne $PID -and "$($_.CommandLine)".Replace('/', '\') -like "*-File*$dst\run_enrich.ps1*" }
}
if (Get-EnrichWrapper) {
    New-Item -ItemType File -Force $stop | Out-Null
    Start-Sleep 8
    Get-EnrichWrapper | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}
Copy-Item "$src\run_enrich.ps1" $dst -Force

if (-not (Test-Path -LiteralPath $cfg)) {
    $json = '{' + "`r`n" + '  "window_start": "01:00",' + "`r`n" + '  "window_end": "07:00",' + "`r`n" + '  "batch": 20,' + "`r`n" + '  "pause_s": 60,' + "`r`n" + '  "pack": ""' + "`r`n" + '}'
    [System.IO.File]::WriteAllText($cfg, $json, (New-Object System.Text.ASCIIEncoding))
    Write-Output 'enrich.json created (window 01:00-07:00, batch 20, pause 60 s)'
} else {
    Write-Output 'enrich.json kept'
}
if (Test-Path -LiteralPath $stop) { Remove-Item -LiteralPath $stop -Force }

if ($hosted) {
    $conf = @{ kind = 'daemon'; description = 'throttled vision-tag enrichment wrapper (run_enrich.ps1). Managed by Ue-Asset-Manager windows/hf_ue_asset_mcp/install_enrich.ps1.'
        argv = @("$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe", '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "$dst\run_enrich.ps1")
        cwd = $dst; restart = 'on-failure'; backoff_s = 5; backoff_max_s = 300; stop_timeout_s = 20 }
    Register-HfService -Name 'ue-asset-enrich' -Conf $conf -RetireTask 'HFUeAssetEnrich'
    if ($wasHosted) { Restart-HfService 'ue-asset-enrich' }   # the stop file above ended the hosted wrapper
    return
}

$args2 = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$dst\run_enrich.ps1`""
$a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $args2 -WorkingDirectory $dst
$t = New-ScheduledTaskTrigger -AtLogOn -User "$env:COMPUTERNAME\$env:USERNAME"
$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -RestartCount 5 -RestartInterval (New-TimeSpan -Minutes 5) -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -Priority 7
Register-ScheduledTask -TaskName 'HFUeAssetEnrich' -Action $a -Trigger $t -Settings $s -Force | Out-Null
if (-not $NoStart) { Start-ScheduledTask -TaskName 'HFUeAssetEnrich'; Start-Sleep 3 }
Get-ScheduledTask -TaskName 'HFUeAssetEnrich' | Get-ScheduledTaskInfo | Select LastRunTime,LastTaskResult | Format-List
