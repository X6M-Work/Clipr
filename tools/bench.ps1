# Mesure de Clipr face au budget : CPU, mémoire (colonne « Mémoire » du
# Gestionnaire des tâches = working set privé), temps de sauvegarde.
#
# Usage :  powershell -ExecutionPolicy Bypass -File tools\bench.ps1 [-Warmup 40] [-Seconds 20] [-Load]
#   -Load : affiche une mire animée bruitée en plein écran (ffplay requis) pour
#           simuler un jeu (débit vidéo maximal). Sans -Load, lancez votre jeu.
# Le script lance clipr.exe (release), attend que le buffer soit plein, mesure,
# appuie sur le raccourci (Alt+F10 par défaut), puis arrête Clipr (--quit).

param(
    [int]$Warmup = 40,
    [int]$Seconds = 20,
    [switch]$Load,
    [string]$Exe = "$PSScriptRoot\..\target\release\clipr.exe"
)

$ErrorActionPreference = "Stop"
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

$ff = $null
if ($Load) {
    $ff = Start-Process ffplay -PassThru -ArgumentList '-v error -an -fs -f lavfi -i "testsrc2=s=1920x1080:r=60,noise=alls=40:allf=t"'
    Start-Sleep 2
}

$p = Start-Process $Exe -ArgumentList "--background" -PassThru
Write-Host "Préchauffage $Warmup s (remplissage du buffer)..."
Start-Sleep $Warmup

$p.Refresh(); $c0 = $p.TotalProcessorTime; $t0 = Get-Date
$ws = @(); $commit = @()
for ($i = 0; $i -lt [math]::Max(1, [int]($Seconds / 5)); $i++) {
    Start-Sleep 5
    # Lecture par PID : le compteur « Process(clipr) » est ambigu quand la
    # fenêtre (--ui) tourne aussi, et son nom dépend de la langue de Windows.
    $perf = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess=$($p.Id)"
    $ws += [math]::Round([double]$perf.WorkingSetPrivate / 1MB, 1)
    $commit += [math]::Round([double]$perf.PrivateBytes / 1MB, 1)
}
$p.Refresh(); $c1 = $p.TotalProcessorTime; $t1 = Get-Date
$cores = [Environment]::ProcessorCount
$cpu = ($c1 - $c0).TotalSeconds / (($t1 - $t0).TotalSeconds * $cores) * 100

# Raccourci Alt+F10 simulé (intercepté par Clipr, n'atteint pas l'appli au premier plan).
Add-Type -Namespace W -Name K -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);'
[W.K]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [W.K]::keybd_event(0x79, 0, 0, [UIntPtr]::Zero)
[W.K]::keybd_event(0x79, 0, 2, [UIntPtr]::Zero); [W.K]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
Start-Sleep 3

& $Exe --quit | Out-Null
$p.WaitForExit(10000) | Out-Null
if ($ff) { Stop-Process $ff -ErrorAction SilentlyContinue }

"CPU moyen      : {0:N2} % de la machine ({1} cœurs logiques)  [budget < 3 %]" -f $cpu, $cores
"Mémoire (WS privé) : {0} Mo  [budget < 150 Mo]" -f ($ws -join " / ")
"Mémoire engagée    : {0} Mo" -f ($commit -join " / ")
Get-Content "$env:APPDATA\Clipr\clipr.log" -Tail 40 -Encoding utf8 |
    Select-String "temps de muxage|clip enregistré|arrêt du pipeline vidéo" |
    ForEach-Object { "  " + $_.Line.Substring([Math]::Min(28, $_.Line.Length)) }
