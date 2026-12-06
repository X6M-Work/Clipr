//! Gardes RAII pour COM et Media Foundation.
//!
//! Chaque thread qui touche à COM/WinRT/MF doit appeler `CoInitializeEx`.
//! On utilise l'appartement multithread (MTA) partout sauf sur le thread de
//! l'interface (tray/hotkey) : les objets WGC, D3D11 et MF utilisés ici sont
//! tous « agiles » ou free-threaded, donc aucun marshaling n'est nécessaire.

use anyhow::{Context, Result};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};

/// Initialise COM en MTA pour le thread courant ; désinitialise au `Drop`.
pub struct ComGuard(());

impl ComGuard {
    pub fn init_mta() -> Result<Self> {
        // SAFETY: appel FFI sans pointeur ; doit être équilibré par CoUninitialize
        // sur le même thread, ce que garantit le Drop (le type n'est pas Send).
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("CoInitializeEx(MTA)")?;
        Ok(Self(()))
    }

    /// Appartement monothread (boîtes de dialogue du Shell).
    pub fn init_sta() -> Result<Self> {
        // SAFETY: comme `init_mta`.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .context("CoInitializeEx(STA)")?;
        Ok(Self(()))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: équilibre l'appel réussi de `init_mta` sur ce thread.
        unsafe { CoUninitialize() };
    }
}

/// Démarre Media Foundation pour tout le processus (compté par référence par MF).
pub struct MfGuard(());

impl MfGuard {
    pub fn start() -> Result<Self> {
        // SAFETY: FFI simple ; équilibré par MFShutdown dans Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup")?;
        Ok(Self(()))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: équilibre MFStartup.
        let _ = unsafe { MFShutdown() };
    }
}
