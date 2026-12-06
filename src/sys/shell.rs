//! Opérations « bureau » : presse-papiers de fichier (coller dans Discord,
//! l'Explorateur…), corbeille, Explorateur, démarrage avec Windows, interface.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, SHFileOperationW, DROPFILES, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FO_DELETE, SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOWNORMAL,
};

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().collect()
}

/// Copie le fichier dans le presse-papiers (CF_HDROP), comme Ctrl+C dans
/// l'Explorateur : Ctrl+V l'envoie dans Discord, un mail, un dossier…
pub fn copy_file_to_clipboard(path: &Path) -> Result<()> {
    copy_files_to_clipboard(&[path])
}

/// Copie du texte brut (URL de partage…) dans le presse-papiers (CF_UNICODETEXT).
pub fn copy_text_to_clipboard(text: &str) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = utf16.len() * 2;
    // SAFETY: bloc mémoire global alloué de taille exacte, transféré au presse-papiers.
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes).context("GlobalAlloc")?;
        let p = GlobalLock(hmem) as *mut u8;
        if p.is_null() {
            bail!("GlobalLock");
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, p, bytes);
        let _ = GlobalUnlock(hmem);
        OpenClipboard(None).context("clipboard busy")?;
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)));
        let _ = CloseClipboard();
        r.context("SetClipboardData")?;
    }
    Ok(())
}

/// Liste de chemins au format du shell : chacun terminé par 0, puis un 0 final.
fn file_list(paths: &[&Path]) -> Vec<u16> {
    let mut list = Vec::new();
    for p in paths {
        list.extend(wide(p.as_os_str()));
        list.push(0);
    }
    list.push(0);
    if paths.is_empty() {
        list.push(0);
    }
    list
}

/// Copie plusieurs fichiers (collables d'un coup dans Discord, l'Explorateur…).
pub fn copy_files_to_clipboard(paths: &[&Path]) -> Result<()> {
    anyhow::ensure!(!paths.is_empty(), "aucun fichier");
    let list = file_list(paths);
    let header = std::mem::size_of::<DROPFILES>();
    let bytes = header + list.len() * 2;
    // SAFETY: on écrit `bytes` octets dans un bloc global de cette taille, verrouillé ;
    // après SetClipboardData réussi, le système possède le bloc.
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes).context("GlobalAlloc")?;
        let p = GlobalLock(hmem) as *mut u8;
        if p.is_null() {
            bail!("GlobalLock");
        }
        let df = DROPFILES { pFiles: header as u32, fWide: true.into(), ..Default::default() };
        std::ptr::write_unaligned(p as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, p.add(header), list.len() * 2);
        let _ = GlobalUnlock(hmem);
        OpenClipboard(None).context("clipboard busy")?;
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hmem.0)));
        let _ = CloseClipboard();
        r.context("SetClipboardData")?;
    }
    Ok(())
}

/// Envoie le fichier à la corbeille (récupérable).
pub fn recycle(path: &Path) -> Result<()> {
    recycle_many(&[path])
}

/// Envoie plusieurs fichiers à la corbeille en une opération.
pub fn recycle_many(paths: &[&Path]) -> Result<()> {
    anyhow::ensure!(!paths.is_empty(), "aucun fichier");
    let from = file_list(paths);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    // SAFETY: structure et chaîne (doublement terminée) valides pendant l'appel.
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        bail!("delete failed (code {r})");
    }
    Ok(())
}

/// Ouvre l'Explorateur avec le fichier sélectionné.
pub fn reveal_in_explorer(path: &Path) {
    let args: Vec<u16> = format!("/select,\"{}\"", path.display()).encode_utf16().chain(Some(0)).collect();
    // SAFETY: chaînes terminées par 0 vivant pendant l'appel.
    unsafe {
        ShellExecuteW(None, w!("open"), w!("explorer.exe"), PCWSTR(args.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// Ouvre un fichier avec l'application par défaut (lecteur vidéo…).
pub fn open_default(path: &Path) {
    let p: Vec<u16> = wide(path.as_os_str()).into_iter().chain(Some(0)).collect();
    // SAFETY: idem.
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// Boîte « Ouvrir avec » de Windows pour ce fichier (choix d'une autre
/// application) ; ne bloque pas l'interface.
pub fn open_with_dialog(path: &Path) {
    let p: Vec<u16> = wide(path.as_os_str()).into_iter().chain(Some(0)).collect();
    // Boîte modale : sur son propre thread pour ne pas figer l'interface.
    let _ = std::thread::Builder::new().name("clipr-openwith".into()).spawn(move || {
        use windows::Win32::UI::Shell::{SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO};
        let Ok(_com) = super::com::ComGuard::init_sta() else { return };
        let info = OPENASINFO { pcszFile: PCWSTR(p.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC };
        // SAFETY: chaîne terminée par NUL, vivante pendant l'appel.
        let _ = unsafe { SHOpenWithDialog(None, &info) };
    });
}

/// Ouvre une URL http(s) dans le navigateur par défaut.
pub fn open_url(url: &str) {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return;
    }
    let u: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    // SAFETY: chaîne UTF-16 terminée par 0 valide pendant l'appel.
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(u.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("Clipr");

fn autostart_command() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!("\"{}\" --background", exe.display()))
}

/// Vrai si Clipr est inscrit au démarrage de la session (clé Run de l'utilisateur).
pub fn autostart_enabled() -> bool {
    autostart_value().is_some()
}

fn autostart_value() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: tampon et taille cohérents.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        )
    };
    r.is_ok().then(|| {
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        String::from_utf16_lossy(&buf[..n])
    })
}

/// Exécutable visé par une commande `"C:\…\clipr.exe" --background`.
fn command_exe(cmd: &str) -> Option<std::path::PathBuf> {
    let rest = cmd.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].into())
}

/// Si `clipr.exe` a été déplacé (l'ancien chemin n'existe plus), repointe le
/// démarrage automatique et le raccourci du menu Démarrer vers l'exécutable
/// courant. On ne touche à rien tant que l'ancien exécutable existe : une
/// copie lancée ailleurs (tests) ne détourne pas l'installation.
pub fn repair_integrations() {
    if let Some(old) = autostart_value().as_deref().and_then(command_exe) {
        if !old.exists() {
            match set_autostart(true) {
                Ok(()) => tracing::info!(old = %old.display(), "démarrage automatique repointé"),
                Err(e) => tracing::warn!("démarrage automatique : {e:#}"),
            }
        }
    }
    if let Some(old) = open_with_command().as_deref().and_then(command_exe) {
        if !old.exists() {
            match set_open_with(true) {
                Ok(()) => tracing::info!("« Ouvrir avec » repointé"),
                Err(e) => tracing::warn!("« Ouvrir avec » : {e:#}"),
            }
        }
    }
    if let Ok(link) = start_menu_link() {
        if link.exists() && link_target(&link).is_some_and(|t| !t.exists()) {
            match set_start_menu(true) {
                Ok(()) => tracing::info!("raccourci du menu Démarrer repointé"),
                Err(e) => tracing::warn!("raccourci du menu Démarrer : {e:#}"),
            }
        }
    }
}

/// Cible d'un raccourci .lnk (COM initialisé sur le thread).
fn link_target(link: &Path) -> Option<std::path::PathBuf> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    // SAFETY: appels COM séquentiels ; tampon de sortie de taille annoncée.
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(&HSTRING::from(link.as_os_str()), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        sl.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]).into())
    }
}

pub fn set_autostart(on: bool) -> Result<()> {
    // SAFETY: chaînes terminées par 0 vivant pendant l'appel.
    unsafe {
        if on {
            let cmd: Vec<u16> = autostart_command()?.encode_utf16().chain(Some(0)).collect();
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(cmd.as_ptr() as *const _),
                (cmd.len() * 2) as u32,
            )
            .ok()
            .context("écriture de la clé Run")?;
        } else {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
            if r.is_err() && r != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                r.ok().context("suppression de la clé Run")?;
            }
        }
    }
    Ok(())
}

/// Types proposés dans « Ouvrir avec » (clips et captures).
const OPEN_WITH_TYPES: [&str; 5] = [".mp4", ".png", ".jpg", ".jpeg", ".gif"];

fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Clé `Applications\<exe>` : déclare Clipr pour « Ouvrir avec » (HKCU, sans droits admin).
fn open_with_app_key() -> Result<String> {
    let exe = std::env::current_exe().context("chemin de l'exécutable")?;
    let name = exe.file_name().context("nom de l'exécutable")?.to_string_lossy().into_owned();
    Ok(format!(r"Software\Classes\Applications\{name}"))
}

fn reg_set(key: &str, value: Option<&str>, data: &str) -> Result<()> {
    let (k, d) = (wz(key), wz(data));
    let v = value.map(wz);
    // SAFETY: chaînes terminées par 0 vivant pendant l'appel.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(k.as_ptr()),
            v.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            REG_SZ.0,
            Some(d.as_ptr() as *const _),
            (d.len() * 2) as u32,
        )
        .ok()
        .with_context(|| format!("écriture de {key}"))
    }
}

fn reg_get(key: &str, value: Option<&str>) -> Option<String> {
    let k = wz(key);
    let v = value.map(wz);
    let mut buf = [0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: tampon et taille cohérents ; chaînes terminées par 0.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(k.as_ptr()),
            v.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        )
    };
    r.is_ok().then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1).min(buf.len())]))
}

fn reg_delete_tree(key: &str) -> Result<()> {
    use windows::Win32::System::Registry::RegDeleteTreeW;
    let k = wz(key);
    // SAFETY: chaîne terminée par 0 vivant pendant l'appel.
    let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr())) };
    if r.is_err() && r != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
        r.ok().with_context(|| format!("suppression de {key}"))?;
    }
    Ok(())
}

/// Commande enregistrée pour « Ouvrir avec », si Clipr y figure.
fn open_with_command() -> Option<String> {
    reg_get(&format!(r"{}\shell\open\command", open_with_app_key().ok()?), None)
}

pub fn open_with_enabled() -> bool {
    open_with_command().is_some()
}

/// Ajoute ou retire Clipr du menu « Ouvrir avec » des vidéos MP4 et des images.
pub fn set_open_with(on: bool) -> Result<()> {
    let app = open_with_app_key()?;
    let exe_name = app.rsplit('\\').next().unwrap_or("clipr.exe").to_string();
    if on {
        let exe = std::env::current_exe().context("chemin de l'exécutable")?;
        reg_set(&format!(r"{app}\shell\open\command"), None, &format!("\"{}\" \"%1\"", exe.display()))?;
        reg_set(&app, Some("FriendlyAppName"), "Clipr")?;
        for ext in OPEN_WITH_TYPES {
            reg_set(&format!(r"{app}\SupportedTypes"), Some(ext), "")?;
            reg_set(&format!(r"Software\Classes\{ext}\OpenWithList\{exe_name}"), None, "")?;
        }
    } else {
        reg_delete_tree(&app)?;
        for ext in OPEN_WITH_TYPES {
            reg_delete_tree(&format!(r"Software\Classes\{ext}\OpenWithList\{exe_name}"))?;
        }
    }
    // SAFETY: notification sans paramètre.
    unsafe {
        use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    Ok(())
}

/// Raccourci « Clipr » du menu Démarrer de l'utilisateur (sans droits admin).
fn start_menu_link() -> Result<std::path::PathBuf> {
    use windows::Win32::UI::Shell::FOLDERID_Programs;
    Ok(crate::paths::known_folder(&FOLDERID_Programs)?.join("Clipr.lnk"))
}

pub fn start_menu_enabled() -> bool {
    start_menu_link().is_ok_and(|p| p.exists())
}

/// Ajoute ou retire Clipr du menu Démarrer (donc de la recherche Windows).
pub fn set_start_menu(on: bool) -> Result<()> {
    let link = start_menu_link()?;
    if on {
        let exe = std::env::current_exe().context("chemin de l'exécutable")?;
        create_shortcut(&link, &exe, "", "Clipr — game clips")
    } else {
        match std::fs::remove_file(&link) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("suppression du raccourci"),
            _ => Ok(()),
        }
    }
}

/// Crée un raccourci .lnk (COM doit être initialisé sur le thread).
pub fn create_shortcut(link: &Path, target: &Path, args: &str, description: &str) -> Result<()> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    // SAFETY: appels COM séquentiels ; chaînes HSTRING vivantes pendant chaque appel.
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).context("ShellLink")?;
        sl.SetPath(&HSTRING::from(target.as_os_str()))?;
        sl.SetArguments(&HSTRING::from(args))?;
        sl.SetDescription(&HSTRING::from(description))?;
        if let Some(dir) = target.parent() {
            sl.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        sl.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
        let pf: IPersistFile = sl.cast()?;
        pf.Save(&HSTRING::from(link.as_os_str()), true).context("écriture du raccourci")?;
    }
    Ok(())
}

/// Titre de la fenêtre principale (sert à la retrouver).
pub const UI_TITLE: &str = "Clipr";

/// Ramène au premier plan la fenêtre de l'interface si elle est ouverte.
pub fn focus_ui() -> bool {
    let title: Vec<u16> = UI_TITLE.encode_utf16().chain(Some(0)).collect();
    // SAFETY: chaîne terminée par 0 ; HWND renvoyé par le système.
    unsafe {
        match FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
            Ok(h) if !h.is_invalid() => {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
                true
            }
            _ => false,
        }
    }
}

/// Ouvre l'interface (nouveau processus `clipr --ui`) ou la ramène devant.
pub fn launch_ui() {
    if focus_ui() {
        return;
    }
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).arg("--ui").spawn() {
                tracing::error!("ouverture de l'interface impossible : {e}");
            }
        }
        Err(e) => tracing::error!("chemin de l'exécutable introuvable : {e}"),
    }
}

/// Affiche le clip le plus récent de `dir` dans l'interface (ouverte ou non).
pub fn open_latest_clip(dir: &Path) {
    if super::ipc::ask_ui_open_latest() {
        focus_ui();
        return;
    }
    let latest = crate::paths::media_files(dir)
        .into_iter()
        .filter(|(p, _)| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
        .filter_map(|(p, m)| Some((m.modified().ok()?, p)))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p);
    match (std::env::current_exe(), latest) {
        (Ok(exe), Some(clip)) => {
            if let Err(e) = std::process::Command::new(exe).arg("--ui").arg(clip).spawn() {
                tracing::error!("ouverture de l'interface impossible : {e}");
            }
        }
        _ => launch_ui(),
    }
}

/// Date locale lisible d'un instant (ex. « 01/12/2026 11:27 ») et le jour
/// local (a, m, j) pour regrouper les clips par date.
pub fn local_time(t: std::time::SystemTime) -> Option<(u16, u16, u16, u16, u16)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let since = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ft100 = since.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft100 as u32, dwHighDateTime: (ft100 >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: pointeurs vers des structures locales.
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some((local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute))
}

/// Sélecteur de dossier Windows. Exécuté dans un thread STA dédié (exigence
/// des boîtes de dialogue du shell), l'appelant attend le résultat.
pub fn pick_folder(start: Option<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    std::thread::spawn(move || {
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{
            FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
            FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        };
        // SAFETY: COM STA initialisé et libéré sur ce thread ; chaînes renvoyées
        // par le shell libérées avec CoTaskMemFree.
        unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                return None;
            }
            let result = (|| -> windows::core::Result<Option<std::path::PathBuf>> {
                let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
                dlg.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
                if let Some(s) = start {
                    let w: Vec<u16> = wide(s.as_os_str()).into_iter().chain(Some(0)).collect();
                    if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None) {
                        let _ = dlg.SetFolder(&item);
                    }
                }
                if dlg.Show(None).is_err() {
                    return Ok(None); // annulé
                }
                let item = dlg.GetResult()?;
                let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
                let s = p.to_string().ok();
                CoTaskMemFree(Some(p.0 as *const _));
                Ok(s.map(std::path::PathBuf::from))
            })();
            CoUninitialize();
            result.ok().flatten()
        }
    })
    .join()
    .ok()
    .flatten()
}

/// Nom de l'application au premier plan (titre de la fenêtre, sinon nom de
/// l'exécutable), pour nommer les clips d'après le jeu. `None` pour le bureau,
/// l'Explorateur ou Clipr lui-même.
pub fn foreground_app_name() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId};
    // SAFETY: lectures d'informations publiques sur la fenêtre au premier plan ;
    // tampons locaux de taille connue, handle de processus refermé.
    let (title, exe) = unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        let title = String::from_utf16_lossy(&buf[..n]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut exe = String::new();
        if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path = [0u16; 512];
            let mut len = path.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len).is_ok() {
                let full = String::from_utf16_lossy(&path[..len as usize]);
                exe = Path::new(&full).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            }
            let _ = CloseHandle(h);
        }
        (title, exe)
    };
    app_label(&title, &exe)
}

/// Choisit et nettoie le libellé (testable sans Windows).
pub fn app_label(title: &str, exe: &str) -> Option<String> {
    let exe_l = exe.to_ascii_lowercase();
    if matches!(exe_l.as_str(), "" | "explorer" | "clipr" | "searchhost" | "shellexperiencehost" | "startmenuexperiencehost") {
        return None;
    }
    // Les jeux ont un titre court ; un titre long (navigateur, éditeur) est
    // moins parlant que le nom de l'exécutable.
    let raw = if !title.trim().is_empty() && title.chars().count() <= 40 { title.to_string() } else { exe.to_string() };
    let mut cleaned = raw;
    for suffix in ["-Win64-Shipping", "-Win32-Shipping", "_x64", "_dx12", "_dx11", "-x64"] {
        cleaned = cleaned.replace(suffix, "");
    }
    let s: String = cleaned
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == ' ' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_");
    let s: String = s.chars().take(32).collect();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::app_label;

    #[test]
    fn labels() {
        assert_eq!(app_label("VALORANT  ", "VALORANT-Win64-Shipping").as_deref(), Some("VALORANT"));
        assert_eq!(app_label("Counter-Strike 2", "cs2").as_deref(), Some("Counter-Strike_2"));
        assert_eq!(app_label("", "RocketLeague").as_deref(), Some("RocketLeague"));
        assert_eq!(
            app_label("Une page très longue — Mozilla Firefox avec un titre interminable", "firefox").as_deref(),
            Some("firefox")
        );
        assert_eq!(app_label("Program Manager", "explorer"), None);
        assert_eq!(app_label("Minecraft* 1.21: Multijoueur", "javaw").as_deref(), Some("Minecraft_1_21_Multijoueur"));
    }
}

#[cfg(test)]
mod list_tests {
    #[test]
    fn double_null_terminated() {
        let l = super::file_list(&[std::path::Path::new("a"), std::path::Path::new("bc")]);
        assert_eq!(l, [b'a' as u16, 0, b'b' as u16, b'c' as u16, 0, 0]);
    }
}

#[cfg(test)]
mod shortcut_tests {
    #[test]
    fn creates_shortcut() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let dir = std::env::temp_dir().join(format!("clipr-lnk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("Clipr.lnk");
        let exe = std::env::current_exe().unwrap();
        super::create_shortcut(&link, &exe, "--ui", "test").unwrap();
        assert_eq!(super::link_target(&link).as_deref(), Some(exe.as_path()));
        assert_eq!(
            super::command_exe(r#""C:\A B\clipr.exe" --background"#).as_deref(),
            Some(std::path::Path::new(r"C:\A B\clipr.exe"))
        );
        // Commande « Ouvrir avec » : même exécutable.
        assert_eq!(
            super::command_exe(r#""C:\A B\clipr.exe" "%1""#).as_deref(),
            Some(std::path::Path::new(r"C:\A B\clipr.exe"))
        );
        let bytes = std::fs::read(&link).unwrap();
        // En-tête Shell Link : taille 0x4C puis le CLSID du format.
        assert_eq!(&bytes[..4], &[0x4C, 0, 0, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
