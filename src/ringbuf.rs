//! Ring buffer de paquets **déjà encodés** (jamais d'images brutes).
//!
//! Invariants :
//! - la vidéo commence toujours par une image-clé ;
//! - on retire des GOP entiers : le buffer couvre entre `max_dur` et
//!   `max_dur + 1 GOP` (1 s) de vidéo ;
//! - l'audio est coupé pour ne pas remonter avant la première image vidéo ;
//! - un plafond d'octets protège contre un débit anormal.

use std::collections::VecDeque;

use crate::packet::Packet;

pub struct Ring {
    video: VecDeque<Packet>,
    audio: VecDeque<Packet>,
    /// Piste « jeu seul » (optionnelle), permet de retirer le micro après coup.
    game: VecDeque<Packet>,
    /// Piste « micro seul » (optionnelle), découpée comme l'audio principal.
    mic: VecDeque<Packet>,
    max_dur: i64,
    max_bytes: usize,
    bytes: usize,
}

/// Copie instantanée du buffer (les octets sont partagés via `Arc`).
#[derive(Default)]
pub struct Snapshot {
    pub video: Vec<Packet>,
    pub audio: Vec<Packet>,
    /// Jeu seul (piste séparée sans micro), vide si la séparation est désactivée.
    pub game: Vec<Packet>,
    /// Micro seul (piste séparée), vide si la séparation est désactivée.
    pub mic: Vec<Packet>,
}

impl Ring {
    /// `max_dur` en 100 ns.
    pub fn new(max_dur: i64, max_bytes: usize) -> Self {
        Self {
            video: VecDeque::new(),
            audio: VecDeque::new(),
            game: VecDeque::new(),
            mic: VecDeque::new(),
            max_dur,
            max_bytes,
            bytes: 0,
        }
    }

    pub fn push_video(&mut self, p: Packet) {
        if self.video.is_empty() && !p.key {
            return; // on attend la première image-clé
        }
        self.bytes += p.data.len();
        self.video.push_back(p);
        self.evict();
    }

    pub fn push_audio(&mut self, p: Packet) {
        self.bytes += p.data.len();
        self.audio.push_back(p);
        self.evict_audio();
    }

    pub fn push_game(&mut self, p: Packet) {
        self.bytes += p.data.len();
        self.game.push_back(p);
        self.evict_audio();
    }

    pub fn push_mic(&mut self, p: Packet) {
        self.bytes += p.data.len();
        self.mic.push_back(p);
        self.evict_audio();
    }

    pub fn set_limits(&mut self, max_dur: i64, max_bytes: usize) {
        self.max_dur = max_dur;
        self.max_bytes = max_bytes;
        self.evict();
    }

    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.game.clear();
        self.mic.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    pub fn video_duration(&self) -> i64 {
        match (self.video.front(), self.video.back()) {
            (Some(a), Some(b)) => b.pts + b.duration - a.pts,
            _ => 0,
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    fn evict(&mut self) {
        let Some(newest) = self.video.back().map(|p| p.pts + p.duration) else { return };
        let cutoff = newest - self.max_dur;
        // Position de la 2e image-clé : si elle est déjà assez ancienne (ou si
        // le plafond d'octets est dépassé), le premier GOP entier est inutile.
        while let Some(next_key) = self.video.iter().skip(1).position(|p| p.key).map(|i| i + 1) {
            if self.video[next_key].pts > cutoff && self.bytes <= self.max_bytes {
                break;
            }
            for p in self.video.drain(..next_key) {
                self.bytes -= p.data.len();
            }
        }
        self.evict_audio();
    }

    fn evict_audio(&mut self) {
        // Sans vidéo, on garde au plus `max_dur` d'audio.
        let newest = self
            .audio
            .back()
            .into_iter()
            .chain(self.game.back())
            .chain(self.mic.back())
            .map(|a| a.pts)
            .max();
        let start = match self.video.front() {
            Some(v) => v.pts,
            None => newest.map_or(0, |t| t - self.max_dur),
        };
        for q in [&mut self.audio, &mut self.game, &mut self.mic] {
            while let Some(a) = q.front() {
                if a.pts + a.duration <= start {
                    self.bytes -= a.data.len();
                    q.pop_front();
                } else {
                    break;
                }
            }
        }
    }

    /// Copie le buffer. Coût : clonage de quelques milliers d'`Arc`, ~µs.
    pub fn snapshot(&self) -> Snapshot {
        let video: Vec<Packet> = self.video.iter().cloned().collect();
        let (start, end) = match (video.first(), video.last()) {
            (Some(a), Some(b)) => (a.pts, b.pts + b.duration),
            _ => (i64::MIN, i64::MAX),
        };
        let within = |q: &VecDeque<Packet>| -> Vec<Packet> {
            q.iter().filter(|a| a.pts + a.duration > start && a.pts < end).cloned().collect()
        };
        Snapshot { audio: within(&self.audio), game: within(&self.game), mic: within(&self.mic), video }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 10_000_000;

    fn vpkt(i: i64, fps: i64) -> Packet {
        Packet { data: vec![0u8; 100].into(), pts: i * S / fps, duration: S / fps, key: i % fps == 0 }
    }

    #[test]
    fn keeps_duration_and_starts_on_key() {
        let mut r = Ring::new(30 * S, usize::MAX);
        for i in 0..60 * 100 {
            r.push_video(vpkt(i, 60));
        }
        let snap = r.snapshot();
        assert!(snap.video[0].key);
        let d = r.video_duration();
        assert!((30 * S..=31 * S).contains(&d), "durée {d}");
        assert_eq!(r.bytes(), snap.video.len() * 100);
    }

    #[test]
    fn waits_for_first_key() {
        let mut r = Ring::new(30 * S, usize::MAX);
        r.push_video(vpkt(1, 60));
        assert!(r.snapshot().video.is_empty());
        r.push_video(vpkt(60, 60));
        assert_eq!(r.snapshot().video.len(), 1);
    }

    #[test]
    fn byte_cap_evicts_gops() {
        let mut r = Ring::new(30 * S, 100 * 120);
        for i in 0..60 * 10 {
            r.push_video(vpkt(i, 60));
        }
        assert!(r.bytes() <= 100 * 120 + 100 * 60);
        assert!(r.snapshot().video[0].key);
    }

    #[test]
    fn audio_trimmed_to_video() {
        let mut r = Ring::new(2 * S, usize::MAX);
        for i in 0..60 * 5 {
            r.push_video(vpkt(i, 60));
            // audio 1024 échantillons @48k ≈ 21,3 ms
            let ad = 1024 * S / 48_000;
            while r.audio.back().map_or(0, |a| a.pts + a.duration) < (i + 1) * S / 60 {
                let pts = r.audio.back().map_or(0, |a| a.pts + a.duration);
                r.push_audio(Packet { data: vec![1u8; 10].into(), pts, duration: ad, key: true });
            }
        }
        let snap = r.snapshot();
        let v0 = snap.video[0].pts;
        assert!(snap.audio[0].pts + snap.audio[0].duration > v0);
        assert!(snap.audio[0].pts <= v0);
    }
}
