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
pub fn detect_foreground_game() -> Option<ActiveGame> {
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
        if !covers_monitor((wr.left, wr.top, wr.right, wr.bottom), (mr.left, mr.top, mr.right, mr.bottom)) {
            return None;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }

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
        if is_excluded_exe(&exe) {
            return None;
        }

        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        let title = String::from_utf16_lossy(&buf[..n]);
        let name = super::shell::app_label(&title, &exe).unwrap_or(exe);
        Some(ActiveGame { hwnd: hwnd.0 as isize, pid, name })
    }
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

#[cfg(test)]
mod tests {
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
