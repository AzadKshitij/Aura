# Peak memory of one whole-take cleanup, sampled from outside the process.
#
#   powershell -File crates/aura-bench/measure-cleanup-memory.ps1 -Exe target/release/aura-bench.exe -Path apply -Minutes 10
#
# -Path is `apply` (the Cleanup dock's Apply) or `render` (an edit refresh with a Cleanup in the list).
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('apply', 'render')][string]$Path = 'apply',
    [double]$Minutes = 10
)

$proc = Start-Process -FilePath $Exe -ArgumentList @('--minutes', $Minutes, '--cleanup-memory', $Path) `
    -PassThru -NoNewWindow
$peakPrivate = 0
$peakWorking = 0
while (-not $proc.HasExited) {
    Start-Sleep -Milliseconds 100
    try {
        $proc.Refresh()
        $peakWorking = [math]::Max($peakWorking, [math]::Round($proc.PeakWorkingSet64 / 1MB))
        $peakPrivate = [math]::Max($peakPrivate, [math]::Round($proc.PeakPagefileUsage / 1MB))
    }
    catch { break }
}
Write-Output "peak working set = $peakWorking MB, peak private (commit) = $peakPrivate MB"
