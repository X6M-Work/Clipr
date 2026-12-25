//! Enregistrement de session complète (sans limite de RAM du replay buffer) :
//! les paquets déjà encodés (vidéo + audio) sont écrits au fil de l'eau dans
//! un fichier spool temporaire sur disque, puis muxés en MP4 faststart en deux
//! passes sans charger la session en mémoire.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::VideoCodec;
use crate::mux::avc;
use crate::mux::mp4::{AudioTrack, MuxStats, VideoTrack};
use crate::packet::Packet;

pub const TRACK_VIDEO: u8 = 0;
pub const TRACK_AUDIO: u8 = 1;
pub const TRACK_GAME: u8 = 2;
pub const TRACK_MIC: u8 = 3;
/// Repère (touche de clip pressée pendant la session) : enregistrement vide,
/// devient un chapitre du MP4 final.
pub const TRACK_MARK: u8 = 4;
/// Paramètres de la session (taille, codec, audio), écrits en premier :
/// permettent de récupérer le spool après un arrêt brutal.
pub const TRACK_INFO: u8 = 5;
/// Nom du jeu en cours (le dernier enregistré l'emporte) : nom du fichier
/// d'une session récupérée.
pub const TRACK_GAME_NAME: u8 = 6;
/// Préfixe des fichiers spool (cachés dans le dossier des clips).
const SPOOL_PREFIX: &str = ".clipr-session-";

/// Origine d'un chapitre de session.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MarkKind {
    /// Clip sauvegardé pendant la session.
    Clip,
    /// Simple repère (raccourci dédié), sans fichier de clip.
    Bookmark,
}

impl MarkKind {
    fn title(self, n: usize) -> String {
        match self {
            MarkKind::Clip => format!("Clip {n}"),
            MarkKind::Bookmark => format!("Bookmark {n}"),
        }
    }
}

/// Session sans aucune image : rien à récupérer.
#[derive(Debug)]
struct NothingRecorded;
impl std::fmt::Display for NothingRecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("aucune image-clé enregistrée dans la session")
    }
}
impl std::error::Error for NothingRecorded {}

/// Écrit les paquets encodés directement sur disque pendant une session longue.
pub struct SessionSpool {
    path: PathBuf,
    writer: BufWriter<File>,
    started_video: bool,
    first_video_pts: i64,
    pub video_frames: usize,
    /// Octets écrits, et (position de l'en-tête, pts, durée) de la dernière image.
    written: u64,
    last_video: Option<(u64, i64, i64)>,
    /// Lecture du spool par le replay (mode session sans replay séparé).
    reader: Option<std::sync::Arc<crate::diskring::Segment>>,
    /// Une écriture a échoué : la fin du fichier est incertaine, on n'écrit
    /// plus rien (les positions suivantes seraient fausses).
    failed: bool,
    /// Repères posés (chapitres « Clip N »).
    marks: usize,
    /// Repères par type (clips, simples repères) et titre du dernier.
    kind_count: [usize; 2],
    last_title: String,
    /// Dernier nom de jeu écrit dans le spool.
    game_name: Option<String>,
    /// Début du dernier repère et fin du clip qui l'a posé.
    last_mark: i64,
    mark_floor: i64,
}

impl SessionSpool {
    pub fn create(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let path = dir.join(format!("{SPOOL_PREFIX}{}-{ts}.part", std::process::id()));
        let file = File::create(&path).with_context(|| format!("création du spool {}", path.display()))?;
        let reader = crate::diskring::open_reader(&path)
            .map_err(|e| tracing::warn!("spool de session illisible pour le replay : {e}"))
            .ok();
        Ok(Self {
            path,
            writer: BufWriter::with_capacity(512 << 10, file),
            started_video: false,
            first_video_pts: 0,
            video_frames: 0,
            written: 0,
            last_video: None,
            reader,
            failed: false,
            marks: 0,
            kind_count: [0; 2],
            game_name: None,
            last_title: String::new(),
            last_mark: i64::MIN,
            mark_floor: i64::MIN,
        })
    }

    /// Écrit une image ; renvoie son localisateur dans le spool (pour le
    /// replay lu depuis la session), ou None si elle n'a pas été écrite.
    pub fn push_video(&mut self, p: &Packet) -> Option<Packet> {
        if !self.started_video {
            if !p.key {
                return None;
            }
            self.started_video = true;
            self.first_video_pts = p.pts;
        }
        let at = self.written;
        // Image-clé (~1/s) : ce qui précède part sur disque, un arrêt brutal
        // ne perd au plus que la dernière seconde.
        if p.key && self.video_frames > 0 && !self.failed {
            if let Err(e) = self.writer.flush() {
                tracing::error!("écriture du spool de session : {e}");
                self.failed = true;
            }
        }
        let payload = self.write_record(TRACK_VIDEO, p).ok()?;
        self.video_frames += 1;
        self.last_video = Some((at, p.pts, p.duration));
        self.locate(payload, p)
    }

    /// Écrit un paquet audio ; renvoie son localisateur comme `push_video`.
    pub fn push_audio(&mut self, track: u8, p: &Packet) -> Option<Packet> {
        if !self.started_video || p.pts + p.duration <= self.first_video_pts {
            return None;
        }
        let payload = self.write_record(track, p).ok()?;
        self.locate(payload, p)
    }

    /// Enregistre les paramètres de la session (avant toute image).
    pub fn write_info(&mut self, vt: &VideoTrack, at: Option<&AudioTrack>) {
        let mut d = Vec::with_capacity(14);
        d.extend_from_slice(&vt.width.to_le_bytes());
        d.extend_from_slice(&vt.height.to_le_bytes());
        d.push(match vt.codec {
            VideoCodec::H264 => 0,
            VideoCodec::Hevc => 1,
            VideoCodec::Av1 => 2,
        });
        d.push(u8::from(at.is_some()));
        d.extend_from_slice(&at.map_or(0, |a| a.bitrate).to_le_bytes());
        let _ = self.write_record(TRACK_INFO, &Packet { data: d.into(), pts: 0, duration: 0, key: false });
    }

    /// Enregistre le jeu en cours s'il a changé (pour nommer une session récupérée).
    pub fn set_game(&mut self, name: &str) {
        if self.game_name.as_deref() == Some(name) || name.is_empty() {
            return;
        }
        let data: Vec<u8> = name.as_bytes()[..name.len().min(128)].to_vec();
        if self.write_record(TRACK_GAME_NAME, &Packet { data: data.into(), pts: 0, duration: 0, key: false }).is_ok() {
            self.game_name = Some(name.to_string());
        }
    }

    /// Pose un repère (chapitre) `back` avant l'image la plus récente : au
    /// début du clip qui vient d'être sauvegardé (0 pour un simple repère),
    /// mais pas avant la fin du précédent (les chapitres ne se chevauchent
    /// pas). Renvoie le titre du chapitre (« Clip 2 », « Bookmark 1 »).
    pub fn mark(&mut self, back: i64, kind: MarkKind) -> Option<String> {
        let (_, pts, _) = self.last_video?;
        let start = (pts - back).max(self.first_video_pts).max(self.mark_floor);
        if self.marks > 0 && start <= self.last_mark {
            return Some(self.last_title.clone()); // même instant : pas de chapitre vide
        }
        let bookmark = kind == MarkKind::Bookmark;
        self.write_record(TRACK_MARK, &Packet { data: Default::default(), pts: start, duration: 0, key: bookmark }).ok()?;
        self.marks += 1;
        self.last_mark = start;
        self.mark_floor = pts;
        self.kind_count[usize::from(bookmark)] += 1;
        self.last_title = kind.title(self.kind_count[usize::from(bookmark)]);
        Some(self.last_title.clone())
    }

    fn locate(&self, payload: u64, p: &Packet) -> Option<Packet> {
        self.reader.as_ref().map(|r| crate::diskring::locator_packet(r.id(), payload, p))
    }

    /// Taille du spool : le MP4 final occupera à peu près autant.
    pub fn bytes_written(&self) -> u64 {
        self.written
    }

    /// Fichier du spool ouvert en lecture (None si l'ouverture a échoué).
    pub fn reader(&self) -> Option<std::sync::Arc<crate::diskring::Segment>> {
        self.reader.clone()
    }

    /// Écrit sur disque les paquets encore en tampon (avant qu'une sauvegarde
    /// du replay ne les relise).
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }

    /// Écrit un enregistrement ; renvoie la position de ses octets utiles.
    fn write_record(&mut self, track: u8, p: &Packet) -> std::io::Result<u64> {
        if self.failed {
            return Err(std::io::Error::other("spool de session en échec"));
        }
        let r = self.write_raw(track, p);
        if let Err(e) = &r {
            tracing::error!("écriture du spool de session : {e} ; la session s'arrête à cet instant");
            self.failed = true;
        }
        r
    }

    fn write_raw(&mut self, track: u8, p: &Packet) -> std::io::Result<u64> {
        let mut hdr = [0u8; 22];
        hdr[0] = track;
        hdr[1] = u8::from(p.key);
        hdr[2..10].copy_from_slice(&p.pts.to_le_bytes());
        hdr[10..18].copy_from_slice(&p.duration.to_le_bytes());
        hdr[18..22].copy_from_slice(&(p.data.len() as u32).to_le_bytes());
        self.writer.write_all(&hdr)?;
        self.writer.write_all(&p.data)?;
        let payload = self.written + 22;
        self.written = payload + p.data.len() as u64;
        Ok(payload)
    }

    #[cfg(test)]
    pub fn finish(self) -> Result<PathBuf> {
        self.finish_at(None)
    }

    /// Termine le spool. Avec `end` (horloge des pts), la dernière image reste
    /// affichée jusqu'à cet instant (au plus `KEEPALIVE`) : sur écran figé, la
    /// cadence variable peut l'avoir encodée jusqu'à 0,5 s plus tôt.
    pub fn finish_at(mut self, end: Option<i64>) -> Result<PathBuf> {
        let flushed = self.writer.flush();
        if self.failed {
            return Ok(self.path);
        }
        flushed.context("flush du spool de session")?;
        if let (Some(end), Some((at, pts, dur))) = (end, self.last_video) {
            let shown = (end - pts).min(crate::sys::video::KEEPALIVE);
            if shown > dur {
                let f = self.writer.get_mut();
                f.seek(SeekFrom::Start(at + 10)).context("spool de session")?;
                f.write_all(&shown.to_le_bytes()).context("spool de session")?;
                f.flush().context("spool de session")?;
            }
        }
        Ok(self.path)
    }
}

/// Index compact d'un paquet sur disque (32 octets/trame → < 8 Mo RAM pour 1 h à 60 fps).
pub struct SpoolEntry {
    pub file_offset: u64,
    pub raw_len: u32,
    pub mp4_size: u32,
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
}

/// Muxe un fichier spool en MP4 faststart en deux passes, puis supprime le spool.
pub fn mux_spool_to_mp4(
    spool_path: &Path,
    dst: &Path,
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
) -> Result<MuxStats> {
    let result = mux_spool_inner(spool_path, dst, vt, at);
    // Échec récupérable (disque plein…) : le spool reste pour le prochain démarrage.
    if result.is_ok() || !recoverable(spool_path, &result) {
        let _ = std::fs::remove_file(spool_path);
    } else {
        tracing::warn!(path = %spool_path.display(), "spool de session conservé : récupération au prochain démarrage");
    }
    result
}

fn recoverable(spool_path: &Path, result: &Result<MuxStats>) -> bool {
    let empty = result.as_ref().err().is_some_and(|e| e.downcast_ref::<NothingRecorded>().is_some());
    !empty && read_info(spool_path).is_some()
}

/// Paramètres écrits par `write_info` en tête du spool.
pub fn read_info(spool_path: &Path) -> Option<(VideoTrack, Option<AudioTrack>)> {
    let mut f = File::open(spool_path).ok()?;
    let mut b = [0u8; 22 + 14];
    f.read_exact(&mut b).ok()?;
    if b[0] != TRACK_INFO || u32::from_le_bytes(b[18..22].try_into().ok()?) != 14 {
        return None;
    }
    let d = &b[22..];
    let codec = match d[8] {
        0 => VideoCodec::H264,
        1 => VideoCodec::Hevc,
        2 => VideoCodec::Av1,
        _ => return None,
    };
    let vt = VideoTrack {
        width: u32::from_le_bytes(d[0..4].try_into().ok()?),
        height: u32::from_le_bytes(d[4..8].try_into().ok()?),
        skip: 0,
        codec,
    };
    let at = (d[9] != 0).then(|| AudioTrack {
        sample_rate: crate::audio_mix::RATE as u32,
        channels: crate::audio_mix::CHANNELS as u16,
        asc: crate::sys::aac::AacEncoder::audio_specific_config(),
        priming: 0,
        bitrate: u32::from_le_bytes(d[10..14].try_into().unwrap_or_default()),
    });
    Some((vt, at))
}

/// Spools laissés par un arrêt brutal (plantage, coupure de courant) : muxés
/// en `<jeu|Clipr>_Session_Recovered_<date>.mp4`. Ignore ceux d'un processus encore vivant et ceux
/// sans paramètres (anciennes versions) ; supprime ceux sans aucune image.
/// Début de la session en cours d'un autre processus Clipr (horodatage du
/// nom de son spool), pour afficher sa durée dans la fenêtre.
pub fn live_session_start(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let (pid, ms) = name.strip_prefix(SPOOL_PREFIX)?.strip_suffix(".part")?.split_once('-')?;
        let (pid, ms) = (pid.parse::<u32>().ok()?, ms.parse::<u64>().ok()?);
        crate::sys::process_alive(pid).then(|| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms))
    })
}

/// Dernier nom de jeu enregistré dans le spool (lecture des seuls en-têtes).
fn scan_game_name(spool_path: &Path) -> Option<String> {
    let file = File::open(spool_path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut r = BufReader::with_capacity(64 << 10, file);
    let (mut pos, mut name) = (0u64, None);
    let mut hdr = [0u8; 22];
    while r.read_exact(&mut hdr).is_ok() {
        let n = u32::from_le_bytes(hdr[18..22].try_into().ok()?) as u64;
        pos += 22 + n;
        if pos > len {
            break;
        }
        if hdr[0] == TRACK_GAME_NAME && n <= 128 {
            let mut b = vec![0u8; n as usize];
            r.read_exact(&mut b).ok()?;
            name = Some(String::from_utf8_lossy(&b).into_owned());
        } else if r.seek_relative(n as i64).is_err() {
            break;
        }
    }
    name
}

/// Nom de fichier sûr (le nom vient d'un titre ou d'un exécutable).
fn safe_name(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control()).collect()
}

/// Remuxe les spools laissés par un Clipr arrêté brutalement. Le fichier
/// récupéré va dans le sous-dossier du jeu avec `per_game` (« One subfolder
/// per game »), sinon à la racine des clips (et à la racine si le sous-dossier
/// ne peut pas être créé).
pub fn recover_orphans(dir: &Path, by_game: bool, per_game: bool) -> Vec<(PathBuf, MuxStats)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix(SPOOL_PREFIX)
            .and_then(|r| r.strip_suffix(".part"))
            .and_then(|r| r.split('-').next())
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() || crate::sys::process_alive(pid) {
            continue;
        }
        let spool = e.path();
        let Some((vt, at)) = read_info(&spool) else {
            tracing::warn!(path = %spool.display(), "spool de session orphelin sans paramètres : laissé en place");
            continue;
        };
        let game = by_game.then(|| scan_game_name(&spool)).flatten().map(|g| safe_name(&g)).filter(|g| !g.trim().is_empty());
        let prefix = format!("{}_Session_Recovered", game.as_deref().unwrap_or("Clipr"));
        let want = crate::paths::game_dir(dir, &prefix, per_game);
        let dst_dir = crate::paths::usable_dir(&want, dir).unwrap_or_else(|_| dir.to_path_buf());
        let dst = crate::paths::unique_path(&dst_dir, &crate::paths::clip_file_name(&prefix));
        match mux_spool_inner(&spool, &dst, &vt, at.as_ref()) {
            Ok(st) => {
                tracing::info!(path = %dst.display(), duration_s = st.duration_s, "session récupérée après un arrêt brutal");
                let _ = std::fs::remove_file(&spool);
                out.push((dst, st));
            }
            Err(err) if err.downcast_ref::<NothingRecorded>().is_some() => {
                let _ = std::fs::remove_file(&spool);
            }
            Err(err) => tracing::error!(path = %spool.display(), "récupération de session impossible : {err:#}"),
        }
    }
    out
}

fn mux_spool_inner(
    spool_path: &Path,
    dst: &Path,
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
) -> Result<MuxStats> {
    let file = File::open(spool_path).context("ouverture du spool")?;
    let file_len = file.metadata().context("taille du spool")?.len();
    let mut reader = BufReader::with_capacity(512 << 10, file);
    let mut video: Vec<SpoolEntry> = Vec::new();
    let mut audio: Vec<SpoolEntry> = Vec::new();
    let mut game: Vec<SpoolEntry> = Vec::new();
    let mut mic: Vec<SpoolEntry> = Vec::new();
    let mut marks: Vec<(i64, MarkKind)> = Vec::new();
    let mut first_key_data: Option<Vec<u8>> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let mut pos: u64 = 0;

    // Passe 1 : lecture séquentielle des en-têtes (et calcul des tailles AVCC/HVCC).
    loop {
        let mut hdr = [0u8; 22];
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e).context("lecture du spool"),
        }
        let track = hdr[0];
        let key = hdr[1] != 0;
        let pts = i64::from_le_bytes(hdr[2..10].try_into().unwrap());
        let duration = i64::from_le_bytes(hdr[10..18].try_into().unwrap());
        let raw_len = u32::from_le_bytes(hdr[18..22].try_into().unwrap());
        let payload_offset = pos + 22;

        let next_pos = payload_offset.saturating_add(raw_len as u64);
        if next_pos > file_len || raw_len > (256 << 20) {
            break; // dernier enregistrement tronqué ou corrompu (arrêt brutal ou disque plein)
        }
        let mp4_size = if track == TRACK_VIDEO {
            scratch.resize(raw_len as usize, 0);
            if reader.read_exact(&mut scratch).is_err() {
                break;
            }
            if first_key_data.is_none() && key {
                first_key_data = Some(scratch.clone());
            }
            match vt.codec {
                VideoCodec::H264 => avc::avcc_size(&scratch) as u32,
                VideoCodec::Hevc => avc::hvcc_size(&scratch) as u32,
                VideoCodec::Av1 => raw_len,
            }
        } else {
            if reader.seek(SeekFrom::Current(raw_len as i64)).is_err() {
                break;
            }
            raw_len
        };
        pos = next_pos;

        let entry = SpoolEntry { file_offset: payload_offset, raw_len, mp4_size, pts, duration, key };
        match track {
            TRACK_VIDEO => video.push(entry),
            TRACK_AUDIO => audio.push(entry),
            TRACK_GAME => game.push(entry),
            TRACK_MIC => mic.push(entry),
            TRACK_MARK => marks.push((pts, if key { MarkKind::Bookmark } else { MarkKind::Clip })),
            _ => {}
        }
    }

    let Some(first_key) = first_key_data else { return Err(NothingRecorded.into()) };
    let base = video.first().map_or(0, |e| e.pts);
    // Posés dans l'ordre chronologique (voir `mark`) : numérotés par type.
    let mut count = [0usize; 2];
    let marks: Vec<(i64, String)> = marks
        .iter()
        .map(|&(t, k)| {
            let c = &mut count[usize::from(k == MarkKind::Bookmark)];
            *c += 1;
            (t - base, k.title(*c))
        })
        .collect();
    crate::mux::mp4::write_mp4_from_spool(spool_path, dst, &first_key, &video, &audio, &game, &mic, vt, at, &marks)
}

#[cfg(test)]
mod tests {
    #[test]
    fn finish_at_holds_last_frame_until_stop() {
        use crate::clock::TICKS_PER_SEC as S;
        let dir = crate::paths::test_output_dir().join(format!("spool-hold-{}", std::process::id()));
        let mut sp = SessionSpool::create(&dir).unwrap();
        let key = [0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0, 0, 0, 1, 0x65, 1, 0x80];
        sp.push_video(&Packet { data: key.to_vec().into(), pts: 0, duration: S / 60, key: true });
        sp.push_video(&Packet { data: vec![0, 0, 0, 1, 0x41, 3, 0x80].into(), pts: S / 2, duration: S / 60, key: false });
        // Arrêt 0,3 s après la dernière image (écran figé).
        let spool = sp.finish_at(Some(S / 2 + 3 * S / 10)).unwrap();
        let out = dir.join("hold.mp4");
        let vt = VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 };
        let st = mux_spool_to_mp4(&spool, &out, &vt, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!((st.duration_s - 0.8).abs() < 0.01, "durée {}", st.duration_s);
    }

    use super::*;
    use crate::mux::demux::demux;

    #[test]
    fn spool_roundtrip_to_valid_mp4() {
        let dir = std::env::temp_dir().join(format!("clipr-spool-test-{}", std::process::id()));
        let mut spool = SessionSpool::create(&dir).unwrap();
        let s = 10_000_000i64;
        for i in 0..60i64 {
            let mut d = Vec::new();
            if i % 30 == 0 {
                d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
            }
            d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
            spool.push_video(&Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 });
        }
        let ad = 1024 * s / 48_000;
        for i in 0..90i64 {
            spool.push_audio(TRACK_AUDIO, &Packet { data: vec![0x21, i as u8].into(), pts: i * ad, duration: ad, key: true });
        }
        let spool_path = spool.finish().unwrap();
        let dst = dir.join("session.mp4");
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let st = mux_spool_to_mp4(
            &spool_path,
            &dst,
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        assert!(!spool_path.exists(), "spool supprimé après muxage");
        let d = demux(&dst).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st.video_frames, 60);
        assert_eq!(d.video.len(), 60);
        assert_eq!(d.audio.len(), 90);
        // Positions de chunks justes : chaque échantillon audio relu est le bon.
        assert!(d.audio.iter().enumerate().all(|(i, p)| p.data[..] == [0x21, i as u8]));
    }

    #[test]
    fn marks_become_chapters() {
        let dir = crate::paths::test_output_dir().join(format!("spool-marks-{}", std::process::id()));
        let mut sp = SessionSpool::create(&dir).unwrap();
        let s = 10_000_000i64;
        let t0 = 5 * s; // horloge absolue : la session ne commence pas à 0
        for i in 0..300i64 {
            let mut d = Vec::new();
            if i % 30 == 0 {
                d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
            }
            d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 1, 0x80]);
            sp.push_video(&Packet { data: d.into(), pts: t0 + i * s / 30, duration: s / 30, key: i % 30 == 0 });
            let title = match i {
                30 => sp.mark(30 * s, MarkKind::Clip),  // clip plus long que la session → début
                120 => sp.mark(30 * s, MarkKind::Clip), // recouvre le précédent → commence à sa fin (1 s)
                121 => sp.mark(30 * s, MarkKind::Clip), // même instant ou presque : chapitre distinct court
                200 => sp.mark(0, MarkKind::Bookmark),  // simple repère à l'instant (≈ 6,6 s)
                270 => sp.mark(2 * s, MarkKind::Clip),  // clip de 2 s sauvegardé à 9 s → repère à 7 s
                _ => None,
            };
            if i == 200 {
                assert_eq!(title.as_deref(), Some("Bookmark 1"));
            }
        }
        let spool = sp.finish().unwrap();
        let out = dir.join("marks.mp4");
        let vt = VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 };
        mux_spool_to_mp4(&spool, &out, &vt, None).unwrap();
        let ch = crate::mux::demux::chapters(&out);
        assert_eq!(demux(&out).unwrap().video.len(), 300);
        if std::env::var_os("CLIPR_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        let names: Vec<&str> = ch.iter().map(|c| c.1.as_str()).collect();
        assert_eq!(names, ["Clip 1", "Clip 2", "Clip 3", "Bookmark 1", "Clip 4"]);
        let t: Vec<f64> = ch.iter().map(|c| c.0).collect();
        let want = [0.0, 1.0, 4.0, 200.0 / 30.0, 7.0];
        assert!(t.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{ch:?}");
    }

    #[test]
    fn orphan_spools_are_recovered() {
        let dir = crate::paths::test_output_dir().join(format!("spool-orphan-{}", std::process::id()));
        let s = 10_000_000i64;
        let vt = VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 };
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 128_000 };
        let key = [0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0, 0, 0, 1, 0x65, 1, 0x80];
        // Spool d'un processus mort (pid inexistant), interrompu sans `finish`.
        let mut sp = SessionSpool::create(&dir).unwrap();
        sp.write_info(&vt, Some(&at));
        sp.set_game("Desktop");
        for i in 0..60i64 {
            let k = i % 30 == 0;
            let d: Vec<u8> = if k { key.to_vec() } else { vec![0, 0, 0, 1, 0x41, 1, 0x80] };
            sp.push_video(&Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: k });
            sp.push_audio(TRACK_AUDIO, &Packet { data: vec![0x21, 0].into(), pts: i * s / 30, duration: s / 30, key: true });
        }
        sp.mark(s, MarkKind::Clip);
        sp.set_game("VALORANT");
        sp.set_game("VALORANT"); // inchangé : pas de second enregistrement
        let crashed = sp.path.clone();
        drop(sp);
        let dead = dir.join(format!("{SPOOL_PREFIX}99999999-1.part"));
        std::fs::rename(&crashed, &dead).unwrap();
        assert_eq!(read_info(&dead).map(|(v, a)| (v.width, v.codec, a.map(|a| a.bitrate))), Some((640, VideoCodec::H264, Some(128_000))));
        // Spool d'un processus mort sans image : supprimé. Spool sans en-tête : laissé.
        let mut empty = SessionSpool::create(&dir).unwrap();
        empty.write_info(&vt, None);
        let empty_path = dir.join(format!("{SPOOL_PREFIX}99999998-1.part"));
        let p = empty.path.clone();
        drop(empty);
        std::fs::rename(&p, &empty_path).unwrap();
        let legacy = dir.join(format!("{SPOOL_PREFIX}99999997-1.part"));
        std::fs::write(&legacy, [0u8; 40]).unwrap();
        // Spool du processus courant (session en cours) : jamais touché.
        let live = SessionSpool::create(&dir).unwrap();

        let got = recover_orphans(&dir, true, true);
        let d = got.first().map(|(p, _)| demux(p).unwrap());
        let left = (dead.exists(), empty_path.exists(), legacy.exists(), live.path.exists());
        let chapters = got.first().map(|(p, _)| crate::mux::demux::chapters(p).len());
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 1);
        let name = got[0].0.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("VALORANT_Session_Recovered_"), "{name}");
        assert_eq!(got[0].0.parent(), Some(dir.join("VALORANT").as_path()), "dossier du jeu");
        let d = d.unwrap();
        assert_eq!((d.video.len(), d.audio.len()), (60, 60));
        assert_eq!(chapters, Some(2)); // « Start » + « Clip 1 »
        assert_eq!(left, (false, false, true, true));
    }

    #[test]
    fn live_session_start_from_spool_name() {
        let dir = crate::paths::test_output_dir().join(format!("live-session-{}", std::process::id()));
        let sp = SessionSpool::create(&dir).unwrap();
        let since = live_session_start(&dir);
        drop(sp);
        let _ = std::fs::remove_dir_all(&dir);
        let age = since.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
        assert!(age.is_some_and(|a| a < 60), "{age:?}");
    }

    #[test]
    fn truncated_tail_and_failed_spool() {
        let dir = crate::paths::test_output_dir().join(format!("spool-tail-{}", std::process::id()));
        let mut sp = SessionSpool::create(&dir).unwrap();
        let s = 10_000_000i64;
        let key = [0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0, 0, 0, 1, 0x65, 1, 0x80];
        sp.push_video(&Packet { data: key.to_vec().into(), pts: 0, duration: s / 30, key: true });
        sp.push_audio(TRACK_AUDIO, &Packet { data: vec![0x21, 0].into(), pts: 0, duration: s / 50, key: true });
        // Écriture en échec : plus aucun localisateur, plus aucune écriture.
        sp.failed = true;
        assert!(sp.push_video(&Packet { data: key.to_vec().into(), pts: s / 30, duration: s / 30, key: true }).is_none());
        let spool = sp.finish_at(Some(s)).unwrap();
        // Enregistrement audio tronqué en fin de fichier (disque plein).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&spool).unwrap();
            let mut hdr = [0u8; 22];
            hdr[0] = TRACK_AUDIO;
            hdr[18..22].copy_from_slice(&1000u32.to_le_bytes());
            f.write_all(&hdr).unwrap();
            f.write_all(&[0x21; 10]).unwrap();
        }
        let out = dir.join("tail.mp4");
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let vt = VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 };
        mux_spool_to_mp4(&spool, &out, &vt, Some(&at)).unwrap();
        let d = demux(&out).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((d.video.len(), d.audio.len()), (1, 1));
    }

    /// Mesure : finalisation d'une session synthétique d'une heure (60 i/s +
    /// audio). `cargo test --release hour_session -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hour_session_finalize_memory() {
        let dir = std::env::temp_dir().join(format!("clipr-spool-bench-{}", std::process::id()));
        let mut spool = SessionSpool::create(&dir).unwrap();
        let s = 10_000_000i64;
        let ad = 1024 * s / 48_000;
        let mut a = 0i64;
        for i in 0..3600 * 60i64 {
            let mut d = Vec::new();
            if i % 60 == 0 {
                d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
            }
            d.extend_from_slice(&[0, 0, 0, 1, if i % 60 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
            let pts = i * s / 60;
            spool.push_video(&Packet { data: d.into(), pts, duration: s / 60, key: i % 60 == 0 });
            while a * ad < pts {
                spool.push_audio(TRACK_AUDIO, &Packet { data: vec![0x21, a as u8].into(), pts: a * ad, duration: ad, key: true });
                a += 1;
            }
        }
        let spool_path = spool.finish().unwrap();
        let before = crate::sys::process_memory();
        let t = std::time::Instant::now();
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let st = mux_spool_to_mp4(
            &spool_path,
            &dir.join("hour.mp4"),
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let peak = {
            use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
            use windows::Win32::System::Threading::GetCurrentProcess;
            let mut c = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
            // SAFETY: structure de la bonne taille, processus courant.
            let _ = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
            c.PeakWorkingSetSize
        };
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!(
            "{} images, {} audio : {} ms, mémoire avant {:?}, pic {:.1} Mo",
            st.video_frames,
            a,
            t.elapsed().as_millis(),
            before,
            peak as f64 / 1e6
        );
    }

    #[test]
    fn corrupt_video_tail_does_not_oom() {
        let dir = std::env::temp_dir().join(format!("clipr-spool-oom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut spool = SessionSpool::create(&dir).unwrap();
        let mut key_nal = Vec::new();
        key_nal.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
        key_nal.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x80]);
        spool.push_video(&Packet { data: key_nal.into(), pts: 0, duration: 166_667, key: true });
        let sp = spool.finish().unwrap();
        // Append a corrupt TRACK_VIDEO header claiming u32::MAX payload bytes with 0 bytes following.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&sp).unwrap();
            let mut hdr = [0u8; 22];
            hdr[0] = TRACK_VIDEO;
            hdr[18..22].copy_from_slice(&u32::MAX.to_le_bytes());
            f.write_all(&hdr).unwrap();
        }
        let dst = dir.join("out.mp4");
        let vt = VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 };
        let st = mux_spool_to_mp4(&sp, &dst, &vt, None).unwrap();
        assert_eq!(st.video_frames, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
