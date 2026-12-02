//! Clips favoris, protégés du nettoyage automatique (`max_storage_gb`).
//!
//! La marque est un flux NTFS secondaire du fichier (`clip.mp4:clipr.favorite`) :
//! elle suit le clip quand on le renomme ou le déplace sur le même disque, sans
//! fichier d'index à tenir à jour ni partagé entre processus. Écrire un flux
//! change la date de modification du fichier : on la restaure, car la galerie
//! trie et met en cache les miniatures selon cette date.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

fn stream(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(":clipr.favorite");
    PathBuf::from(s)
}

pub fn is_favorite(path: &Path) -> bool {
    std::fs::metadata(stream(path)).is_ok()
}

pub fn set_favorite(path: &Path, on: bool) -> Result<()> {
    if on == is_favorite(path) {
        return Ok(());
    }
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).context("lecture du clip")?;
    if on {
        std::fs::write(stream(path), b"1").context("marquage du favori (disque NTFS requis)")?;
    } else {
        std::fs::remove_file(stream(path)).context("retrait du favori")?;
    }
    // Ouverture en écriture sans troncature, uniquement pour la date.
    std::fs::File::options().write(true).open(path)?.set_modified(modified)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_keeps_date_and_follows_rename() {
        let dir = std::env::temp_dir().join(format!("clipr-fav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("Clipr_2026-01-01_00-00-00.mp4");
        std::fs::write(&a, b"video").unwrap();
        let before = std::fs::metadata(&a).unwrap().modified().unwrap();

        assert!(!is_favorite(&a));
        set_favorite(&a, true).unwrap();
        assert!(is_favorite(&a));
        assert_eq!(std::fs::metadata(&a).unwrap().modified().unwrap(), before);
        assert_eq!(std::fs::read(&a).unwrap(), b"video");

        let b = dir.join("renommé.mp4");
        std::fs::rename(&a, &b).unwrap();
        assert!(is_favorite(&b));
        set_favorite(&b, false).unwrap();
        assert!(!is_favorite(&b));
        assert_eq!(std::fs::metadata(&b).unwrap().modified().unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
