# Offline test of run_enrich.ps1's no-progress alert: loads its functions only (no loop, no describer),
# feeds sample "done:" lines and reads what the real notify_post client would send from its spool file.
# Run: powershell -NoProfile -ExecutionPolicy Bypass -File test_run_enrich_health.ps1
# Needs python and the hf-automation checkout under HF_GIT_ROOT (default E:\git). ASCII only.
$ErrorActionPreference = 'Stop'
if (-not $env:HF_GIT_ROOT) { $env:HF_GIT_ROOT = 'E:\git' }
$tmp = Join-Path $env:TEMP ("enrich-health-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $tmp | Out-Null
$env:HF_NOTIFY_SPOOL = Join-Path $tmp 'spool.jsonl'

$ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'run_enrich.ps1'), [ref]$null, [ref]$null)
$ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $false) |
    ForEach-Object { . ([scriptblock]::Create($_.Extent.Text)) }
$alertKey = 'ue_asset_enrich_no_progress'
$alertFile = Join-Path $tmp 'enrich.alert'
$logFile = Join-Path $tmp 'enrich.log'
$maxLogBytes = 5MB
$notifyPost = Join-Path $env:HF_GIT_ROOT 'claude-plugin-hf-automation\tools\wi-helpers\notify_post.py'

function Step([string]$line) {
    Remove-Item -LiteralPath $env:HF_NOTIFY_SPOOL -ErrorAction SilentlyContinue
    Update-Health (Parse-Done @($line))
    if (Test-Path -LiteralPath $env:HF_NOTIFY_SPOOL) {
        return (@(Get-Content -LiteralPath $env:HF_NOTIFY_SPOOL) | ForEach-Object { ($_ | ConvertFrom-Json).state }) -join ','
    }
    return ''
}
function Done([int]$d, [int]$f) { "done: 3 pack(s), $d described, $f failed, 0 without thumbnail, 1487 already done" }
function Check([string]$name, [string]$got, [string]$want) {
    if ($got -ne $want) { throw "FAIL ${name}: got '$got', want '$want'" }
    Write-Output "PASS ${name}: '$got'"
}
try {
    Check 'healthy batch, no alert up' (Step (Done 20 0)) ''
    Check 'empty queue, no alert up' (Step (Done 0 0)) ''
    Check 'failing batch' (Step (Done 0 80)) 'raise'
    Check 'still failing' (Step (Done 0 80)) 'raise'
    Check 'recovered' (Step (Done 18 2)) 'clear'
    Check 'stays healthy' (Step (Done 20 0)) ''
    Check 'no result line' (Step 'ue_asset_enrich: boom') 'raise'
    Check 'queue empty after failure' (Step (Done 0 0)) 'clear'
} finally {
    Remove-Item Env:HF_NOTIFY_SPOOL
    foreach ($f in @(Get-ChildItem -LiteralPath $tmp)) { Remove-Item -LiteralPath $f.FullName -Force }
    Remove-Item -LiteralPath $tmp -Force
}
