#requires -Version 5.1
# Run with powershell.exe -NoProfile -File desktop/tests/installWindows.ps1
param([switch]$VerifyToml)
$ErrorActionPreference = 'Stop'
$installer = (Resolve-Path "$PSScriptRoot\..\..\scripts\install-windows.ps1").Path
$errors = $null
$null = [Management.Automation.Language.Parser]::ParseFile($installer, [ref]$null, [ref]$errors)
if ($errors.Count) { throw $errors[0] }

$root = Join-Path $PSScriptRoot ([IO.Path]::GetRandomFileName())
$originalPath = $env:Path
$local = 'C:\QuotaNode\foo\state.json'
$options = @{
    NonInteractive = $true
    SourceDir = $root
    DataDir = Join-Path $root 'data'
    InstallDir = Join-Path $root 'bin'
}
$path = Join-Path $options.DataDir 'node.toml'
# Keep fixture installs isolated from the developer's real taskbar and scheduler.
$legacyTask = @{
    TaskName = 'LOS-QuotaBar'
    Principal = @{ UserId = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value }
    Settings = @{ Enabled = $true }
    Actions = @(@{ Execute = Join-Path $root 'quota-bar.exe' })
}
$sessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
$changes = [Collections.Generic.List[string]]::new()
function Get-ScheduledTask($TaskPath) {
    Assert-Equal $TaskPath '\' taskRoot
    @{ TaskName = 'LOS-QuotaNode' }
    if ($legacyTask) { $legacyTask }
}
function Disable-ScheduledTask($TaskPath, $TaskName) {
    Assert-Equal $TaskPath '\' disableRoot
    $changes.Add("disable $TaskName")
    $legacyTask.Settings.Enabled = $false
}
function Get-Process($Name) {
    Assert-Equal $Name 'quota-bar' processFilter
    foreach ($session in $sessionId, ($sessionId + 1)) {
        @{ SessionId = $session; Path = Join-Path $root 'quota-bar.exe'; HasExited = $false
           FileVersionInfo = @{ ProductName = 'Quota Bar' } }
    }
    @{ SessionId = $sessionId; Path = Join-Path $root 'other\quota-bar.exe'
       FileVersionInfo = @{ ProductName = 'Other' } }
}
function Stop-Process($InputObject) {
    Assert-Equal $InputObject.SessionId $sessionId currentSession
    $changes.Add('stop bar')
}
$expected = 'local_state_path = "C:\\QuotaNode\\foo\\state.json"'
function Assert-Equal($actual, $expectedValue, $case) {
    if ($actual -cne $expectedValue) { throw "Failed: $case" }
}
function Assert-Rejected($inputText) {
    [IO.File]::WriteAllText($path, $inputText)
    $inputBytes = [IO.File]::ReadAllBytes($path)
    $rejected = $false
    try { & $installer @options -EnableResetRadar }
    catch { if ($_.Exception.Message -notmatch 'node.toml') { throw }; $rejected = $true }
    Assert-Equal $rejected $true "reject $inputText"
    Assert-Equal ([Linq.Enumerable]::SequenceEqual($inputBytes, [IO.File]::ReadAllBytes($path))) $true "original $inputText"
}
[void][IO.Directory]::CreateDirectory($root)
try {
    $env:Path = "$env:SystemRoot\System32;$PSHOME"
    if (Get-Command python.exe -ErrorAction SilentlyContinue) { throw 'Python still on PATH' }
    foreach ($file in 'quota-node.exe', 'quota-gpui.exe', 'quota-bar.exe', 'deskband11lib.dll') {
        [IO.File]::WriteAllText((Join-Path $root $file), 'fixture')
    }
    Assert-Equal ((& $installer @options -DryRun | ConvertFrom-Json).reset_radar_mode) off default
    Assert-Equal ((& $installer @options -DryRun -EnableResetRadar | ConvertFrom-Json).reset_radar_mode) builtin builtin
    Assert-Equal ((& $installer @options -DryRun -ResetRadarLocalFile $local | ConvertFrom-Json).reset_radar_mode) local_file local
    Assert-Equal (Test-Path $path) $false dryRun
    $plan = & $installer @options -Client gpui -DryRun | ConvertFrom-Json
    Assert-Equal ($plan.actions -contains 'disable LOS-QuotaBar if enabled (found: True)') $true taskPlan
    Assert-Equal ($plan.actions -contains 'stop quota-bar.exe in this session if running (found: 1)') $true processPlan
    foreach ($client in 'legacy', 'both') {
        $plan = & $installer @options -Client $client -DryRun | ConvertFrom-Json
        Assert-Equal @($plan.actions -match '^(disable|stop) ').Count 0 keepLegacy
    }
    Assert-Equal $changes.Count 0 dryRunSideEffects
    $owner = $legacyTask.Principal.UserId
    $legacyTask.Principal.UserId = 'S-1-5-18'
    $rejected = $false
    try { & $installer @options }
    catch { if ($_.Exception.Message -notmatch 'Unexpected owner') { throw }; $rejected = $true }
    Assert-Equal $rejected $true foreignTaskRejected
    Assert-Equal (Test-Path $path) $false foreignTaskNoWrite
    Assert-Equal $changes.Count 0 foreignTaskUntouched
    $legacyTask.Principal.UserId = $owner

    [void][IO.Directory]::CreateDirectory($options.DataDir)
    Assert-Rejected 'roles = ["probe" "ui"]'
    Assert-Equal (Test-Path -LiteralPath "$path.bak") $false noBackupCreated
    [IO.File]::Delete($path)

    & $installer @options -ResetRadarLocalFile $local
    Assert-Equal ($changes -join ',') 'disable LOS-QuotaBar,stop bar' migrate
    $changes.Clear()
    foreach ($client in 'legacy', 'both') { & $installer @options -Client $client }
    Assert-Equal $changes.Count 0 keepLegacyRunning
    & $installer @options
    Assert-Equal ($changes -join ',') 'stop bar' alreadyDisabled
    $changes.Clear()
    $legacyTask = $null
    & $installer @options
    Assert-Equal ($changes -join ',') 'stop bar' standaloneBar
    $fresh = [IO.File]::ReadAllText($path)
    Assert-Equal ($fresh.Replace("`r`n", "`n").Contains("[reset_radar]`nmode = `"local_file`"`n$expected`n")) $true fresh
    Assert-Equal ($fresh -match '(?m)^\s*local_file\s*=') $false wrongKey
    & $installer @options -EnableResetRadar
    Assert-Equal ([IO.File]::ReadAllText("$path.bak")) $fresh backup
    Assert-Equal ([IO.File]::ReadAllText($path)) ($fresh.Replace('"local_file"', '"builtin"')) builtinUpgrade

    $noTable = "name = 'test' # [reset_radar]`n[other]`nmode = 'keep'"
    [IO.File]::WriteAllText($path, $noTable)
    & $installer @options -EnableResetRadar
    Assert-Equal ([IO.File]::ReadAllText($path)) "$noTable`n`n[reset_radar]`nmode = `"builtin`"`n" append
    $before = @'
# [reset_radar]
roles = [
  "ui", # ]
  "probe"
]
[ reset_radar ] # preserve
  mode = "builtin" # keep
other = 'a#b[foo]'
[[links]]
mode = "unrelated"
'@ -replace "\r\n", "`n"
    [IO.File]::WriteAllText($path, $before)
    & $installer @options -ResetRadarLocalFile $local
    $merged = [IO.File]::ReadAllText($path)
    Assert-Equal $merged ($before.Replace('# preserve', "# preserve`n$expected").Replace('"builtin"', '"local_file"')) merge
    & $installer @options -ResetRadarLocalFile $local
    & $installer @options
    Assert-Equal ([IO.File]::ReadAllText($path)) $merged idempotent
    Assert-Equal ([IO.File]::ReadAllText("$path.bak")) $before unchangedBackup
    & $installer @options -ResetRadarLocalFile 'D:\new#dir\state.json'
    Assert-Equal ([IO.File]::ReadAllText($path)) ($merged.Replace('C:\\QuotaNode\\foo', 'D:\\new#dir')) updatePath

    $eof = "[other]`r`nmode = 'keep'`r`n[`"reset_radar`"] # eof"
    [IO.File]::WriteAllText($path, $eof, [Text.UTF8Encoding]::new($true))
    & $installer @options -EnableResetRadar
    Assert-Equal ([IO.File]::ReadAllText($path)) "$eof`r`nmode = `"builtin`"`r`n" eof
    Assert-Equal ([IO.File]::ReadAllBytes($path)[0..2] -join ',') '239,187,191' bom
    $valid = @'
numbers = [0, -12, +1_000, 0xCA_FE, 0o7_1, 0b10_01, -1.2e+3, 1E-2, +inf, nan]
nested = [[], [true, false,], { x = ["a,#]", 'b#c'], y = { z = 1 } },] # ]
escaped = "\"\\\b\t\n\f\r\u0041\U0001F600#"
[[links]]
name = "first"
[[links]]
name = "second"
'@
    [IO.File]::WriteAllText($path, $valid)
    & $installer @options -EnableResetRadar
    Assert-Equal ([IO.File]::ReadAllText($path).StartsWith($valid)) $true validValues

    # Include a BOM and CRLF so text decoding cannot mask backup changes.
    [IO.File]::WriteAllText("$path.bak", $eof, [Text.UTF8Encoding]::new($true))
    $backupBytes = [IO.File]::ReadAllBytes("$path.bak")
    $bad = @('[broken', '[bad header]', '[bad] trailing', '[[links]', 'roles = ["probe"', 'x = "broken',
        'roles = ["probe" "ui"]', 'anchor_lease_sec = 10.0.0',
        'pace_window_sec = +0x3C', 'pace_window_sec = -0x1', 'pace_window_sec = +0o7', 'pace_window_sec = -0b10',
        'x = 1..2', 'x = 1.2.3', 'x = .5', 'x = 5.', 'x = 1e+', 'x = 1__2', 'x = 0b2', 'x = 01',
        'x = [1,,2]', 'x = [[1 2]]', "x = [1 # comment`n2]", 'x = [1] extra', 'x = TRUE',
        'x = "\q"', 'x = "\uD800"', 'x = "\U00110000"', "x = 'a`0b'", 'x = """abc"""', "x = '''abc'''",
        'x = {a = 1 b = 2}', 'x = {a = 1,}', 'x = {a = 1, "a" = 2}', 'x = {a = [1.2.3]}',
        "[other]`nx = 1`n'x' = 2", "a.b = 1`na . 'b' = 2", "[a.b]`n[a . 'b']", "a = 1`n[a]",
        "[reset_radar]`nmode = 'off'`nbad = [1,,2]",
        '[reset_radar.mode]', "[reset_radar]`nmode.key = 'broken'",
        "[reset_radar]`n[reset_radar]", 'reset_radar.mode = "off"', '[[]]', 'x = ]', 'garbage')
    foreach ($inputText in $bad) {
        Assert-Rejected $inputText
        Assert-Equal ([Linq.Enumerable]::SequenceEqual($backupBytes, [IO.File]::ReadAllBytes("$path.bak"))) $true "backup $inputText"
        & $installer @options
        Assert-Equal ([IO.File]::ReadAllText($path)) $inputText corruption
        Assert-Equal ([IO.File]::ReadAllText("$path.bak")) $eof protectedBackup
    }
    Assert-Equal @(Get-ChildItem $options.DataDir -Filter '*.tmp').Count 0 cleanup
    Write-Output "PowerShell $($PSVersionTable.PSVersion): 6 dry runs, GPUI migration, legacy, both, fresh, upgrade, merge, idempotence, off, $($bad.Count) corruption cases passed without Python"
    if ($VerifyToml) {
        $env:Path = $originalPath
        foreach ($config in $fresh, $merged) {
            [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($config)) |
                python.exe -I -B -c 'import base64,tomllib; r=tomllib.loads(base64.b64decode(input()).decode())[''reset_radar'']; assert r[''mode'']==''local_file'' and r[''local_state_path'']==r''C:\QuotaNode\foo\state.json'' and ''local_file'' not in r'
            if ($LASTEXITCODE) { throw 'tomllib contract failed' }
        }
        Write-Output '2 tomllib contract checks passed'
    }
} finally {
    $env:Path = $originalPath
    if ((Split-Path $root -Parent) -eq $PSScriptRoot) { Remove-Item -LiteralPath $root -Recurse -Force }
}
