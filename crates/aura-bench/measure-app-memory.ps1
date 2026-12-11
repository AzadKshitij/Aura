param([string]$Exe, [string]$Take, [int]$Seconds = 60)

$proc = Start-Process -FilePath $Exe -ArgumentList @('--open', $Take) -PassThru
$start = Get-Date
$peakPrivate = 0
$peakWorking = 0
try {
    while (((Get-Date) - $start).TotalSeconds -lt $Seconds) {
        Start-Sleep -Seconds 2
        $proc.Refresh()
        if ($proc.HasExited) { Write-Output "app exited with code $($proc.ExitCode)"; break }
        $private = [math]::Round($proc.PrivateMemorySize64 / 1MB)
        $working = [math]::Round($proc.WorkingSet64 / 1MB)
        $peakPrivate = [math]::Max($peakPrivate, $private)
        $peakWorking = [math]::Max($peakWorking, $working)
        $t = [math]::Round(((Get-Date) - $start).TotalSeconds)
        Write-Output ("t={0,3}s  working={1,5} MB  private={2,5} MB  responding={3}  title='{4}'" -f $t, $working, $private, $proc.Responding, $proc.MainWindowTitle)
    }
}
finally {
    Write-Output "peak working=$peakWorking MB  peak private=$peakPrivate MB"
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id }
}
