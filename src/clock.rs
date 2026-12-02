//! Horloge commune audio/vidéo : QueryPerformanceCounter exprimé en 100 ns.
//!
//! `Direct3D11CaptureFrame::SystemRelativeTime` (WGC) et le `u64QPCPosition`
//! de WASAPI sont déjà dans cette unité et sur cette base : tous les
//! horodatages du pipeline sont donc comparables directement.

use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

fn freq() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: pointeur de sortie valide ; ne peut pas échouer depuis Windows XP.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

/// Instant présent, en unités de 100 ns sur la base QPC.
pub fn now_100ns() -> i64 {
    let mut c = 0i64;
    // SAFETY: pointeur de sortie valide.
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    ((c as i128 * 10_000_000) / freq() as i128) as i64
}

pub const TICKS_PER_SEC: i64 = 10_000_000;
