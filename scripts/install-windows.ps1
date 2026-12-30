#requires -Version 5.1
<#
.SYNOPSIS
Install Quota Node from a local Windows release bundle. Nothing is downloaded or started.
.DESCRIPTION
Radar and logon startup are opt-in. Off preserves an existing configuration verbatim.
Existing TOML is updated locally using PowerShell, with a backup before replacement.
Unsupported TOML layouts fail closed. Stop running clients before upgrading or removing.
GPUI-only installs disable the user's legacy task and stop Quota Bar in this session.
Uninstall keeps configuration, history and backups. DryRun only prints the plan.
.EXAMPLE
.\install-windows.ps1 -NonInteractive -DryRun
.EXAMPLE
.\install-windows.ps1 -Client both -ResetRadarLocalFile C:\temp\state.json -AutoStart
#>
[CmdletBinding()]
param(
    [ValidateSet('gpui', 'legacy', 'both')] [string]$Client = 'gpui',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'QuotaNode\bin'),
    [string]$DataDir = (Join-Path $env:LOCALAPPDATA 'QuotaNode'),
    [string]$SourceDir = '',
    [switch]$AutoStart,
    [switch]$EnableResetRadar,
    [string]$ResetRadarLocalFile = '',
    [switch]$NonInteractive,
    [switch]$Uninstall,
    [switch]$DryRun
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$utf8 = [Text.UTF8Encoding]::new($false, $true)
if (!$SourceDir) { $SourceDir = $PSScriptRoot }
if (!$Uninstall -and !$NonInteractive -and !$PSBoundParameters.ContainsKey('EnableResetRadar') -and
    !$PSBoundParameters.ContainsKey('ResetRadarLocalFile')) {
    Write-Host "1. GPUI 原生客户端 (推荐)"
    Write-Host "2. 兼容模式 (Tauri + DeskBand)"
    Write-Host "3. 两者都安装"
    switch ((Read-Host "选择客户端 [Enter = $Client]").Trim()) {
        '1' { $Client = 'gpui' }
        '2' { $Client = 'legacy' }
        '3' { $Client = 'both' }
        ''  { }
        default { throw 'Invalid client choice.' }
    }
    switch ((Read-Host '[可选] 是否启用外部公开重置预告源（nextreset / codexradar / geminiradar）？默认关闭，零外联 [y=内置公开源 / l=本地 state.json / N=关闭]').Trim()) {
        'y' { $EnableResetRadar = $true }
        'l' {
            $ResetRadarLocalFile = (Read-Host '本地 state.json 路径').Trim()
            if (!$ResetRadarLocalFile) { throw 'A local file path is required.' }
        }
        'n' { }
        ''  { }
        default { throw 'Invalid radar choice.' }
    }
}

$Client = $Client.ToLowerInvariant()
$mode = 'off'
if ($Uninstall) {
    $AutoStart = $false
    $ResetRadarLocalFile = ''
} elseif ($ResetRadarLocalFile) {
    if ($EnableResetRadar) { throw 'Choose either built-in sources or a local file.' }
    if ($ResetRadarLocalFile -notmatch '^[A-Za-z]:[\\/]' -or $ResetRadarLocalFile -match '[\x00-\x1f\x7f"]') {
        throw 'Use an absolute local drive path for state.json.'
    }
    $mode = 'local_file'
} elseif ($EnableResetRadar) {
    $mode = 'builtin'
}

$files = @('quota-node.exe')
if ($Uninstall -or $Client -ne 'legacy') { $files += 'quota-gpui.exe' }
if ($Uninstall -or $Client -ne 'gpui') { $files += @('quota-bar.exe', 'deskband11lib.dll') }
$tasks = @('LOS-QuotaNode', 'LOS-QuotaBar')
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$actions = @()
$gpuiOnly = !$Uninstall -and $Client -eq 'gpui'
function Get-LegacyTask {
    $task = Get-ScheduledTask -TaskPath '\' | Where-Object { $_.TaskName -eq 'LOS-QuotaBar' }
    if (!$task) { return }
    $user = [Security.Principal.WindowsIdentity]::GetCurrent()
    $owner = $task.Principal.UserId
    if (!$owner -or $owner -notin @($user.Name, $user.User.Value, $env:USERNAME) -or
        @($task.Actions).Count -ne 1 -or
        [IO.Path]::GetFileName($task.Actions[0].Execute.Trim('"')) -ne 'quota-bar.exe') {
        throw 'Unexpected owner or action for LOS-QuotaBar. Check the task before migrating.'
    }
    return $task
}
function Get-LegacyBar($task) {
    $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
    Get-Process -Name quota-bar -ErrorAction SilentlyContinue | Where-Object {
        $_.SessionId -eq $session -and $_.Path -and
        [IO.Path]::GetFileName($_.Path) -eq 'quota-bar.exe' -and
        ( ($task -and $_.Path -eq $task.Actions[0].Execute.Trim('"')) -or
          $_.FileVersionInfo.ProductName -eq 'Quota Bar' )
    }
}
if ($Uninstall) {
    $actions += 'remove tasks LOS-QuotaNode, LOS-QuotaBar and Run value QuotaNodeGPUI'
    foreach ($name in $files) { $actions += "remove $name" }
    $actions += 'preserve user data'
} else {
    foreach ($name in $files) { $actions += "copy $name" }
    if ($gpuiOnly -and $DryRun) {
        $task = Get-LegacyTask
        $actions += "disable LOS-QuotaBar if enabled (found: $([bool]$task))"
        $actions += "stop quota-bar.exe in this session if running (found: $(@(Get-LegacyBar $task).Count))"
    }
    if ($mode -eq 'off') { $actions += 'preserve node.toml or create with radar off' }
    else { $actions += "configure reset_radar $mode" }
    if ($AutoStart) {
        $actions += 'register LOS-QuotaNode'
        if ($Client -ne 'gpui') { $actions += 'register LOS-QuotaBar' }
        if ($Client -ne 'legacy') { $actions += 'set Run QuotaNodeGPUI' }
    }
}
if ($DryRun) {
    [ordered]@{
        client = $Client
        install_dir = $InstallDir
        data_dir = $DataDir
        reset_radar_mode = $mode
        reset_radar_local_file = $ResetRadarLocalFile
        autostart = [bool]$AutoStart
        actions = $actions
    } | ConvertTo-Json -Depth 4
    return
}

# Use the caller's PowerShell working directory even when .NET's current directory differs.
$InstallDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)
$DataDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($DataDir)
if ($Uninstall) {
    Get-ScheduledTask -TaskPath '\' | Where-Object { $tasks -contains $_.TaskName } |
        Unregister-ScheduledTask -Confirm:$false
    if ((Test-Path -LiteralPath $runKey) -and ((Get-Item -LiteralPath $runKey).Property -contains 'QuotaNodeGPUI')) {
        Remove-ItemProperty -LiteralPath $runKey -Name QuotaNodeGPUI
    }
    foreach ($name in $files) {
        $path = Join-Path $InstallDir $name
        if (Test-Path -LiteralPath $path -PathType Leaf) { Remove-Item -LiteralPath $path }
    }
    return
}

function New-NodeDefaults {
    $bytes = New-Object byte[] 32
    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    $psk = [BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant()
    $id = [Environment]::MachineName -replace '[^a-zA-Z0-9_-]', '_'
    return @"
node_id = "$id"
display_name = "$id"
roles = ["probe", "ui", "backup", "relay"]
ipc_endpoint = '\\.\pipe\quota-node-v1'
api_bind = ""
udp_bind = ""
cluster_psk = "$psk"
anchor_lease_sec = 120.0
default_proxy = "system"
peer_sync_mode = "low_bw"
links = []
"@
}

function ConvertTo-TomlString([string]$Value) {
    $escaped = $Value.Replace('\', '\\').Replace('"', '\"')
    return '"' + [regex]::Replace($escaped, '[\x00-\x1f\x7f]', {
        param($m)
        '\u{0:X4}' -f [int][char]$m.Value
    }) + '"'
}

# Quoted and bare spellings of the same key share a path. Control characters
# cannot occur in supported keys, so they also separate literal dots from paths.
function Get-TomlKeyParts([string]$KeyText) {
    foreach ($part in [regex]::Matches($KeyText, $name)) {
        $word = $part.Value
        if ($word[0] -in '"', "'") { $word = $word.Substring(1, $word.Length - 2) }
        $word
    }
}

function Register-TomlPath($scope, $parts, $kind) {
    for ($n = 0; $n -lt $parts.Count; $n++) {
        $scope += [char]1 + $parts[$n]
        $previous = $null
        $known = $definitions.TryGetValue($scope, [ref]$previous)
        if ($n -lt $parts.Count - 1) {
            if ($previous -eq 'value') { throw $invalid }
            if ($kind -eq 'value') {
                if ($known -and $previous -notin 'implicit', 'dotted') { throw $invalid }
                $definitions[$scope] = 'dotted'
            } elseif (!$known) {
                $definitions[$scope] = 'implicit'
            } elseif ($previous -like 'array*') {
                $scope += [char]2 + $previous
            }
        } elseif ($kind -eq 'array') {
            if ($known -and $previous -notlike 'array*') { throw $invalid }
            # Each array-of-tables element starts a new namespace.
            $definitions[$scope] = "array$i"
            $scope += [char]2 + $definitions[$scope]
        } else {
            if ($known -and !($kind -eq 'table' -and $previous -eq 'implicit')) { throw $invalid }
            $definitions[$scope] = $kind
        }
    }
    return $scope
}

function Skip-TomlArrayWhitespace {
    while ($cursor.rest -match '^(?:#.*)?$') {
        $cursor.line++
        if ($cursor.line -ge $lines.Length) { throw $invalid }
        $cursor.rest = $lines[$cursor.line].TrimStart(' ', [char]9)
    }
}

# Consume exactly one value. Its caller checks the following comma, closing
# delimiter or end of line. Only arrays may continue past a comment or newline.
function Read-TomlValue([int]$Depth) {
    if ($Depth -gt 64) { throw $invalid }
    if ($cursor.rest.StartsWith('[')) {
        $cursor.rest = $cursor.rest.Substring(1).TrimStart(' ', [char]9)
        Skip-TomlArrayWhitespace
        while (!$cursor.rest.StartsWith(']')) {
            Read-TomlValue ($Depth + 1)
            Skip-TomlArrayWhitespace
            if ($cursor.rest.StartsWith(']')) { break }
            if (!$cursor.rest.StartsWith(',')) { throw $invalid }
            $cursor.rest = $cursor.rest.Substring(1).TrimStart(' ', [char]9)
            Skip-TomlArrayWhitespace
        }
        $cursor.rest = $cursor.rest.Substring(1)
    } elseif ($cursor.rest.StartsWith('{')) {
        $startLine = $cursor.line
        $fields = [Collections.Generic.HashSet[string]]::new()
        $cursor.rest = $cursor.rest.Substring(1).TrimStart(' ', [char]9)
        if (!$cursor.rest.StartsWith('}')) {
            while ($true) {
                # Support simple keys only inside inline tables.
                if ($cursor.rest -cnotmatch "^($name)[ \t]*=[ \t]*") { throw $invalid }
                $cursor.rest = $cursor.rest.Substring($Matches[0].Length)
                if (!$fields.Add((Get-TomlKeyParts $Matches[1]))) { throw $invalid }
                Read-TomlValue ($Depth + 1)
                if ($cursor.line -ne $startLine) { throw $invalid }
                if ($cursor.rest.StartsWith('}')) { break }
                if (!$cursor.rest.StartsWith(',')) { throw $invalid }
                $cursor.rest = $cursor.rest.Substring(1).TrimStart(' ', [char]9)
            }
        }
        $cursor.rest = $cursor.rest.Substring(1)
    } else {
        $scalar = $scalarPattern.Match($cursor.rest)
        if (!$scalar.Success) { throw $invalid }
        foreach ($escape in $scalar.Groups['unicode'].Captures) {
            $point = [Convert]::ToUInt32($escape.Value, 16)
            if ($point -gt 0x10ffff -or ($point -ge 0xd800 -and $point -le 0xdfff)) { throw $invalid }
        }
        $cursor.rest = $cursor.rest.Substring($scalar.Length)
    }
    $cursor.rest = $cursor.rest.TrimStart(' ', [char]9)
}

function Update-RadarTable([string]$Text) {
    $newline = if ($Text.Contains("`r`n")) { "`r`n" } else { "`n" }
    $outputLines = [regex]::Split($Text, '(?<=\n)')
    $pending = [ordered]@{ mode = ConvertTo-TomlString $mode }
    if ($mode -eq 'local_file') {
        $pending.local_state_path = ConvertTo-TomlString $ResetRadarLocalFile
    }

    # Restrict keys to bare or simply quoted names. Reject ambiguous layouts
    # (including multiline strings) instead of treating their content as headers.
    $name = '(?:[A-Za-z0-9_-]+|"[^"\\]*"|''[^'']*'')'
    $key = "$name(?:[ \t]*\.[ \t]*$name)*"
    $header = "^\[(?<array>\[)?[ \t]*(?<key>$key)[ \t]*\](?(array)\])[ \t]*(?:#.*)?$"
    $assignment = "^(?<key>$key)[ \t]*=[ \t]*"
    $string = '"(?:[^"\\]|\\(?:["\\btnfr]|u(?<unicode>[0-9a-fA-F]{4})|U(?<unicode>[0-9a-fA-F]{8})))*"|''[^'']*'''
    $digits = '[0-9](?:_?[0-9])*'
    $integer = '(?:0|[1-9](?:_?[0-9])*)'
    $radix = '0x[0-9a-fA-F](?:_?[0-9a-fA-F])*|0o[0-7](?:_?[0-7])*|0b[01](?:_?[01])*'
    $number = "(?:$radix|[+-]?(?:inf|nan|$integer(?:\.$digits)?(?:[eE][+-]?$digits)?))"
    $scalarPattern = [regex]"^(?:$string|true|false|$number)"
    $headerIndex = -1
    $inRadar = $false
    $scope = ''
    $definitions = [Collections.Generic.Dictionary[string,string]]::new()
    $lines = [regex]::Split($Text, '\r?\n')
    if ($Text -match '[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]|\r(?!\n)') {
        throw 'Invalid control character in node.toml. Original unchanged.'
    }
    for ($i = 0; $i -lt $lines.Length; $i++) {
        $invalid = "Invalid or unsupported node.toml at line $($i + 1). Original unchanged."
        $code = $lines[$i].TrimStart(' ', [char]9)
        if (!$code -or $code.StartsWith('#')) { continue }
        if ($code.StartsWith('[')) {
            if ($code -cnotmatch $header) { throw $invalid }
            $array = $Matches.ContainsKey('array')
            $parts = @(Get-TomlKeyParts $Matches.key)
            $kind = if ($array) { 'array' } else { 'table' }
            $scope = Register-TomlPath '' $parts $kind
            $inRadar = $parts[0] -ceq 'reset_radar' -and $parts.Count -eq 1
            if ($parts[0] -ceq 'reset_radar' -and $parts.Count -gt 1 -and
                $parts[1] -cin 'mode', 'local_state_path') { throw $invalid }
            if ($inRadar) {
                if ($array) { throw $invalid }
                $headerIndex = $i
            }
            continue
        }
        if ($code -cnotmatch $assignment) { throw $invalid }
        $prefix = $Matches[0].Length
        $parts = @(Get-TomlKeyParts $Matches.key)
        $field = $parts[0]
        $null = Register-TomlPath $scope $parts 'value'
        if (!$scope -and $field -ceq 'reset_radar') { throw $invalid }
        $radarField = $inRadar -and $field -cin 'mode', 'local_state_path'
        if ($radarField -and $parts.Count -gt 1) { throw $invalid }

        $value = $code.Substring($prefix)
        $cursor = @{ line = $i; rest = $value }
        Read-TomlValue 0
        if ($cursor.rest -and !$cursor.rest.StartsWith('#')) { throw $invalid }
        if ($radarField -and $pending.Contains($field)) {
            if ($value[0] -notin '"', "'") { throw $invalid }
            $offset = $lines[$i].Length - $value.Length
            $length = $value.Substring(0, $value.Length - $cursor.rest.Length).TrimEnd(' ', [char]9).Length
            $outputLines[$i] = $outputLines[$i].Remove($offset, $length).Insert($offset, $pending[$field])
            $pending.Remove($field)
        }
        $i = $cursor.line
    }
    $insert = ''
    foreach ($field in $pending.Keys) { $insert += "$field = $($pending[$field])$newline" }
    if ($headerIndex -lt 0) {
        if ($Text -and !$Text.EndsWith("`n")) { $Text += $newline }
        if ($Text) { $Text += $newline }
        return $Text + '[reset_radar]' + $newline + $insert
    }
    if ($insert) {
        if (!$outputLines[$headerIndex].EndsWith("`n")) { $outputLines[$headerIndex] += $newline }
        $outputLines[$headerIndex] += $insert
    }
    return $outputLines -join ''
}

function Set-RadarConfig {
    $path = Join-Path $DataDir 'node.toml'
    $exists = [IO.File]::Exists($path)
    if ($exists -and $mode -eq 'off') { return }
    if ($exists) {
        $original = [IO.File]::ReadAllBytes($path)
        $before = $utf8.GetString($original).TrimStart([char]0xfeff)
    } else {
        $before = New-NodeDefaults
    }
    $after = Update-RadarTable $before
    if ($exists) {
        if ($before.Equals($after)) { return }
        if ($original.Length -ne $utf8.GetByteCount($before)) { $after = [char]0xfeff + $after }
    }
    $tmp = Join-Path $DataDir ([IO.Path]::GetRandomFileName() + '.tmp')
    try {
        [IO.File]::WriteAllText($tmp, $after, $utf8)
        if ($exists) {
            if (![Linq.Enumerable]::SequenceEqual($original, [IO.File]::ReadAllBytes($path))) {
                throw 'node.toml changed during setup. Retry after stopping the daemon.'
            }
            [IO.File]::Replace($tmp, $path, "$path.bak")
        } else {
            [IO.File]::Move($tmp, $path)
        }
    } finally {
        if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) }
    }
}

# Validate every selected bundle member before writing configuration or copying files.
$SourceDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SourceDir)
if ($SourceDir.StartsWith('\\')) { throw 'Use a local release bundle.' }
foreach ($name in $files) {
    $source = Join-Path $SourceDir $name
    if (!(Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing bundle file $source" }
}
if ($gpuiOnly) { $task = Get-LegacyTask }
[void][IO.Directory]::CreateDirectory($DataDir)
Set-RadarConfig
[void][IO.Directory]::CreateDirectory($InstallDir)
foreach ($name in $files) {
    $source = Join-Path $SourceDir $name
    $target = Join-Path $InstallDir $name
    if ($source -ne $target) { [IO.File]::Copy($source, $target, $true) }
}

if ($gpuiOnly) {
    # Disable first so a scheduled launch cannot race the process scan.
    if ($task -and $task.Settings.Enabled) {
        Disable-ScheduledTask -TaskPath '\' -TaskName 'LOS-QuotaBar' | Out-Null
    }
    foreach ($bar in Get-LegacyBar $task) {
        if (!$bar.HasExited) { Stop-Process -InputObject $bar -ErrorAction Stop }
    }
}

if ($AutoStart) {
    $user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
    $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
    $options = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    $nodeArgs = '--config "{0}" --data-dir "{1}"' -f (Join-Path $DataDir 'node.toml'), $DataDir
    $action = New-ScheduledTaskAction -Execute (Join-Path $InstallDir 'quota-node.exe') -Argument $nodeArgs
    Register-ScheduledTask -TaskName 'LOS-QuotaNode' -Action $action -Trigger $trigger -Principal $principal -Settings $options -Force | Out-Null
    if ($Client -ne 'gpui') {
        $action = New-ScheduledTaskAction -Execute (Join-Path $InstallDir 'quota-bar.exe')
        Register-ScheduledTask -TaskName 'LOS-QuotaBar' -Action $action -Trigger $trigger -Principal $principal -Settings $options -Force | Out-Null
    }
    if ($Client -ne 'legacy') {
        if (!(Test-Path -LiteralPath $runKey)) { New-Item -Path $runKey | Out-Null }
        $command = '"{0}"' -f (Join-Path $InstallDir 'quota-gpui.exe')
        New-ItemProperty -LiteralPath $runKey -Name QuotaNodeGPUI -PropertyType String -Value $command -Force | Out-Null
    }
}
