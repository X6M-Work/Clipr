# Construit une version distribuable : tests, compilation optimisée, puis
# dist\Clipr-<version>.zip (clipr.exe + LISEZMOI.txt + NOUVEAUTES.md). Aucun installateur :
# Clipr est portable (paramètres dans %APPDATA%\Clipr, rien d'autre sur disque).
# Usage : powershell -ExecutionPolicy Bypass -File tools\package.ps1 [-SkipTests]
param([switch]$SkipTests)
$ErrorActionPreference = "Stop"
$root = Resolve-Path "$PSScriptRoot\.."
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
    if (-not $SkipTests) {
        cargo test --release --quiet
        if ($LASTEXITCODE -ne 0) { throw "tests en échec" }
    }
    cargo build --release --quiet
    if ($LASTEXITCODE -ne 0) { throw "compilation en échec" }

    $stage = Join-Path $root "dist\Clipr-$version"
    if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
    New-Item -ItemType Directory -Force $stage | Out-Null
    Copy-Item target\release\clipr.exe $stage
    Copy-Item CHANGELOG.md (Join-Path $stage "NOUVEAUTES.md")
    @"
Clipr $version — enregistreur de clips de jeu pour Windows 10/11

1. Placez clipr.exe où vous voulez (ex. dans Documents\Clipr) et lancez-le.
2. Alt+F10 en jeu enregistre les 30 dernières secondes dans Vidéos\Clipr.
   Alt+F11 : capture d'écran (PNG) au même endroit.
   Si un raccourci est déjà pris (ex. overlay NVIDIA), changez-le dans Paramètres.
3. Paramètres : démarrage avec Windows, menu Démarrer, raccourcis, qualité,
   limite d'espace disque, micro (volume, coupure du bruit)…

Désinstaller : Paramètres > décocher « démarrage » et « menu Démarrer »,
quitter Clipr (icône de notification > Quitter), supprimer clipr.exe et
%APPDATA%\Clipr (configuration et journal).

Aucune connexion réseau, aucun compte, aucune télémétrie.
"@ | Set-Content -Encoding utf8 (Join-Path $stage "LISEZMOI.txt")

    $zip = Join-Path $root "dist\Clipr-$version.zip"
    if (Test-Path $zip) { Remove-Item $zip -Force }
    Compress-Archive -Path "$stage\*" -DestinationPath $zip
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash
    "{0}  ({1:N1} Mo)`nSHA-256 : {2}" -f $zip, ((Get-Item $zip).Length / 1MB), $hash
}
finally {
    Pop-Location
}
