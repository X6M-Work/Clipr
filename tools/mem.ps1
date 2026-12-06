# Relevé CPU / mémoire de chaque processus Clipr déjà lancé, séparément :
# l'enregistreur (arrière-plan) et la fenêtre (--ui) sont deux processus.
#
# Usage :  powershell -ExecutionPolicy Bypass -File tools\mem.ps1 [-Seconds 30]
# Tailles en Mio. « WS privé » = colonne Mémoire du Gestionnaire des tâches ;
# « Engagé » = mémoire privée réservée (inclut ce qu'EmptyWorkingSet a sorti
# de la RAM).

param([int]$Seconds = 30)

$cores = [Environment]::ProcessorCount
$procs = @(Get-CimInstance Win32_Process -Filter "Name='clipr.exe'")
if (-not $procs) { "Aucun processus clipr.exe."; exit 1 }

$t0 = @{}
foreach ($c in $procs) {
    $p = Get-Process -Id $c.ProcessId -ErrorAction SilentlyContinue
    if ($p) { $t0[[int]$c.ProcessId] = @{ Cpu = $p.TotalProcessorTime.TotalSeconds; Start = $p.StartTime } }
}
$clock = [Diagnostics.Stopwatch]::StartNew()
Start-Sleep $Seconds
$elapsed = $clock.Elapsed.TotalSeconds

$rows = foreach ($c in $procs) {
    $id = [int]$c.ProcessId
    $p = Get-Process -Id $id -ErrorAction SilentlyContinue
    $before = $t0[$id]
    if (-not $p -or -not $before -or $p.StartTime -ne $before.Start) { continue }
    $perf = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess=$id"
    [pscustomobject]@{
        PID       = $id
        Rôle      = if ($c.CommandLine -match '(^|\s)--ui(\s|$)') { 'Fenêtre' } else { 'Enregistreur' }
        'CPU %'   = [math]::Round(100 * ($p.TotalProcessorTime.TotalSeconds - $before.Cpu) / ($elapsed * $cores), 2)
        'WS privé' = [math]::Round([double]$perf.WorkingSetPrivate / 1MB, 1)
        'Engagé'  = [math]::Round([double]$perf.PrivateBytes / 1MB, 1)
    }
}
$rows | Format-Table -AutoSize
