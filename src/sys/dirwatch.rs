//! Surveillance légère d'un dossier (`FindFirstChangeNotificationW`) : la
//! galerie ne relit le dossier des clips que lorsqu'il a réellement changé.

use std::path::Path;

use windows::core::HSTRING;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::Win32::System::Threading::WaitForSingleObject;

pub struct DirWatch(HANDLE);

// SAFETY: un handle de notification n'est lié à aucun thread.
unsafe impl Send for DirWatch {}

impl DirWatch {
    /// `None` si le dossier n'existe pas ou ne peut pas être surveillé
    /// (l'appelant revient alors à un rescan périodique).
    pub fn new(dir: &Path) -> Option<Self> {
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: chemin valide pendant l'appel ; le handle est fermé dans Drop.
        let h = unsafe { FindFirstChangeNotificationW(&HSTRING::from(dir.as_os_str()), true, filter) }.ok()?;
        Some(Self(h))
    }

    /// Vrai si le dossier a changé depuis le dernier appel (non bloquant).
    pub fn changed(&self) -> bool {
        // SAFETY: handle valide tant que `self` existe.
        unsafe {
            if WaitForSingleObject(self.0, 0) != WAIT_OBJECT_0 {
                return false;
            }
            let _ = FindNextChangeNotification(self.0);
        }
        true
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        // SAFETY: handle obtenu de FindFirstChangeNotificationW.
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn detects_new_file() {
        let dir = std::env::temp_dir().join(format!("clipr-dirwatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = super::DirWatch::new(&dir).expect("watch");
        assert!(!w.changed());
        std::fs::write(dir.join("a.mp4"), b"x").unwrap();
        // La notification est asynchrone : on laisse un court délai.
        let ok = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            w.changed()
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok);
    }
}
