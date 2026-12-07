//! Toute l'interop Windows (COM, D3D11, WGC, Media Foundation, WASAPI) et donc
//! tout le code `unsafe` de l'application vit dans ce module.

pub mod aac;
pub mod audio;
pub mod capture;
pub mod com;
pub mod convert;
pub mod d3d;
pub mod dpapi;
pub mod dirwatch;
pub mod game;
pub mod gif;
pub mod gifplay;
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
/// Le processus `pid` tourne-t-il encore ? (`true` en cas de doute : accès
/// refusé à un processus d'un autre utilisateur.)
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: handle ouvert ici, fermé avant de sortir.
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let mut code = 0u32;
                let alive = GetExitCodeProcess(h, &mut code).is_err() || code == STILL_ACTIVE.0 as u32;
                let _ = CloseHandle(h);
                alive
            }
            Err(e) => e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

/// Octets libres pour l'utilisateur sur le volume de `path`.
pub fn free_disk_bytes(path: &std::path::Path) -> Option<u64> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0u64;
    // SAFETY: chaîne valide le temps de l'appel, sortie vers une variable locale.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(path.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// En dessous, la notification d'un clip enregistré prévient que le disque
/// est presque plein (les clips suivants risquent d'échouer).
const LOW_DISK_NOTE: u64 = 2_000_000_000;

/// « disk almost full (850 MB left) » si le volume de `dir` a peu d'espace libre.
pub fn low_disk_note(dir: &std::path::Path) -> Option<String> {
    low_disk_text(free_disk_bytes(dir)?)
}

fn low_disk_text(free: u64) -> Option<String> {
    if free >= LOW_DISK_NOTE {
        return None;
    }
    let left = if free >= 1_000_000_000 { format!("{:.1} GB", free as f64 / 1e9) } else { format!("{} MB", free / 1_000_000) };
    Some(format!("disk almost full ({left} left)"))
}

/// Session Windows verrouillée (écran de verrouillage / Ctrl+Alt+Suppr) :
/// le bureau d'entrée n'est plus le bureau « Default » de l'utilisateur.
pub fn desktop_locked() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, UOI_NAME,
    };
    // SAFETY: handle ouvert ici et fermé avant de sortir ; tampon local.
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else {
            return true; // bureau sécurisé (Winlogon) : inaccessible
        };
        let mut name = [0u16; 64];
        let ok = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            (name.len() * 2) as u32,
            None,
        )
        .is_ok();
        let _ = CloseDesktop(desk);
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        ok && !String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case("Default")
    }
}

/// Raison courte d'un échec d'écriture dans `dir`, pour la notification.
pub fn write_failure_hint(dir: &std::path::Path, e: &anyhow::Error) -> &'static str {
    use std::io::ErrorKind;
    if free_disk_bytes(dir).is_some_and(|f| f < 256_000_000) {
        return "Disk full: free some space";
    }
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).map(std::io::Error::kind) {
        Some(ErrorKind::PermissionDenied) => "Clips folder is not writable",
        Some(ErrorKind::NotFound) => "Clips folder is unavailable",
        Some(ErrorKind::StorageFull) => "Disk full: free some space",
        _ => "Details in clipr.log",
    }
}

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
pub use ui::{pump_messages_or, shell_open, single_instance};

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

/// Projette un fichier en lecture seule pour toute la vie du processus
/// (polices de Windows) : ses pages sont adossées au fichier et partagées
/// avec les autres programmes qui l'utilisent, au lieu d'une copie privée
/// sur le tas. `None` si le fichier est absent, vide ou illisible.
pub fn map_file_static(path: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY};
    let file = std::fs::File::open(path).ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok().filter(|&n| n > 0)?;
    // SAFETY: handle de fichier valide le temps de l'appel ; la vue reste
    // valide après la fermeture des handles (le noyau garde la projection)
    // et n'est jamais libérée, d'où la durée 'static. Lecture seule : aucune
    // écriture ne peut passer par ce slice.
    unsafe {
        let map = CreateFileMappingW(HANDLE(file.as_raw_handle()), None, PAGE_READONLY, 0, 0, None).ok()?;
        let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, 0);
        let _ = CloseHandle(map);
        if view.Value.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(view.Value as *const u8, len))
    }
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

/// Répartition de la mémoire privée engagée du processus (`--ui-probe`) :
/// tas Windows (dont celui de Rust, le tas du processus) et autres zones
/// privées, les plus grosses d'abord. Pour savoir où part la mémoire.
pub fn memory_breakdown() -> String {
    use windows::Win32::System::Memory::{
        GetProcessHeap, GetProcessHeaps, HeapSummary, VirtualQuery, HEAP_SUMMARY, MEMORY_BASIC_INFORMATION, MEM_COMMIT,
        MEM_PRIVATE,
    };
    let mut out = String::new();
    // SAFETY: tampons locaux de taille annoncée ; VirtualQuery ne lit que les
    // métadonnées des pages, jamais leur contenu.
    unsafe {
        let mut heaps = vec![windows::Win32::Foundation::HANDLE::default(); 64];
        let n = GetProcessHeaps(&mut heaps) as usize;
        heaps.truncate(n.min(64));
        let main = GetProcessHeap().unwrap_or_default();
        let mut heap_total = 0usize;
        let mut heap_bases = Vec::new();
        for h in &heaps {
            let mut sum = HEAP_SUMMARY { cb: std::mem::size_of::<HEAP_SUMMARY>() as u32, ..Default::default() };
            if HeapSummary(*h, 0, &mut sum).as_bool() {
                heap_total += sum.cbCommitted;
                heap_bases.push(h.0 as usize);
                if sum.cbCommitted > 256 * 1024 {
                    out += &format!(
                        "heap {:x}{}: committed {:.1} MB, allocated {:.1} MB\n",
                        h.0 as usize,
                        if *h == main { " (process/Rust)" } else { "" },
                        sum.cbCommitted as f64 / 1048576.0,
                        sum.cbAllocated as f64 / 1048576.0
                    );
                }
            }
        }
        let mut by_base: std::collections::HashMap<usize, usize> = Default::default();
        let mut addr = 0usize;
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        while VirtualQuery(Some(addr as *const _), &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0 {
            if mbi.State == MEM_COMMIT && mbi.Type == MEM_PRIVATE {
                *by_base.entry(mbi.AllocationBase as usize).or_default() += mbi.RegionSize;
            }
            let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            if next <= addr {
                break;
            }
            addr = next;
        }
        let total: usize = by_base.values().sum();
        let mut v: Vec<_> = by_base.into_iter().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        out += &format!(
            "private committed {:.1} MB, of which heaps {:.1} MB ({} heaps)\n",
            total as f64 / 1048576.0,
            heap_total as f64 / 1048576.0,
            heaps.len()
        );
        for (base, size) in v.iter().take(25) {
            let tag = if heap_bases.contains(base) { " heap" } else { "" };
            out += &format!("  region {base:x}: {:.2} MB{tag}\n", *size as f64 / 1048576.0);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn process_alive_detects_self_and_missing() {
        assert!(super::process_alive(std::process::id()));
        assert!(!super::process_alive(99_999_999));
    }

    #[test]
    fn desktop_lock_query_does_not_fail() {
        // Le résultat dépend de l'état de la session (verrouillée ou non) ;
        // on vérifie seulement que la requête aboutit sans planter.
        let _ = super::desktop_locked();
    }

    #[test]
    fn low_disk_text_below_two_gb() {
        assert_eq!(super::low_disk_text(50_000_000_000), None);
        assert_eq!(super::low_disk_text(2_000_000_000), None);
        assert_eq!(super::low_disk_text(1_450_000_000).as_deref(), Some("disk almost full (1.4 GB left)"));
        assert_eq!(super::low_disk_text(850_400_000).as_deref(), Some("disk almost full (850 MB left)"));
    }

    #[test]
    fn write_failure_hints() {
        let tmp = std::env::temp_dir();
        let io = |k| anyhow::Error::from(std::io::Error::from(k)).context("écriture");
        assert_eq!(super::write_failure_hint(&tmp, &io(std::io::ErrorKind::PermissionDenied)), "Clips folder is not writable");
        assert_eq!(super::write_failure_hint(&tmp, &io(std::io::ErrorKind::NotFound)), "Clips folder is unavailable");
        assert_eq!(super::write_failure_hint(&tmp, &anyhow::anyhow!("encodeur")), "Details in clipr.log");
    }

    #[test]
    fn free_disk_space_is_reported() {
        assert!(super::free_disk_bytes(&std::env::temp_dir()).is_some_and(|f| f > 0));
        assert!(super::free_disk_bytes(std::path::Path::new(r"Q:\nope\missing")).is_none());
    }
}
