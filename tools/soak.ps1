# Test d'endurance (fuites) : lance Clipr N minutes, échantillonne mémoire
# engagée, working set privé, handles et threads toutes les 30 s, déclenche un
# clip toutes les 5 min, puis affiche la tendance.
#
# Usage : powershell -ExecutionPolicy Bypass -File tools\soak.ps1 [-Minutes 120] [-Csv soak.csv]

param(
    [int]$Minutes = 120,
    [string]$Csv = "$env:TEMP\clipr_soak.csv",
    [string]$Exe = "$PSScriptRoot\..\target\release\clipr.exe"
)

$Exe = (Resolve-Path $Exe).Path
# --quit ci-dessous ferme l'instance unique de Clipr, quelle qu'elle soit :
# refuser de tourner si un autre clipr.exe (build installé de l'utilisateur)
# est lancé, pour ne pas l'arrêter.
$other = @(Get-CimInstance Win32_Process -Filter "Name='clipr.exe'" |
    Where-Object { $_.ExecutablePath -and $_.ExecutablePath -ne $Exe })
if ($other) {
    "Un autre Clipr tourne ($($other[0].ExecutablePath)) : quittez-le d'abord, ce script l'arrêterait."
    exit 1
}
# Clips de test hors de la galerie de l'utilisateur (hérité par Clipr).
$env:CLIPR_OUTPUT_DIR = Join-Path $env:TEMP "Clipr-tests"
& $Exe --quit | Out-Null
Start-Sleep 1
Add-Type -Namespace W -Name K -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);'

$p = Start-Process $Exe -ArgumentList "--background" -PassThru
$start = Get-Date
$rows = @()
while (((Get-Date) - $start).TotalMinutes -lt $Minutes) {
    Start-Sleep 30
    if ($p.HasExited) { Write-Host "Clipr s'est arrêté !"; break }
    $p.Refresh()
    $min = [math]::Round(((Get-Date) - $start).TotalMinutes, 1)
    $pws = (Get-Counter "\Process(clipr)\Working Set - Private").CounterSamples[0].CookedValue
    $row = [pscustomobject]@{
        minute   = $min
        commitMB = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
        wsPrivMB = [math]::Round($pws / 1MB, 1)
        handles  = $p.HandleCount
        threads  = $p.Threads.Count
        cpuSec   = [math]::Round($p.TotalProcessorTime.TotalSeconds, 1)
    }
    $rows += $row
    $row | Export-Csv $Csv -Append -NoTypeInformation
    if ([int]($min * 2) % 10 -eq 0) {
        [W.K]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [W.K]::keybd_event(0x79, 0, 0, [UIntPtr]::Zero)
        [W.K]::keybd_event(0x79, 0, 2, [UIntPtr]::Zero); [W.K]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    }
}
& $Exe --quit | Out-Null

# Tendance après la 2e minute (buffer plein) : pente par heure.
$steady = $rows | Where-Object { $_.minute -ge 2 }
if ($steady.Count -ge 2) {
    $a = $steady[0]; $b = $steady[-1]; $h = ($b.minute - $a.minute) / 60
    "Durée stable : {0:N1} min" -f ($b.minute - $a.minute)
    "Commit   : {0} -> {1} Mo  ({2:N1} Mo/h)" -f $a.commitMB, $b.commitMB, (($b.commitMB - $a.commitMB) / $h)
    "WS privé : {0} -> {1} Mo" -f $a.wsPrivMB, $b.wsPrivMB
    "Handles  : {0} -> {1}" -f $a.handles, $b.handles
    "Threads  : {0} -> {1}" -f $a.threads, $b.threads
    "CPU moyen: {0:N2} % de la machine" -f (($b.cpuSec - $a.cpuSec) / (($b.minute - $a.minute) * 60 * [Environment]::ProcessorCount) * 100)
}
"Détail : $Csv"
