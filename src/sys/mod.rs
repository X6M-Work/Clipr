//! Toute l'interop Windows (COM, D3D11, WGC, Media Foundation, WASAPI) et donc
//! tout le code `unsafe` de l'application vit dans ce module.

pub mod aac;
pub mod audio;
pub mod capture;
pub mod com;
pub mod convert;
pub mod d3d;
pub mod game;
pub mod gif;
#[allow(non_upper_case_globals)]
pub mod h264;
pub mod ipc;
pub mod mf;
pub mod overlay;
pub mod player;
pub mod ptt;
pub mod screenshot;
pub mod shell;
pub mod synctest;
pub mod thumb;
pub mod timer;
pub mod transcode;
pub mod ui;
pub mod upload;
pub mod verify;
pub mod video;
pub mod wasapi;

/// Enveloppe permettant de déplacer/partager une interface COM entre threads.
///
/// windows-rs ne marque pas `Send`/`Sync` les interfaces dont il ne peut pas
/// prouver l'agilité. On ne l'utilise que pour des objets réellement
/// free-threaded : le device D3D11 (protégé par `SetMultithreadProtected`),
/// son enveloppe WinRT `IDirect3DDevice`, les objets du video processor et les
/// objets Media Foundation (MTA).
pub struct Agile<T>(pub T);
// SAFETY: voir le commentaire du type ; restreint aux objets listés.
unsafe impl<T> Send for Agile<T> {}
// SAFETY: idem.
unsafe impl<T> Sync for Agile<T> {}

/// Bip système discret (confirmation d'enregistrement d'un clip).
pub fn beep() {
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::UI::WindowsAndMessaging::MB_OK;
    // SAFETY: FFI simple, asynchrone.
    let _ = unsafe { MessageBeep(MB_OK) };
}
/// Son distinct (« exclamation ») : micro coupé.
pub fn beep_off() {
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::UI::WindowsAndMessaging::MB_ICONEXCLAMATION;
    // SAFETY: FFI simple, asynchrone.
    let _ = unsafe { MessageBeep(MB_ICONEXCLAMATION) };
}

/// Son d'erreur système (clip non enregistré).
pub fn beep_error() {
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::UI::WindowsAndMessaging::MB_ICONHAND;
    // SAFETY: FFI simple, asynchrone.
    let _ = unsafe { MessageBeep(MB_ICONHAND) };
}
pub use ui::{pump_messages, shell_open, single_instance};

/// Temps CPU (noyau + utilisateur) consommé par le thread courant, en ms.
pub fn thread_cpu_ms() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: pseudo-handle du thread courant, pointeurs de sortie valides.
    if unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) }.is_err() {
        return 0;
    }
    let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) / 10_000;
    f(k) + f(u)
}

/// Mémoire du processus en octets : (validation privée, working set).
pub fn process_memory() -> (usize, usize) {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: la structure EX commence par PROCESS_MEMORY_COUNTERS ; `cb`
    // annonce sa taille réelle, l'API remplit alors aussi PrivateUsage.
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb)
    };
    if ok.as_bool() { (c.PrivateUsage, c.WorkingSetSize) } else { (0, 0) }
}

/// Retire du working set les pages qui ne servent plus (initialisation du
/// pilote graphique, du MFT, tables de démarrage…). Les pages réellement
/// utilisées reviennent aussitôt (faute de page douce, sans accès disque).
/// Appelé une fois, quand le pipeline est stabilisé.
pub fn trim_working_set() {
    use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: pseudo-handle du processus courant.
    let _ = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
}
