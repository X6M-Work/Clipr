//! Reprise de lecture des longs enregistrements : la position atteinte à la
//! fermeture du lecteur est gardée dans un flux NTFS du clip
//! (`clip.mp4:clipr.resume`, comme les favoris). Elle suit le clip renommé ou
//! déplacé et disparaît avec lui, sans index à tenir.

use std::path::Path;

const STREAM: &str = "clipr.resume";
/// Clips plus courts : relus depuis le début, rien n'est retenu.
const MIN_DURATION: f64 = 120.0;
/// Position trop proche du début ou de la fin : pas de reprise.
const MIN_POS: f64 = 15.0;
const END_MARGIN: f64 = 10.0;

/// Position à retenir pour un clip de cette durée, ou `None` (début, fin,
/// clip court).
pub fn worth_keeping(pos: f64, duration: f64) -> Option<f64> {
    (duration >= MIN_DURATION && pos >= MIN_POS && pos <= duration - END_MARGIN).then_some(pos)
}

/// Position retenue pour ce clip.
pub fn load(path: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(crate::favorites::stream(path, STREAM)).ok()?;
    text.trim().parse::<f64>().ok().filter(|p| p.is_finite() && *p > 0.0)
}

/// Retient (`Some`) ou oublie (`None`) la position ; ne réécrit rien si elle
/// n'a pas changé à la seconde près.
pub fn store(path: &Path, pos: Option<f64>) {
    let old = load(path);
    let same = match (old, pos) {
        (Some(a), Some(b)) => (a - b).abs() < 1.0,
        (None, None) => true,
        _ => false,
    };
    if same || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("part")) {
        return;
    }
    let text = pos.map(|p| format!("{p:.1}"));
    let _ = crate::favorites::write_stream(path, STREAM, text.as_deref().map(str::as_bytes));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_middle_of_long_clips() {
        assert_eq!(worth_keeping(60.0, 600.0), Some(60.0));
        assert_eq!(worth_keeping(60.0, 90.0), None, "clip court");
        assert_eq!(worth_keeping(5.0, 600.0), None, "début");
        assert_eq!(worth_keeping(595.0, 600.0), None, "fin");
    }

    #[test]
    fn position_round_trips_and_keeps_date() {
        let dir = std::env::temp_dir().join(format!("clipr-resume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("Clipr_session.mp4");
        std::fs::write(&a, b"video").unwrap();
        let before = std::fs::metadata(&a).unwrap().modified().unwrap();

        assert_eq!(load(&a), None);
        store(&a, Some(754.26));
        assert_eq!(load(&a), Some(754.3));
        assert_eq!(std::fs::metadata(&a).unwrap().modified().unwrap(), before);
        assert_eq!(std::fs::read(&a).unwrap(), b"video");
        store(&a, None);
        assert_eq!(load(&a), None);
        store(&a, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
