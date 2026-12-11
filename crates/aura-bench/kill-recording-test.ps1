# Slice 17A manual check: kill the real app mid-recording, then read the take back.
#
#   powershell -File crates/aura-bench/kill-recording-test.ps1 `
#       -AppExe target/release/aura-app.exe -BenchExe target/release/aura-bench.exe -Dir <scratch dir>
#
# Starts the app with AURA_RECORDINGS_DIR pointed at -Dir (so no take lands in Documents), presses
# Space to record, waits, force-kills only that process, then prints the WAV header's declared
# audio size next to the file size and what Aura reads from it. Needs a working input device.
param(
    [Parameter(Mandatory)][string]$AppExe,
    [Parameter(Mandatory)][string]$BenchExe,
    [Parameter(Mandatory)][string]$Dir,
    [int]$Seconds = 6
)

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
Remove-Item (Join-Path $Dir 'take-*.wav') -ErrorAction SilentlyContinue
$env:AURA_RECORDINGS_DIR = $Dir

$app = Start-Process -FilePath $AppExe -PassThru
Start-Sleep -Seconds 4
$shell = New-Object -ComObject WScript.Shell
[void]$shell.AppActivate($app.Id)
Start-Sleep -Seconds 1
$shell.SendKeys(' ')
Start-Sleep -Seconds $Seconds

$take = Get-ChildItem -Path $Dir -Filter 'take-*.wav' | Select-Object -First 1
if (-not $take) {
    Stop-Process -Id $app.Id -Force
    Write-Output 'no take file was created; is an input device present and was Space delivered?'
    exit 2
}
Write-Output ("before kill: {0} has {1} bytes" -f $take.Name, $take.Length)

Stop-Process -Id $app.Id -Force
Start-Sleep -Seconds 1
$take.Refresh()

$stream = [IO.File]::OpenRead($take.FullName)
$head = New-Object byte[] 96
[void]$stream.Read($head, 0, 96)
$stream.Close()
$text = [Text.Encoding]::ASCII.GetString($head)
$at = $text.IndexOf('data')
$declared = [BitConverter]::ToUInt32($head, $at + 4)
Write-Output ("after kill: {0} bytes on disk, header declares {1} bytes of audio" -f $take.Length, $declared)

& $BenchExe --read-wav $take.FullName
