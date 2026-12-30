# hf-services host hand-off for the server-side installers (HF WI-1947 t400). ASCII only (PowerShell 5.1).
# Deploy: copy this file next to each installer that dot-sources it (U:\ue_assets_library\_deploy\ and
# U:\ue_assets_library\_deploy\mcp\); the installers look in their own folder, then in parent folders
# and their windows\ subfolders (repo checkout).
#
# A machine that runs the hf-services host (scheduled task HF-Services, hf-automation plugin) gets a
# manifest in ~/.hf-services/services.d instead of a scheduled task: the host restarts the service with
# backoff (5 s doubling to 5 min) where the old tasks relaunched every minute, and logs to the manifest's
# `log` path. The hand-off is `python -m hf_services.register adopt`: disable + stop the old task, run
# -StopPs1 (ends an instance the task stop does not reach), write the manifest, wait until running and,
# with -ReadyHttp, until that URL answers 200; then delete the old task. On failure the manifest is removed,
# the old task is re-enabled and started, and Register-HfService throws.
# Machines without the host keep the scheduled task (the caller's legacy path).

function Get-HfServicesTool {
    $task = Get-ScheduledTask -TaskName 'HF-Services' -ErrorAction SilentlyContinue
    if (-not $task) { return $null }
    $act = $task.Actions[0]
    $py = ($act.Execute.Trim('"')) -replace 'pythonw\.exe$', 'python.exe'
    $tools = $act.WorkingDirectory
    if ($tools) { $tools = $tools.Trim('"') }
    if (-not $tools -and $env:HF_AUTOMATION_ROOT) { $tools = Join-Path $env:HF_AUTOMATION_ROOT 'tools' }
    if (-not $tools -or -not (Test-Path -LiteralPath (Join-Path $tools 'hf_services'))) { return $null }
    return @{ Python = $py; Tools = $tools }
}

function Test-HfServicesHost { return [bool](Get-HfServicesTool) }

function Test-HfServiceHosted([string]$Name) {
    # register.is_hosted counts the shipped definitions too; the per-machine toml alone misses them (2026-12-30).
    $tool = Get-HfServicesTool
    if (-not $tool) { return $false }
    Push-Location $tool.Tools
    try { $out = & $tool.Python -c 'import sys; from hf_services.register import is_hosted; print(is_hosted(sys.argv[1]))' $Name; $rc = $LASTEXITCODE } finally { Pop-Location }
    if ($rc -ne 0) { throw "hf-services is_hosted $Name failed (exit $rc)" }
    return "$out".Trim() -eq 'True'
}

# A running exe cannot be overwritten but can be renamed: park it as <exe>.old so a new copy can land while
# the hosted instance keeps serving; Restart-HfService then swaps to the new file.
function Move-HfLockedFile([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    Remove-Item -LiteralPath "$Path.old" -Force -ErrorAction SilentlyContinue
    Move-Item -LiteralPath $Path -Destination "$Path.old" -Force
}

function Restart-HfService([string]$Name) {
    $tool = Get-HfServicesTool
    Push-Location $tool.Tools
    try { & $tool.Python -m hf_services restart $Name; $rc = $LASTEXITCODE } finally { Pop-Location }
    if ($rc -ne 0) { throw "hf-services restart $Name failed (exit $rc)" }
}

function Register-HfService {
    param([string]$Name, [hashtable]$Conf, [string[]]$RetireTask, [string]$ReadyHttp, [string]$StopPs1,
          [int]$ReadyTimeoutS = 120)
    $tool = Get-HfServicesTool
    if (-not $tool) { throw 'hf-services host not installed on this machine' }
    $file = Join-Path $env:TEMP "hf-service-$Name.json"
    [System.IO.File]::WriteAllText($file, ($Conf | ConvertTo-Json -Depth 6), (New-Object System.Text.UTF8Encoding $false))
    $argList = @('-m', 'hf_services.register', 'adopt', $Name, '--conf-json', $file)
    foreach ($t in $RetireTask) { $argList += @('--retire-task', $t) }
    if ($ReadyHttp) { $argList += @('--ready-http', $ReadyHttp, '--ready-timeout-s', "$ReadyTimeoutS") }
    if ($StopPs1) { $argList += @('--stop-ps1', $StopPs1) }
    Push-Location $tool.Tools
    try { & $tool.Python @argList; $rc = $LASTEXITCODE } finally { Pop-Location; Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue }
    if ($rc -ne 0) { throw "hf-services adopt $Name failed (exit $rc); the old task was restored" }
    Write-Output "hf-services ${Name}: hosted (task $($RetireTask -join ', ') retired)"
}
