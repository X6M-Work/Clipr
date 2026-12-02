//! Emplacements sur disque : dossiers connus Windows et noms de fichiers.

use std::path::PathBuf;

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

/// Dossier des fichiers produits par les modes de test (`--save-test`,
/// `--encode-test`…) et par les scripts de mesure : `CLIPR_OUTPUT_DIR` s'il
/// est défini, sinon %TEMP%\Clipr-tests — jamais la galerie de l'utilisateur.
pub fn test_output_dir() -> PathBuf {
    let dir = std::env::var_os("CLIPR_OUTPUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("Clipr-tests"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// <Préfixe>_YYYY-MM-DD_HH-MM-SS.mp4 (heure locale), préfixe « Clipr » par défaut.
pub fn clip_file_name(prefix: &str) -> String {
    // SAFETY: FFI sans pointeur, renvoie une structure par valeur.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{prefix}_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// %LOCALAPPDATA%\Clipr\thumbs : cache des miniatures (recréé si effacé).
pub fn thumb_cache_dir() -> PathBuf {
    let base = known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("Clipr").join("thumbs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}
