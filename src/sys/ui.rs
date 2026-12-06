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
/// arrive d'autres, ou qu'un de `handles` soit signalé ; renvoie `(continuer, indice du handle signalé)` (`continuer` faux sur WM_QUIT). Pour un
/// événement auto-reset, l'attente le consomme : l'appelant doit traiter
/// l'indice renvoyé.
pub fn pump_messages_or(timeout: Duration, handles: &[windows::Win32::Foundation::HANDLE]) -> (bool, Option<usize>) {
    let mut msg = MSG::default();
    // SAFETY: boucle de messages standard sur le thread propriétaire des fenêtres.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return (false, None);
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let r = MsgWaitForMultipleObjects(
            (!handles.is_empty()).then_some(handles),
            false,
            timeout.as_millis() as u32,
            QS_ALLINPUT,
        );
        let i = r.0.wrapping_sub(windows::Win32::Foundation::WAIT_OBJECT_0.0) as usize;
        (true, (i < handles.len()).then_some(i))
    }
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};

    #[test]
    fn wakes_on_signaled_handle() {
        // SAFETY: événements anonymes créés et fermés ici.
        unsafe {
            let a = CreateEventW(None, false, false, None).unwrap();
            let b = CreateEventW(None, false, false, None).unwrap();
            let t = Instant::now();
            assert_eq!(super::pump_messages_or(Duration::from_millis(30), &[a, b]), (true, None));
            assert!(t.elapsed() >= Duration::from_millis(25));

            SetEvent(b).unwrap();
            let t = Instant::now();
            assert_eq!(super::pump_messages_or(Duration::from_secs(5), &[a, b]), (true, Some(1)));
            assert!(t.elapsed() < Duration::from_secs(1));
            // Auto-reset : consommé par l'attente.
            assert_eq!(super::pump_messages_or(Duration::from_millis(1), &[a, b]), (true, None));
            let _ = (CloseHandle(a), CloseHandle(b));
        }
    }
}
