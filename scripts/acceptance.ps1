#requires -Version 7.0
<#
.SYNOPSIS
    End-to-end acceptance harness for Aura (docs/aura/03-interaction-spec.md, lines 141-152).

.DESCRIPTION
    Builds aura-app once, then for every scenario starts a fresh app instance pointed at a
    throwaway recordings/export folder, drives it with real OS input (WScript.Shell AppActivate
    + SendKeys) and reads/click it through Windows UI Automation (System.Windows.Automation).

    A scenario is PASS, FAIL or SKIP. The table is printed at the end and written to
    %TEMP%\opencode\aura-acceptance.json. The process exits non-zero when any scenario fails.

    Nothing under Documents, %APPDATA%\Aura or %APPDATA% is touched: AURA_RECORDINGS_DIR /
    AURA_EXPORT_DIR / AURA_IMPORTS_DIR always point into
    %TEMP%\opencode\aura-acceptance-<stamp>\<scenario>\. The import scenarios open a generated
    file with `--open`, so the app writes its working WAV and .aura into the scenario's imports
    folder instead of the user's own.

.PARAMETER SkipBuild
    Reuse target\debug\aura-app.exe instead of running cargo build.

.EXAMPLE
    pwsh -NoProfile -File .\scripts\acceptance.ps1
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------------------------
# Constants and shared state
# ---------------------------------------------------------------------------------------------

$RepoRoot = Split-Path $PSScriptRoot -Parent
$ExePath = Join-Path $RepoRoot 'target\debug\aura-app.exe'
$TempRoot = Join-Path $env:TEMP 'opencode'
$SeedPath = Join-Path $TempRoot 'aura-accept-seed.wav'
$ReportPath = Join-Path $TempRoot 'aura-acceptance.json'
$Stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$RunRoot = Join-Path $TempRoot "aura-acceptance-$Stamp"
$Results = [System.Collections.Generic.List[object]]::new()
$Shell = $null

New-Item -ItemType Directory -Force -Path $TempRoot | Out-Null
New-Item -ItemType Directory -Force -Path $RunRoot | Out-Null

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class AuraNative {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
}
'@

# ---------------------------------------------------------------------------------------------
# Assertions and small helpers
# ---------------------------------------------------------------------------------------------

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Assert-Near {
    param([double]$Actual, [double]$Expected, [double]$Tolerance, [string]$What)
    if ([Math]::Abs($Actual - $Expected) -gt $Tolerance) {
        throw "$What was $([Math]::Round($Actual, 3)), expected about $Expected (±$Tolerance)"
    }
}

function Wait-For {
    param([scriptblock]$Condition, [int]$TimeoutMs = 6000, [int]$IntervalMs = 100)
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        try { if (& $Condition) { return $true } } catch { }
        Start-Sleep -Milliseconds $IntervalMs
    }
    try { return [bool](& $Condition) } catch { return $false }
}

function Get-FileFingerprint {
    param([string]$Path)
    $file = Get-Item -LiteralPath $Path
    [pscustomobject]@{
        Length = $file.Length
        Hash   = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    }
}

function Assert-OriginalUnchanged {
    param([string]$Path, $Before, [switch]$SkipHash)
    Assert-True (Test-Path -LiteralPath $Path) "the original file $Path disappeared"
    $after = Get-FileFingerprint $Path
    Assert-True ($after.Length -eq $Before.Length) "the original changed length: $($Before.Length) -> $($after.Length) bytes"
    if (-not $SkipHash) {
        Assert-True ($after.Hash -eq $Before.Hash) "the original changed: SHA-256 $($Before.Hash) -> $($after.Hash)"
    }
    $after
}

function Get-ForegroundHandle {
    [AuraNative]::GetForegroundWindow()
}

function New-ScenarioDirs {
    param([string]$Name)
    $root = Join-Path $RunRoot $Name
    $recordings = Join-Path $root 'recordings'
    $export = Join-Path $root 'export'
    $imports = Join-Path $root 'imports'
    Remove-Item $root -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $recordings | Out-Null
    New-Item -ItemType Directory -Force -Path $export | Out-Null
    New-Item -ItemType Directory -Force -Path $imports | Out-Null
    [pscustomobject]@{ Root = $root; Recordings = $recordings; Export = $export; Imports = $imports }
}

function Initialize-Take {
    param([string]$Name)
    $dirs = New-ScenarioDirs $Name
    Copy-Item -LiteralPath $SeedPath -Destination (Join-Path $dirs.Recordings 'take-0001.wav')
    $dirs
}

function Stop-AuraProcesses {
    Get-Process -Name 'aura-app' -ErrorAction SilentlyContinue | ForEach-Object {
        try { $_.Kill(); $_.WaitForExit(3000) | Out-Null } catch { }
    }
    Start-Sleep -Milliseconds 250
}

# ---------------------------------------------------------------------------------------------
# Seeded WAV (12 s, 48 kHz mono 16-bit, speech-like tone bursts)
# ---------------------------------------------------------------------------------------------

function Write-SpeechWav {
    param([string]$Path, [int]$Seconds = 12, [int]$SampleRate = 48000)

    if (Test-Path $Path) { return }
    $frames = $Seconds * $SampleRate
    $stream = [System.IO.File]::Create($Path)
    $writer = [System.IO.BinaryWriter]::new($stream)
    try {
        $ascii = [System.Text.Encoding]::ASCII
        $writer.Write($ascii.GetBytes('RIFF'))
        $writer.Write([int](36 + $frames * 2))
        $writer.Write($ascii.GetBytes('WAVE'))
        $writer.Write($ascii.GetBytes('fmt '))
        $writer.Write([int]16)
        $writer.Write([int16]1)              # PCM
        $writer.Write([int16]1)              # mono
        $writer.Write([int]$SampleRate)
        $writer.Write([int]($SampleRate * 2))
        $writer.Write([int16]2)
        $writer.Write([int16]16)
        $writer.Write($ascii.GetBytes('data'))
        $writer.Write([int]($frames * 2))

        $random = [System.Random]::new(7)
        $twoPi = 2.0 * [Math]::PI
        for ($i = 0; $i -lt $frames; $i++) {
            $t = $i / $SampleRate
            # 400 ms voiced burst, 150 ms gap: speech-like enough for waveform and DSP.
            $envelope = if (($t % 0.55) -lt 0.40) { 1.0 } else { 0.0 }
            $v = 0.22 * $envelope * (
                [Math]::Sin($twoPi * 180.0 * $t) +
                0.60 * [Math]::Sin($twoPi * 360.0 * $t) +
                0.30 * [Math]::Sin($twoPi * 2700.0 * $t)
            ) + 0.01 * ($random.NextDouble() * 2.0 - 1.0)
            if ($v -gt 1.0) { $v = 1.0 }
            if ($v -lt -1.0) { $v = -1.0 }
            $writer.Write([int16]($v * 32000))
        }
    }
    finally {
        $writer.Dispose()
        $stream.Dispose()
    }
}

function Read-WavInfo {
    param([string]$Path)
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    Assert-True ($bytes.Length -ge 44) "WAV $Path is shorter than a header"
    $ascii = [System.Text.Encoding]::ASCII
    Assert-True ($ascii.GetString($bytes, 0, 4) -eq 'RIFF') "WAV $Path does not start with RIFF"
    Assert-True ($ascii.GetString($bytes, 8, 4) -eq 'WAVE') "WAV $Path is not a WAVE file"

    $format = $null
    $dataLength = -1
    $offset = 12
    while ($offset + 8 -le $bytes.Length) {
        $id = $ascii.GetString($bytes, $offset, 4)
        $length = [BitConverter]::ToUInt32($bytes, $offset + 4)
        $body = $offset + 8
        if ($id -eq 'fmt ') {
            $format = [pscustomobject]@{
                AudioFormat = [BitConverter]::ToUInt16($bytes, $body)
                Channels    = [BitConverter]::ToUInt16($bytes, $body + 2)
                SampleRate  = [BitConverter]::ToUInt32($bytes, $body + 4)
                Bits        = [BitConverter]::ToUInt16($bytes, $body + 14)
            }
        }
        elseif ($id -eq 'data') { $dataLength = [int]$length }
        $offset = $body + [int]$length + ([int]$length % 2)
    }
    Assert-True ($null -ne $format) "WAV $Path has no fmt chunk"
    Assert-True ($dataLength -ge 0) "WAV $Path has no data chunk"
    $blockAlign = [int]$format.Channels * [int]$format.Bits / 8
    [pscustomobject]@{
        AudioFormat = $format.AudioFormat
        Channels    = $format.Channels
        SampleRate  = $format.SampleRate
        Bits        = $format.Bits
        Frames      = [math]::Floor($dataLength / [Math]::Max($blockAlign, 1))
        Bytes       = $bytes.Length
    }
}

function Read-WavHeader {
    param([string]$Path, [string]$What)
    # Only the first 44 bytes: the working WAV an import writes is 32-bit float, and this reads
    # the declared format without decoding a file the size of the take.
    $bytes = [byte[]]::new(44)
    $read = 0
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        while ($read -lt 44) {
            $got = $stream.Read($bytes, $read, 44 - $read)
            if ($got -le 0) { break }
            $read += $got
        }
    }
    finally { $stream.Dispose() }
    Assert-True ($read -ge 44) "$What is shorter than a 44-byte WAV header"
    $ascii = [System.Text.Encoding]::ASCII
    Assert-True ($ascii.GetString($bytes, 0, 4) -eq 'RIFF') "$What does not start with RIFF"
    Assert-True ($ascii.GetString($bytes, 8, 4) -eq 'WAVE') "$What is not a WAVE file"
    [pscustomobject]@{
        FormatTag  = [BitConverter]::ToUInt16($bytes, 20)   # fmt body: format tag
        Channels   = [BitConverter]::ToUInt16($bytes, 22)
        SampleRate = [BitConverter]::ToUInt32($bytes, 24)
        Bits       = [BitConverter]::ToUInt16($bytes, 34)
    }
}

# ---------------------------------------------------------------------------------------------
# Window discovery, focus and real OS input
# ---------------------------------------------------------------------------------------------

function Focus-Aura {
    param($Ctx)
    $hwnd = $Ctx.Handle
    [AuraNative]::ShowWindow($hwnd, 9) | Out-Null   # SW_RESTORE
    [AuraNative]::BringWindowToTop($hwnd) | Out-Null
    if ((Get-ForegroundHandle) -eq $hwnd) { return $true }

    # WScript.Shell AppActivate by process id: the Aura window, not the console window.
    if ($Shell.AppActivate($Ctx.Process.Id)) {
        Start-Sleep -Milliseconds 100
        if ((Get-ForegroundHandle) -eq $hwnd) { return $true }
    }

    # Windows foreground lock: attach to the current foreground thread and retry.
    for ($i = 0; $i -lt 5; $i++) {
        [AuraNative]::SetForegroundWindow($hwnd) | Out-Null
        Start-Sleep -Milliseconds 80
        if ((Get-ForegroundHandle) -eq $hwnd) { return $true }

        $foreground = Get-ForegroundHandle
        [uint32]$foregroundPid = 0
        $foregroundThread = [AuraNative]::GetWindowThreadProcessId($foreground, [ref]$foregroundPid)
        $thisThread = [AuraNative]::GetCurrentThreadId()
        [AuraNative]::AttachThreadInput($thisThread, $foregroundThread, $true) | Out-Null
        [AuraNative]::SetForegroundWindow($hwnd) | Out-Null
        [AuraNative]::AttachThreadInput($thisThread, $foregroundThread, $false) | Out-Null
        Start-Sleep -Milliseconds 80
        if ((Get-ForegroundHandle) -eq $hwnd) { return $true }
    }
    return $false
}

function Send-Keys {
    param($Ctx, [string]$Keys, [int]$AfterMs = 180)
    if (-not (Focus-Aura $Ctx)) {
        throw "could not bring the Aura window to the foreground before sending '$Keys'"
    }
    $Shell.SendKeys($Keys)
    Start-Sleep -Milliseconds $AfterMs
    # Do not fail on a foreground change after the send: other apps on this machine can grab
    # focus a beat later, after the keystroke has already been delivered. Focus is verified
    # before every send, and every scenario asserts the effect, not the focus.
}

function Start-Aura {
    param(
        [string]$Recordings,
        [string]$Export,
        [string]$Imports,
        [string[]]$AppArgs = @()
    )
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $ExePath
    $psi.Arguments = ($AppArgs -join ' ')
    $psi.UseShellExecute = $false
    $psi.WorkingDirectory = $RepoRoot
    $psi.EnvironmentVariables['AURA_RECORDINGS_DIR'] = $Recordings
    $psi.EnvironmentVariables['AURA_EXPORT_DIR'] = $Export
    $psi.EnvironmentVariables['AURA_IMPORTS_DIR'] = $Imports
    $psi.EnvironmentVariables['RUNE_PERF_WARN'] = '0'

    $process = [System.Diagnostics.Process]::Start($psi)
    $root = [System.Windows.Automation.AutomationElement]::RootElement
    $pidCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty, $process.Id)

    $window = $null
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline -and -not $window) {
        foreach ($candidate in $root.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCondition)) {
            if ($candidate.Current.Name -eq 'Aura') { $window = $candidate; break }
        }
        if (-not $window) { Start-Sleep -Milliseconds 100 }
    }
    if (-not $window) {
        try { $process.Kill() } catch { }
        throw "the Aura window did not appear within 25 s (pid $($process.Id))"
    }

    $ctx = [pscustomobject]@{
        Process    = $process
        Window     = $window
        Handle     = [IntPtr]$window.Current.NativeWindowHandle
        Recordings = $Recordings
        Export     = $Export
        Imports    = $Imports
    }
    Start-Sleep -Milliseconds 700
    # The first synthetic keystroke after activation is routinely eaten by the window
    # transition; spend it on a harmless Esc so every scenario starts on a live keyboard.
    try { Send-Keys $ctx '{ESC}' | Out-Null } catch { }
    Start-Sleep -Milliseconds 200
    return $ctx
}

# ---------------------------------------------------------------------------------------------
# UI Automation readers and clicks
# ---------------------------------------------------------------------------------------------

function Get-AllElements {
    param($Ctx)
    $Ctx.Window.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition)
}

function Find-Element {
    param($Ctx, [string]$Name, $ControlType = $null)
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.Name -ne $Name) { continue }
        if ($null -ne $ControlType -and $element.Current.ControlType -ne $ControlType) { continue }
        return $element
    }
    return $null
}

function Find-ElementById {
    param($Ctx, [string]$Id)
    $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::AutomationIdProperty, $Id)
    $Ctx.Window.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition)
}

function Find-Button {
    param($Ctx, [string]$Name, [switch]$Prefix)
    $buttons = [System.Windows.Automation.ControlType]::Button
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.ControlType -ne $buttons) { continue }
        if ($element.Current.Name -eq $Name) { return $element }
    }
    if ($Prefix) {
        foreach ($element in (Get-AllElements $Ctx)) {
            if ($element.Current.ControlType -ne $buttons) { continue }
            if ($element.Current.Name.StartsWith($Name)) { return $element }
        }
    }
    return $null
}

function Find-TextLike {
    param($Ctx, [string]$Pattern)
    $text = [System.Windows.Automation.ControlType]::Text
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.ControlType -eq $text -and $element.Current.Name -match $Pattern) {
            return $element.Current.Name
        }
    }
    return $null
}

function Find-ElementNameLike {
    param($Ctx, [string]$Pattern)
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.Name -match $Pattern) { return $element.Current.Name }
    }
    return $null
}

function Find-WindowByName {
    param($Ctx, [string]$Name)
    $windowType = [System.Windows.Automation.ControlType]::Window
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.ControlType -eq $windowType -and $element.Current.Name -eq $Name) {
            return $element
        }
    }
    return $null
}

function Invoke-ButtonByName {
    param($Ctx, [string]$Name)

    $button = Find-Button $Ctx $Name
    if (-not $button) { throw "button '$Name' is not in the UI Automation tree" }

    $pattern = $null
    if ($button.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
        $pattern.Toggle()
    }
    elseif ($button.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
        $pattern.Invoke()
    }
    else {
        throw "button '$Name' exposes neither Toggle nor Invoke"
    }
    Start-Sleep -Milliseconds 350
}

function Get-ToggleState {
    param($Ctx, [string]$Name)
    $button = Find-Button $Ctx $Name
    if (-not $button) { return $null }
    $pattern = $null
    if ($button.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
        return $pattern.Current.ToggleState
    }
    return $null
}

function Get-RulerSeconds {
    param($Ctx)
    $ruler = Find-ElementById $Ctx 'edit-ruler'
    if (-not $ruler) { return $null }
    $max = -1.0
    foreach ($element in $ruler.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition)) {
        if ($element.Current.Name -match '^(\d+):(\d\d)(?:\.(\d))?$') {
            $seconds = [double]$Matches[1] * 60.0 + [double]$Matches[2]
            if ($Matches[3]) { $seconds += [double]("0." + $Matches[3]) }
            if ($seconds -gt $max) { $max = $seconds }
        }
    }
    if ($max -lt 0) { return $null }
    return $max
}

function Get-SelectionReadout {
    param($Ctx)
    $readout = Find-ElementById $Ctx 'selection-readout'
    if ($readout) { return $readout.Current.Name }
    return ''
}

function Get-TakeSeconds {
    param($Ctx)
    # The ruler labels the visible view window, not necessarily the whole take: Delete keeps the
    # view (KEEP_VIEW) and undo deliberately leaves zoom alone (MOD-05). `0` fits the whole take,
    # so this measures the take, not where the user last looked.
    Start-Sleep -Milliseconds 150
    Send-Keys $Ctx '0' -AfterMs 400
    return Get-RulerSeconds $Ctx
}

function Set-ToggleOn {
    param($Ctx, [string]$Name)
    $on = [System.Windows.Automation.ToggleState]::On
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        if ((Get-ToggleState $Ctx $Name) -eq $on) { return $true }
        Invoke-ButtonByName $Ctx $Name
        # The accessibility tree can lag the click by a frame while the sheet settles.
        if (Wait-For { (Get-ToggleState $Ctx $Name) -eq $on } 1500) { return $true }
    }
    return ((Get-ToggleState $Ctx $Name) -eq $on)
}

function Get-ToastMessages {
    param($Ctx)
    $status = [System.Windows.Automation.ControlType]::StatusBar
    $messages = [System.Collections.Generic.List[string]]::new()
    foreach ($element in (Get-AllElements $Ctx)) {
        if ($element.Current.ControlType -ne $status) { continue }
        $name = $element.Current.Name
        if ($name -match '^(Trimmed|Deleted|Silenced|Normalized|Faded|Cleanup applied|Gain )') {
            if (-not $messages.Contains($name)) { $messages.Add($name) }
        }
    }
    return $messages.ToArray()
}

function Get-ProjectJson {
    param($Ctx)
    $path = Join-Path $Ctx.Recordings 'take-0001.aura'
    if (-not (Test-Path $path)) { return $null }
    try { return (Get-Content -LiteralPath $path -Raw | ConvertFrom-Json) } catch { return $null }
}

# ---------------------------------------------------------------------------------------------
# Scenario runner
# ---------------------------------------------------------------------------------------------

function Add-Result {
    param([string]$Scenario, [string]$Status, [string]$Observation, [long]$Milliseconds)
    $Results.Add([pscustomobject]@{
        Scenario    = $Scenario
        Status      = $Status
        Observation = $Observation
        Ms          = $Milliseconds
    })
    $colour = switch ($Status) {
        'PASS' { 'Green' }
        'FAIL' { 'Red' }
        default { 'Yellow' }
    }
    Write-Host ("[{0}] {1} — {2}" -f $Status, $Scenario, $Observation) -ForegroundColor $colour
}

function Invoke-Scenario {
    param([string]$Name, [scriptblock]$Body)
    Write-Host "`n=== $Name ===" -ForegroundColor Cyan
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    Stop-AuraProcesses
    $status = 'PASS'
    $observation = ''
    try {
        $observation = & $Body
        if ($observation -is [string] -and $observation.StartsWith('SKIP:')) {
            $status = 'SKIP'
            $observation = $observation.Substring(5).Trim()
        }
    }
    catch {
        $status = 'FAIL'
        $observation = $_.Exception.Message -replace '\s+', ' '
    }
    finally {
        Stop-AuraProcesses
        $clock.Stop()
    }
    Add-Result -Scenario $Name -Status $status -Observation $observation -Milliseconds $clock.ElapsedMilliseconds
}

# ---------------------------------------------------------------------------------------------
# 1. First recording (REC-05/07, 03 § Acceptance 1)
# ---------------------------------------------------------------------------------------------

function Test-FirstRecording {
    $dirs = New-ScenarioDirs '01-first-recording'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports

    Assert-True ([bool](Find-Button $ctx 'Record')) 'the Record screen did not show its Record button'
    Assert-True ($null -eq (Get-RulerSeconds $ctx)) 'a WAV was already open instead of an empty Record screen'

    Send-Keys $ctx ' ' -AfterMs 100
    $recording = Wait-For { [bool](Find-Button $ctx 'Stop') } 3000
    Assert-True $recording 'Space did not start recording (no Stop button appeared; input may be missing)'
    Start-Sleep -Milliseconds 3000
    Send-Keys $ctx ' ' -AfterMs 1500

    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $exists = Wait-For { Test-Path $take } 8000
    Assert-True $exists 'the take WAV was not written to disk'
    $landed = Wait-For { [bool](Find-Button $ctx 'Clean up audio' -Prefix) } 8000
    Assert-True $landed 'the app did not switch to Edit (Clean up audio never appeared)'

    $info = Read-WavInfo $take
    $seconds = $info.Frames / $info.SampleRate
    Assert-True ($info.SampleRate -eq 48000) "the take is $($info.SampleRate) Hz, not 48000"
    Assert-True ($info.Channels -eq 1) "the take is $($info.Channels)-channel, not mono"
    Assert-True ($seconds -ge 2.6 -and $seconds -le 3.9) "the take is $([Math]::Round($seconds, 2)) s, expected about 3 s"

    "recorded $([Math]::Round($seconds, 2)) s to take-0001.wav, then Edit showed Clean up audio"
}

# ---------------------------------------------------------------------------------------------
# 2. Selection and trim (EDT-12, 03 § Acceptance 2)
# ---------------------------------------------------------------------------------------------

function Select-RangeByKeys {
    param($Ctx, [int]$StartTenths, [int]$LengthTenths)
    # Home, then 10 ms Right nudges. Shift+Right is not delivered by SendKeys here, and the
    # 10 ms ladder is exact: 100 presses = 1.0 s. A lost burst is retried from Home.
    $startLabel = '{0}:{1:00}.{2}' -f [Math]::Floor($StartTenths / 600), ([Math]::Floor(($StartTenths % 600) / 10)), ($StartTenths % 10)
    $lengthLabel = [string]::Format([System.Globalization.CultureInfo]::InvariantCulture, '{0:N1} s', ($LengthTenths / 10.0))
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        Send-Keys $Ctx '{HOME}' -AfterMs 250
        if ($StartTenths -gt 0) {
            Send-Keys $Ctx ('{RIGHT}' * ($StartTenths * 10)) -AfterMs 700
        }
        Send-Keys $Ctx 'i' -AfterMs 250
        Send-Keys $Ctx ('{RIGHT}' * ($LengthTenths * 10)) -AfterMs 700
        Send-Keys $Ctx 'o' -AfterMs 300
        $readout = Get-SelectionReadout $Ctx
        if ($readout.Contains($startLabel) -and $readout.Contains("($lengthLabel)")) { return $readout }
    }
    throw "could not build the $lengthLabel selection from $startLabel (readout: '$readout')"
}

function Test-SelectionAndTrim {
    $dirs = Initialize-Take '02-selection-trim'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    $before = Get-TakeSeconds $ctx
    Assert-True ($null -ne $before) 'the waveform ruler is missing'
    Assert-Near $before 12.0 0.1 'the seeded take duration'

    Send-Keys $ctx '^a' -AfterMs 350
    $readout = Get-SelectionReadout $ctx
    Assert-True ($readout -match '\(12\.0 s\)') "Ctrl+A selected '$readout', not the whole take"

    Send-Keys $ctx 't' -AfterMs 600
    $afterWhole = Get-TakeSeconds $ctx
    Assert-Near $afterWhole 12.0 0.15 'the duration after a whole-take trim'
    $toast = Get-ToastMessages $ctx
    Assert-True (-not ($toast | Where-Object { $_ -like 'Trimmed*' })) "a whole-take trim raised a toast: $($toast -join ', ')"

    $null = Select-RangeByKeys $ctx -StartTenths 10 -LengthTenths 10
    $readout = Get-SelectionReadout $ctx
    Assert-True ($readout -match '\(1\.0 s\)') "the keyboard selection is '$readout', expected 1.0 s"

    Send-Keys $ctx 't' -AfterMs 700
    $afterTrim = Get-TakeSeconds $ctx
    Assert-True ($null -ne $afterTrim) 'the ruler disappeared after the trim'
    Assert-Near $afterTrim 1.0 0.15 'the trimmed duration'
    $toast = Get-ToastMessages $ctx
    Assert-True ([bool]($toast | Where-Object { $_ -like 'Trimmed 1.0 s*' })) "no 'Trimmed 1.0 s' toast (saw: $($toast -join ', '))"
    $undo = Find-Button $ctx 'Undo'
    Assert-True ($null -ne $undo -and $undo.Current.IsEnabled) 'the trim toast has no usable Undo'

    Send-Keys $ctx '^z' -AfterMs 600
    $restored = Get-TakeSeconds $ctx
    Assert-Near $restored 12.0 0.15 'the duration after Ctrl+Z'
    $undone = Wait-For {
        $project = Get-ProjectJson $ctx
        $null -ne $project -and @($project.edits).Count -eq 0
    } 5000
    Assert-True $undone 'Ctrl+Z left the trim in the .aura edit list'

    "whole-take trim was a no-op; 1.0 s trim changed 12.0 s to $([Math]::Round($afterTrim, 2)) s with Undo; Ctrl+Z restored 12.0 s and emptied the edit list"
}

# ---------------------------------------------------------------------------------------------
# 3. Cleanup preview and apply (CLN-10/11, 03 § Acceptance 3)
# ---------------------------------------------------------------------------------------------

function Wait-ForCleanupSheet {
    param($Ctx)
    # The sheet's Window element appears before its rows reach the accessibility tree; wait for
    # its Apply cleanup footer, which is built with the content.
    Wait-For { [bool](Find-Button $Ctx 'Apply cleanup') } 6000
}

function Apply-NoiseCleanup {
    param($Ctx)
    Send-Keys $Ctx 'c' -AfterMs 500
    Assert-True ([bool](Wait-ForCleanupSheet $Ctx)) 'the Cleanup sheet did not open'
    $apply = Find-Button $Ctx 'Apply cleanup'
    Assert-True ($null -ne $apply) 'the Cleanup sheet has no Apply cleanup button'
    Assert-True (-not $apply.Current.IsEnabled) 'Apply cleanup is enabled before any pass is on'
    Assert-True (Set-ToggleOn $Ctx 'Noise removal') 'Noise removal did not turn on'
    $apply = Find-Button $Ctx 'Apply cleanup'
    Assert-True ($apply.Current.IsEnabled) 'Apply cleanup stayed disabled after enabling Noise removal'
    Invoke-ButtonByName $Ctx 'Apply cleanup'
    Assert-True ([bool](Wait-For { [bool](Get-ToastMessages $Ctx | Where-Object { $_ -like 'Cleanup applied*' }) } 6000)) 'the Cleanup applied toast never appeared'
}

function Test-CleanupApply {
    $dirs = Initialize-Take '03-cleanup-apply'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    Apply-NoiseCleanup $ctx
    Assert-True ([bool](Wait-For { -not (Find-WindowByName $ctx 'Cleanup') } 4000)) 'the Cleanup sheet stayed open after Apply'

    Send-Keys $ctx 'c' -AfterMs 600
    Assert-True ([bool](Wait-ForCleanupSheet $ctx)) 'the Cleanup sheet did not reopen'
    $applied = Wait-For { $null -ne (Find-TextLike $ctx '^Applied$') } 3000
    Assert-True $applied 'reopening Cleanup did not show Applied'
    $noiseOn = Wait-For { (Get-ToggleState $ctx 'Noise removal') -eq [System.Windows.Automation.ToggleState]::On } 3000
    Assert-True $noiseOn 'reopening Cleanup did not show Noise removal on'
    Send-Keys $ctx '{ESC}' -AfterMs 300

    'sheet opened, Noise removal toggled by name, Apply closed it with a toast, reopening showed Applied'
}

# ---------------------------------------------------------------------------------------------
# 4. Cleanup cancel (CLN-01/11, 03 § Acceptance 4)
# ---------------------------------------------------------------------------------------------

function Test-CleanupCancel {
    $dirs = Initialize-Take '04-cleanup-cancel'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    Apply-NoiseCleanup $ctx
    $saved = Wait-For {
        $project = Get-ProjectJson $ctx
        $null -ne $project -and @($project.edits).Count -eq 1
    } 6000
    Assert-True $saved 'the applied cleanup was not autosaved to the .aura project'

    Send-Keys $ctx 'c' -AfterMs 500
    Assert-True ([bool](Wait-ForCleanupSheet $ctx)) 'the Cleanup sheet did not reopen'
    Assert-True (Set-ToggleOn $ctx 'De-hum') 'De-hum did not turn on'
    Send-Keys $ctx '{ESC}' -AfterMs 500

    $closed = Wait-For { -not (Find-WindowByName $ctx 'Cleanup') } 3000
    Assert-True $closed 'Esc did not close the Cleanup sheet'
    $project = Get-ProjectJson $ctx
    $edits = @($project.edits)
    Assert-True ($edits.Count -eq 1) "cancelling added an edit: the project has $($edits.Count) edits"
    Assert-True ($edits[0].op -eq 'cleanup') "the saved edit is '$($edits[0].op)', not cleanup"
    Assert-True ($null -eq $edits[0].settings.de_hum) 'the cancelled De-hum change reached the project'

    Send-Keys $ctx 'c' -AfterMs 600
    Assert-True ([bool](Wait-ForCleanupSheet $ctx)) 'the Cleanup sheet did not reopen after cancel'
    Assert-True ([bool](Wait-For { $null -ne (Find-TextLike $ctx '^Applied$') } 3000)) 'reopening after cancel did not show Applied'
    Assert-True ([bool](Wait-For { (Get-ToggleState $ctx 'De-hum') -eq [System.Windows.Automation.ToggleState]::Off } 3000)) 'the cancelled De-hum setting was kept'
    Assert-True ([bool](Wait-For { (Get-ToggleState $ctx 'Noise removal') -eq [System.Windows.Automation.ToggleState]::On } 3000)) 'the applied Noise removal setting was lost'
    Send-Keys $ctx '{ESC}' -AfterMs 300

    'Esc discarded the De-hum change; the project kept only the applied noise cleanup and reopening showed it'
}

# ---------------------------------------------------------------------------------------------
# 5. Export WAV (EXP-01..10, 03 § Acceptance 5)
# ---------------------------------------------------------------------------------------------

function Test-ExportWav {
    $dirs = Initialize-Take '05-export-wav'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    Apply-NoiseCleanup $ctx
    Assert-True ([bool](Wait-For { -not (Find-WindowByName $ctx 'Cleanup') } 5000)) 'the Cleanup sheet stayed open after Apply'

    Send-Keys $ctx '^e' -AfterMs 600
    Assert-True ([bool](Wait-For { [bool](Find-WindowByName $ctx 'Export audio') } 5000)) 'Ctrl+E did not open the Export sheet'
    $nameField = Find-ElementById $ctx 'export-name'
    if (-not $nameField) {
        foreach ($element in (Get-AllElements $ctx)) {
            if ($element.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit) { $nameField = $element; break }
        }
    }
    Assert-True ($null -ne $nameField) 'the Export sheet has no file name field'
    $valuePattern = $null
    $name = ''
    if ($nameField.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$valuePattern)) {
        $name = $valuePattern.Current.Value
    }
    Assert-True ($name -match 'take-0001 cleaned') "the default export name is '$name'"

    Send-Keys $ctx '{ENTER}' -AfterMs 300
    $done = Wait-For { [bool](Find-TextLike $ctx '^Exported$') } 30000
    Assert-True $done 'the Export sheet never reached Exported'

    $files = @(Get-ChildItem -LiteralPath $dirs.Export -Filter '*.wav' -File -ErrorAction SilentlyContinue)
    Assert-True ($files.Count -eq 1) "expected one exported WAV, found $($files.Count)"
    $exported = $files[0].FullName
    $info = Read-WavInfo $exported
    Assert-True ($info.AudioFormat -eq 1) "the export is not PCM (format $($info.AudioFormat))"
    Assert-True ($info.SampleRate -eq 48000) "the export is $($info.SampleRate) Hz, not 48000"
    Assert-True ($info.Channels -eq 1) "the export is $($info.Channels)-channel, not mono"
    Assert-True ($info.Bits -eq 16) "the export is $($info.Bits)-bit, not 16-bit"
    Assert-True ($info.Frames -eq 576000) "the export has $($info.Frames) frames, expected 576000 (12.0 s)"

    "Exported '$($files[0].Name)' · 48000 Hz mono 16-bit · $($info.Frames) frames · $([Math]::Round($info.Bytes / 1MB, 2)) MB"
}

# ---------------------------------------------------------------------------------------------
# 6. Input loss — deliberately not automatable on this machine
# ---------------------------------------------------------------------------------------------

function Test-InputLoss {
    'SKIP: unplugging the capture device would disturb the host audio stack and other apps; ' +
    'the behaviour is implemented in crates/aura-ui/src/record.rs:616 (amber "Input disconnected" banner) ' +
    'and the 5 s silence window comes from aura-record REC-09 handling.'
}

# ---------------------------------------------------------------------------------------------
# 7. Delete versus silence (EDT-26, 03 § Acceptance 7)
# ---------------------------------------------------------------------------------------------

function Test-DeleteVsSilence {
    $dirs = Initialize-Take '07-delete-silence'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    $before = Get-TakeSeconds $ctx
    Assert-Near $before 12.0 0.1 'the seeded take duration'

    $null = Select-RangeByKeys $ctx -StartTenths 20 -LengthTenths 10
    $readout = Get-SelectionReadout $ctx
    Assert-True ($readout -match '\(1\.0 s\)') "the 1 s selection is '$readout'"

    Send-Keys $ctx '{DELETE}' -AfterMs 700
    $deleted = Get-TakeSeconds $ctx
    Assert-Near $deleted 11.0 0.2 'the duration after Delete'
    $toast = Get-ToastMessages $ctx
    Assert-True ([bool]($toast | Where-Object { $_ -like 'Deleted 1.0 s*' })) "no 'Deleted 1.0 s' toast (saw: $($toast -join ', '))"

    Send-Keys $ctx '^z' -AfterMs 600
    Assert-Near (Get-TakeSeconds $ctx) 12.0 0.15 'the duration after undoing Delete'

    $null = Select-RangeByKeys $ctx -StartTenths 20 -LengthTenths 10
    $readout = Get-SelectionReadout $ctx
    Assert-True ($readout -match '\(1\.0 s\)') "the second 1 s selection is '$readout'"

    Send-Keys $ctx '{BACKSPACE}' -AfterMs 700
    $silenced = Get-TakeSeconds $ctx
    Assert-Near $silenced 12.0 0.1 'the duration after Backspace (silence keeps time)'
    $toast = Get-ToastMessages $ctx
    Assert-True ([bool]($toast | Where-Object { $_ -like 'Silenced 1.0 s*' })) "no 'Silenced 1.0 s' toast (saw: $($toast -join ', '))"

    "Delete shortened 12.0 s to $([Math]::Round($deleted, 2)) s; Backspace kept 12.0 s (silence); undo restored 12.0 s"
}

# ---------------------------------------------------------------------------------------------
# 8. Keyboard only (03 § Acceptance 8)
# ---------------------------------------------------------------------------------------------

function Test-KeyboardOnly {
    $dirs = Initialize-Take '08-keyboard-only'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    # No Invoke-ButtonByName in this scenario: every action below is a keystroke.
    $null = Select-RangeByKeys $ctx -StartTenths 10 -LengthTenths 10
    $readout = Get-SelectionReadout $ctx
    Assert-True ($readout -match '\(1\.0 s\)') "the keyboard selection is '$readout'"

    Send-Keys $ctx 't' -AfterMs 700
    Assert-True ([bool](Wait-For { [bool](Get-ToastMessages $ctx | Where-Object { $_ -like 'Trimmed 1.0 s*' }) } 4000)) 'the keyboard trim did not toast'
    Assert-Near (Get-TakeSeconds $ctx) 1.0 0.15 'the keyboard-trimmed duration'

    Send-Keys $ctx 'c' -AfterMs 600
    Assert-True ([bool](Wait-ForCleanupSheet $ctx)) 'C did not open the Cleanup sheet'

    $focus = [System.Windows.Automation.AutomationElement]::FocusedElement.Current.Name
    $reached = $false
    for ($i = 0; $i -lt 6 -and -not $reached; $i++) {
        if ($focus -eq 'Noise removal') { $reached = $true; break }
        Send-Keys $ctx '{TAB}' -AfterMs 200
        $focus = [System.Windows.Automation.AutomationElement]::FocusedElement.Current.Name
    }
    Assert-True $reached "could not Tab to the Noise removal switch (focus: $focus)"
    Send-Keys $ctx ' ' -AfterMs 400
    $apply = Find-Button $ctx 'Apply cleanup'
    Assert-True ([bool](Wait-For { $apply.Current.IsEnabled } 2000)) 'Space on the Noise removal switch did not enable Apply cleanup'

    $reached = $false
    for ($i = 0; $i -lt 12 -and -not $reached; $i++) {
        Send-Keys $ctx '{TAB}' -AfterMs 200
        $focus = [System.Windows.Automation.AutomationElement]::FocusedElement.Current.Name
        if ($focus -eq 'Apply cleanup') { $reached = $true }
    }
    Assert-True $reached "could not Tab to Apply cleanup (focus: $focus)"
    Send-Keys $ctx ' ' -AfterMs 500
    Assert-True ([bool](Wait-For { [bool](Get-ToastMessages $ctx | Where-Object { $_ -like 'Cleanup applied*' }) } 6000)) 'Space on Apply cleanup did not apply the cleanup'

    Send-Keys $ctx '^e' -AfterMs 600
    Assert-True ([bool](Wait-For { [bool](Find-WindowByName $ctx 'Export audio') } 5000)) 'Ctrl+E did not open the Export sheet'
    Send-Keys $ctx '{ENTER}' -AfterMs 300
    Assert-True ([bool](Wait-For { [bool](Find-TextLike $ctx '^Exported$') } 30000)) 'Enter did not finish the export'

    $files = @(Get-ChildItem -LiteralPath $dirs.Export -Filter '*.wav' -File -ErrorAction SilentlyContinue)
    Assert-True ($files.Count -eq 1) "expected the keyboard-only export, found $($files.Count) WAV files"

    'selected with I/O, trimmed, cleaned (Tab + Space), and exported with Ctrl+E + Enter, no mouse click'
}

# ---------------------------------------------------------------------------------------------
# 9. Export failure (EXP-11, 03 § Acceptance 9)
# ---------------------------------------------------------------------------------------------

function Test-ExportFailure {
    $dirs = Initialize-Take '09-export-failure'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    $identity = "$env:USERDOMAIN\$env:USERNAME"
    & icacls $dirs.Export /deny "${identity}:(OI)(CI)(W)" | Out-Null
    Start-Sleep -Milliseconds 200

    try {
        Send-Keys $ctx '^e' -AfterMs 600
        Assert-True ([bool](Wait-For { [bool](Find-WindowByName $ctx 'Export audio') } 5000)) 'Ctrl+E did not open the Export sheet'
        Send-Keys $ctx '{ENTER}' -AfterMs 400

        $failed = Wait-For {
            $null -ne (Find-Button $ctx 'Try again') -or $null -ne (Find-TextLike $ctx 'denied|Access is denied|Could not create|not available')
        } 15000
        Assert-True $failed 'the export never showed an inline error'

        Start-Sleep -Milliseconds 500
        $leftover = @(Get-ChildItem -LiteralPath $dirs.Export -Force -ErrorAction SilentlyContinue)
        Assert-True ($leftover.Count -eq 0) "the failed export left $($leftover.Count) file(s): $($leftover.Name -join ', ')"
        $message = Find-TextLike $ctx 'denied|Access|Could not|error|failed'
        Assert-True ($null -ne $message) 'the inline error had no readable message'
    }
    finally {
        & icacls $dirs.Export /remove:d $identity | Out-Null
    }

    "inline error '$message'; no final file and no .part left in the read-only folder"
}

# ---------------------------------------------------------------------------------------------
# 10. Crash safety (MOD-04, D-26, 03 § Acceptance 10)
# ---------------------------------------------------------------------------------------------

function Test-CrashSafety {
    $dirs = Initialize-Take '10-crash-safety'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    Send-Keys $ctx 'n' -AfterMs 700
    Assert-True ([bool](Wait-For { [bool](Get-ToastMessages $ctx | Where-Object { $_ -like 'Normalized*' }) } 4000)) 'N did not normalize the take'

    $saved = Wait-For {
        $project = Get-ProjectJson $ctx
        $null -ne $project -and @($project.edits | Where-Object { $_.op -eq 'normalize' }).Count -ge 1
    } 6000
    Assert-True $saved 'the normalize edit never reached the .aura autosave (waited 6 s)'
    Start-Sleep -Milliseconds 3500
    Stop-AuraProcesses

    $project = Get-ProjectJson ([pscustomobject]@{ Recordings = $dirs.Recordings })
    Assert-True ($null -ne $project) 'the .aura project is missing after the kill'
    Assert-True (@($project.edits | Where-Object { $_.op -eq 'normalize' }).Count -ge 1) 'the killed project lost the normalize edit'

    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports
    # D-26: a launch with no flags always starts on Record. The last autosave stays on disk, so
    # the screen shows the Record button and no waveform ruler.
    $startedOnRecord = Wait-For { [bool](Find-Button $ctx 'Record') } 12000
    Assert-True $startedOnRecord 'relaunching with no flags did not show the Record screen'
    Assert-True ($null -eq (Get-RulerSeconds $ctx)) 'the last project reopened instead of the Record screen'
    Assert-True (-not [bool](Find-Button $ctx 'Clean up audio' -Prefix)) 'an Edit screen replaced the Record screen'

    $reloaded = Get-ProjectJson $ctx
    Assert-True (@($reloaded.edits | Where-Object { $_.op -eq 'normalize' }).Count -ge 1) 'the autosaved project lost the edit'
    $info = Read-WavInfo $take
    Assert-True ($info.Frames -eq 576000) "the source WAV changed: $($info.Frames) frames"

    'after a forced kill, relaunching with no flags started on Record; the .aura kept the normalize edit and the WAV was intact'
}

# ---------------------------------------------------------------------------------------------
# 11. Responsive processing (CLN-08/10, D-18, 03 § Acceptance 11)
# ---------------------------------------------------------------------------------------------

function Test-ResponsiveProcessing {
    $dirs = New-ScenarioDirs '11-responsive-processing'
    $take = Join-Path $dirs.Recordings 'take-0001.wav'
    Write-SpeechWav -Path $take -Seconds 120 -SampleRate 48000
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$take`"")

    # Opening a take now runs on a D-18 worker too, so the Edit screen only appears once it lands.
    $editReady = Wait-For {
        ($null -ne (Find-ElementById $ctx 'edit-ruler')) -or
        [bool](Find-Button $ctx 'Clean up audio' -Prefix)
    } 40000
    Assert-True $editReady 'the Edit screen (ruler / Clean up audio) did not appear within 40 s of opening the 120 s take'
    $before = Get-TakeSeconds $ctx
    Assert-True ($null -ne $before) 'the waveform ruler is missing after opening the 120 s take'
    Assert-Near $before 120.0 0.5 'the long take duration'

    Send-Keys $ctx 'c' -AfterMs 500
    Assert-True ([bool](Wait-ForCleanupSheet $ctx)) 'the Cleanup sheet did not open'
    Assert-True (Set-ToggleOn $ctx 'Noise removal') 'Noise removal did not turn on'
    $apply = Find-Button $ctx 'Apply cleanup'
    Assert-True ($null -ne $apply) 'the Cleanup sheet has no Apply cleanup button'
    Assert-True ($apply.Current.IsEnabled) 'Apply cleanup stayed disabled after enabling Noise removal'

    Invoke-ButtonByName $ctx 'Apply cleanup'
    $applying = Wait-For { $null -ne (Find-ElementNameLike $ctx 'Applying') } 5000
    Assert-True $applying 'the Applying… indicator did not appear within 5 s of Apply'

    # The render is still on the worker: a blocked UI thread would stall this UIA round-trip.
    Assert-True ($null -ne (Find-ElementNameLike $ctx 'Applying')) 'the Applying… indicator vanished before the UIA latency was measured'
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    $null = Get-AllElements $ctx
    $clock.Stop()
    $uiaMs = $clock.ElapsedMilliseconds
    Assert-True ($uiaMs -lt 2000) "the accessibility tree answered in $uiaMs ms (≥ 2000 ms: the UI thread is blocked during the render)"

    $landed = Wait-For { [bool](Get-ToastMessages $ctx | Where-Object { $_ -like 'Cleanup applied*' }) } 180000
    Assert-True $landed 'the Cleanup applied toast never appeared within 180 s'
    $after = Get-TakeSeconds $ctx
    Assert-Near $after 120.0 0.5 'the take length after cleanup (cleanup preserves length)'
    Assert-True (-not $ctx.Process.HasExited) 'the app exited during the responsive-processing scenario'

    "the sheet kept painting with Applying… while the 120 s cleanup rendered; the UIA tree answered in $uiaMs ms (< 2000 ms); Cleanup applied landed with the length still 120 s"
}

# ---------------------------------------------------------------------------------------------
# 12/13. Import a file onto Edit (`--open <wav|flac|mp3>`, IMP-01..)
#     Decodes the file, averages channels to mono, resamples to 48 kHz, writes a 32-bit-float
#     working WAV plus its .aura into AURA_IMPORTS_DIR and shows it on Edit. The source is never
#     written. Both scenarios generate their own source through ffmpeg, so they SKIP without it.
# ---------------------------------------------------------------------------------------------

function Find-TakeTitle {
    param($Ctx, [string]$Stem)
    # The Edit toolbar shows the take's own title. Match any element naming the stem, whatever
    # suffix or casing the UI adds around it (`-match` is case-insensitive).
    Find-ElementNameLike $Ctx ([regex]::Escape($Stem))
}

function New-ImportSource {
    param([string]$Path, [string[]]$EncoderArgs)
    $ffmpeg = Get-Command ffmpeg -ErrorAction SilentlyContinue
    Assert-True ($null -ne $ffmpeg) 'ffmpeg disappeared after the availability check'
    # Stereo on purpose: the import must average both channels down to mono.
    $graph = 'sine=frequency=440:sample_rate=44100:duration=2'
    & $ffmpeg.Source -hide_banner -loglevel error -y -f lavfi -i $graph -ac 2 @EncoderArgs $Path
    Assert-True ($LASTEXITCODE -eq 0) "ffmpeg could not write $([System.IO.Path]::GetFileName($Path)) (exit $LASTEXITCODE)"
    Assert-True (Test-Path -LiteralPath $Path) "ffmpeg reported success but wrote no $Path"
}

function Test-ImportFile {
    param(
        [string]$Name,
        [string]$Extension,
        [string[]]$EncoderArgs,
        [switch]$SkipHash
    )

    if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) {
        return 'SKIP: ffmpeg not found; it generates the stereo source file this import needs'
    }

    $dirs = New-ScenarioDirs $Name
    $sourceStem = 'tone'
    $source = Join-Path $dirs.Root "$sourceStem.$Extension"
    $sourceName = [System.IO.Path]::GetFileName($source)
    $null = New-ImportSource -Path $source -EncoderArgs $EncoderArgs
    $before = Get-FileFingerprint $source

    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports -AppArgs @('--open', "`"$source`"")

    # The Edit screen's own landmarks, as the other Edit scenarios use them: the waveform ruler
    # and the toolbar's Export audio action (plus the take title below).
    $editReady = Wait-For {
        ($null -ne (Find-ElementById $ctx 'edit-ruler')) -and
        (([bool](Find-Button $ctx 'Export audio')) -or ($null -ne (Find-ElementNameLike $ctx '^Export audio$')))
    } 40000
    Assert-True $editReady "opening $sourceName did not reach Edit (no ruler / Export audio action)"

    $landed = Wait-For {
        (@(Get-ChildItem -LiteralPath $dirs.Imports -Filter '*.wav' -File -ErrorAction SilentlyContinue)).Count -eq 1 -and
        (@(Get-ChildItem -LiteralPath $dirs.Imports -Filter '*.aura' -File -ErrorAction SilentlyContinue)).Count -eq 1
    } 30000
    $saw = @(Get-ChildItem -LiteralPath $dirs.Imports -Force -ErrorAction SilentlyContinue)
    Assert-True $landed "the imports folder did not receive one working .wav and one .aura (saw: $($saw.Name -join ', '))"

    $workingWav = @(Get-ChildItem -LiteralPath $dirs.Imports -Filter '*.wav' -File)[0]
    $projectFile = @(Get-ChildItem -LiteralPath $dirs.Imports -Filter '*.aura' -File)[0]
    $stem = [System.IO.Path]::GetFileNameWithoutExtension($workingWav.Name)
    Assert-True ($stem -ieq $sourceStem) "the working file is '$($workingWav.Name)', not a '$sourceStem' import"
    Assert-True ([System.IO.Path]::GetFileNameWithoutExtension($projectFile.Name) -ieq $stem) "the project '$($projectFile.Name)' does not carry the working stem '$stem'"

    $header = Read-WavHeader -Path $workingWav.FullName -What "the working WAV '$($workingWav.Name)'"
    Assert-True ($header.FormatTag -eq 3) "the working WAV has format tag $($header.FormatTag), not 3 (IEEE float)"
    Assert-True ($header.Bits -eq 32) "the working WAV is $($header.Bits)-bit, not 32-bit float"
    Assert-True ($header.Channels -eq 1) "the working WAV is $($header.Channels)-channel, not the mono downmix"
    Assert-True ($header.SampleRate -eq 48000) "the working WAV is $($header.SampleRate) Hz, not 48000"

    $project = $null
    try { $project = Get-Content -LiteralPath $projectFile.FullName -Raw | ConvertFrom-Json } catch { }
    Assert-True ($null -ne $project) "the project '$($projectFile.Name)' is not readable JSON"
    $origin = [string]$project.origin
    Assert-True (-not [string]::IsNullOrWhiteSpace($origin)) "the project has no 'origin' field"
    $originPath = $origin.Replace('/', '\')
    $namesSource = ($originPath -ieq $source) -or $originPath.EndsWith($sourceName, [StringComparison]::OrdinalIgnoreCase)
    Assert-True $namesSource "the project origin is '$origin', which does not name '$source'"

    $null = Assert-OriginalUnchanged -Path $source -Before $before -SkipHash:$SkipHash

    Stop-AuraProcesses

    # No --open this time: a bare launch reopens the newest project across recordings and imports.
    $ctx = Start-Aura -Recordings $dirs.Recordings -Export $dirs.Export -Imports $dirs.Imports
    $reopened = Wait-For {
        ($null -ne (Find-ElementById $ctx 'edit-ruler')) -and [bool](Find-Button $ctx 'Clean up audio' -Prefix)
    } 20000
    Assert-True $reopened 'relaunching with no arguments did not reopen the imported take on Edit'
    Assert-True ($null -ne (Find-TakeTitle $ctx $stem)) "the reopened Edit screen does not show the '$stem' take title"

    $null = Assert-OriginalUnchanged -Path $source -Before $before -SkipHash:$SkipHash

    $untouched = if ($SkipHash) { 'original untouched (same length)' } else { 'original byte-identical' }
    "$sourceName (44.1 kHz stereo) became '$($workingWav.Name)' · 32-bit float mono 48000 Hz · .aura origin $origin · $untouched · relaunch opened '$stem' on Edit"
}

function Test-ImportFlac {
    Test-ImportFile -Name '12-import-flac' -Extension 'flac' -EncoderArgs @('-c:a', 'flac')
}

function Test-ImportMp3 {
    # The lossy case is asked to keep the original file unchanged (same length), not to match an
    # exact SHA-256: decoded MP3 frames are re-encoded by the app, never by this harness.
    Test-ImportFile -Name '13-import-mp3' -Extension 'mp3' -EncoderArgs @('-c:a', 'libmp3lame', '-b:a', '128k') -SkipHash
}

# ---------------------------------------------------------------------------------------------
# 14. File drop onto Aura — a real Explorer drag cannot be driven from this harness
# ---------------------------------------------------------------------------------------------

function Test-FileDropImport {
    'SKIP: a drop is an OLE drag-and-drop from Explorer into the Aura window, and neither ' +
    'SendKeys nor UI Automation can start a real Explorer drag; the decode/import path itself ' +
    'is covered by the --open import scenarios 12 and 13.'
}

# ---------------------------------------------------------------------------------------------
# 15. Drop replace confirmation — needs the drop above
# ---------------------------------------------------------------------------------------------

function Test-DropReplaceConfirmation {
    'SKIP: the replace confirmation only appears for a drop that collides with the take on screen, ' +
    'which needs the real Explorer drag that cannot be driven here; no PASS is claimed.'
}

# ---------------------------------------------------------------------------------------------
# Build, run, report
# ---------------------------------------------------------------------------------------------

Write-Host "Aura acceptance harness · $Stamp" -ForegroundColor Cyan
Write-Host "repo: $RepoRoot"

if (-not $SkipBuild) {
    Write-Host "`nBuilding aura-app..." -ForegroundColor Cyan
    & cargo build -p aura-app --manifest-path (Join-Path $RepoRoot 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw "cargo build -p aura-app failed with exit code $LASTEXITCODE" }
}
Assert-True (Test-Path $ExePath) "aura-app.exe is missing at $ExePath (run without -SkipBuild)"

Write-Host "`nSeeding a 12 s 48 kHz mono WAV at $SeedPath..."
Write-SpeechWav -Path $SeedPath

$Shell = New-Object -ComObject WScript.Shell

Invoke-Scenario '1. First recording' { Test-FirstRecording }
Invoke-Scenario '2. Selection and trim' { Test-SelectionAndTrim }
Invoke-Scenario '3. Cleanup preview and apply' { Test-CleanupApply }
Invoke-Scenario '4. Cleanup cancel' { Test-CleanupCancel }
Invoke-Scenario '5. Export WAV' { Test-ExportWav }
Invoke-Scenario '6. Input loss' { Test-InputLoss }
Invoke-Scenario '7. Delete vs silence' { Test-DeleteVsSilence }
Invoke-Scenario '8. Keyboard only' { Test-KeyboardOnly }
Invoke-Scenario '9. Export failure' { Test-ExportFailure }
Invoke-Scenario '10. Crash safety' { Test-CrashSafety }
Invoke-Scenario '11. Responsive processing' { Test-ResponsiveProcessing }
Invoke-Scenario '12. Import FLAC onto Edit' { Test-ImportFlac }
Invoke-Scenario '13. Import MP3 onto Edit' { Test-ImportMp3 }
Invoke-Scenario '14. File drop import' { Test-FileDropImport }
Invoke-Scenario '15. Drop replace confirmation' { Test-DropReplaceConfirmation }

Stop-AuraProcesses

$report = [pscustomobject]@{
    generated = (Get-Date).ToString('o')
    host      = $env:COMPUTERNAME
    exe       = $ExePath
    runRoot   = $RunRoot
    results   = $Results
}
$report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $ReportPath -Encoding utf8

Write-Host "`n================ Acceptance results ================" -ForegroundColor Cyan
$Results | Format-Table -Property Scenario, Status, Observation -AutoSize -Wrap | Out-String -Width 200 | Write-Host

$failed = @($Results | Where-Object { $_.Status -eq 'FAIL' }).Count
$skipped = @($Results | Where-Object { $_.Status -eq 'SKIP' }).Count
$passed = @($Results | Where-Object { $_.Status -eq 'PASS' }).Count
Write-Host "PASS $passed · FAIL $failed · SKIP $skipped"
Write-Host "report: $ReportPath"

if ($failed -gt 0) { exit 1 }
exit 0

