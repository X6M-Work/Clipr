//! Icône de la zone de notification et son menu.
//!
//! Les événements du menu sont lus par la boucle de messages du thread
//! principal (le même thread que celui qui a créé l'icône, exigé par Win32).

use anyhow::{Context, Result};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum TrayAction {
    OpenUi,
    OpenLatest,
    SaveClip,
    /// Clip des dernières secondes seulement.
    SaveShortClip,
    ToggleRecord,
    /// Repère dans la session en cours (raccourci seulement).
    Bookmark,
    Screenshot,
    TogglePause,
    ToggleMic,
    OpenFolder,
    ReloadConfig,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    open: MenuItem,
    latest: MenuItem,
    save: MenuItem,
    /// Clip court (dernières secondes seulement).
    short: MenuItem,
    record: MenuItem,
    /// Repère dans la session (actif seulement pendant une session).
    bookmark: MenuItem,
    shot: MenuItem,
    pause: MenuItem,
    mic: CheckMenuItem,
    folder: MenuItem,
    reload: MenuItem,
    quit: MenuItem,
    icon_on: Icon,
    icon_off: Icon,
    /// Libellé du raccourci de pause (vide = aucun), ajouté à l'élément Pause.
    pause_hotkey: std::cell::RefCell<String>,
    /// Dernière infobulle envoyée (évite de la renvoyer à chaque sondage).
    tip: std::cell::RefCell<String>,
}

impl Tray {
    pub fn new(hotkey: &str, mic: bool) -> Result<Self> {
        let open = MenuItem::new("Open Clipr", true, None);
        let latest = MenuItem::new("Play latest clip", true, None);
        let save = MenuItem::new(format!("Save clip\t{hotkey}"), true, None);
        let short = MenuItem::new("Save last 15 s", true, None);
        let record = MenuItem::new("Start full recording", true, None);
        let bookmark = MenuItem::new("Bookmark this moment", false, None);
        let shot = MenuItem::new("Take screenshot", true, None);
        let pause = MenuItem::new("Pause recording", true, None);
        let mic = CheckMenuItem::new("Microphone", true, mic, None);
        let folder = MenuItem::new("Open clips folder", true, None);
        let reload = MenuItem::new("Reload config", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &open,
            &latest,
            &PredefinedMenuItem::separator(),
            &save,
            &short,
            &record,
            &bookmark,
            &shot,
            &pause,
            &mic,
            &PredefinedMenuItem::separator(),
            &folder,
            &reload,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let icon_on = make_icon(true)?;
        let icon_off = make_icon(false)?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Clipr")
            .with_icon(icon_on.clone())
            .build()
            .context("create tray icon")?;
        Ok(Self { icon, open, latest, save, short, record, bookmark, shot, pause, mic, folder, reload, quit, icon_on, icon_off, pause_hotkey: Default::default(), tip: Default::default() })
    }

    /// Updates tray icon, tooltip, and Pause/Resume label.
    pub fn set_state(&self, recording: bool, detail: &str) {
        let _ = self.icon.set_icon(Some(if recording { self.icon_on.clone() } else { self.icon_off.clone() }));
        self.set_tooltip(detail);
        let base = if recording { "Pause recording" } else { "Resume recording" };
        let hk = self.pause_hotkey.borrow();
        self.pause.set_text(if hk.is_empty() { base.to_string() } else { format!("{base}\t{hk}") });
        self.save.set_enabled(recording);
        self.short.set_enabled(recording);
        self.shot.set_enabled(recording);
    }

    /// Infobulle seule (durée de session, jeu détecté), envoyée seulement si elle change.
    pub fn set_tooltip(&self, detail: &str) {
        let tip = fit_tooltip(format!("Clipr — {detail}"));
        if *self.tip.borrow() != tip {
            let _ = self.icon.set_tooltip(Some(tip.clone()));
            *self.tip.borrow_mut() = tip;
        }
    }

    /// Raccourci de pause affiché dans le menu (pris en compte au prochain `set_state`).
    pub fn set_pause_hotkey(&self, hotkey: &str, available: bool) {
        *self.pause_hotkey.borrow_mut() = if hotkey.is_empty() { String::new() } else { hotkey_label(hotkey, available) };
    }

    pub fn set_mic(&self, on: bool) {
        self.mic.set_checked(on);
    }

    pub fn set_hotkey(&self, hotkey: &str, available: bool) {
        self.save.set_text(format!("Save clip\t{}", hotkey_label(hotkey, available)));
    }

    pub fn set_screenshot_hotkey(&self, hotkey: &str, available: bool) {
        self.shot.set_text(if hotkey.is_empty() {
            "Take screenshot".to_string()
        } else {
            format!("Take screenshot\t{}", hotkey_label(hotkey, available))
        });
    }

    pub fn set_mic_hotkey(&self, hotkey: &str, available: bool) {
        self.mic.set_text(if hotkey.is_empty() {
            "Microphone".to_string()
        } else {
            format!("Microphone\t{}", hotkey_label(hotkey, available))
        });
    }

    pub fn set_bookmark_hotkey(&self, hotkey: &str, available: bool) {
        self.bookmark.set_text(if hotkey.is_empty() {
            "Bookmark this moment".to_string()
        } else {
            format!("Bookmark this moment\t{}", hotkey_label(hotkey, available))
        });
    }

    pub fn set_short_clip(&self, seconds: u32, hotkey: &str, available: bool) {
        let base = format!("Save last {seconds} s");
        self.short.set_text(if hotkey.is_empty() { base } else { format!("{base}\t{}", hotkey_label(hotkey, available)) });
    }

    pub fn set_record_state(&self, active: bool, hotkey: &str, available: bool) {
        self.bookmark.set_enabled(active);
        let base = if active { "Stop full recording" } else { "Start full recording" };
        self.record.set_text(if hotkey.is_empty() {
            base.to_string()
        } else {
            format!("{base}\t{}", hotkey_label(hotkey, available))
        });
    }

    pub fn poll(&self) -> Option<TrayAction> {
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                return Some(TrayAction::OpenUi);
            }
        }
        let ev = MenuEvent::receiver().try_recv().ok()?;
        let id = ev.id();
        Some(if id == self.open.id() {
            TrayAction::OpenUi
        } else if id == self.latest.id() {
            TrayAction::OpenLatest
        } else if id == self.save.id() {
            TrayAction::SaveClip
        } else if id == self.short.id() {
            TrayAction::SaveShortClip
        } else if id == self.record.id() {
            TrayAction::ToggleRecord
        } else if id == self.bookmark.id() {
            TrayAction::Bookmark
        } else if id == self.shot.id() {
            TrayAction::Screenshot
        } else if id == self.pause.id() {
            TrayAction::TogglePause
        } else if id == self.mic.id() {
            TrayAction::ToggleMic
        } else if id == self.folder.id() {
            TrayAction::OpenFolder
        } else if id == self.reload.id() {
            TrayAction::ReloadConfig
        } else if id == self.quit.id() {
            TrayAction::Quit
        } else {
            return None;
        })
    }
}

/// Libellé d'un raccourci dans le menu, avec la raison s'il est inactif.
fn hotkey_label(hotkey: &str, available: bool) -> String {
    if available {
        hotkey.to_string()
    } else if hotkey.parse::<global_hotkey::hotkey::HotKey>().is_err() {
        format!("({hotkey}: invalid hotkey)")
    } else {
        format!("({hotkey} used by another app)")
    }
}

/// 32x32 icon: red REC dot when recording, grey when paused.
fn make_icon(recording: bool) -> Result<Icon> {
    const N: u32 = 32;
    Ok(Icon::from_rgba(crate::icon::rgba(N, recording), N, N)?)
}

/// L'infobulle Windows tient en 128 unités UTF-16, terminateur compris :
/// au-delà, elle est coupée avec « … » (nom de jeu très long).
fn fit_tooltip(tip: String) -> String {
    const MAX: usize = 127;
    if tip.encode_utf16().count() <= MAX {
        return tip;
    }
    let mut out = String::new();
    let mut units = 0;
    for c in tip.chars() {
        if units + c.len_utf16() > MAX - 1 {
            break;
        }
        units += c.len_utf16();
        out.push(c);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn tooltip_fits_windows_limit() {
        assert_eq!(super::fit_tooltip("Clipr — paused".into()), "Clipr — paused");
        let long = super::fit_tooltip(format!("Clipr — {}", "🎮".repeat(100)));
        assert!(long.encode_utf16().count() <= 127 && long.ends_with('…'));
    }

    #[test]
    fn hotkey_labels() {
        assert_eq!(super::hotkey_label("Alt+F10", true), "Alt+F10");
        assert_eq!(super::hotkey_label("Alt+F10", false), "(Alt+F10 used by another app)");
        assert_eq!(super::hotkey_label("Alt+Truc", false), "(Alt+Truc: invalid hotkey)");
    }
}
