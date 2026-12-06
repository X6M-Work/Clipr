# Compare la mémoire de l'enregistreur entre deux builds de Clipr (ancien /
# nouveau), sans toucher à l'instance en cours d'utilisation.
#
# Usage :
#   powershell -ExecutionPolicy Bypass -File tools\ramcompare.ps1 `
#       [-Old dist\Clipr-0.2.0\clipr.exe] [-New target\release\clipr.exe] [-Seconds 60] [-Rounds 2]
#
# Chaque passage lance une copie de l'exécutable en `--save-test` (capture,
# encodeur, son système, tampon de rejeu) et relève sa mémoire toutes les
# 0,5 s, puis l'arrête AVANT la sauvegarde : aucun clip, aucune notification,
# aucun bip. Les copies et relevés vont dans %TEMP%\Clipr-tests\ramcompare,
# supprimé à la fin. Passages alternés (ancien, nouveau, ...) pour lisser les
# variations ; le nouveau est aussi mesuré avec le tampon sur disque.
#
# Le résultat dépend de ce qui est à l'écran : un bureau immobile encode très
# peu (surtout avec le nouveau build, cadence variable), un jeu remplit le
# tampon à plein débit.

param(
    [string]$Old,
    [string]$New = (Join-Path $PSScriptRoot '..\target\release\clipr.exe'),
    [int]$Seconds = 60,
    [int]$Rounds = 2
)
$ErrorActionPreference = 'Stop'

if (-not $Old) {
    $Old = Get-ChildItem (Join-Path $PSScriptRoot '..\dist') -Directory -Filter 'Clipr-*' -ErrorAction SilentlyContinue |
        Sort-Object Name | Select-Object -Last 1 | ForEach-Object { Join-Path $_.FullName 'clipr.exe' }
}
foreach ($exe in @($Old, $New)) {
    if (-not $exe -or -not (Test-Path $exe)) { throw "Exécutable introuvable : $exe" }
}

# Les anciens builds lisent le micro dans la configuration de l'utilisateur
# (le nouveau `--save-test` le coupe toujours) : pas de passage « ancien » si
# le micro y est activé.
$cfg = Join-Path $env:APPDATA 'Clipr\config.toml'
$micOn = (Test-Path $cfg) -and (Select-String -Path $cfg -Pattern '^\s*microphone\s*=\s*true' -Quiet)
if ($micOn) {
    Write-Warning "microphone = true dans $cfg : l'ancien build ouvrirait le micro, il n'est pas mesuré."
}

$work = Join-Path $env:TEMP 'Clipr-tests\ramcompare'
New-Item -ItemType Directory -Force $work | Out-Null
Copy-Item $Old (Join-Path $work 'clipr-old.exe') -Force
Copy-Item $New (Join-Path $work 'clipr-new.exe') -Force

function Measure-Run([string]$Exe, [string]$Label, [bool]$ReplayDisk) {
    if ($ReplayDisk) { $env:CLIPR_REPLAY_DISK = '1' } else { Remove-Item Env:CLIPR_REPLAY_DISK -ErrorAction SilentlyContinue }
    $log = Join-Path $work "$Label.txt"
    $p = Start-Process -FilePath $Exe -ArgumentList '--save-test', '3600' -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput $log -RedirectStandardError "$log.err"
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $rows = @()
    try {
        while ($clock.Elapsed.TotalSeconds -lt $Seconds -and -not $p.HasExited) {
            Start-Sleep -Milliseconds 500
            $p.Refresh()
            $perf = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess=$($p.Id)"
            if (-not $perf) { continue }
            $rows += [pscustomobject]@{
                T      = $clock.Elapsed.TotalSeconds
                WsPriv = [double]$perf.WorkingSetPrivate / 1MB
                Commit = $p.PrivateMemorySize64 / 1MB
                Cpu    = $p.TotalProcessorTime.TotalSeconds
            }
        }
    } finally {
        Remove-Item Env:CLIPR_REPLAY_DISK -ErrorAction SilentlyContinue
        if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
    }
    if ($rows.Count -lt 4) { throw "$Label : processus arrêté trop tôt (voir $log)" }
    $tail = $rows | Where-Object { $_.T -ge $Seconds - 20 }
    $early = $rows | Where-Object { $_.T -le 6 } | Select-Object -Last 1
    $span = $rows[-1].T - $rows[0].T
    [pscustomobject]@{
        Build          = $Label
        'Mémoire Mo'   = [math]::Round(($tail | Measure-Object WsPriv -Average).Average, 1)
        'Engagée Mo'   = [math]::Round(($tail | Measure-Object Commit -Average).Average, 1)
        'Pic Mo'       = [math]::Round(($rows | Measure-Object WsPriv -Maximum).Maximum, 1)
        'Croissance Mo' = [math]::Round($rows[-1].WsPriv - $early.WsPriv, 1)
        'CPU %'        = [math]::Round(100 * ($rows[-1].Cpu - $rows[0].Cpu) / ($span * [Environment]::ProcessorCount), 2)
    }
}

try {
    $results = for ($r = 1; $r -le $Rounds; $r++) {
        if (-not $micOn) { Measure-Run (Join-Path $work 'clipr-old.exe') "ancien #$r" $false }
        Measure-Run (Join-Path $work 'clipr-new.exe') "nouveau #$r" $false
    }
    $results += Measure-Run (Join-Path $work 'clipr-new.exe') 'nouveau, tampon disque' $true
    "Mémoire = colonne Mémoire du Gestionnaire des tâches (WS privé), moyenne des 20 dernières secondes sur $Seconds s."
    $results | Format-Table -AutoSize
} finally {
    # Un processus tout juste arrêté garde son exécutable quelques instants.
    for ($i = 0; $i -lt 20 -and (Test-Path $work); $i++) {
        Start-Sleep -Milliseconds 250
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
}
