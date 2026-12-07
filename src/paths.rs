//! Emplacements sur disque : dossiers connus Windows et noms de fichiers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::core::GUID;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_RoamingAppData, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

pub fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: `id` est un GUID valide ; la chaîne renvoyée est allouée par le
    // shell et libérée avec CoTaskMemFree après copie.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).context("SHGetKnownFolderPath")?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(PathBuf::from(s?))
    }
}

/// %APPDATA%\Clipr (créé si absent).
pub fn app_dir() -> Result<PathBuf> {
    let dir = known_folder(&FOLDERID_RoamingAppData)?.join("Clipr");
    std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    Ok(dir)
}

/// %USERPROFILE%\Videos\Clipr par défaut.
pub fn default_output_dir() -> PathBuf {
    known_folder(&FOLDERID_Videos)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos"))
        .join("Clipr")
}

/// Dossier où écrire : `preferred` s'il existe ou peut être créé, sinon
/// `fallback` (clé USB débranchée, lecteur réseau absent…) pour ne pas
/// perdre l'enregistrement. Erreur si aucun des deux n'est utilisable.
pub fn usable_dir(preferred: &Path, fallback: &Path) -> std::io::Result<PathBuf> {
    match std::fs::create_dir_all(preferred) {
        Ok(()) => Ok(preferred.to_path_buf()),
        Err(e) if preferred == fallback => Err(e),
        Err(e) => {
            tracing::warn!(dir = %preferred.display(), "dossier des clips indisponible ({e}) : repli sur {}", fallback.display());
            std::fs::create_dir_all(fallback).map(|()| fallback.to_path_buf()).map_err(|_| e)
        }
    }
}

/// Dossier d'un enregistrement : `root\<jeu>` si `per_game` (nom de jeu tiré
/// du préfixe, sans `_Session`), sinon `root`. Les enregistrements sans jeu
/// (préfixe « Clipr ») restent à la racine.
pub fn game_dir(root: &Path, prefix: &str, per_game: bool) -> PathBuf {
    if !per_game {
        return root.to_path_buf();
    }
    let game = prefix
        .strip_suffix("_Session_Recovered")
        .or_else(|| prefix.strip_suffix("_Session"))
        .unwrap_or(prefix);
    let clean: String = game
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control())
        .collect();
    let clean = clean.trim().trim_end_matches('.');
    if clean.is_empty() || clean.eq_ignore_ascii_case("Clipr") {
        root.to_path_buf()
    } else {
        root.join(clean)
    }
}

/// Préfixe d'un nom horodaté par Clipr : `VALORANT` pour
/// `VALORANT_2026-01-01_00-00-00_trim.mp4`, `None` sans horodatage.
pub fn stamp_prefix(name: &str) -> Option<&str> {
    const PAT: &[u8] = b"_0000-00-00_00-00-00";
    let b = name.as_bytes();
    let i = b
        .windows(PAT.len())
        .position(|w| w.iter().zip(PAT).all(|(&c, &p)| if p == b'0' { c.is_ascii_digit() } else { c == p }))?;
    name.get(..i)
}

/// Range dans `root\<jeu>` les enregistrements Clipr restés à la racine
/// (sans jeu, préfixe « Clipr » : laissés en place). Renvoie le nombre de
/// fichiers déplacés et la première erreur rencontrée.
pub fn organize_by_game(root: &Path) -> (usize, Option<std::io::Error>) {
    let Ok(rd) = std::fs::read_dir(root) else { return (0, None) };
    let (mut moved, mut err) = (0, None);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !e.metadata().is_ok_and(|m| m.is_file()) || !crate::retention::has_clipr_stamp(&name) {
            continue;
        }
        let Some(prefix) = stamp_prefix(&name) else { continue };
        let dir = game_dir(root, prefix, true);
        if dir == root {
            continue;
        }
        match std::fs::create_dir_all(&dir).and_then(|()| move_into(&e.path(), &dir)) {
            Ok(_) => moved += 1,
            Err(x) => {
                err.get_or_insert(x);
            }
        }
    }
    (moved, err)
}

/// Fichiers médias du dossier des clips : ceux de la racine, plus les
/// enregistrements Clipr (nom horodaté) rangés dans ses sous-dossiers. Dans un
/// dossier de jeu de Clipr (`<racine>\VALORANT` contenant des
/// `VALORANT_<date>…`), tous les médias sont listés, y compris les clips
/// renommés qui ont perdu leur horodatage. Ce dossier est marqué d'un flux
/// NTFS (`VALORANT:clipr.games`) pour le rester même quand plus aucun clip
/// n'y porte d'horodatage ; les autres sous-dossiers ne montrent que les
/// fichiers horodatés, pour laisser de côté les vidéos sans rapport.
pub fn media_files(root: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        if m.is_file() {
            out.push((e.path(), m));
        } else if m.is_dir() && !e.file_name().to_string_lossy().starts_with('.') {
            let dir = e.path();
            let Ok(sub) = std::fs::read_dir(&dir) else { continue };
            let files: Vec<_> = sub.flatten().filter_map(|f| Some((f.path(), f.metadata().ok()?))).collect();
            let game = is_game_folder(root, &dir, &files);
            for (p, m) in files {
                if m.is_file() && (is_stamped(&p) || game && is_media(&p)) {
                    out.push((p, m));
                }
            }
        }
    }
    out
}

fn is_stamped(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(crate::retention::has_clipr_stamp)
}

/// Dossier de jeu créé par Clipr (voir `media_files`) : marqué, ou contenant
/// un enregistrement de ce jeu (il est alors marqué au passage).
fn is_game_folder(root: &Path, dir: &Path, files: &[(PathBuf, std::fs::Metadata)]) -> bool {
    if std::fs::metadata(game_mark(dir)).is_ok() {
        return true;
    }
    let own = files.iter().any(|(p, _)| {
        let prefix = p.file_name().and_then(|n| n.to_str()).and_then(stamp_prefix);
        is_stamped(p) && prefix.is_some_and(|pre| game_dir(root, pre, true) == dir)
    });
    if own {
        // Best effort : sans NTFS (clé exFAT), seule la règle de l'horodatage s'applique.
        let _ = std::fs::write(game_mark(dir), b"1");
    }
    own
}

/// Inverse de `organize_by_game` (option « One subfolder per game »
/// désactivée) : les vidéos et captures des dossiers de jeu de Clipr
/// reviennent à la racine (renommées en cas de doublon) ; un dossier vidé est
/// supprimé. Les autres sous-dossiers ne sont pas touchés.
pub fn flatten_game_folders(root: &Path) -> (usize, Option<std::io::Error>) {
    let Ok(rd) = std::fs::read_dir(root) else { return (0, None) };
    let (mut moved, mut err) = (0, None);
    for e in rd.flatten() {
        if !e.metadata().is_ok_and(|m| m.is_dir()) || e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let dir = e.path();
        let Ok(sub) = std::fs::read_dir(&dir) else { continue };
        let files: Vec<_> = sub.flatten().filter_map(|f| Some((f.path(), f.metadata().ok()?))).collect();
        if !is_game_folder(root, &dir, &files) {
            continue;
        }
        for (p, m) in &files {
            if m.is_file() && is_media(p) {
                match move_into(p, root) {
                    Ok(_) => moved += 1,
                    Err(x) => {
                        err.get_or_insert(x);
                    }
                }
            }
        }
        // Échoue sans rien faire s'il reste des fichiers (autres que des médias).
        let _ = std::fs::remove_dir(&dir);
    }
    (moved, err)
}

fn game_mark(dir: &Path) -> PathBuf {
    let mut s = dir.as_os_str().to_owned();
    s.push(":clipr.games");
    PathBuf::from(s)
}

/// Extension d'image affichée par la bibliothèque (captures, GIF, recadrages).
pub fn is_image_ext(ext: &str) -> bool {
    ["png", "jpg", "jpeg", "gif"].iter().any(|m| ext.eq_ignore_ascii_case(m))
}

/// Chemin d'une image (voir [`is_image_ext`]).
pub fn is_image_path(p: &Path) -> bool {
    p.extension().and_then(|x| x.to_str()).is_some_and(is_image_ext)
}

pub fn is_media(p: &Path) -> bool {
    p.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp4") || is_image_ext(x))
}

/// Jeu reconnu par l'enregistreur (dans %APPDATA%\Clipr), affiché par la
/// fenêtre : les deux processus ne partagent sinon que des événements nommés.
const CURRENT_GAME: &str = "current-game.txt";

/// Écrit (ou efface, avec `None`) le jeu reconnu par l'enregistreur.
pub fn write_current_game(app_dir: &Path, game: Option<&str>) {
    let p = app_dir.join(CURRENT_GAME);
    let r = match game {
        Some(g) => std::fs::write(&p, g),
        None => std::fs::remove_file(&p).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    if let Err(e) = r {
        tracing::debug!("jeu courant : {e}");
    }
}

/// Jeu reconnu par l'enregistreur, s'il y en a un.
pub fn read_current_game(app_dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(app_dir.join(CURRENT_GAME)).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Fichier à ouvrir transmis à la fenêtre déjà ouverte (`clipr <fichier>`) :
/// le chemin est écrit ici, puis l'événement « ouvrir » est signalé.
const OPEN_REQUEST: &str = "open-request.txt";

/// Au-delà, une demande d'ouverture est ignorée (fenêtre fermée entre-temps).
const OPEN_REQUEST_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Demande à la fenêtre ouverte d'afficher `file`.
pub fn write_open_request(app_dir: &Path, file: &Path) -> bool {
    std::fs::write(app_dir.join(OPEN_REQUEST), file.to_string_lossy().as_bytes())
        .inspect_err(|e| tracing::debug!("demande d'ouverture : {e}"))
        .is_ok()
}

/// Reprend (et efface) la demande d'ouverture si elle est récente.
pub fn take_open_request(app_dir: &Path) -> Option<PathBuf> {
    let p = app_dir.join(OPEN_REQUEST);
    let fresh = std::fs::metadata(&p).ok()?.modified().ok()?.elapsed().is_ok_and(|age| age < OPEN_REQUEST_TTL);
    let text = std::fs::read_to_string(&p).ok();
    let _ = std::fs::remove_file(&p);
    let s = text?;
    let s = s.trim();
    (fresh && !s.is_empty()).then(|| PathBuf::from(s))
}

/// Liste (dans %APPDATA%\Clipr) des fichiers enregistrés dans le dossier de
/// repli : l'interface propose ensuite de les ramener dans le dossier des clips.
const FALLBACK_LIST: &str = "fallback-saves.txt";

/// Note un fichier écrit dans le dossier de repli.
pub fn note_fallback_save(app_dir: &Path, file: &Path) {
    use std::io::Write;
    let r = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(app_dir.join(FALLBACK_LIST))
        .and_then(|mut f| writeln!(f, "{}", file.display()));
    if let Err(e) = r {
        tracing::warn!("liste des enregistrements de repli : {e}");
    }
}

/// Fichiers notés par `note_fallback_save` qui existent encore.
pub fn fallback_saves(app_dir: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(app_dir.join(FALLBACK_LIST)).unwrap_or_default();
    let mut out: Vec<PathBuf> = text.lines().filter(|l| !l.trim().is_empty()).map(PathBuf::from).filter(|p| p.is_file()).collect();
    out.dedup();
    out
}

pub fn clear_fallback_saves(app_dir: &Path) {
    let _ = std::fs::remove_file(app_dir.join(FALLBACK_LIST));
}

/// Renomme un clip dans son dossier en gardant son extension ; `new` est le
/// nom sans extension. Le favori et les liens mémorisés (flux NTFS) suivent.
/// Changer seulement la casse (`ace` → `Ace`) est permis.
pub fn rename_media(path: &Path, new: &str) -> Result<PathBuf, String> {
    let new = new.trim();
    if new.is_empty() || new.ends_with('.') || new.chars().any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c)) {
        return Err(r#"Invalid name (forbidden characters: \ / : * ? " < > |)"#.into());
    }
    let stem = new.split('.').next().unwrap_or(new).trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(format!("\"{new}\" is reserved by Windows"));
    }
    let file = match path.extension() {
        Some(ext) => format!("{new}.{}", ext.to_string_lossy()),
        None => new.to_string(),
    };
    let dst = path.with_file_name(file);
    if dst == path {
        return Ok(dst);
    }
    let same_file = dst.as_os_str().to_string_lossy().to_lowercase() == path.as_os_str().to_string_lossy().to_lowercase();
    if !same_file && dst.exists() {
        return Err("A clip with that name already exists".into());
    }
    std::fs::rename(path, &dst).map_err(|e| format!("Rename failed: {e}"))?;
    Ok(dst)
}

/// Déplace `file` dans `dir` (copie puis suppression si autre volume) ;
/// renvoie le nouveau chemin. Le favori (flux NTFS) suit le fichier.
pub fn move_into(file: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("clip.mp4");
    let dst = unique_path(dir, name);
    if std::fs::rename(file, &dst).is_err() {
        std::fs::copy(file, &dst)?;
        std::fs::remove_file(file)?;
    }
    Ok(dst)
}

/// Dossier des fichiers produits par les modes de test (`--save-test`,
/// `--encode-test`…) et par les scripts de mesure : `CLIPR_OUTPUT_DIR` s'il
/// est défini, sinon %TEMP%\Clipr-tests — jamais la galerie de l'utilisateur.
/// Segments du replay sur disque (supprimés par Windows à leur fermeture).
pub fn replay_disk_dir() -> PathBuf {
    std::env::temp_dir().join("Clipr-replay")
}

pub fn test_output_dir() -> PathBuf {
    let dir = std::env::var_os("CLIPR_OUTPUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("Clipr-tests"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// <Préfixe>_YYYY-MM-DD_HH-MM-SS.mp4 (heure locale), préfixe « Clipr » par défaut.
/// `dir/name`, ou `dir/<stem>_N.<ext>` si le nom est déjà pris (deux clips dans la même seconde).
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "mp4"));
    (2..1000).map(|i| dir.join(format!("{stem}_{i}.{ext}"))).find(|p| !p.exists()).unwrap_or(first)
}

pub fn clip_file_name(prefix: &str) -> String {
    // SAFETY: FFI sans pointeur, renvoie une structure par valeur.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{prefix}_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Dossier des caches imposé (`--ui-probe` : tout dans le dossier d'essai,
/// sans toucher au cache des vrais clips).
static CACHE_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn set_cache_root(dir: PathBuf) {
    let _ = CACHE_ROOT.set(dir);
}

/// %LOCALAPPDATA%\Clipr\thumbs : cache des miniatures (recréé si effacé).
pub fn thumb_cache_dir() -> PathBuf {
    let dir = match CACHE_ROOT.get() {
        Some(root) => root.join("thumbs"),
        None => known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("Clipr")
            .join("thumbs"),
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_request_is_taken_once() {
        let dir = std::env::temp_dir().join(format!("clipr-openreq-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(super::take_open_request(&dir), None);
        let file = std::path::Path::new(r"D:\Clips\Game 2026-12-06.mp4");
        assert!(super::write_open_request(&dir, file));
        assert_eq!(super::take_open_request(&dir).as_deref(), Some(file));
        assert_eq!(super::take_open_request(&dir), None);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn usable_dir_falls_back_when_folder_is_gone() {
        let fb = std::env::temp_dir().join(format!("clipr-fallback-{}", std::process::id()));
        let ok = std::env::temp_dir();
        assert_eq!(super::usable_dir(&ok, &fb).unwrap(), ok);
        let gone = std::path::Path::new(r"Q:\missing-drive\Clipr");
        assert_eq!(super::usable_dir(gone, &fb).unwrap(), fb);
        assert!(super::usable_dir(gone, gone).is_err());
        let _ = std::fs::remove_dir(&fb);
    }

    #[test]
    fn per_game_folders() {
        let root = std::path::Path::new(r"C:\Clips");
        assert_eq!(super::game_dir(root, "VALORANT", false), root);
        assert_eq!(super::game_dir(root, "VALORANT", true), root.join("VALORANT"));
        assert_eq!(super::game_dir(root, "VALORANT_Session", true), root.join("VALORANT"));
        assert_eq!(super::game_dir(root, "Clipr", true), root);
        assert_eq!(super::game_dir(root, "Clipr_Session", true), root);
        assert_eq!(super::game_dir(root, "Bad:Name?. ", true), root.join("BadName"));
    }

    #[test]
    fn existing_clips_are_sorted_into_game_folders() {
        assert_eq!(super::stamp_prefix("VALORANT_2026-01-01_00-00-00_trim.mp4"), Some("VALORANT"));
        assert_eq!(super::stamp_prefix("vacances.mp4"), None);
        let root = std::env::temp_dir().join(format!("clipr-org-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for n in [
            "VALORANT_2026-01-01_00-00-00.mp4",
            "VALORANT_Session_Recovered_2026-01-01_00-00-01.mp4",
            "Minecraft_2026-01-01_00-00-02.png",
            "Clipr_2026-01-01_00-00-03.mp4",
            "vacances.mp4",
        ] {
            std::fs::write(root.join(n), b"x").unwrap();
        }
        let (moved, err) = super::organize_by_game(&root);
        assert!(err.is_none());
        assert_eq!(moved, 3);
        assert!(root.join("VALORANT").join("VALORANT_2026-01-01_00-00-00.mp4").is_file());
        assert!(root.join("VALORANT").join("VALORANT_Session_Recovered_2026-01-01_00-00-01.mp4").is_file());
        assert!(root.join("Minecraft").join("Minecraft_2026-01-01_00-00-02.png").is_file());
        assert!(root.join("Clipr_2026-01-01_00-00-03.mp4").is_file() && root.join("vacances.mp4").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn media_files_include_stamped_files_in_game_folders() {
        let root = std::env::temp_dir().join(format!("clipr-media-{}", std::process::id()));
        let game = root.join("VALORANT");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        let other = root.join("Best of");
        std::fs::create_dir_all(&other).unwrap();
        for p in [
            root.join("vacances.mp4"),
            game.join("VALORANT_2026-01-01_00-00-00.mp4"),
            game.join("VALORANT_2026-01-01_00-00-01.png"),
            game.join("ace.mp4"),
            game.join("notes.txt"),
            other.join("VALORANT_2026-01-02_00-00-00.mp4"),
            other.join("film.mp4"),
            root.join(".cache").join("Clipr_2026-01-01_00-00-00.mp4"),
        ] {
            std::fs::write(p, b"x").unwrap();
        }
        let names = |root: &std::path::Path| {
            let mut n: Vec<String> =
                super::media_files(root).iter().map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
            n.sort();
            n
        };
        // Dossier de jeu : clips renommés compris ; autre dossier : horodatés seulement.
        let all = [
            "VALORANT_2026-01-01_00-00-00.mp4",
            "VALORANT_2026-01-01_00-00-01.png",
            "VALORANT_2026-01-02_00-00-00.mp4",
            "ace.mp4",
            "vacances.mp4",
        ];
        assert_eq!(names(&root), all);
        // Le dossier reste reconnu une fois tous ses clips renommés.
        std::fs::rename(game.join("VALORANT_2026-01-01_00-00-00.mp4"), game.join("clutch.mp4")).unwrap();
        std::fs::remove_file(game.join("VALORANT_2026-01-01_00-00-01.png")).unwrap();
        assert_eq!(names(&root), ["VALORANT_2026-01-02_00-00-00.mp4", "ace.mp4", "clutch.mp4", "vacances.mp4"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_media_keeps_extension_and_star() {
        let dir = std::env::temp_dir().join(format!("clipr-ren-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("Clipr_2026-01-01_00-00-00.mp4");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(dir.join("taken.mp4"), b"y").unwrap();
        crate::favorites::set_favorite(&a, true).unwrap();
        for bad in ["", "  ", "a/b", "a:b", "what?", "end.", "con", "NUL.txt", "com3"] {
            assert!(super::rename_media(&a, bad).is_err(), "{bad:?}");
        }
        assert!(super::rename_media(&a, "taken").unwrap_err().contains("already exists"));
        let b = super::rename_media(&a, " ace ").unwrap();
        assert_eq!(b, dir.join("ace.mp4"));
        assert!(!a.exists() && crate::favorites::is_favorite(&b));
        // Casse seule : même fichier, pas « déjà existant ».
        let c = super::rename_media(&b, "Ace").unwrap();
        assert_eq!(c.file_name().unwrap(), "Ace.mp4");
        assert_eq!(super::rename_media(&c, "Ace").unwrap(), c);
        let png = dir.join("shot.png");
        std::fs::write(&png, b"z").unwrap();
        assert_eq!(super::rename_media(&png, "best.shot").unwrap(), dir.join("best.shot.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_folders_are_flattened_back() {
        let root = std::env::temp_dir().join(format!("clipr-flat-{}", std::process::id()));
        let (val, cs, other) = (root.join("VALORANT"), root.join("CS2"), root.join("Best of"));
        for d in [&val, &cs, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        for p in [
            val.join("VALORANT_2026-01-01_00-00-00.mp4"),
            val.join("ace.mp4"),
            val.join("notes.txt"),
            cs.join("CS2_2026-01-01_00-00-00.png"),
            other.join("VALORANT_2026-01-02_00-00-00.mp4"),
            root.join("ace.mp4"),
        ] {
            std::fs::write(p, b"x").unwrap();
        }
        let (n, err) = super::flatten_game_folders(&root);
        assert!(err.is_none());
        assert_eq!(n, 3);
        assert!(root.join("VALORANT_2026-01-01_00-00-00.mp4").is_file());
        assert!(root.join("CS2_2026-01-01_00-00-00.png").is_file());
        assert!(root.join("ace.mp4").is_file() && root.join("ace_2.mp4").is_file(), "doublon renommé");
        assert!(val.join("notes.txt").is_file(), "dossier gardé : il reste un fichier");
        assert!(!cs.exists(), "dossier vidé supprimé");
        assert!(other.join("VALORANT_2026-01-02_00-00-00.mp4").is_file(), "autre dossier intact");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn current_game_file() {
        let dir = std::env::temp_dir().join(format!("clipr-curgame-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(super::read_current_game(&dir), None);
        super::write_current_game(&dir, Some("VALORANT"));
        assert_eq!(super::read_current_game(&dir).as_deref(), Some("VALORANT"));
        super::write_current_game(&dir, None);
        super::write_current_game(&dir, None);
        assert_eq!(super::read_current_game(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_saves_are_listed_and_moved() {
        let root = std::env::temp_dir().join(format!("clipr-fbl-{}", std::process::id()));
        let (app, fb, out) = (root.join("app"), root.join("fb"), root.join("out"));
        for d in [&app, &fb, &out] {
            std::fs::create_dir_all(d).unwrap();
        }
        let a = fb.join("Clipr_2026-01-01_00-00-00.mp4");
        std::fs::write(&a, b"x").unwrap();
        super::note_fallback_save(&app, &a);
        super::note_fallback_save(&app, &fb.join("gone.mp4"));
        assert_eq!(super::fallback_saves(&app), vec![a.clone()], "fichiers disparus ignorés");
        let moved = super::move_into(&a, &out).unwrap();
        assert_eq!(moved, out.join("Clipr_2026-01-01_00-00-00.mp4"));
        assert!(moved.is_file() && !a.exists());
        assert!(super::fallback_saves(&app).is_empty());
        super::clear_fallback_saves(&app);
        assert!(!app.join("fallback-saves.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
