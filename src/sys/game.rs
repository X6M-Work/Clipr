//! Détection légère d'un jeu au premier plan (sans hook ni injection, compatible anti-cheat).
//!
//! Un jeu est reconnu quand la fenêtre au premier plan est visible, non réduite,
//! couvre au moins 95 % de son écran (plein écran ou borderless) et n'appartient
//! pas à la liste des applications bureautiques/système (navigateurs, IDE, chat…).

use std::path::Path;

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveGame {
    pub hwnd: isize,
    pub pid: u32,
    pub name: String,
}

/// Renvoie le jeu plein écran / borderless actuellement au premier plan, s'il y en a un.
/// `always` : exécutables reconnus même en fenêtre ; `never` : jamais reconnus
/// (listes de l'utilisateur, `"Minecraft"` ou `"Minecraft.exe"`).
pub fn detect_foreground_game(always: &[String], never: &[String]) -> Option<ActiveGame> {
    // SAFETY: lectures d'informations publiques sur la fenêtre au premier plan ;
    // tampons locaux de taille connue, handle de processus refermé.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return None;
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let mr = mi.rcMonitor;
        let covers = covers_monitor((wr.left, wr.top, wr.right, wr.bottom), (mr.left, mr.top, mr.right, mr.bottom));
        if !covers && always.is_empty() {
            return None;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }

        let exe = exe_stem_cached(pid);
        if !is_game(&exe, covers, always, never) {
            return None;
        }

        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        let title = String::from_utf16_lossy(&buf[..n]);
        let name = super::shell::app_label(&title, &exe).unwrap_or(exe);
        Some(ActiveGame { hwnd: hwnd.0 as isize, pid, name })
    }
}

/// Nom de l'exécutable (sans extension) du processus `pid`. Le sondage a lieu
/// chaque seconde et le premier plan change rarement : le dernier résultat est
/// gardé tant que le PID est le même (un PID n'est réattribué qu'après la fin
/// du processus, et le jeu suivant aura alors une autre fenêtre).
fn exe_stem_cached(pid: u32) -> String {
    static LAST: std::sync::Mutex<Option<(u32, String)>> = std::sync::Mutex::new(None);
    if let Ok(last) = LAST.lock() {
        if let Some((_, exe)) = last.as_ref().filter(|(p, _)| *p == pid) {
            return exe.clone();
        }
    }
    let exe = exe_stem(pid);
    if let Ok(mut last) = LAST.lock() {
        *last = Some((pid, exe.clone()));
    }
    exe
}

fn exe_stem(pid: u32) -> String {
    let mut exe = String::new();
    // SAFETY: handle de processus en lecture limitée, refermé ; tampon local.
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path = [0u16; 512];
            let mut len = path.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len).is_ok() {
                let full = String::from_utf16_lossy(&path[..len as usize]);
                exe = Path::new(&full).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            }
            let _ = CloseHandle(h);
        }
    }
    exe
}

/// Vrai si le rectangle `win` couvre au moins 95 % de la largeur et de la hauteur
/// de l'écran `mon` (plein écran exclusif ou fenêtré sans bordure).
pub fn covers_monitor(win: (i32, i32, i32, i32), mon: (i32, i32, i32, i32)) -> bool {
    let mw = (mon.2 - mon.0).max(0) as i64;
    let mh = (mon.3 - mon.1).max(0) as i64;
    if mw < 320 || mh < 240 {
        return false;
    }
    let iw = (win.2.min(mon.2) - win.0.max(mon.0)).max(0) as i64;
    let ih = (win.3.min(mon.3) - win.1.max(mon.1)).max(0) as i64;
    iw * 100 >= mw * 95 && ih * 100 >= mh * 95
}

/// Décision finale : la liste « jamais » l'emporte, puis la liste « toujours »
/// (même en fenêtre, même pour une appli de la liste intégrée), sinon il faut
/// couvrir l'écran sans être une appli bureautique connue.
fn is_game(exe: &str, covers: bool, always: &[String], never: &[String]) -> bool {
    if exe.is_empty() || exe.eq_ignore_ascii_case("clipr") {
        return false;
    }
    let listed = |list: &[String]| list.iter().any(|n| n.trim().trim_end_matches(".exe").eq_ignore_ascii_case(exe));
    if listed(never) {
        return false;
    }
    listed(always) || covers && !is_excluded_exe(exe)
}

/// Applications bureautiques/système jamais traitées comme un jeu, même en plein écran.
pub fn is_excluded_exe(exe: &str) -> bool {
    let l = exe.to_ascii_lowercase();
    matches!(
        l.as_str(),
        ""
            | "clipr"
            | "explorer"
            | "searchhost"
            | "shellexperiencehost"
            | "startmenuexperiencehost"
            | "lockapp"
            | "applicationframehost"
            | "taskmgr"
            | "dwm"
            | "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "vivaldi"
            | "arc"
            | "waterfox"
            | "zen"
            | "discord"
            | "yapfast"
            | "slack"
            | "teams"
            | "ms-teams"
            | "telegram"
            | "whatsapp"
            | "skype"
            | "signal"
            | "spotify"
            | "code"
            | "devenv"
            | "idea64"
            | "clion64"
            | "rider64"
            | "pycharm64"
            | "cursor"
            | "windsurf"
            | "antigravity"
            | "zed"
            | "sublime_text"
            | "notepad"
            | "notepad++"
            | "windowsterminal"
            | "wt"
            | "powershell"
            | "pwsh"
            | "cmd"
            | "alacritty"
            | "wezterm-gui"
            | "vlc"
            | "mpv"
            | "mpc-hc64"
            | "obs64"
            | "obs32"
            | "winword"
            | "excel"
            | "powerpnt"
            | "acrobat"
            | "mstsc"
            | "steam"
            | "steamwebhelper"
            | "epicgameslauncher"
            | "battle.net"
            | "eadesktop"
            | "upc"
            | "riotclientux"
    )
}

/// Noms d'exécutables normalisés (`"Discord.exe"` → `"discord"`), sans doublon.
pub fn normalize_exe_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        let n = n.trim().to_ascii_lowercase();
        let n = n.strip_suffix(".exe").unwrap_or(&n).to_string();
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Renvoie un PID par nom d'exécutable demandé (ex. `["Discord", "Spotify"]`),
/// pour capturer plusieurs applications en parallèle via Windows 11 Process Loopback.
///
/// Un seul instantané Toolhelp (noms et parents de tous les processus) au lieu
/// d'ouvrir chaque processus pour lire son chemin. Pour une application
/// multi-processus (Discord, navigateurs), on retient la racine de l'arbre :
/// la capture inclut l'arbre du processus cible, donc ses enfants audio.
pub fn find_pids_by_exe_names(names: &[String]) -> Vec<u32> {
    let targets = normalize_exe_names(names);
    if targets.is_empty() {
        return Vec::new();
    }
    pick_roots(&snapshot_processes(), &targets, std::process::id())
}

/// `(pid, pid parent, nom sans .exe en minuscules)` de tous les processus.
fn snapshot_processes() -> Vec<(u32, u32, String)> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    // SAFETY: instantané refermé en fin de fonction ; `entry.dwSize` est
    // initialisé comme l'exige l'API avant le premier appel.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let stem = Path::new(&name).file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase());
            if let Some(stem) = stem {
                out.push((entry.th32ProcessID, entry.th32ParentProcessID, stem));
            }
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Pour chaque nom voulu, le premier processus de ce nom dont le parent ne
/// porte pas le même nom (racine de l'application), sinon le premier trouvé.
fn pick_roots(procs: &[(u32, u32, String)], targets: &[String], self_pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for t in targets {
        let same: Vec<&(u32, u32, String)> = procs.iter().filter(|(pid, _, n)| n == t && *pid != 0 && *pid != self_pid).collect();
        let root = same.iter().find(|(_, parent, _)| !same.iter().any(|(p, _, _)| p == parent)).or(same.first());
        if let Some((pid, _, _)) = root {
            out.push(*pid);
        }
    }
    out
}

/// Liste les applications fenêtrées actuellement ouvertes (pour le sélecteur multi-app audio).
pub fn list_running_apps() -> Vec<String> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` pointe vers le `Vec<String>` local vivant pendant EnumWindows.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<String>) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || pid == std::process::id() {
            return BOOL(1);
        }
        if let Ok(h) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            let mut path = [0u16; 512];
            let mut len = path.len() as u32;
            if unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len) }.is_ok() {
                let full = String::from_utf16_lossy(&path[..len as usize]);
                if let Some(stem) = Path::new(&full).file_stem().map(|s| s.to_string_lossy().into_owned()) {
                    let l = stem.to_ascii_lowercase();
                    if !matches!(
                        l.as_str(),
                        "" | "explorer"
                            | "clipr"
                            | "searchhost"
                            | "shellexperiencehost"
                            | "startmenuexperiencehost"
                            | "textinputhost"
                            | "applicationframehost"
                            | "systemsettings"
                            | "lockapp"
                    ) && !list.iter().any(|x| x.eq_ignore_ascii_case(&stem))
                    {
                        list.push(stem);
                    }
                }
            }
            let _ = unsafe { CloseHandle(h) };
        }
        BOOL(1)
    }

    let mut apps: Vec<String> = Vec::new();
    // SAFETY: rappel synchrone ; `apps` reste valide pendant tout l'appel.
    let _ = unsafe { EnumWindows(Some(cb), LPARAM(&mut apps as *mut _ as isize)) };
    apps.sort_by_key(|s| s.to_ascii_lowercase());
    apps
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalizes_exe_names() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::normalize_exe_names(&v(&[" Discord.exe", "discord", "Spotify.EXE", "", "x.exe.exe"])), v(&["discord", "spotify", "x.exe"]));
    }

    #[test]
    fn picks_root_of_multi_process_app() {
        let p = |pid, parent, n: &str| (pid, parent, n.to_string());
        // Enfants listés avant la racine (10) ; 99 = Clipr lui-même.
        let procs = vec![p(12, 10, "discord"), p(11, 10, "discord"), p(10, 4, "discord"), p(20, 4, "spotify"), p(99, 4, "obs")];
        let t = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::pick_roots(&procs, &t(&["discord", "spotify", "absent"]), 99), vec![10, 20]);
        assert!(super::pick_roots(&procs, &t(&["obs"]), 99).is_empty(), "jamais Clipr lui-même");
    }

    #[test]
    fn snapshot_sees_current_process() {
        let me = std::process::id();
        let procs = super::snapshot_processes();
        assert!(procs.len() > 10);
        assert!(procs.iter().any(|(pid, parent, name)| *pid == me && *parent != 0 && !name.is_empty()));
    }

    #[test]
    fn exe_stem_of_current_process_is_cached() {
        let me = std::env::current_exe().unwrap();
        let stem = me.file_stem().unwrap().to_string_lossy().into_owned();
        assert_eq!(super::exe_stem_cached(std::process::id()), stem);
        assert_eq!(super::exe_stem_cached(std::process::id()), stem);
    }

    use super::*;

    #[test]
    fn monitor_coverage_threshold() {
        let mon = (0, 0, 1920, 1080);
        assert!(covers_monitor((0, 0, 1920, 1080), mon));
        assert!(covers_monitor((-8, -8, 1928, 1088), mon));
        assert!(covers_monitor((0, 0, 1920, 1040), mon)); // borderless sans barre des tâches
        assert!(!covers_monitor((100, 100, 1600, 900), mon));
        assert!(!covers_monitor((0, 0, 0, 0), mon));
    }

    #[test]
    fn user_game_lists() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_game("FortniteClient", true, &[], &[]));
        assert!(!is_game("FortniteClient", false, &[], &[]), "en fenêtre");
        assert!(is_game("Minecraft", false, &v(&["minecraft.exe"]), &[]), "toujours, même en fenêtre");
        assert!(is_game("vlc", true, &v(&[" VLC "]), &[]), "toujours l'emporte sur la liste intégrée");
        assert!(!is_game("vlc", true, &[], &[]));
        assert!(!is_game("PotPlayerMini64", true, &[], &v(&["PotPlayerMini64"])), "jamais");
        assert!(!is_game("x", true, &v(&["x"]), &v(&["X.exe"])), "jamais l'emporte");
        assert!(!is_game("clipr", true, &v(&["clipr"]), &[]));
        assert!(!is_game("", true, &[], &[]));
    }

    #[test]
    fn excludes_non_games() {
        assert!(is_excluded_exe("chrome"));
        assert!(is_excluded_exe("Explorer"));
        assert!(is_excluded_exe("Discord"));
        assert!(is_excluded_exe("clipr"));
        assert!(is_excluded_exe("Code"));
        assert!(!is_excluded_exe("cs2"));
        assert!(!is_excluded_exe("VALORANT-Win64-Shipping"));
        assert!(!is_excluded_exe("RocketLeague"));
    }
}
