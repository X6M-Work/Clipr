//! Limite de stockage : au-delà de `max_storage_gb`, les clips les plus
//! anciens partent à la Corbeille (récupérables). Seuls les fichiers nommés
//! par Clipr (`<Préfixe>_AAAA-MM-JJ_HH-MM-SS*.mp4`) sont concernés ; le clip
//! qui vient d'être écrit et les favoris (★) ne sont jamais supprimés.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Vrai si le nom suit le schéma de Clipr : `…_AAAA-MM-JJ_HH-MM-SS…mp4`.
pub fn is_clipr_clip(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".mp4") && has_clipr_stamp(name)
}

/// Média (mp4, png, gif) nommé par Clipr : horodatage `_AAAA-MM-JJ_HH-MM-SS`.
pub fn has_clipr_stamp(name: &str) -> bool {
    let ext = std::path::Path::new(name).extension().and_then(|x| x.to_str()).unwrap_or_default();
    if !(ext.eq_ignore_ascii_case("mp4") || crate::paths::is_image_ext(ext)) {
        return false;
    }
    let b = name.as_bytes();
    // Motif « _DDDD-DD-DD_DD-DD-DD » n'importe où dans le nom.
    const PAT: &[u8] = b"_0000-00-00_00-00-00";
    b.windows(PAT.len()).any(|w| {
        w.iter().zip(PAT).all(|(&c, &p)| if p == b'0' { c.is_ascii_digit() } else { c == p })
    })
}

pub struct Entry {
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
}

/// Clips à retirer (du plus ancien au plus récent) pour revenir sous `limit`
/// octets, sans jamais toucher `keep`.
pub fn select(mut files: Vec<Entry>, limit: u64, keep: &Path) -> Vec<PathBuf> {
    let mut total: u64 = files.iter().map(|e| e.size).sum();
    if total <= limit {
        return Vec::new();
    }
    files.sort_by_key(|e| e.modified);
    let mut out = Vec::new();
    for e in files {
        if total <= limit {
            break;
        }
        if e.path == keep {
            continue;
        }
        total -= e.size;
        out.push(e.path);
    }
    out
}

/// Applique les limites au dossier des clips : taille (`limit_gb`) et âge
/// (`max_age_days`), 0 = sans limite.
pub fn enforce(dir: &Path, limit_gb: u32, max_age_days: u32, keep: &Path) {
    if limit_gb == 0 && max_age_days == 0 {
        return;
    }
    let max_age = (max_age_days > 0).then(|| std::time::Duration::from_secs(u64::from(max_age_days) * 86_400));
    for p in plan(dir, limit_gb as u64 * 1_000_000_000, max_age, SystemTime::now(), keep) {
        match crate::sys::shell::recycle(&p) {
            Ok(()) => tracing::info!(path = %p.display(), "nettoyage automatique : clip mis à la Corbeille"),
            Err(e) => {
                tracing::warn!("nettoyage automatique : {e:#}");
                return;
            }
        }
    }
}

/// Clips du dossier à retirer (sans rien supprimer) : clips Clipr hors
/// favoris, d'abord ceux plus vieux que `max_age`, puis les plus anciens
/// jusqu'à revenir sous `limit` octets (0 = sans limite de taille).
fn plan(dir: &Path, limit: u64, max_age: Option<std::time::Duration>, now: SystemTime, keep: &Path) -> Vec<PathBuf> {
    // Racine et sous-dossiers de jeu (option « un dossier par jeu »).
    let files: Vec<Entry> = crate::paths::media_files(dir)
        .into_iter()
        .filter(|(p, _)| p.file_name().and_then(|n| n.to_str()).is_some_and(is_clipr_clip))
        .map(|(path, m)| Entry { path, size: m.len(), modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH) })
        .collect();
    let too_old = |e: &Entry| e.path != keep && max_age.is_some_and(|a| now.duration_since(e.modified).is_ok_and(|d| d > a));
    // Cas courant (sous la limite, rien de trop vieux) : rien à trier ni à
    // vérifier. Lire l'étoile ouvre un flux NTFS par clip, donc seulement
    // quand il faut vraiment libérer de la place.
    let over = limit > 0 && files.iter().map(|e| e.size).sum::<u64>() > limit;
    if !over && !files.iter().any(too_old) {
        return Vec::new();
    }
    let mut fav_bytes = 0u64;
    let (mut old, rest): (Vec<Entry>, Vec<Entry>) = files
        .into_iter()
        .filter(|e| {
            if crate::favorites::is_favorite(&e.path) {
                fav_bytes = fav_bytes.saturating_add(e.size);
                false
            } else {
                true
            }
        })
        .partition(too_old);
    old.sort_by_key(|e| e.modified);
    let mut out: Vec<PathBuf> = old.into_iter().map(|e| e.path).collect();
    if limit > 0 {
        out.extend(select(rest, limit.saturating_sub(fav_bytes), keep));
    }
    out
}

/// Fichiers partiels de Clipr (clips, exports, captures, GIF). Le spool d'une
/// session (`….part` sans extension média) n'en fait pas partie : il sert à
/// la récupération après plantage.
const PART_SUFFIXES: [&str; 4] = [".mp4.part", ".png.part", ".jpg.part", ".gif.part"];

/// Supprime les fichiers partiels laissés par un arrêt brutal pendant une
/// écriture, dans le dossier des clips et ses dossiers de jeu. Seuls ceux de
/// plus d'une heure sont visés : une écriture en cours (autre processus)
/// n'est jamais touchée.
pub fn remove_stale_parts(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
    let subdirs = entries.iter().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path());
    let nested: Vec<std::fs::DirEntry> = subdirs.filter_map(|d| std::fs::read_dir(d).ok()).flat_map(|rd| rd.flatten()).collect();
    let hour = std::time::Duration::from_secs(3600);
    entries
        .iter()
        .chain(&nested)
        .filter(|e| e.file_name().to_str().is_some_and(|n| PART_SUFFIXES.iter().any(|s| n.ends_with(s))))
        .filter(|e| e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d > hour)))
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn names() {
        assert!(is_clipr_clip("Clipr_2026-12-01_21-04-12.mp4"));
        assert!(is_clipr_clip("VALORANT_2026-12-01_21-04-12_2.mp4"));
        assert!(is_clipr_clip("Clipr_2026-12-01_21-04-12_extrait.MP4"));
        assert!(!is_clipr_clip("vacances.mp4"));
        assert!(!is_clipr_clip("Clipr_2026-12-01_21-04-12.mkv"));
    }

    #[test]
    fn oldest_first_keeps_current() {
        let t = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let e = |n: &str, size, s| Entry { path: PathBuf::from(n), size, modified: t(s) };
        let files = vec![e("c", 40, 3), e("a", 40, 1), e("b", 40, 2), e("new", 40, 0)];
        // 160 octets pour une limite de 90 : retirer a puis b ; « new » protégé.
        assert_eq!(select(files, 90, Path::new("new")), vec![PathBuf::from("a"), PathBuf::from("b")]);
        assert!(select(vec![e("a", 10, 1)], 90, Path::new("x")).is_empty());
    }

    #[test]
    fn plan_on_disk_skips_favorites_and_foreign_files() {
        let dir = std::env::temp_dir().join(format!("clipr-ret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str, secs: u64| {
            let p = dir.join(name);
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + secs);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            p
        };
        let oldest = mk("Clipr_2026-01-01_00-00-00.mp4", 0);
        let fav = mk("Clipr_2026-01-01_00-00-01.mp4", 1);
        let mid = mk("Clipr_2026-01-01_00-00-02.mp4", 2);
        let _mine = mk("vacances.mp4", 3);
        let new = mk("Clipr_2026-01-01_00-00-04.mp4", 4);
        crate::favorites::set_favorite(&fav, true).unwrap();
        // 3 clips comptés (300 o), limite 150 : retirer les 2 plus anciens hors favori.
        let now = SystemTime::now();
        assert_eq!(plan(&dir, 150, None, now, &new), vec![oldest.clone(), mid.clone()]);
        assert!(plan(&dir, 1000, None, now, &new).is_empty());
        // Âge : tout est « vieux » sauf le clip protégé et le favori.
        let day = Some(Duration::from_secs(86_400));
        assert_eq!(plan(&dir, 0, day, now, &new), vec![oldest.clone(), mid.clone()]);
        // Âge + taille : le vieux d'abord, puis la taille sur le reste.
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + s);
        let age = Some(Duration::from_secs(1));
        assert_eq!(plan(&dir, 0, age, t(2), &new), vec![oldest.clone()]);
        assert_eq!(plan(&dir, 150, age, t(2), &mid), vec![oldest.clone(), new.clone()]);
        assert!(plan(&dir, 0, day, t(4), &new).is_empty(), "rien d'assez vieux");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_parts_removed_fresh_kept() {
        let dir = std::env::temp_dir().join(format!("clipr-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("VALORANT");
        std::fs::create_dir_all(&game).unwrap();
        let old = dir.join("Clipr_a.mp4.part");
        let fresh = dir.join("Clipr_b.mp4.part");
        let clip = dir.join("Clipr_c.mp4");
        let old_gif = game.join("VALORANT_d.gif.part");
        let spool = dir.join("CliprSession-1-2.part");
        for p in [&old, &fresh, &clip, &old_gif, &spool] {
            std::fs::write(p, b"x").unwrap();
        }
        let t = SystemTime::now() - std::time::Duration::from_secs(7200);
        for p in [&old, &clip, &old_gif, &spool] {
            std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        }
        assert_eq!(remove_stale_parts(&dir), 2);
        assert!(!old.exists() && !old_gif.exists(), "partiels anciens, aussi dans un dossier de jeu");
        assert!(fresh.exists() && clip.exists() && spool.exists(), "récents, clips et spool de session gardés");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_counts_favorite_bytes_toward_limit() {
        let dir = std::env::temp_dir().join(format!("clipr-retfav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fav = dir.join("Clipr_2026-01-01_00-00-01.mp4");
        let old = dir.join("Clipr_2026-01-01_00-00-02.mp4");
        let keep = dir.join("Clipr_2026-01-01_00-00-03.mp4");
        std::fs::write(&fav, vec![0u8; 100]).unwrap();
        std::fs::write(&old, vec![0u8; 50]).unwrap();
        std::fs::write(&keep, vec![0u8; 100]).unwrap();
        crate::favorites::set_favorite(&fav, true).unwrap();
        assert_eq!(plan(&dir, 150, None, SystemTime::now(), &keep), vec![old]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
