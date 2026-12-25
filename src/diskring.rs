//! Replay sur disque : les octets encodés vont dans des fichiers segments
//! temporaires (≈ 10 s chacun) et le ring ne garde que des localisateurs de
//! 16 octets par paquet. La RAM du replay passe de dizaines de Mo à quelques
//! centaines de Ko, au prix d'écritures continues (débit vidéo + audio).
//!
//! Les segments sont ouverts en `FILE_FLAG_DELETE_ON_CLOSE` : Windows les
//! supprime à la fermeture du dernier handle, même après un arrêt brutal. Une
//! sauvegarde garde des `Arc<Segment>` (« épingles ») : les segments qu'elle lit
//! restent sur disque jusqu'à la fin de son muxage, même si le ring avance.

use std::collections::VecDeque;
use std::fs::File;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::packet::Packet;

/// Durée couverte par un segment avant d'en ouvrir un nouveau (100 ns).
const SEGMENT_SPAN: i64 = 10 * 10_000_000;
/// Taille d'un localisateur : id de segment (u32), position (u64), longueur (u32).
const LOCATOR: usize = 16;

pub struct Segment {
    id: u32,
    file: File,
    /// Fin (pts + durée) du paquet le plus récent écrit dans ce segment.
    last_end: AtomicI64,
}

pub struct DiskStore {
    dir: PathBuf,
    segs: VecDeque<Arc<Segment>>,
    next_id: u32,
    /// Position d'écriture et premier pts du segment courant (le dernier de `segs`).
    write_off: u64,
    cur_first: i64,
}

impl DiskStore {
    /// Dossier des segments (vidé des restes éventuels d'une autre version).
    pub fn new(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("dossier du replay {}", dir.display()))?;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_name().to_str().is_some_and(|n| n.starts_with("seg-") && n.ends_with(".bin")) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(Self { dir: dir.to_path_buf(), segs: VecDeque::new(), next_id: 0, write_off: 0, cur_first: 0 })
    }

    fn open_segment(&mut self, first_pts: i64) -> std::io::Result<()> {
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let path = self.dir.join(format!("seg-{}-{id}.bin", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&path)?;
        self.segs.push_back(Arc::new(Segment { id, file, last_end: AtomicI64::new(first_pts) }));
        self.write_off = 0;
        self.cur_first = first_pts;
        Ok(())
    }

    /// Écrit les octets de `p` et renvoie le même paquet avec un localisateur
    /// à la place des données.
    pub fn store(&mut self, p: &Packet) -> std::io::Result<Packet> {
        let rotate = self.segs.back().is_none_or(|_| p.pts - self.cur_first >= SEGMENT_SPAN);
        if rotate {
            self.open_segment(p.pts)?;
        }
        let seg = self.segs.back().expect("segment courant");
        let mut done = 0;
        while done < p.data.len() {
            let n = seg.file.seek_write(&p.data[done..], self.write_off + done as u64)?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
            }
            done += n;
        }
        let loc = locator_packet(seg.id, self.write_off, p);
        seg.last_end.fetch_max(p.pts.saturating_add(p.duration.max(1)), Ordering::Relaxed);
        self.write_off += p.data.len() as u64;
        Ok(loc)
    }

    /// Libère les segments dont tous les paquets sont plus anciens que
    /// `oldest` (le plus ancien pts encore dans le ring). Le segment courant
    /// est toujours gardé.
    pub fn prune(&mut self, oldest: i64) {
        while self.segs.len() > 1 && self.segs.front().is_some_and(|s| s.last_end.load(Ordering::Relaxed) <= oldest) {
            self.segs.pop_front();
        }
    }

    /// Segments vivants, à garder par une sauvegarde le temps de les lire.
    pub fn pins(&self) -> Vec<Arc<Segment>> {
        self.segs.iter().cloned().collect()
    }

    /// Vide le replay (pause, redémarrage) : les segments partent dès qu'aucune
    /// sauvegarde ne les lit plus.
    pub fn reset(&mut self) {
        self.segs.clear();
    }

    #[cfg(test)]
    pub fn segment_count(&self) -> usize {
        self.segs.len()
    }
}

/// Paquet `p` remplacé par le localisateur de ses octets (`off` dans le
/// fichier du segment `id`).
pub fn locator_packet(id: u32, off: u64, p: &Packet) -> Packet {
    let mut loc = [0u8; LOCATOR];
    loc[0..4].copy_from_slice(&id.to_le_bytes());
    loc[4..12].copy_from_slice(&off.to_le_bytes());
    loc[12..16].copy_from_slice(&(p.data.len() as u32).to_le_bytes());
    Packet { data: Arc::from(&loc[..]), pts: p.pts, duration: p.duration, key: p.key }
}

/// Identifiants des fichiers de session lus comme replay, hors de la plage
/// des segments du replay disque (qui partent de 0).
static NEXT_SPOOL_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x8000_0000);

/// Ouvre en lecture un fichier écrit par ailleurs (spool de session), pour
/// que le replay y relise ses paquets. Partage complet : l'écrivain continue
/// et le fichier peut être supprimé pendant qu'une sauvegarde le lit encore.
pub fn open_reader(path: &Path) -> std::io::Result<Arc<Segment>> {
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .open(path)?;
    let id = NEXT_SPOOL_ID.fetch_add(1, Ordering::Relaxed);
    Ok(Arc::new(Segment { id, file, last_end: AtomicI64::new(i64::MAX) }))
}

impl Segment {
    pub fn id(&self) -> u32 {
        self.id
    }
}

/// Identifiant de segment d'un localisateur (None si invalide).
pub fn locator_segment(p: &Packet) -> Option<u32> {
    locator(p).ok().map(|(id, _, _)| id)
}

fn locator(p: &Packet) -> Result<(u32, u64, usize)> {
    anyhow::ensure!(p.data.len() == LOCATOR, "localisateur de replay invalide");
    let id = u32::from_le_bytes(p.data[0..4].try_into().expect("4 octets"));
    let off = u64::from_le_bytes(p.data[4..12].try_into().expect("8 octets"));
    let len = u32::from_le_bytes(p.data[12..16].try_into().expect("4 octets")) as usize;
    Ok((id, off, len))
}

/// Taille des octets d'un paquet stocké sur disque (0 si localisateur invalide).
pub fn stored_len(p: &Packet) -> usize {
    locator(p).map_or(0, |(_, _, len)| len)
}

/// Relit les octets d'un paquet stocké sur disque.
pub fn read(p: &Packet, pins: &[Arc<Segment>]) -> Result<Vec<u8>> {
    let (id, off, len) = locator(p)?;
    let seg = pins.iter().find(|s| s.id == id).context("segment de replay déjà libéré")?;
    let mut buf = vec![0u8; len];
    let mut done = 0;
    while done < len {
        let n = seg.file.seek_read(&mut buf[done..], off + done as u64).context("lecture du replay sur disque")?;
        anyhow::ensure!(n > 0, "segment de replay tronqué");
        done += n;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(pts: i64, n: usize, key: bool) -> Packet {
        Packet { data: (0..n).map(|i| (i as i64 + pts) as u8).collect::<Vec<u8>>().into(), pts, duration: 10, key }
    }

    #[test]
    fn stores_rotates_prunes_and_pins() {
        let dir = std::env::temp_dir().join(format!("clipr-diskring-{}", std::process::id()));
        let mut d = DiskStore::new(&dir).unwrap();
        let a = pkt(0, 5000, true);
        let la = d.store(&a).unwrap();
        assert_eq!(la.data.len(), LOCATOR);
        assert_eq!((la.pts, la.key), (0, true));
        let b = pkt(SEGMENT_SPAN + 1, 300, false); // nouveau segment
        let lb = d.store(&b).unwrap();
        assert_eq!(d.segment_count(), 2);
        let pins = d.pins();
        assert_eq!(&read(&la, &pins).unwrap()[..], &a.data[..]);
        assert_eq!(&read(&lb, &pins).unwrap()[..], &b.data[..]);
        // Le ring ne contient plus `a` : le 1er segment part, mais l'épingle
        // d'une sauvegarde en cours le garde lisible.
        d.prune(SEGMENT_SPAN);
        assert_eq!(d.segment_count(), 1);
        assert_eq!(&read(&la, &pins).unwrap()[..], &a.data[..]);
        let files = || std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(files(), 2);
        drop(pins);
        assert_eq!(files(), 1, "segment supprimé à la fermeture du dernier handle");
        assert!(read(&la, &d.pins()).is_err());
        assert_eq!(stored_len(&lb), 300);
        d.reset();
        assert_eq!(files(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_zero_duration_packet_at_oldest_pts() {
        let dir = std::env::temp_dir().join(format!("clipr-dzero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut d = DiskStore::new(&dir).unwrap();
        let p0 = Packet { data: Arc::from(vec![7u8; 64]), pts: 0, duration: 0, key: true };
        let l0 = d.store(&p0).unwrap();
        let p1 = pkt(SEGMENT_SPAN + 1, 64, false);
        let _ = d.store(&p1).unwrap();
        d.prune(0);
        assert_eq!(&read(&l0, &d.pins()).unwrap()[..], &[7u8; 64]);
        d.reset();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
