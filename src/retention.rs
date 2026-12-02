//! Limite de stockage : au-delà de `max_storage_gb`, les clips les plus
//! anciens partent à la Corbeille (récupérables). Seuls les fichiers nommés
//! par Clipr (`<Préfixe>_AAAA-MM-JJ_HH-MM-SS*.mp4`) sont concernés ; le clip
//! qui vient d'être écrit et les favoris (★) ne sont jamais supprimés.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Vrai si le nom suit le schéma de Clipr : `…_AAAA-MM-JJ_HH-MM-SS…mp4`.
pub fn is_clipr_clip(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".mp4") {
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

/// Applique la limite au dossier des clips (0 = illimité).
pub fn enforce(dir: &Path, limit_gb: u32, keep: &Path) {
    if limit_gb == 0 {
        return;
    }
    for p in plan(dir, limit_gb as u64 * 1_000_000_000, keep) {
        match crate::sys::shell::recycle(&p) {
            Ok(()) => tracing::info!(path = %p.display(), "limite de stockage : clip mis à la Corbeille"),
            Err(e) => {
                tracing::warn!("limite de stockage : {e:#}");
                return;
            }
        }
    }
}

/// Clips du dossier à retirer pour revenir sous `limit` octets (sans rien
/// supprimer) : clips Clipr hors favoris, du plus ancien au plus récent.
fn plan(dir: &Path, limit: u64, keep: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let files: Vec<Entry> = rd
        .flatten()
        .filter(|d| d.file_name().to_str().is_some_and(is_clipr_clip))
        .filter(|d| !crate::favorites::is_favorite(&d.path()))
        .filter_map(|d| {
            let m = d.metadata().ok()?;
            m.is_file().then(|| Entry { path: d.path(), size: m.len(), modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH) })
        })
        .collect();
    select(files, limit, keep)
}

/// Supprime les fichiers partiels (`.mp4.part`, `.png.part`) laissés par un
/// arrêt brutal pendant une écriture. Seuls ceux de plus d'une heure sont
/// visés : une écriture en cours (autre processus) n'est jamais touchée.
pub fn remove_stale_parts(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let hour = std::time::Duration::from_secs(3600);
    rd.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".mp4.part") || n.ends_with(".png.part")))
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
        assert_eq!(plan(&dir, 150, &new), vec![oldest.clone(), mid.clone()]);
        assert!(plan(&dir, 1000, &new).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_parts_removed_fresh_kept() {
        let dir = std::env::temp_dir().join(format!("clipr-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("Clipr_a.mp4.part");
        let fresh = dir.join("Clipr_b.mp4.part");
        let clip = dir.join("Clipr_c.mp4");
        for p in [&old, &fresh, &clip] {
            std::fs::write(p, b"x").unwrap();
        }
        let t = SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(t).unwrap();
        std::fs::File::options().write(true).open(&clip).unwrap().set_modified(t).unwrap();
        assert_eq!(remove_stale_parts(&dir), 1);
        assert!(!old.exists() && fresh.exists() && clip.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
