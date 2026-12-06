//! Porte de bruit pour le micro : coupe le signal entre les phrases (clavier,
//! souffle, ventilateur) et le rouvre dès qu'on parle.
//!
//! Niveau mesuré par blocs de 10 ms (RMS) avec hystérésis (ouverture à
//! −40 dBFS, fermeture sous −46 dBFS), maintien de 250 ms pour ne pas couper
//! les fins de mots, et rampes de gain (5 ms à l'ouverture, 100 ms à la
//! fermeture) pour éviter les clics. Coût : quelques opérations par échantillon.

use crate::audio_mix::{CHANNELS, RATE};

const BLOCK: usize = (RATE / 100) as usize; // 10 ms
const OPEN_RMS: f32 = 0.01; // −40 dBFS
const CLOSE_RMS: f32 = 0.005; // −46 dBFS
const HOLD_FRAMES: i64 = RATE / 4; // 250 ms
const ATTACK_STEP: f32 = 1.0 / (RATE as f32 * 0.005);
const RELEASE_STEP: f32 = 1.0 / (RATE as f32 * 0.100);

/// Seuil RMS (pleine échelle 1.0) exprimé en énergie moyenne d'échantillons i16.
fn threshold_sq(rms: f32) -> f64 {
    let t = rms as f64 * 32768.0;
    t * t
}

pub struct NoiseGate {
    gain: f32,
    open: bool,
    hold: i64,
}

impl Default for NoiseGate {
    fn default() -> Self {
        Self { gain: 0.0, open: false, hold: 0 }
    }
}

impl NoiseGate {
    /// Traite en place des échantillons stéréo entrelacés.
    pub fn process(&mut self, samples: &mut [i16]) {
        for block in samples.chunks_mut(BLOCK * CHANNELS) {
            let frames = block.len() / CHANNELS;
            if frames == 0 {
                continue;
            }
            // Énergie moyenne comparée aux seuils au carré : somme entière
            // exacte, sans division ni racine par échantillon.
            let sum: i64 = block.iter().map(|&s| s as i64 * s as i64).sum();
            let mean_sq = sum as f64 / block.len() as f64;
            if mean_sq >= threshold_sq(OPEN_RMS) {
                self.open = true;
                self.hold = HOLD_FRAMES;
            } else if mean_sq < threshold_sq(CLOSE_RMS) {
                self.hold -= frames as i64;
                if self.hold <= 0 {
                    self.open = false;
                }
            }
            let target = if self.open { 1.0 } else { 0.0 };
            // Régime établi : porte ouverte (signal intact) ou fermée (silence).
            if self.gain == target {
                if target == 0.0 {
                    block.fill(0);
                }
                continue;
            }
            for frame in block.as_chunks_mut::<CHANNELS>().0 {
                self.gain = if self.gain < target {
                    (self.gain + ATTACK_STEP).min(target)
                } else {
                    (self.gain - RELEASE_STEP).max(target)
                };
                if self.gain < 1.0 {
                    for s in frame {
                        *s = (*s as f32 * self.gain) as i16;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize, amp: f32) -> Vec<i16> {
        (0..frames)
            .flat_map(|i| {
                let v = (amp * 32767.0 * (i as f32 * 0.07).sin()) as i16;
                [v, v]
            })
            .collect()
    }

    fn peak(s: &[i16]) -> i16 {
        s.iter().map(|v| v.saturating_abs()).max().unwrap_or(0)
    }

    #[test]
    fn mutes_noise_passes_voice_and_holds() {
        let mut g = NoiseGate::default();
        // Bruit de fond faible (−52 dBFS) : coupé.
        let mut noise = tone(4800, 0.0025);
        g.process(&mut noise);
        assert_eq!(peak(&noise), 0);
        // Voix : passe (après une rampe de 5 ms).
        let mut voice = tone(4800, 0.3);
        g.process(&mut voice);
        assert!(peak(&voice[480..]) > 9000, "voix atténuée : {}", peak(&voice[480..]));
        // Silence juste après : maintenu 250 ms (le bruit passe encore)…
        let mut tail = tone(2400, 0.0025);
        g.process(&mut tail);
        assert!(peak(&tail) > 0);
        // …puis refermé après maintien + relâchement.
        let mut later = tone(48_000, 0.0025);
        g.process(&mut later);
        assert_eq!(peak(&later[later.len() - 960..]), 0);
    }
}
