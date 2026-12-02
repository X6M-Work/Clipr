# Clipr

Enregistreur de clips de jeu ultra-léger pour Windows 11 : garde en mémoire les
N dernières secondes (vidéo H.264 QuickSync + son système AAC) et les écrit en
MP4 sur un raccourci clavier. Pas de réseau, pas de compte, pas de télémétrie.

## Utilisation

```powershell
cargo build --release
.\target\release\clipr.exe
```

Version à partager : `powershell -ExecutionPolicy Bypass -File tools\package.ps1`
→ `dist\Clipr-<version>.zip` (exe portable + LISEZMOI + nouveautés, ~2,8 Mo, empreinte SHA-256 affichée).
Historique des versions : [CHANGELOG.md](CHANGELOG.md).

- **Double-clic sur `clipr.exe`** : démarre l'enregistreur (s'il ne tourne pas) et ouvre l'interface.
- **Alt+F10** (en jeu) : enregistre les 30 dernières secondes dans
  `%USERPROFILE%\Videos\Clipr\Clipr_AAAA-MM-JJ_HH-MM-SS.mp4` (un bip confirme ; le son
  d'erreur de Windows signale un clip non enregistré : pause, disque plein, dossier inaccessible).
- **Alt+F11** : capture d'écran PNG pleine résolution à côté des clips (~50 ms, en
  arrière-plan ; fonctionne aussi sur un écran immobile : dernière image WGC gardée).
- **Raccourci déjà pris** (ex. Alt+F10 = Instant Replay de NVIDIA) : l'interface et le menu de
  l'icône le signalent ; changez-le dans Paramètres (nouvelle tentative à chaque enregistrement).
- **Icône de notification** : clic gauche = ouvrir Clipr ; clic droit = menu (dernier clip, clip, capture d'écran, pause, micro, dossier, quitter).
- `clipr.exe --background` : enregistreur seul (utilisé par le démarrage automatique).
- `clipr.exe --ui [clip.mp4]` : interface seule, éventuellement sur un clip.
- `clipr.exe --quit` : arrête proprement l'enregistreur.
- Journal : `%APPDATA%\Clipr\clipr.log` (niveau via `CLIPR_LOG=debug`).

### Interface

| Page | Contenu |
|---|---|
| **Clips** | galerie groupée par jour (miniature, durée, heure, taille ; captures d'écran incluses), recherche, filtres par jeu et ★ Favoris, sélection multiple (Ctrl+clic, Ctrl+A : copier tous les fichiers d'un coup ou Corbeille), clic droit : lire / copier / Explorateur / favori / Corbeille (la marque favori est un flux NTFS du fichier : elle suit les renommages) ; notification à chaque nouveau clip |
| **Lecteur** | lecture avec son (moteur vidéo de Windows, décodage matériel), barre de temps, volume, **découpe sans réencodage** (I / O ou poignées, export en ~50 ms ; vidéos d'autres logiciels avec images B : extrait réencodé par le GPU au débit de la source, ~1 s), renommer, **copier le fichier** (Ctrl+V dans Discord), **🗜 Compresser** en 10 / 25 / 50 / 100 Mo (réencode le clip ou l'extrait sous la taille choisie puis le copie, annulable ; jamais plus gros que la source, simple copie s'il tient déjà ; 10 Mo = limite Discord gratuite : 30 s 1080p60 → 9,4 Mo en 540p30 en ~5 s, extrait de 10 s gardé en 1080p60), ouvrir, supprimer (Corbeille) |
| **Image** | visionneuse des captures d'écran : ajustée à la fenêtre, ← / → entre captures, copier (Ctrl+C), favori (F), Explorateur, Corbeille (Suppr), Échap |
| **Paramètres** | durée, fps, écran, résolution, débit, préréglages Économe / Équilibré / Haute qualité, son système / micro, leurs volumes et la porte de bruit du micro, qualité audio, raccourcis clip et capture d'écran (saisis au clavier), dossier, limite d'espace, nom d'après le jeu, bip, démarrage avec Windows, raccourci du menu Démarrer (recherche Windows ; démarrage auto et raccourci suivent l'exe s'il est déplacé) ; appliqués à chaud |
| **Barre latérale** | état de l'enregistreur (actif / pause / arrêté), boutons Clip, Pause, Démarrer, micro activé/coupé (cliquable) ; alerte si le raccourci est pris par une autre application |

Raccourcis du lecteur : Espace/K lecture, ←/→ (J/L) ±5 s, I/O début/fin de l'extrait, F favori, Ctrl+C copier le fichier, Suppr, Échap.

L'interface est un **processus séparé** (egui + OpenGL, pas de navigateur) : elle
n'existe que fenêtre ouverte et rend toute sa mémoire en se fermant ; l'enregistreur
n'est jamais ralenti par elle. Les deux communiquent par événements nommés Windows.

| Processus | CPU | Mémoire (Gestionnaire) |
|---|---|---|
| Enregistreur (1080p60, buffer plein) | 0,6-1,6 % (selon l'animation de l'image) | 20-57 Mo |
| Interface, galerie au repos | ~0 % | ~40 Mo |
| Interface, lecture d'un clip 1080p | ~1 % (13 % d'un cœur) | ~160 Mo (décodeur matériel) |
| Interface fermée | 0 | 0 |

### Configuration — `%APPDATA%\Clipr\config.toml`

| Clé | Défaut | Rôle |
|---|---|---|
| `buffer_seconds` | 30 | durée gardée en mémoire (5-300) |
| `fps` | 60 | 30 ou 60 |
| `monitor` | `""` | écran capturé (ex. `'\\.\DISPLAY2'`, liste : `clipr.exe --monitors`) ; vide = principal |
| `output_height` | 0 | hauteur encodée (0 = résolution de l'écran ; réduction par le GPU, jamais d'agrandissement — sauf `CLIPR_ALLOW_UPSCALE=1`, pour les mesures) |
| `video_bitrate_kbps` | 12000 | débit moyen (VBR plafonné à 1,5×) |
| `hotkey` | `"Alt+F10"` | ex. `"Ctrl+Shift+S"` |
| `screenshot_hotkey` | `"Alt+F11"` | capture d'écran PNG ; `""` = désactivé |
| `mic_hotkey` | `""` | activer/couper le micro en jeu (bip différent selon l'état), ex. `"Ctrl+Alt+M"` |
| `output_dir` | Vidéos\Clipr | dossier des clips |
| `system_audio` | true | son du système (loopback) |
| `microphone` | false | micro par défaut mixé dans la piste |
| `audio_bitrate_kbps` | 160 | 96 / 128 / 160 / 192 |
| `separate_mic_track` | false | 2e piste audio « micro seul » (désactivée par défaut dans les lecteurs, importée par DaVinci/Premiere) ; le mixage reste la 1re piste ; conservée par la découpe |
| `mic_noise_gate` | false | porte de bruit sur le micro : coupe clavier et souffle entre les phrases (ouverture −40 dBFS, maintien 250 ms, rampes anti-clic) |
| `system_volume` / `mic_volume` | 100 | volume de chaque source dans le clip, en % (0-300) ; appliqué sans couper la capture |
| `sound_on_save` | true | bip de confirmation |
| `name_by_game` | false | nommer les clips d'après le jeu au premier plan (`VALORANT_2026-12-01_21-04-12.mp4`) ; filtre par jeu dans la galerie |
| `max_storage_gb` | 0 | taille max du dossier en Go (0 = illimité) ; au-delà, les clips Clipr les plus anciens partent à la Corbeille après chaque enregistrement (le clip qui vient d'être écrit, les favoris ★ et les fichiers non nommés par Clipr ne sont jamais touchés ni comptés) |

Modifiable depuis la page Paramètres (appliqué à chaud : seul ce qui a changé
redémarre ; le buffer vidéo est conservé si seuls l'audio ou la durée changent).

## Architecture

```
 Thread principal : boucle de messages Win32 ── tray-icon, global-hotkey, --quit
        │ Save                                          ┌──── Ring buffer (Mutex) ────┐
        ▼                                               │ paquets H.264 / AAC déjà    │
 WGC FrameArrived (pool système, 2 buffers)             │ encodés, Arc<[u8]>, QPC     │
   └ VideoProcessorBlt BGRA→NV12 (GPU) → « dernière »   │ GOP entiers, débute sur IDR │
 clipr-video : minuterie 60 Hz → MFT H.264 QuickSync ──►│                             │
   (async, événements NeedInput/HaveOutput)             │                             │
 clipr-audio : WASAPI loopback (+micro) toutes 10 ms    │                             │
   → mixeur sur ligne de temps QPC → MFT AAC ──────────►│                             │
                                                        └──────────────┬──────────────┘
                                     snapshot (clone des Arc, ~0,2 ms) │
                                                                       ▼
                                   clipr-mux : muxer MP4 Rust → .mp4.part → renommage
```

- **Zéro copie CPU** : un seul `ID3D11Device` (multithread protégé) partagé par
  WGC, le video processor et le MFT (via `IMFDXGIDeviceManager`). Les textures
  NV12 viennent d'un `IMFVideoSampleAllocatorEx` : une texture ne revient dans le
  pool qu'une fois relâchée par l'encodeur, sans synchronisation manuelle.
- **Cadence fixe** : WGC ne livre une frame que si l'écran change ; le thread
  vidéo soumet une image à chaque tick (copie GPU de la précédente si besoin),
  donc GOP = 60 images = 1 s exactement et chaque clip commence sur une IDR.
- **Synchro A/V** : `SystemRelativeTime` (WGC) et la position QPC de WASAPI sont
  sur la même horloge ; l'audio est mixé sur une ligne de temps indexée par QPC,
  les trous (aucun son joué) deviennent du silence. En loopback, WASAPI date le son
  à l'instant où le *périphérique* le jouera (casque sans fil : +10 à +40 ms) ;
  Clipr estime ce retard (avance maximale des horodatages sur leur lecture) et le
  retranche, pour dater le son au moment où le jeu l'émet.
- **MP4** : muxer maison (~450 lignes, safe) plutôt que le Sink Writer MF :
  tout est déjà en RAM, on écrit `moov` avant `mdat` (faststart) en deux passes,
  avec un contrôle exact des horodatages et de l'edit list audio, sans COM.
- **Unsafe** : uniquement dans `src/sys/` (interop Windows), chaque bloc commenté.
- **Ressources de l'exe** : icône (16 à 256 px, même dessin que l'icône de
  notification), informations de version et manifeste (DPI par écran, chemins
  longs) écrits par `build.rs` directement au format `.res` et passés à
  l'éditeur de liens MSVC : ni `rc.exe` ni crate.

| Crate | Pourquoi |
|---|---|
| `windows` | WGC, D3D11, Media Foundation, WASAPI, Win32 (features minimales) |
| `global-hotkey`, `tray-icon` | imposées ; partagent la boucle de messages du thread principal |
| `serde` + `toml` | configuration |
| `tracing` + `tracing-subscriber` | journal fichier (sans `env-filter` ni `tracing-appender`) |
| `anyhow` | erreurs applicatives |
| `eframe` (egui, rendu `glow` seul) | interface native légère, rendu OpenGL seul (ni wgpu ni accesskit) ; Segoe UI / Segoe UI Symbol lues dans Windows, police egui intégrée en secours |
| `bytemuck` | réinterprétation sans copie des images vidéo (déjà présent via egui) |
| `windows-core` | requis par la macro `#[implement]` (rappel COM du lecteur) |

Écartées : `windows-capture` (impose son propre device D3D11, incompatible avec
le zéro copie), `chrono`/`dirs` (API Windows directes), `crossbeam`, crate `mp4`.

## Tests et mesures

```powershell
cargo test                                   # ring buffer, mixeur, AVCC, muxer MP4, config, AAC
.\target\release\clipr.exe --capture-test 10  # étape 2 : FPS capturés
.\target\release\clipr.exe --encode-test 10   # étape 3 : .h264 brut + GOP/SPS/PPS
.\target\release\clipr.exe --save-test 10     # étape 4-5 : MP4 sans raccourci
.\target\release\clipr.exe --loopback-test 5  # diagnostic audio (WAV brut)
.\target\release\clipr.exe --mic-test 5
.\target\release\clipr.exe --aac-test         # délai d'amorçage AAC (mesuré : 0)
.\target\release\clipr.exe --verify Clipr_xxx.mp4  # décodage complet par Media Foundation (= lecteur Windows)
.\target\release\clipr.exe --sync-test 8   # mire flash + bip jouée par Clipr ; puis : python tools\avsync.py <clip>
.\target\release\clipr.exe --trim clip.mp4 12 18   # découpe sans réencodage en ligne de commande
.\target\release\clipr.exe --compress clip.mp4 10 [début fin]   # réencodage matériel sous 10 Mo
.\target\release\clipr.exe --monitors             # écrans disponibles (clé monitor)
powershell -ExecutionPolicy Bypass -File tools\bench.ps1 -Load   # budget CPU/RAM/sauvegarde
powershell -ExecutionPolicy Bypass -File tools\soak.ps1 -Minutes 120  # fuites
python tools\avsync.py --make mire.mp4 ; python tools\avsync.py Clipr_xxx.mp4  # synchro A/V
```

Les modes de test et les scripts écrivent dans `%TEMP%\Clipr-tests` (ou
`CLIPR_OUTPUT_DIR`), jamais dans la galerie.

Vérifier un clip : `ffprobe -show_streams Clipr_xxx.mp4`, lecteur Windows, VLC.

Pour mesurer à la main : Gestionnaire des tâches → Détails → colonnes « Processeur »,
« Mémoire (plage de travail privée active) » et « Validation » ; onglet
Performances → GPU → moteurs « Video Encode » / « Video Processing ».
L'impact sur un jeu se mesure avec PresentMon (FPS avec/sans Clipr).

### Résultats (i5-1334U, Iris Xe, écran 1280×720 @ 120 Hz, encodage forcé en 1080p60 via `CLIPR_ALLOW_UPSCALE=1`)

| Critère | Budget | Mesuré |
|---|---|---|
| CPU moyen (1080p60, contenu animé) | < 3 % | **1,3-1,6 %** de la machine |
| RAM (colonne Gestionnaire, buffer 30 s plein) | < 150 Mo | **57 Mo** après le tri unique du working set ; 166 Mo avant (validation : ~230 Mo, surtout pilote Intel + MFT) |
| Sauvegarde 30 s (48 Mo) | < 1 s | **44-81 ms** (snapshot 0,2-0,4 ms) |
| Lecture | WMP / VLC | H.264 High + AAC-LC ; décodage complet sans erreur par Media Foundation (`--verify`) et ffmpeg (moteur de VLC) |
| Synchro A/V | < 50 ms | **+3 à +22 ms** (médiane 5 ms) sur casque sans fil, via `--sync-test` (pas de mesure : 1 image = 16,7 ms) |
| Fuites (2 h) | aucune | **aucune** : handles 516 → 505, threads 10, CPU 1,1 % ; mémoire hors buffer 164 → 172 Mo dans la 1re heure puis plate (169-172 Mo) ; la validation totale varie avec le contenu du buffer (10-22 Mo selon la complexité de l'image) — journal `mémoire` toutes les 10 min |

## Limites connues

- Un seul écran capturé à la fois (choix dans les Paramètres) ; HDR non géré (capture BGRA 8 bits, couleurs délavées) : détecté et signalé dans Paramètres, le journal et `--monitors`.
- Plein écran exclusif « à l'ancienne » : WGC peut renvoyer des images noires
  (la plupart des jeux récents passent par le flip model et fonctionnent).
- Changement de résolution en cours de route : l'image est mise à l'échelle vers
  la taille initiale ; changement d'écran/GPU perdu : le pipeline redémarre seul
  (tentatives espacées jusqu'à 5 min si l'encodeur matériel reste indisponible).
- Encodeur matériel requis (QuickSync ; les autres GPU ne sont pas ciblés).
- Favoris : flux NTFS ; perdus si le clip est copié vers un disque FAT/exFAT ou synchronisé par certains clouds.
