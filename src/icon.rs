//! Dessin de l'icône de Clipr (point « REC » sur carré arrondi sombre),
//! partagé par `build.rs` (icône de l'exe), l'icône de notification et la
//! fenêtre : une seule source pour un rendu identique partout.
#![allow(dead_code)]

/// Pixel RGBA (non prémultiplié) de l'icône de taille `s`, suréchantillonné 4×4.
pub fn pixel(x: u32, y: u32, s: u32, recording: bool) -> [u8; 4] {
    let sf = s as f32;
    let (mut bg, mut dot, mut rim) = (0.0f32, 0.0f32, 0.0f32);
    for sy in 0..4 {
        for sx in 0..4 {
            let px = (x as f32 + (sx as f32 + 0.5) / 4.0) / sf;
            let py = (y as f32 + (sy as f32 + 0.5) / 4.0) / sf;
            // Carré arrondi (marge 4 %, rayon 22 %).
            let (m, r) = (0.04, 0.22);
            let qx = (px - 0.5).abs() - (0.5 - m - r);
            let qy = (py - 0.5).abs() - (0.5 - m - r);
            let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
            if d <= 0.0 {
                bg += 1.0;
                let c = ((px - 0.5).powi(2) + (py - 0.5).powi(2)).sqrt();
                if c <= 0.25 {
                    dot += 1.0;
                } else if c <= 0.31 {
                    rim += 1.0;
                }
            }
        }
    }
    let (bg, dot, rim) = (bg / 16.0, dot / 16.0, rim / 16.0);
    if bg == 0.0 {
        return [0, 0, 0, 0];
    }
    // Fond sombre, anneau clair, point rouge « REC ».
    let mix = |base: f32, ring: f32, red: f32| -> u8 {
        let other = (bg - dot - rim).max(0.0);
        ((base * other + ring * rim + red * dot) / bg).round() as u8
    };
    // En pause, le point devient gris.
    let red = if recording { [232.0, 37.0, 37.0] } else { [128.0, 130.0, 138.0] };
    [mix(24.0, 236.0, red[0]), mix(26.0, 236.0, red[1]), mix(33.0, 240.0, red[2]), (bg * 255.0).round() as u8]
}

pub fn image(s: u32, recording: bool) -> Vec<[u8; 4]> {
    (0..s * s).map(|i| pixel(i % s, i / s, s, recording)).collect()
}

/// Octets RGBA à plat.
pub fn rgba(s: u32, recording: bool) -> Vec<u8> {
    image(s, recording).concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_when_recording_grey_when_paused() {
        let on = image(32, true);
        let off = image(32, false);
        let center = (16 * 32 + 16) as usize;
        assert_eq!(on[center], [232, 37, 37, 255]);
        assert_eq!(off[center], [128, 130, 138, 255]);
        assert_eq!(on[0][3], 0, "coin transparent (carré arrondi)");
    }
}
