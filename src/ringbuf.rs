//! Ring buffer de paquets **déjà encodés** (jamais d'images brutes).
//!
//! Invariants :
//! - la vidéo commence toujours par une image-clé ;
//! - on retire des GOP entiers : le buffer couvre entre `max_dur` et
//!   `max_dur + 1 GOP` (1 s) de vidéo ;
//! - l'audio est coupé pour ne pas remonter avant la première image vidéo ;
//! - un plafond d'octets protège contre un débit anormal.

use std::collections::VecDeque;

use crate::diskring::{DiskStore, Segment};
use crate::packet::Packet;

/// Marge audio au-delà de `max_dur` (2 GOP de 1 s) : en régime normal la
/// première image vidéo est toujours plus récente, cette borne ne joue que si
/// la vidéo s'arrête alors que l'audio continue.
const AUDIO_SLACK: i64 = 2 * 10_000_000;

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
    /// Replay sur disque : les paquets du ring ne portent que des localisateurs.
    disk: Option<DiskStore>,
    /// Session complète sans replay séparé : les paquets poussés sont des
    /// localisateurs dans le spool de la session, relu à la sauvegarde.
    spool: Option<std::sync::Arc<Segment>>,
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
    /// Replay sur disque : segments à garder pour relire les paquets
    /// (localisateurs) ; vide en mode RAM.
    pub pins: Vec<std::sync::Arc<Segment>>,
}

impl Snapshot {
    /// Octets d'un paquet : partagés en mode RAM, relus un à un sur disque en
    /// mode replay disque (le muxage ne tient jamais tout le clip en mémoire).
    pub fn bytes(&self, p: &Packet) -> anyhow::Result<std::sync::Arc<[u8]>> {
        if self.pins.is_empty() {
            Ok(p.data.clone())
        } else {
            crate::diskring::read(p, &self.pins).map(std::sync::Arc::from)
        }
    }

    /// Ne garde que les `span` dernières unités de 100 ns (clip court), en
    /// partant de l'image clé qui les couvre ; l'audio suit la vidéo gardée.
    pub fn keep_last(&mut self, span: i64) {
        let Some(last) = self.video.last() else { return };
        let from = last.pts + last.duration - span;
        let Some(k) = self.video.iter().rposition(|p| p.key && p.pts <= from) else { return };
        if k == 0 {
            return;
        }
        self.video.drain(..k);
        let start = self.video[0].pts;
        for q in [&mut self.audio, &mut self.game, &mut self.mic] {
            q.retain(|a| a.pts + a.duration > start);
        }
    }

    /// Matérialise les paquets disque/spool en RAM si nécessaire (rare :
    /// uniquement quand un post-roll enjambe un changement de mode de stockage).
    fn materialize_into_ram(&mut self) {
        if self.pins.is_empty() {
            return;
        }
        for q in [&mut self.video, &mut self.audio, &mut self.game, &mut self.mic] {
            for p in q.iter_mut() {
                if let Ok(bytes) = crate::diskring::read(p, &self.pins) {
                    p.data = std::sync::Arc::from(bytes);
                }
            }
        }
        self.pins.clear();
    }

    /// Prolonge ce snapshot avec les paquets plus récents d'un snapshot pris
    /// plus tard (post-roll) : le début reste celui d'origine même si le ring
    /// a avancé entre-temps. Les segments disque des deux restent épinglés.
    pub fn extend_with(&mut self, mut later: Snapshot) {
        fn append(dst: &mut Vec<Packet>, src: Vec<Packet>) {
            let after = dst.last().map_or(i64::MIN, |p| p.pts);
            dst.extend(src.into_iter().filter(|p| p.pts > after));
        }
        if self.video.is_empty() {
            *self = later;
            return;
        }
        if self.pins.is_empty() != later.pins.is_empty() {
            self.materialize_into_ram();
            later.materialize_into_ram();
        }
        append(&mut self.video, later.video);
        append(&mut self.audio, later.audio);
        append(&mut self.game, later.game);
        append(&mut self.mic, later.mic);
        for p in later.pins {
            if !self.pins.iter().any(|q| std::sync::Arc::ptr_eq(q, &p)) {
                self.pins.push(p);
            }
        }
    }

    /// Taille des octets d'un paquet, sans les relire.
    pub fn payload_len(&self, p: &Packet) -> usize {
        if self.pins.is_empty() {
            p.data.len()
        } else {
            crate::diskring::stored_len(p)
        }
    }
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
            disk: None,
            spool: None,
        }
    }

    /// Passe le replay sur disque (`Some(dossier)`) ou en RAM (`None`) ; le
    /// contenu actuel est vidé.
    pub fn set_disk(&mut self, dir: Option<&std::path::Path>) -> anyhow::Result<()> {
        self.clear();
        self.disk = match dir {
            Some(d) => Some(DiskStore::new(d)?),
            None => None,
        };
        Ok(())
    }

    /// Bascule le replay sur le spool d'une session complète (`Some`) : il
    /// n'en garde que des localisateurs, sans seconde copie des paquets ; ou
    /// le rétablit (`None`). Le ring est vidé dans les deux cas.
    pub fn set_spool(&mut self, spool: Option<std::sync::Arc<Segment>>) {
        self.clear();
        self.spool = spool;
    }

    #[cfg(test)]
    pub fn is_spool(&self) -> bool {
        self.spool.is_some()
    }

    /// Paquet à pousser : le localisateur du spool en mode session, le paquet
    /// lui-même sinon (choisi sous le verrou du ring, donc jamais mélangés).
    pub fn route(&self, p: Packet, spool_loc: Option<Packet>) -> Option<Packet> {
        match &self.spool {
            Some(s) => spool_loc.filter(|l| crate::diskring::locator_segment(l) == Some(s.id())),
            None => Some(p),
        }
    }

    /// En mode disque, écrit les octets et renvoie le localisateur. Sur erreur
    /// d'écriture (disque plein…), repasse en RAM en vidant le replay : un
    /// ring ne mélange jamais localisateurs et données.
    fn store(&mut self, p: Packet) -> Packet {
        if self.spool.is_some() {
            return p; // déjà un localisateur dans le spool
        }
        let Some(d) = self.disk.as_mut() else { return p };
        match d.store(&p) {
            Ok(loc) => loc,
            Err(e) => {
                tracing::error!("replay sur disque : {e} ; retour en RAM");
                self.clear();
                self.disk = None;
                p
            }
        }
    }

    /// Plus ancien instant encore référencé par le ring (pour libérer les segments).
    fn prune_disk(&mut self) {
        let Some(d) = self.disk.as_mut() else { return };
        let oldest = [&self.video, &self.audio, &self.game, &self.mic]
            .iter()
            .filter_map(|q| q.front().map(|p| p.pts))
            .min()
            .unwrap_or(i64::MAX);
        d.prune(oldest);
    }

    pub fn push_video(&mut self, p: Packet) {
        if self.video.is_empty() && !p.key {
            return; // on attend la première image-clé
        }
        let p = self.store(p);
        if self.video.is_empty() && !p.key {
            return; // retour en RAM juste après une erreur disque
        }
        self.bytes += p.data.len();
        self.video.push_back(p);
        self.evict();
        self.prune_disk();
    }

    pub fn push_audio(&mut self, p: Packet) {
        let p = self.store(p);
        self.bytes += p.data.len();
        self.audio.push_back(p);
        self.evict_audio();
        self.prune_disk();
    }

    pub fn push_game(&mut self, p: Packet) {
        let p = self.store(p);
        self.bytes += p.data.len();
        self.game.push_back(p);
        self.evict_audio();
        self.prune_disk();
    }

    pub fn push_mic(&mut self, p: Packet) {
        let p = self.store(p);
        self.bytes += p.data.len();
        self.mic.push_back(p);
        self.evict_audio();
        self.prune_disk();
    }

    pub fn set_limits(&mut self, max_dur: i64, max_bytes: usize) {
        self.max_dur = max_dur;
        self.max_bytes = max_bytes;
        self.evict();
        // Durée fortement réduite : rendre la place des index devenus inutiles
        // (jusqu'à ~1,4 Mo pour 300 s à 120 i/s), sans réallouer à chaque paquet.
        for q in [&mut self.video, &mut self.audio, &mut self.game, &mut self.mic] {
            if q.capacity() > 2 * q.len() + 256 {
                q.shrink_to(q.len() + q.len() / 4);
            }
        }
    }

    /// Vide le buffer (pause, redémarrage) et libère aussi les index.
    pub fn clear(&mut self) {
        self.video = VecDeque::new();
        self.audio = VecDeque::new();
        self.game = VecDeque::new();
        self.mic = VecDeque::new();
        self.bytes = 0;
        if let Some(d) = self.disk.as_mut() {
            d.reset();
        }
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
        // Un seul GOP qui dépasse à lui seul le plafond (encodeur qui ne
        // produit plus d'image-clé) : on l'abandonne, `push_video` reprendra
        // à la prochaine image-clé.
        if self.bytes > self.max_bytes && !self.video.is_empty() {
            for p in self.video.drain(..) {
                self.bytes -= p.data.len();
            }
        }
        self.evict_audio();
    }

    fn evict_audio(&mut self) {
        // L'audio ne remonte jamais avant la première image vidéo, ni (vidéo
        // figée ou absente) au-delà de `max_dur` + 2 GOP avant le plus récent.
        let newest = self
            .audio
            .back()
            .into_iter()
            .chain(self.game.back())
            .chain(self.mic.back())
            .map(|a| a.pts)
            .max();
        let floor = newest.map_or(i64::MIN, |t| t - self.max_dur - AUDIO_SLACK);
        let start = self.video.front().map_or(floor, |v| v.pts.max(floor));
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
        Snapshot {
            audio: within(&self.audio),
            game: within(&self.game),
            mic: within(&self.mic),
            video,
            pins: self.disk.as_ref().map(DiskStore::pins).unwrap_or_default().into_iter().chain(self.spool.clone()).collect(),
        }
    }
}

#[cfg(test)]
mod disk_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn disk_ring_matches_ram_ring() {
        const S: i64 = 10_000_000;
        let dir = std::env::temp_dir().join(format!("clipr-ring-disk-{}", std::process::id()));
        let mut ram = Ring::new(5 * S, usize::MAX);
        let mut disk = Ring::new(5 * S, usize::MAX);
        disk.set_disk(Some(&dir)).unwrap();
        // 30 s à 30 i/s (clé chaque seconde) + audio : plusieurs segments créés puis libérés.
        for i in 0..900i64 {
            let v = Packet { data: Arc::from(vec![(i % 251) as u8; 1000 + (i as usize % 7)]), pts: i * S / 30, duration: S / 30, key: i % 30 == 0 };
            ram.push_video(v.clone());
            disk.push_video(v);
            if i % 2 == 0 {
                let a = Packet { data: Arc::from(vec![(i % 13) as u8; 9]), pts: i * S / 30, duration: S / 15, key: true };
                ram.push_audio(a.clone());
                disk.push_audio(a);
            }
        }
        let segs = std::fs::read_dir(&dir).unwrap().count();
        assert!(segs <= 2, "segments anciens libérés ({segs})");
        assert!(disk.bytes() < ram.bytes() / 5, "le ring disque ne garde que des localisateurs");
        let (a, b) = (ram.snapshot(), disk.snapshot());
        assert!(!b.video.is_empty() && !b.pins.is_empty());
        for (x, y) in [(&a.video, &b.video), (&a.audio, &b.audio)] {
            assert_eq!(x.len(), y.len());
            assert!(x.iter().zip(y).all(|(p, q)| p.pts == q.pts
                && p.key == q.key
                && b.payload_len(q) == p.data.len()
                && b.bytes(q).unwrap() == p.data));
        }
        drop(b);
        disk.set_disk(None).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "retour en RAM : segments supprimés");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use std::sync::Arc;

    fn pkt(pts: i64, key: bool) -> Packet {
        Packet { data: Arc::from(vec![0u8; 10]), pts, duration: 1, key }
    }

    #[test]
    fn clear_and_shorter_limit_release_capacity() {
        let mut r = Ring::new(100_000, usize::MAX);
        for i in 0..10_000 {
            r.push_video(pkt(i, i % 100 == 0));
        }
        assert!(r.video.capacity() >= 10_000);
        r.set_limits(1_000, usize::MAX);
        assert!(r.video.len() <= 1_100 && r.video.capacity() < 4_000, "len {} cap {}", r.video.len(), r.video.capacity());
        r.clear();
        assert_eq!(r.video.capacity(), 0);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn post_roll_extends_without_losing_the_start() {
        use std::sync::Arc;
        let pk = |pts: i64| Packet { data: Arc::from(vec![0u8; 2]), pts, duration: 1, key: pts % 10 == 0 };
        let snap = |r: std::ops::Range<i64>| super::Snapshot {
            video: r.clone().map(pk).collect(),
            audio: r.clone().map(pk).collect(),
            game: Vec::new(),
            mic: Vec::new(),
            pins: Vec::new(),
        };
        // À l'appui : 0..30 ; 20 unités plus tard le ring a avancé : 20..50.
        let mut s = snap(0..30);
        s.extend_with(snap(20..50));
        assert_eq!(s.video.first().unwrap().pts, 0, "début conservé");
        assert_eq!(s.video.len(), 50, "sans doublon");
        assert!(s.video.windows(2).all(|w| w[1].pts == w[0].pts + 1));
        assert_eq!(s.audio.len(), 50);
        // Rien à l'appui (pipeline qui démarre) : le second snapshot seul.
        let mut e = snap(0..0);
        e.extend_with(snap(5..8));
        assert_eq!(e.video.len(), 3);
    }

    #[test]
    fn keep_last_starts_on_a_keyframe() {
        use std::sync::Arc;
        const S: i64 = 10_000_000;
        let pk = |pts: i64, key: bool| Packet { data: Arc::from(vec![0u8; 4]), pts, duration: S / 10, key };
        // 10 s de vidéo (10 i/s, clé chaque seconde) et d'audio.
        let video: Vec<Packet> = (0..100).map(|i| pk(i * S / 10, i % 10 == 0)).collect();
        let audio: Vec<Packet> = (0..100).map(|i| pk(i * S / 10, true)).collect();
        let mut snap = super::Snapshot { video: video.clone(), audio: audio.clone(), game: Vec::new(), mic: audio.clone(), pins: Vec::new() };
        snap.keep_last(3 * S + S / 2); // 3,5 s → depuis la clé de 6 s
        assert_eq!(snap.video[0].pts, 6 * S);
        assert!(snap.video[0].key);
        assert_eq!(snap.video.len(), 40);
        assert_eq!(snap.audio[0].pts, 6 * S);
        assert_eq!(snap.mic.len(), 40);
        // Plus long que le replay : inchangé.
        let mut all = super::Snapshot { video, audio, game: Vec::new(), mic: Vec::new(), pins: Vec::new() };
        all.keep_last(60 * S);
        assert_eq!(all.video.len(), 100);
        assert_eq!(all.audio.len(), 100);
    }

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
    fn byte_cap_holds_without_second_key() {
        // Encodeur qui ne produit plus d'image-clé : le plafond tient quand même.
        let cap = 64 * 1024;
        let mut r = Ring::new(5 * S, cap);
        r.push_video(Packet { data: vec![0u8; 1024].into(), pts: 0, duration: S / 60, key: true });
        for i in 1..600 {
            r.push_video(Packet { data: vec![0u8; 4096].into(), pts: i * S / 60, duration: S / 60, key: false });
            assert!(r.bytes() <= cap, "{} octets", r.bytes());
        }
        // Reprise à la prochaine image-clé.
        r.push_video(Packet { data: vec![0u8; 1024].into(), pts: 600 * S / 60, duration: S / 60, key: true });
        let snap = r.snapshot();
        assert!(snap.video[0].key);
    }

    #[test]
    fn audio_bounded_when_video_freezes() {
        let mut r = Ring::new(5 * S, usize::MAX);
        r.push_video(Packet { data: vec![0u8; 1024].into(), pts: 0, duration: S / 60, key: true });
        let ad = 1024 * S / 48_000;
        for i in 0..3000 {
            r.push_audio(Packet { data: vec![1u8; 400].into(), pts: i * ad, duration: ad, key: true });
        }
        // ≤ max_dur + marge, soit 7 s d'audio.
        let max = (7 * S / ad + 2) as usize * 400 + 1024;
        assert!(r.bytes() <= max, "{} > {max}", r.bytes());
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

    #[test]
    fn extend_with_handles_mixed_ram_and_disk_snapshots() {
        let dir = std::env::temp_dir().join(format!("clipr-mixsnap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ram_ring = Ring::new(10 * S, usize::MAX);
        ram_ring.push_video(Packet { data: vec![0xAA; 24].into(), pts: 0, duration: S / 60, key: true });
        let mut snap = ram_ring.snapshot();

        let mut disk_ring = Ring::new(10 * S, usize::MAX);
        disk_ring.set_disk(Some(&dir)).unwrap();
        disk_ring.push_video(Packet { data: vec![0xBB; 24].into(), pts: S, duration: S / 60, key: true });
        let later = disk_ring.snapshot();

        snap.extend_with(later);
        assert_eq!(&snap.bytes(&snap.video[0]).unwrap()[..], &[0xAA; 24]);
        assert_eq!(&snap.bytes(&snap.video[1]).unwrap()[..], &[0xBB; 24]);
        drop(snap);
        disk_ring.set_disk(None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
