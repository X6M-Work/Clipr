//! Mixage audio sur une ligne de temps absolue (index d'échantillon sur QPC).
//!
//! Chaque source (son système, micro) écrit ses échantillons à leur position
//! horodatée ; les trous restent à zéro (= silence). Quand une position est
//! plus ancienne que « maintenant − latence », elle est finalisée et envoyée à
//! l'encodeur AAC. Ce modèle règle d'un coup :
//! - le loopback WASAPI qui ne livre rien quand aucun son ne joue ;
//! - le mixage de deux périphériques aux horloges différentes ;
//! - la synchro avec la vidéo (même horloge QPC).

use std::collections::VecDeque;

use crate::clock::TICKS_PER_SEC;

pub const RATE: i64 = 48_000;
pub const CHANNELS: usize = 2;

/// Index absolu d'échantillon correspondant à un instant QPC (100 ns).
pub fn ticks_to_index(t: i64) -> i64 {
    ((t as i128 * RATE as i128) / TICKS_PER_SEC as i128) as i64
}

pub fn index_to_ticks(i: i64) -> i64 {
    ((i as i128 * TICKS_PER_SEC as i128) / RATE as i128) as i64
}

pub struct MixBuf {
    /// Index absolu de la première trame du buffer.
    start: i64,
    /// Trames entrelacées (stéréo), accumulateur 32 bits pour sommer sans saturer.
    buf: VecDeque<i32>,
}

impl MixBuf {
    pub fn new(start: i64) -> Self {
        Self { start, buf: VecDeque::with_capacity(RATE as usize * CHANNELS / 2) }
    }

    pub fn start(&self) -> i64 {
        self.start
    }

    /// Ajoute (somme) `frames` (stéréo i16 entrelacé) à la position `at`.
    /// Ce qui tombe avant le début (déjà finalisé) est ignoré.
    #[cfg(test)]
    pub fn add(&mut self, at: i64, frames: &[i16]) {
        self.add_scaled(at, frames, 100);
    }

    /// Comme `add`, avec un volume en pourcentage (100 = inchangé).
    pub fn add_scaled(&mut self, at: i64, frames: &[i16], percent: u32) {
        let n = (frames.len() / CHANNELS) as i64;
        if n <= 0 {
            return;
        }
        let skip = (self.start - at).clamp(0, n);
        if skip >= n {
            return;
        }
        let first = at + skip;
        let offset_frames = (first - self.start) as usize;
        let remaining_frames = (n - skip) as usize;
        // Garde-fou : ignore un horodatage aberrant (> 10 s dans le futur).
        if offset_frames.saturating_add(remaining_frames) > (RATE as usize) * 10 {
            return;
        }
        let offset = offset_frames * CHANNELS;
        let needed = offset + remaining_frames * CHANNELS;
        if self.buf.len() < needed {
            self.buf.resize(needed, 0);
        }
        let src = &frames[(skip as usize) * CHANNELS..];
        // Parcours par tranches contiguës (au plus deux) plutôt qu'un accès
        // indexé au VecDeque par échantillon.
        let (a, b) = self.buf.as_mut_slices();
        let (a, b) = if offset < a.len() {
            (&mut a[offset..], b)
        } else {
            (&mut b[offset - a.len()..], &mut [][..])
        };
        let (sa, sb) = src.split_at(src.len().min(a.len()));
        if percent == 100 {
            for (d, s) in a.iter_mut().zip(sa).chain(b.iter_mut().zip(sb)) {
                *d += *s as i32;
            }
        } else {
            let g = percent as i32;
            for (d, s) in a.iter_mut().zip(sa).chain(b.iter_mut().zip(sb)) {
                *d += *s as i32 * g / 100;
            }
        }
    }

    /// Finalise toutes les trames avant l'index `upto` (silence si rien n'a été écrit).
    pub fn take_until(&mut self, upto: i64, out: &mut Vec<i16>) {
        let n = (upto - self.start).max(0) as usize;
        if n == 0 {
            return;
        }
        let have = self.buf.len().min(n * CHANNELS);
        out.extend(self.buf.drain(..have).map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16));
        out.resize(out.len() + n * CHANNELS - have, 0);
        self.start = upto;
    }
}

/// Suivi de continuité d'une source : on fait confiance au compteur
/// d'échantillons tant que l'horodatage QPC reste à ±10 ms, sinon on se
/// recale (gigue des horodatages vs dérive réelle / trou).
pub struct SourceClock {
    next: Option<i64>,
}

const RESYNC_FRAMES: i64 = RATE / 100; // 10 ms

impl SourceClock {
    pub fn new() -> Self {
        Self { next: None }
    }

    pub fn reset(&mut self) {
        self.next = None;
    }

    /// Position où écrire un paquet de `n` trames horodaté `qpc_index`.
    pub fn place(&mut self, qpc_index: i64, n: i64) -> i64 {
        let at = match self.next {
            Some(next) if (qpc_index - next).abs() <= RESYNC_FRAMES => next,
            _ => qpc_index,
        };
        self.next = Some(at + n);
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test --release mix_bench -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mix_bench() {
        let pkt: Vec<i16> = (0..480 * CHANNELS).map(|i| (i as i16).wrapping_mul(37)).collect();
        let mut m = MixBuf::new(0);
        let mut out = Vec::new();
        let t = std::time::Instant::now();
        // 10 min de deux sources (paquets de 10 ms) + finalisation toutes les 20 ms.
        for k in 0..60_000i64 {
            m.add_scaled(k * 480, &pkt, 100);
            m.add_scaled(k * 480, &pkt, 80);
            if k % 2 == 1 {
                out.clear();
                m.take_until((k - 1) * 480, &mut out);
            }
        }
        eprintln!("10 min de mixage à 2 sources : {} ms", t.elapsed().as_millis());
    }

    #[test]
    fn mixes_and_fills_silence() {
        let mut m = MixBuf::new(100);
        m.add(80, &[9, 9, 9, 9]); // entièrement avant le début : ignoré (pas de panique)
        m.add(100 + RATE * 60, &[9, 9]); // trop loin dans le futur : ignoré
        m.add(102, &[1000, 1000, 1000, 1000]); // trames 102-103
        m.add(103, &[32000, 32000]); // trame 103, saturation (1000 + 32000)
        m.add(98, &[5, 5, 5, 5, 5, 5]); // 98-100 : seule 100 compte
        m.add_scaled(104, &[1000, -1000], 50); // trame 104 à 50 %
        let mut out = Vec::new();
        m.take_until(105, &mut out);
        assert_eq!(out, vec![5, 5, 0, 0, 1000, 1000, 32767, 32767, 500, -500]);
        assert_eq!(m.start(), 105);
        m.take_until(104, &mut out);
        assert_eq!(out.len(), 10);
    }

    #[test]
    fn clock_tolerates_jitter_and_resyncs() {
        let mut c = SourceClock::new();
        assert_eq!(c.place(1000, 480), 1000);
        assert_eq!(c.place(1485, 480), 1480); // gigue 5 ms : continu
        assert_eq!(c.place(5000, 480), 5000); // trou : recalage
    }

    #[test]
    fn index_roundtrip() {
        let t = 123_456_789_012;
        let i = ticks_to_index(t);
        assert!((index_to_ticks(i) - t).abs() < TICKS_PER_SEC / RATE + 1);
    }
}
