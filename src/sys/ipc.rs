//! Communication entre l'interface (`clipr --ui`) et l'enregistreur (processus
//! en arrière-plan) par événements nommés du noyau : aucune socket, aucun
//! fichier, rien qui sorte de la session Windows de l'utilisateur.

use anyhow::Result;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, OpenMutexW, ResetEvent, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    SYNCHRONIZATION_SYNCHRONIZE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Quit,
    Reload,
    TogglePause,
    SaveClip,
    ToggleMic,
    ToggleRecord,
    Bookmark,
    SaveShortClip,
}

const CMDS: [(Cmd, PCWSTR); 8] = [
    (Cmd::Quit, w!("Local\\Clipr.Quit")),
    (Cmd::Reload, w!("Local\\Clipr.Reload")),
    (Cmd::TogglePause, w!("Local\\Clipr.TogglePause")),
    (Cmd::SaveClip, w!("Local\\Clipr.SaveClip")),
    (Cmd::ToggleMic, w!("Local\\Clipr.ToggleMic")),
    (Cmd::ToggleRecord, w!("Local\\Clipr.ToggleRecord")),
    (Cmd::Bookmark, w!("Local\\Clipr.Bookmark")),
    (Cmd::SaveShortClip, w!("Local\\Clipr.SaveShortClip")),
];
/// État « raccourci global refusé par Windows » (pris par une autre appli).
const HOTKEY_FAILED: PCWSTR = w!("Local\\Clipr.HotkeyFailed");
const PAUSED: PCWSTR = w!("Local\\Clipr.Paused");
/// État « enregistrement de session complète en cours ».
const RECORDING: PCWSTR = w!("Local\\Clipr.Recording");
/// Interface → « ouvre le dernier clip » (demandé depuis l'icône).
#[cfg(not(test))]
const UI_OPEN_LATEST: PCWSTR = w!("Local\\Clipr.UiOpenLatest");
// Nom distinct en test : ne doit pas piloter une interface réellement ouverte.
#[cfg(test)]
const UI_OPEN_LATEST: PCWSTR = w!("Local\\Clipr.Test.UiOpenLatest");
const INSTANCE: PCWSTR = w!("Local\\Clipr.SingleInstance");

/// Côté enregistreur : crée les événements et les interroge.
pub struct Server {
    cmds: Vec<(Cmd, HANDLE)>,
    paused: HANDLE,
    recording: HANDLE,
    hotkey_failed: HANDLE,
}

impl Server {
    pub fn new() -> Result<Self> {
        let mut cmds = Vec::new();
        // SAFETY: FFI ; handles fermés dans Drop.
        unsafe {
            for (c, name) in CMDS {
                cmds.push((c, CreateEventW(None, false, false, name)?)); // auto-reset
            }
            let paused = CreateEventW(None, true, false, PAUSED)?; // manuel = état
            let recording = CreateEventW(None, true, false, RECORDING)?;
            let hotkey_failed = CreateEventW(None, true, false, HOTKEY_FAILED)?;
            Ok(Self { cmds, paused, recording, hotkey_failed })
        }
    }

    /// Handles des commandes, dans l'ordre de `cmd_at` (attente groupée).
    pub fn handles(&self) -> Vec<HANDLE> {
        self.cmds.iter().map(|c| c.1).collect()
    }

    pub fn cmd_at(&self, i: usize) -> Option<Cmd> {
        self.cmds.get(i).map(|c| c.0)
    }

    pub fn poll(&self) -> Vec<Cmd> {
        self.cmds
            .iter()
            // SAFETY: handles valides ; attente non bloquante.
            .filter(|(_, h)| unsafe { WaitForSingleObject(*h, 0) } == WAIT_OBJECT_0)
            .map(|(c, _)| *c)
            .collect()
    }

    /// Publie l'échec (ou la réussite) de l'enregistrement du raccourci.
    pub fn set_hotkey_failed(&self, failed: bool) {
        // SAFETY: handle valide.
        let _ = unsafe { if failed { SetEvent(self.hotkey_failed) } else { ResetEvent(self.hotkey_failed) } };
    }

    /// Publie l'état pause/enregistrement pour l'interface.
    pub fn set_paused(&self, paused: bool) {
        // SAFETY: handle valide.
        let _ = unsafe { if paused { SetEvent(self.paused) } else { ResetEvent(self.paused) } };
    }

    /// Publie l'état « enregistrement de session complète » pour l'interface.
    pub fn set_recording(&self, on: bool) {
        // SAFETY: handle valide.
        let _ = unsafe { if on { SetEvent(self.recording) } else { ResetEvent(self.recording) } };
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // SAFETY: handles possédés.
        unsafe {
            for (_, h) in &self.cmds {
                let _ = CloseHandle(*h);
            }
            let _ = CloseHandle(self.paused);
            let _ = CloseHandle(self.recording);
            let _ = CloseHandle(self.hotkey_failed);
        }
    }
}

/// Côté interface (ou `--quit`) : envoie une commande à l'enregistreur.
/// Faux si l'enregistreur ne tourne pas.
pub fn send(cmd: Cmd) -> bool {
    let Some((_, name)) = CMDS.iter().find(|(c, _)| *c == cmd) else { return false };
    set_named(*name)
}

/// Demande à l'interface ouverte d'afficher le dernier clip ; faux si elle
/// n'est pas ouverte.
pub fn ask_ui_open_latest() -> bool {
    set_named(UI_OPEN_LATEST)
}

/// Boîte de réception de l'interface.
pub struct UiInbox(HANDLE);

impl UiInbox {
    pub fn new() -> Option<Self> {
        // SAFETY: FFI ; handle fermé dans Drop.
        unsafe { CreateEventW(None, false, false, UI_OPEN_LATEST) }.ok().map(Self)
    }

    pub fn open_latest_requested(&self) -> bool {
        // SAFETY: handle valide ; attente non bloquante (auto-reset).
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for UiInbox {
    fn drop(&mut self) {
        // SAFETY: handle possédé.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn set_named(name: PCWSTR) -> bool {
    // SAFETY: FFI ; handle temporaire fermé aussitôt.
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, name) {
            Ok(h) => {
                let ok = SetEvent(h).is_ok();
                let _ = CloseHandle(h);
                ok
            }
            Err(_) => false,
        }
    }
}

pub fn recorder_running() -> bool {
    // SAFETY: FFI ; handle temporaire fermé aussitôt.
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, INSTANCE) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

pub fn recorder_paused() -> bool {
    is_set(PAUSED)
}

pub fn recorder_recording() -> bool {
    is_set(RECORDING)
}

/// Vrai si l'enregistreur n'a pas pu réserver son raccourci global.
pub fn recorder_hotkey_failed() -> bool {
    is_set(HOTKEY_FAILED)
}

fn is_set(name: PCWSTR) -> bool {
    // SAFETY: FFI ; handle temporaire fermé aussitôt.
    unsafe {
        match OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, name) {
            Ok(h) => {
                let set = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(h);
                set
            }
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_inbox_roundtrip() {
        let inbox = UiInbox::new().expect("événement");
        assert!(!inbox.open_latest_requested());
        assert!(ask_ui_open_latest());
        assert!(inbox.open_latest_requested());
        // Auto-reset : consommé une seule fois.
        assert!(!inbox.open_latest_requested());
        drop(inbox);
        assert!(!ask_ui_open_latest(), "plus d'interface : la demande doit échouer");
    }
}
