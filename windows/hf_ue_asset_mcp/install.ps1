# Server-side install of the hosted read-only asset-library MCP service (hf-services daemon ue-asset-mcp,
# or scheduled task HFUeAssetMcp on a machine without the hf-services host).
# Run on scott-server (through the WSL ssh route or locally); idempotent, safe to re-run.
# Cloned from the sanitizer install.ps1 template (U:\ue_assets_library\_deploy\install.ps1).
# Source files live in U:\ue_assets_library\_deploy\mcp\ (a SUBDIRECTORY: the sanitizer script
# copies every exe/dll of _deploy itself, so this service must not sit next to it), together with
# hf_services.ps1 (repo windows\hf_services.ps1).
# The service is read-only: it never gets --write-overlays and never writes into the library share.
# No bearer token (Scott 2026-11-26): the service runs with --no-auth, LAN-only and read-only. An old
# token.txt left on disk is ignored and never deleted by this script.
# hf-services host present (WI-1947): the service is a daemon manifest (restart with 5 s..5 min backoff,
# /health readiness probe) and the old HFUeAssetMcp task is retired; the log stays logs\service.log.
param([switch]$NoTask, [switch]$NoCopy)   # -NoTask: copy files only, do not register or start the service
# -NoCopy: re-register the service only (leave the installed exes alone, e.g. while the enrich task runs)
$ErrorActionPreference = 'Stop'
$src = 'U:\ue_assets_library\_deploy\mcp'
$dst = 'C:\HF\ue_asset_mcp'
$bundles = Join-Path $dst 'bundles'
$bind = '192.168.12.201:8433'
New-Item -ItemType Directory -Force $dst | Out-Null
New-Item -ItemType Directory -Force $bundles | Out-Null

$hfs = @($PSScriptRoot, (Split-Path $PSScriptRoot)) | ForEach-Object { Join-Path $_ 'hf_services.ps1' } |
    Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if ($hfs) { . $hfs } elseif (Get-ScheduledTask -TaskName 'HF-Services' -ErrorAction SilentlyContinue) {
    throw "hf-services host present but hf_services.ps1 is missing next to $PSCommandPath (copy windows\hf_services.ps1 there)"
}
$hosted = [bool]$hfs -and (Test-HfServicesHost)
$wasHosted = $hosted -and (Test-HfServiceHosted 'ue-asset-mcp')

if (-not $NoCopy) {
    if ($wasHosted) {
        # the host would restart a killed exe within seconds: park the running files, copy, then restart below
        foreach ($f in 'ue_asset_mcp.exe', 'ue_asset_enrich.exe', 'libwinpthread-1.dll') { Move-HfLockedFile (Join-Path $dst $f) }
    } else {
        Get-Process ue_asset_mcp -ErrorAction SilentlyContinue | Stop-Process -Force
        Start-Sleep 1
    }
    Copy-Item "$src\ue_asset_mcp.exe", "$src\ue_asset_enrich.exe", "$src\libwinpthread-1.dll" $dst -Force
}

if ($NoTask) { Write-Output 'service registration skipped'; return }

$svcArgs = @('--http', $bind, '--no-auth', '--read-only', '--library', 'U:/ue_assets_library/library', '--cache',
    "$dst\catalog.json", '--bundle-dir', $bundles, '--no-generated', '--no-install-log')
# The service logs to stderr only; it is appended to logs\service.log (rotated over 5 MB: by the host at each
# start, by this script on the task path). One line per reload at most every 5 minutes, so the file grows slowly.
$logDir = Join-Path $dst 'logs'
$logFile = Join-Path $logDir 'service.log'
New-Item -ItemType Directory -Force $logDir | Out-Null

if ($hosted) {
    $conf = @{ kind = 'daemon'; description = 'read-only asset-library MCP (:8433). Managed by Ue-Asset-Manager windows/hf_ue_asset_mcp/install.ps1.'
        argv = @("$dst\ue_asset_mcp.exe") + $svcArgs; cwd = $dst; log = $logFile
        restart = 'always'; backoff_s = 5; backoff_max_s = 300; stop_timeout_s = 20
        ready_http = "http://$bind/health"; ready_grace_s = 120 }
    $stop = if ($wasHosted) { '' } else { 'Get-Process ue_asset_mcp -ErrorAction SilentlyContinue | Stop-Process -Force' }
    Register-HfService -Name 'ue-asset-mcp' -Conf $conf -RetireTask 'HFUeAssetMcp' -ReadyHttp "http://$bind/health" -ReadyTimeoutS 180 -StopPs1 $stop
    if ($wasHosted -and -not $NoCopy) { Restart-HfService 'ue-asset-mcp' }
    Get-Process ue_asset_mcp -ErrorAction SilentlyContinue | Select Id,Path | Format-List
    return
}

if ((Test-Path -LiteralPath $logFile) -and ((Get-Item -LiteralPath $logFile).Length -ge 5MB)) {
    Move-Item -LiteralPath $logFile -Destination "$logFile.1" -Force
}
$args2 = ($svcArgs | ForEach-Object { if ($_ -match ' ') { "`"$_`"" } else { $_ } }) -join ' '
$cmdLine = "/c `"`"$dst\ue_asset_mcp.exe`" $args2 >> `"$logFile`" 2>&1`""
$a = New-ScheduledTaskAction -Execute "$env:SystemRoot\System32\cmd.exe" -Argument $cmdLine -WorkingDirectory $dst
$t = New-ScheduledTaskTrigger -AtLogOn -User "$env:COMPUTERNAME\$env:USERNAME"
$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -RestartCount 5 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit ([TimeSpan]::Zero)
Register-ScheduledTask -TaskName 'HFUeAssetMcp' -Action $a -Trigger $t -Settings $s -Force | Out-Null
Start-ScheduledTask -TaskName 'HFUeAssetMcp'
Start-Sleep 3
Get-ScheduledTask -TaskName 'HFUeAssetMcp' | Get-ScheduledTaskInfo | Select LastRunTime,LastTaskResult | Format-List
Get-Process ue_asset_mcp -ErrorAction SilentlyContinue | Select Id,Path | Format-List
