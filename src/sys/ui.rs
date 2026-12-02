//! Boucle de messages Win32 et instance unique.

use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT, SW_SHOWNORMAL, WM_QUIT,
};

/// Traite les messages en attente puis attend jusqu'à `timeout` qu'il en
/// arrive d'autres. Renvoie `false` sur WM_QUIT.
pub fn pump_messages(timeout: Duration) -> bool {
    let mut msg = MSG::default();
    // SAFETY: boucle de messages standard sur le thread propriétaire des fenêtres.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        MsgWaitForMultipleObjects(None, false, timeout.as_millis() as u32, QS_ALLINPUT);
    }
    true
}

/// Vrai si aucune autre instance de Clipr ne tourne (mutex nommé de session).
pub fn single_instance() -> bool {
    // SAFETY: FFI ; le handle est volontairement conservé jusqu'à la fin du
    // processus (le système le ferme à la sortie).
    unsafe {
        match CreateMutexW(None, true, w!("Local\\Clipr.SingleInstance")) {
            Ok(_) => GetLastError() != ERROR_ALREADY_EXISTS,
            Err(_) => true,
        }
    }
}

/// Ouvre un dossier dans l'Explorateur.
pub fn shell_open(path: &std::path::Path) {
    shell_exec(w!("open"), path, windows::core::PCWSTR::null());
}

fn shell_exec(verb: windows::core::PCWSTR, path: &std::path::Path, params: windows::core::PCWSTR) {
    let p: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: chaînes terminées par 0 vivant pendant l'appel.
    unsafe {
        ShellExecuteW(None, verb, windows::core::PCWSTR(p.as_ptr()), params, windows::core::PCWSTR::null(), SW_SHOWNORMAL);
    }
}
