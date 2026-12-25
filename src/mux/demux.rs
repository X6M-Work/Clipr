//! Démultiplexeur MP4 minimal (H.264 / HEVC / AV1 + AAC), suffisant pour relire
//! les clips Clipr afin de les découper ou d'en extraire une piste audio sans réencodage.

use std::sync::Arc;

use anyhow::{bail, Context, Result};

use crate::config::VideoCodec;
use crate::packet::Packet;

const TICKS: i64 = 10_000_000;

pub struct Demuxed {
    /// Paquets vidéo (Annex B pour H.264/HEVC, OBU bruts pour AV1),
    /// horodatés en temps de présentation (100 ns, 0 = début du fichier).
    pub video: Vec<Packet>,
    pub codec: VideoCodec,
    pub audio: Vec<Packet>,
    /// Piste AAC « jeu seul » (sans micro), même format que `audio`.
    pub game: Vec<Packet>,
    /// Piste AAC « micro seul », même format que `audio`.
    pub mic: Vec<Packet>,
    pub width: u32,
    pub height: u32,
    pub audio_rate: u32,
    pub audio_channels: u16,
    pub audio_asc: Vec<u8>,
    pub duration: i64,
}

/// Résultat rapide de détection des pistes audio séparées (sans lire `mdat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioTrackPresence {
    pub has_game_track: bool,
    pub has_mic_track: bool,
}

/// Inspecte uniquement le `moov` d'un MP4 pour détecter les pistes séparées `Clipr Game` / `Clipr Micro`.
pub fn probe_audio_tracks(path: &std::path::Path) -> AudioTrackPresence {
    let Ok(file) = std::fs::File::open(path) else {
        return AudioTrackPresence::default();
    };
    let Ok(meta) = file.metadata() else {
        return AudioTrackPresence::default();
    };
    let mut src = FileSource { file, total: meta.len(), buf: Vec::new() };
    let Ok(moov) = src.find_moov() else {
        return AudioTrackPresence::default();
    };
    probe_audio_tracks_in_moov(&moov, 8, moov.len())
}

#[cfg(test)]
fn probe_audio_tracks_bytes(data: &[u8]) -> AudioTrackPresence {
    let r = Reader { b: data, total: data.len() as u64 };
    let mut p = 0usize;
    while p + 8 <= data.len() {
        let Ok(mut size) = r.u32(p).map(|v| v as u64) else { break };
        let t: [u8; 4] = data[p + 4..p + 8].try_into().unwrap_or([0; 4]);
        let mut hdr = 8usize;
        if size == 1 {
            let Ok(s64) = r.u64(p + 8) else { break };
            size = s64;
            hdr = 16;
        }
        if size < hdr as u64 {
            break;
        }
        let Some(next) = (p as u64).checked_add(size) else { break };
        if &t == b"moov" {
            if next <= data.len() as u64 {
                return probe_audio_tracks_in_moov(data, p + hdr, next as usize);
            }
            break;
        }
        if next >= data.len() as u64 {
            break;
        }
        p = next as usize;
    }
    AudioTrackPresence::default()
}

fn probe_audio_tracks_in_moov(data: &[u8], ms: usize, me: usize) -> AudioTrackPresence {
    let r = Reader { b: data, total: data.len() as u64 };
    let Ok(children) = r.children(ms, me) else {
        return AudioTrackPresence::default();
    };
    let mut audio_names: Vec<String> = Vec::new();
    for (t, s, e) in children {
        if &t != b"trak" {
            continue;
        }
        let Ok(Some((ds, de))) = r.child(s, e, b"mdia") else { continue };
        let Ok(Some((hs, he))) = r.child(ds, de, b"hdlr") else { continue };
        if hs + 24 > he {
            continue;
        }
        if &data[hs + 8..hs + 12] != b"soun" {
            continue;
        }
        let name = String::from_utf8_lossy(&data[hs + 24..he])
            .trim_end_matches('\0')
            .to_string();
        audio_names.push(name);
    }
    if audio_names.len() <= 1 {
        return AudioTrackPresence::default();
    }
    let mut out = AudioTrackPresence::default();
    for name in &audio_names[1..] {
        if name.eq_ignore_ascii_case("Clipr Game") {
            out.has_game_track = true;
        } else if name.eq_ignore_ascii_case("Clipr Micro") {
            out.has_mic_track = true;
        }
    }
    // Compatibilité avec les anciens clips 2 pistes (piste 2 = micro).
    if !out.has_game_track && !out.has_mic_track && audio_names.len() >= 2 {
        out.has_mic_track = true;
    }
    out
}

struct Reader<'a> {
    b: &'a [u8],
    /// Taille du fichier entier (borne les compteurs lus dans les tables ;
    /// `b` peut ne contenir que la boîte `moov`).
    total: u64,
}

impl Reader<'_> {
    fn u8(&self, p: usize) -> Result<u8> {
        self.b.get(p).copied().context("MP4 tronqué")
    }
    fn u16(&self, p: usize) -> Result<u16> {
        Ok(u16::from_be_bytes(self.b.get(p..p + 2).context("MP4 tronqué")?.try_into()?))
    }
    fn u32(&self, p: usize) -> Result<u32> {
        Ok(u32::from_be_bytes(self.b.get(p..p + 4).context("MP4 tronqué")?.try_into()?))
    }
    fn u64(&self, p: usize) -> Result<u64> {
        Ok(u64::from_be_bytes(self.b.get(p..p + 8).context("MP4 tronqué")?.try_into()?))
    }

    fn children(&self, start: usize, end: usize) -> Result<Vec<([u8; 4], usize, usize)>> {
        let mut out = Vec::new();
        let mut p = start;
        while p + 8 <= end {
            let mut size = self.u32(p)? as u64;
            let t: [u8; 4] = self.b[p + 4..p + 8].try_into()?;
            let mut hdr = 8;
            if size == 1 {
                size = self.u64(p + 8)?;
                hdr = 16;
            } else if size == 0 {
                size = (end - p) as u64;
            }
            if size < hdr as u64 || p as u64 + size > end as u64 {
                bail!("boîte {} invalide", String::from_utf8_lossy(&t));
            }
            out.push((t, p + hdr, p + size as usize));
            p += size as usize;
        }
        Ok(out)
    }

    fn child(&self, start: usize, end: usize, t: &[u8; 4]) -> Result<Option<(usize, usize)>> {
        Ok(self.children(start, end)?.into_iter().find(|c| &c.0 == t).map(|c| (c.1, c.2)))
    }

    fn path(&self, start: usize, end: usize, path: &[&[u8; 4]]) -> Result<Option<(usize, usize)>> {
        let mut cur = (start, end);
        for t in path {
            match self.child(cur.0, cur.1, t)? {
                Some(c) => cur = c,
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }
}

enum Codec {
    Avc { width: u32, height: u32, nal_len: usize, sps: Vec<Vec<u8>>, pps: Vec<Vec<u8>> },
    Hevc { width: u32, height: u32, nal_len: usize, param_sets: Vec<Vec<u8>> },
    Av1 { width: u32, height: u32, config_obus: Vec<u8> },
    Aac { rate: u32, channels: u16, asc: Vec<u8> },
    Other,
}

struct TrackData {
    codec: Codec,
    handler_name: String,
    samples: Vec<(u64, u32, i64, bool)>,
    durations: Vec<i64>,
    timescale: u32,
    shift: i64,
}

/// Démultiplexe tout le fichier.
pub fn demux(path: &std::path::Path) -> Result<Demuxed> {
    demux_window(path, None)
}

/// Démultiplexe en lisant seulement l'index (`moov`) puis, si `window` est
/// donné (100 ns, `[début, fin)`), uniquement les échantillons utiles : la
/// vidéo depuis l'image-clé précédant le début jusqu'à l'image-clé suivant la
/// fin, l'audio correspondant. Une découpe de quelques secondes dans une
/// session d'une heure ne charge donc que ces quelques secondes en mémoire.
/// `duration` reste celle du fichier entier.
pub fn demux_window(path: &std::path::Path, window: Option<(i64, i64)>) -> Result<Demuxed> {
    let ctx = || format!("lecture de {}", path.display());
    let file = std::fs::File::open(path).with_context(ctx)?;
    let total = file.metadata().with_context(ctx)?.len();
    let mut src = FileSource { file, total, buf: Vec::new() };
    let moov = src.find_moov().with_context(ctx)?;
    let r = Reader { b: &moov, total };
    demux_core(&r, 8, moov.len(), &mut src, window)
}

/// Cadence nominale de la piste vidéo (images/s), d'après la plus courte durée
/// d'image de `stts` (hors dernière image, durées < 1/250 s ignorées). Les
/// clips Clipr sont à cadence variable sur écran figé : la moyenne (celle
/// que rapporte Media Foundation) peut tomber à 2 i/s alors que les passages
/// animés sont à 60. Ne lit que l'index (`moov`).
pub fn nominal_fps(path: &std::path::Path) -> Option<f64> {
    let file = std::fs::File::open(path).ok()?;
    let total = file.metadata().ok()?.len();
    let mut src = FileSource { file, total, buf: Vec::new() };
    let moov = src.find_moov().ok()?;
    let r = Reader { b: &moov, total };
    nominal_fps_in(&r, 8, moov.len())
}

/// Durée de la piste vidéo (secondes), d'après l'index seul (`moov`).
pub fn video_duration_s(path: &std::path::Path) -> Option<f64> {
    let file = std::fs::File::open(path).ok()?;
    let total = file.metadata().ok()?.len();
    let mut src = FileSource { file, total, buf: Vec::new() };
    let moov = src.find_moov().ok()?;
    let r = Reader { b: &moov, total };
    let me = moov.len();
    let movie_ts = match r.child(8, me, b"mvhd").ok()? {
        Some((s, _)) if r.u8(s).ok()? == 1 => r.u32(s + 20).ok()?,
        Some((s, _)) => r.u32(s + 12).ok()?,
        None => 1000,
    };
    r.children(8, me).ok()?.into_iter().filter(|c| &c.0 == b"trak").find_map(|(_, s, e)| {
        let t = parse_trak(&r, s, e, movie_ts).ok()?;
        matches!(t.codec, Codec::Avc { .. } | Codec::Hevc { .. } | Codec::Av1 { .. })
            .then(|| t.durations.iter().map(|&d| d as f64).sum::<f64>() / t.timescale.max(1) as f64)
    })
}

/// Chapitres Nero (`moov/udta/chpl`) : (début en secondes, titre).
pub fn chapters(path: &std::path::Path) -> Vec<(f64, String)> {
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    let Ok(total) = file.metadata().map(|m| m.len()) else { return Vec::new() };
    let mut src = FileSource { file, total, buf: Vec::new() };
    let Ok(moov) = src.find_moov() else { return Vec::new() };
    chapters_in(&moov)
}

fn chapters_in(moov: &[u8]) -> Vec<(f64, String)> {
    let r = Reader { b: moov, total: moov.len() as u64 };
    let Ok(Some((us, ue))) = r.child(8, moov.len(), b"udta") else { return Vec::new() };
    let Ok(Some((cs, ce))) = r.child(us, ue, b"chpl") else { return Vec::new() };
    // version/flags (4) [+ réservé (4) en version 1], puis le nombre.
    let mut p = cs + if moov.get(cs) == Some(&1) { 8 } else { 4 };
    let Some(&n) = moov.get(p).filter(|_| p < ce) else { return Vec::new() };
    p += 1;
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let Ok(t) = r.u64(p) else { break };
        let Some(&len) = moov.get(p + 8) else { break };
        let end = p + 9 + len as usize;
        if end > ce {
            break;
        }
        out.push((t as f64 / TICKS as f64, String::from_utf8_lossy(&moov[p + 9..end]).into_owned()));
        p = end;
    }
    out
}

fn nominal_fps_in(r: &Reader, ms: usize, me: usize) -> Option<f64> {
    let movie_ts = match r.child(ms, me, b"mvhd").ok()? {
        Some((s, _)) if r.u8(s).ok()? == 1 => r.u32(s + 20).ok()?,
        Some((s, _)) => r.u32(s + 12).ok()?,
        None => 1000,
    };
    for (t, s, e) in r.children(ms, me).ok()? {
        if &t != b"trak" {
            continue;
        }
        let Ok(t) = parse_trak(r, s, e, movie_ts) else { continue };
        if !matches!(t.codec, Codec::Avc { .. } | Codec::Hevc { .. } | Codec::Av1 { .. }) {
            continue;
        }
        let floor = (t.timescale as i64 / 250).max(1);
        let n = t.durations.len().saturating_sub(1);
        let min = t.durations[..n].iter().copied().filter(|&d| d >= floor).min()?;
        return Some(t.timescale as f64 / min as f64);
    }
    None
}

/// Démultiplexe un MP4 déjà en mémoire. Ne panique jamais sur une entrée invalide.
#[cfg(test)]
pub fn demux_bytes(data: &[u8]) -> Result<Demuxed> {
    let r = Reader { b: data, total: data.len() as u64 };
    let (ms, me) = r
        .children(0, data.len())?
        .into_iter()
        .find(|c| &c.0 == b"moov")
        .map(|c| (c.1, c.2))
        .context("boîte moov absente")?;
    demux_core(&r, ms, me, &mut SliceSource(data), None)
}

/// Accès aux octets des échantillons (fichier en mémoire ou lu à la demande).
trait SampleSource {
    fn sample(&mut self, off: u64, size: u32) -> Result<&[u8]>;
}

#[cfg(test)]
struct SliceSource<'a>(&'a [u8]);

#[cfg(test)]
impl SampleSource for SliceSource<'_> {
    fn sample(&mut self, off: u64, size: u32) -> Result<&[u8]> {
        let start = usize::try_from(off).ok().context("échantillon hors fichier")?;
        self.0.get(start..start.saturating_add(size as usize)).context("échantillon hors fichier")
    }
}

struct FileSource {
    file: std::fs::File,
    total: u64,
    buf: Vec<u8>,
}

impl FileSource {
    fn read_at(&mut self, off: u64, len: usize) -> Result<&[u8]> {
        use std::os::windows::fs::FileExt;
        anyhow::ensure!(off.checked_add(len as u64).is_some_and(|e| e <= self.total), "échantillon hors fichier");
        self.buf.resize(len, 0);
        let mut done = 0;
        while done < len {
            let n = self.file.seek_read(&mut self.buf[done..], off + done as u64)?;
            anyhow::ensure!(n > 0, "fin de fichier inattendue");
            done += n;
        }
        Ok(&self.buf)
    }

    /// Parcourt les en-têtes de boîtes de premier niveau et renvoie la boîte
    /// `moov` complète (en-tête inclus, ramené à 8 octets).
    fn find_moov(&mut self) -> Result<Vec<u8>> {
        let mut p = 0u64;
        while p + 8 <= self.total {
            let h = self.read_at(p, 16.min((self.total - p) as usize))?.to_vec();
            let mut size = u32::from_be_bytes(h[0..4].try_into()?) as u64;
            let t: [u8; 4] = h[4..8].try_into()?;
            let mut hdr = 8u64;
            if size == 1 {
                anyhow::ensure!(h.len() >= 16, "MP4 tronqué");
                size = u64::from_be_bytes(h[8..16].try_into()?);
                hdr = 16;
            } else if size == 0 {
                size = self.total - p;
            }
            anyhow::ensure!(size >= hdr && p + size <= self.total, "boîte {} invalide", String::from_utf8_lossy(&t));
            if &t == b"moov" {
                let body = (size - hdr) as usize;
                // L'index d'une heure de vidéo tient en quelques Mo.
                anyhow::ensure!(body <= 512 * 1024 * 1024, "boîte moov démesurée");
                let mut out = Vec::with_capacity(8 + body);
                out.extend_from_slice(&((8 + body) as u32).to_be_bytes());
                out.extend_from_slice(b"moov");
                out.extend_from_slice(self.read_at(p + hdr, body)?);
                return Ok(out);
            }
            p += size;
        }
        bail!("boîte moov absente")
    }
}

impl SampleSource for FileSource {
    fn sample(&mut self, off: u64, size: u32) -> Result<&[u8]> {
        self.read_at(off, size as usize)
    }
}

/// Indices `[a, b)` des échantillons vidéo à lire pour couvrir `[s, e)` :
/// de l'image-clé précédant `s` à l'image-clé suivant `e` (marge sûre même
/// avec des B-frames, dont l'ordre de décodage diffère de l'affichage).
fn video_range(pts: &[i64], keys: &[bool], (s, e): (i64, i64)) -> (usize, usize) {
    let n = pts.len();
    let a = (0..n).rev().find(|&i| keys[i] && pts[i] <= s).unwrap_or(0);
    let past = (a..n).find(|&i| pts[i] >= e).unwrap_or(n);
    let b = (past..n).find(|&i| keys[i]).unwrap_or(n);
    (a, b)
}

fn demux_core(r: &Reader, ms: usize, me: usize, src: &mut dyn SampleSource, window: Option<(i64, i64)>) -> Result<Demuxed> {
    let movie_ts = match r.child(ms, me, b"mvhd")? {
        Some((s, _)) if r.u8(s)? == 1 => r.u32(s + 20)?,
        Some((s, _)) => r.u32(s + 12)?,
        None => 1000,
    };

    let mut tracks = Vec::new();
    for (t, s, e) in r.children(ms, me)? {
        if &t == b"trak" {
            tracks.push(parse_trak(r, s, e, movie_ts)?);
        }
    }

    let is_video = |c: &Codec| matches!(c, Codec::Avc { .. } | Codec::Hevc { .. } | Codec::Av1 { .. });
    let to100 = |t: &TrackData, v: i64| (v as i128 * TICKS as i128 / t.timescale as i128) as i64 + t.shift;
    // Plages à lire : vidéo d'abord (alignée sur les images-clés), l'audio suit.
    let mut duration = 0;
    let mut video_sel = None;
    let mut audio_win = None;
    if let Some(t) = tracks.iter().find(|t| is_video(&t.codec)) {
        let pts: Vec<i64> = t.samples.iter().map(|s| to100(t, s.2)).collect();
        duration = pts.iter().zip(&t.durations).map(|(p, d)| p + to100(t, *d) - t.shift).max().unwrap_or(0);
        if let Some(w) = window {
            let keys: Vec<bool> = t.samples.iter().map(|s| s.3).collect();
            let (a, b) = video_range(&pts, &keys, w);
            let v_start = pts.get(a).copied().unwrap_or(w.0).min(w.0);
            video_sel = Some((a, b));
            audio_win = Some((v_start, w.1.saturating_add(TICKS)));
        }
    }

    let mut out = Demuxed {
        video: Vec::new(),
        codec: VideoCodec::H264,
        audio: Vec::new(),
        game: Vec::new(),
        mic: Vec::new(),
        width: 0,
        height: 0,
        audio_rate: 48_000,
        audio_channels: 2,
        audio_asc: Vec::new(),
        duration,
    };
    let mut audio_seen = false;
    for t in tracks {
        let to100 = |v: i64| to100(&t, v);
        let (va, vb) = video_sel.unwrap_or((0, t.samples.len()));
        match &t.codec {
            Codec::Avc { width, height, nal_len, sps, pps } if out.video.is_empty() => {
                out.codec = VideoCodec::H264;
                out.width = *width;
                out.height = *height;
                let sets: Vec<&[u8]> = sps.iter().chain(pps).map(Vec::as_slice).collect();
                for i in va..vb.min(t.samples.len()) {
                    let (off, size, pts, key) = t.samples[i];
                    let annexb = length_prefixed_to_annexb(src.sample(off, size)?, *nal_len, key, &sets)?;
                    out.video.push(Packet { data: annexb.into(), pts: to100(pts), duration: to100(t.durations[i]) - t.shift, key });
                }
            }
            Codec::Hevc { width, height, nal_len, param_sets } if out.video.is_empty() => {
                out.codec = VideoCodec::Hevc;
                out.width = *width;
                out.height = *height;
                let sets: Vec<&[u8]> = param_sets.iter().map(Vec::as_slice).collect();
                for i in va..vb.min(t.samples.len()) {
                    let (off, size, pts, key) = t.samples[i];
                    let annexb = length_prefixed_to_annexb(src.sample(off, size)?, *nal_len, key, &sets)?;
                    out.video.push(Packet { data: annexb.into(), pts: to100(pts), duration: to100(t.durations[i]) - t.shift, key });
                }
            }
            Codec::Av1 { width, height, config_obus } if out.video.is_empty() => {
                out.codec = VideoCodec::Av1;
                out.width = *width;
                out.height = *height;
                for i in va..vb.min(t.samples.len()) {
                    let (off, size, pts, key) = t.samples[i];
                    let raw = src.sample(off, size)?;
                    let bytes: Arc<[u8]> = if key && !config_obus.is_empty() && super::avc::av1_sequence_header(raw).is_none() {
                        let mut v = Vec::with_capacity(config_obus.len() + raw.len());
                        v.extend_from_slice(config_obus);
                        v.extend_from_slice(raw);
                        v.into()
                    } else {
                        Arc::from(raw)
                    };
                    out.video.push(Packet { data: bytes, pts: to100(pts), duration: to100(t.durations[i]) - t.shift, key });
                }
            }
            Codec::Aac { rate, channels, asc } => {
                let first = !audio_seen;
                if !first && (*rate != out.audio_rate || *channels != out.audio_channels || *asc != out.audio_asc) {
                    continue;
                }
                let dst = if first {
                    audio_seen = true;
                    out.audio_rate = *rate;
                    out.audio_channels = *channels;
                    out.audio_asc = asc.clone();
                    &mut out.audio
                } else if t.handler_name.eq_ignore_ascii_case("Clipr Game") && out.game.is_empty() {
                    &mut out.game
                } else if out.mic.is_empty() {
                    &mut out.mic
                } else {
                    continue;
                };
                for (i, &(off, size, pts, _)) in t.samples.iter().enumerate() {
                    let (pts, duration) = (to100(pts), to100(t.durations[i]) - t.shift);
                    if let Some((a, b)) = audio_win {
                        if pts + duration <= a {
                            continue;
                        }
                        if pts >= b {
                            break;
                        }
                    }
                    dst.push(Packet { data: Arc::from(src.sample(off, size)?), pts, duration, key: true });
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(!out.video.is_empty(), "aucune piste vidéo exploitable");
    if out.duration == 0 {
        out.duration = out.video.last().map_or(0, |p| p.pts + p.duration);
    }
    Ok(out)
}

fn parse_trak(r: &Reader, s: usize, e: usize, movie_ts: u32) -> Result<TrackData> {
    let (ds, de) = r.child(s, e, b"mdia")?.context("mdia absent")?;
    let (hs, _he) = r.child(ds, de, b"mdhd")?.context("mdhd absent")?;
    let timescale = if r.u8(hs)? == 1 { r.u32(hs + 20)? } else { r.u32(hs + 12)? }.max(1);
    let handler_name = match r.child(ds, de, b"hdlr")? {
        Some((hls, hle)) if hls + 24 <= hle => String::from_utf8_lossy(&r.b[hls + 24..hle])
            .trim_end_matches('\0')
            .to_string(),
        _ => String::new(),
    };
    let (st_s, st_e) = r.path(ds, de, &[b"minf", b"stbl"])?.context("stbl absent")?;

    let mut shift = 0i64;
    if let Some((es, _)) = r.path(s, e, &[b"edts", b"elst"])? {
        let v1 = r.u8(es)? == 1;
        let n = r.u32(es + 4)?;
        let mut p = es + 8;
        let mut empty = 0i128;
        let mts = movie_ts.max(1) as i128;
        let ts = timescale.max(1) as i128;
        for _ in 0..n {
            let (dur, mt) = if v1 {
                (r.u64(p)? as i64, r.u64(p + 8)? as i64)
            } else {
                (r.u32(p)? as i64, r.u32(p + 4)? as i32 as i64)
            };
            p += if v1 { 20 } else { 12 };
            if mt == -1 {
                empty += dur as i128;
            } else {
                shift = (empty * TICKS as i128 / mts - mt as i128 * TICKS as i128 / ts)
                    .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                break;
            }
        }
    }

    let codec = parse_stsd(r, st_s, st_e)?;
    let tbl = |t: &[u8; 4]| r.child(st_s, st_e, t);

    let (zs, _) = tbl(b"stsz")?.context("stsz absent")?;
    let uniform = r.u32(zs + 4)?;
    let count = r.u32(zs + 8)? as usize;
    anyhow::ensure!(count as u64 <= r.total, "nombre d'échantillons incohérent ({count})");
    let mut sizes = Vec::with_capacity(count);
    for i in 0..count {
        sizes.push(if uniform != 0 { uniform } else { r.u32(zs + 12 + 4 * i)? });
    }
    let mut chunks = Vec::new();
    if let Some((cs, _)) = tbl(b"stco")? {
        for i in 0..r.u32(cs + 4)? as usize {
            chunks.push(r.u32(cs + 8 + 4 * i)? as u64);
        }
    } else if let Some((cs, _)) = tbl(b"co64")? {
        for i in 0..r.u32(cs + 4)? as usize {
            chunks.push(r.u64(cs + 8 + 8 * i)?);
        }
    } else {
        bail!("stco absent");
    }
    let (scs, _) = tbl(b"stsc")?.context("stsc absent")?;
    let entries: Vec<(u32, u32)> =
        (0..r.u32(scs + 4)? as usize).map(|i| Ok((r.u32(scs + 8 + 12 * i)?, r.u32(scs + 12 + 12 * i)?))).collect::<Result<_>>()?;
    let mut offsets = Vec::with_capacity(count);
    let mut si = 0usize;
    for (ci, &base) in chunks.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        let per = entries.iter().rev().find(|(first, _)| *first <= chunk_no).map_or(1, |e| e.1);
        let mut off = base;
        for _ in 0..per {
            if si >= count {
                break;
            }
            offsets.push(off);
            off += sizes[si] as u64;
            si += 1;
        }
    }
    anyhow::ensure!(offsets.len() == count, "table de chunks incohérente");
    let (ts, _) = tbl(b"stts")?.context("stts absent")?;
    let mut durations = Vec::with_capacity(count);
    for i in 0..r.u32(ts + 4)? as usize {
        let (n, d) = (r.u32(ts + 8 + 8 * i)?, r.u32(ts + 12 + 8 * i)?);
        let room = count.saturating_sub(durations.len());
        durations.extend(std::iter::repeat_n(d as i64, (n as usize).min(room)));
    }
    durations.resize(count, durations.last().copied().unwrap_or(1));
    let mut cts = vec![0i64; count];
    if let Some((cs, _)) = tbl(b"ctts")? {
        let v1 = r.u8(cs)? == 1;
        let mut k = 0;
        for i in 0..r.u32(cs + 4)? as usize {
            let n = r.u32(cs + 8 + 8 * i)?;
            let raw = r.u32(cs + 12 + 8 * i)?;
            let off = if v1 { raw as i32 as i64 } else { raw as i64 };
            for _ in 0..(n as usize).min(count.saturating_sub(k)) {
                cts[k] = off;
                k += 1;
            }
        }
    }
    let keys: Option<std::collections::HashSet<u32>> = match tbl(b"stss")? {
        Some((ks, _)) => Some((0..r.u32(ks + 4)? as usize).map(|i| r.u32(ks + 8 + 4 * i)).collect::<Result<_>>()?),
        None => None,
    };

    let mut samples = Vec::with_capacity(count);
    let mut dts = 0i64;
    for i in 0..count {
        let key = keys.as_ref().is_none_or(|k| k.contains(&(i as u32 + 1)));
        samples.push((offsets[i], sizes[i], dts + cts[i], key));
        dts += durations[i];
    }
    Ok(TrackData { codec, handler_name, samples, durations, timescale, shift })
}

fn parse_stsd(r: &Reader, st_s: usize, st_e: usize) -> Result<Codec> {
    let Some((ss, se)) = r.child(st_s, st_e, b"stsd")? else { return Ok(Codec::Other) };
    let entries = r.children(ss + 8, se)?;
    let Some((t, es, ee)) = entries.first().copied() else { return Ok(Codec::Other) };
    match &t {
        b"avc1" | b"avc3" => {
            let width = r.u16(es + 24)? as u32;
            let height = r.u16(es + 26)? as u32;
            let (cs, ce) = r.child(es + 78, ee, b"avcC")?.context("avcC absent")?;
            let rec = &r.b[cs..ce];
            anyhow::ensure!(rec.len() >= 7, "avcC trop court");
            let nal_len = (rec[4] & 3) as usize + 1;
            let mut p = 5;
            let read_sets = |p: &mut usize, n: usize| -> Result<Vec<Vec<u8>>> {
                let mut v = Vec::new();
                for _ in 0..n {
                    let len = u16::from_be_bytes(rec.get(*p..*p + 2).context("avcC")?.try_into()?) as usize;
                    v.push(rec.get(*p + 2..*p + 2 + len).context("avcC")?.to_vec());
                    *p += 2 + len;
                }
                Ok(v)
            };
            let nsps = (rec[p] & 0x1f) as usize;
            p += 1;
            let sps = read_sets(&mut p, nsps)?;
            let npps = *rec.get(p).context("avcC")? as usize;
            p += 1;
            let pps = read_sets(&mut p, npps)?;
            Ok(Codec::Avc { width, height, nal_len, sps, pps })
        }
        b"hvc1" | b"hev1" => {
            let width = r.u16(es + 24)? as u32;
            let height = r.u16(es + 26)? as u32;
            let (cs, ce) = r.child(es + 78, ee, b"hvcC")?.context("hvcC absent")?;
            let rec = &r.b[cs..ce];
            anyhow::ensure!(rec.len() >= 23, "hvcC trop court");
            let nal_len = (rec[21] & 3) as usize + 1;
            let num_arrays = rec[22] as usize;
            let mut p = 23usize;
            let mut param_sets = Vec::new();
            for _ in 0..num_arrays {
                let _kind = *rec.get(p).context("hvcC")?;
                let num_nalus = u16::from_be_bytes(rec.get(p + 1..p + 3).context("hvcC")?.try_into()?) as usize;
                p += 3;
                for _ in 0..num_nalus {
                    let len = u16::from_be_bytes(rec.get(p..p + 2).context("hvcC")?.try_into()?) as usize;
                    param_sets.push(rec.get(p + 2..p + 2 + len).context("hvcC")?.to_vec());
                    p += 2 + len;
                }
            }
            Ok(Codec::Hevc { width, height, nal_len, param_sets })
        }
        b"av01" => {
            let width = r.u16(es + 24)? as u32;
            let height = r.u16(es + 26)? as u32;
            let config_obus = match r.child(es + 78, ee, b"av1C")? {
                Some((cs, ce)) if ce > cs + 4 => r.b[cs + 4..ce].to_vec(),
                _ => Vec::new(),
            };
            Ok(Codec::Av1 { width, height, config_obus })
        }
        b"mp4a" => {
            let channels = r.u16(es + 16)?;
            let rate = r.u32(es + 24)? >> 16;
            let asc = match r.child(es + 28, ee, b"esds")? {
                Some((ds, de)) if de >= ds + 4 => find_dsi(&r.b[ds + 4..de]).unwrap_or_default(),
                _ => Vec::new(),
            };
            Ok(Codec::Aac { rate, channels, asc })
        }
        _ => Ok(Codec::Other),
    }
}

fn find_dsi(d: &[u8]) -> Option<Vec<u8>> {
    let mut p = 0;
    while p < d.len() {
        let tag = d[p];
        p += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = *d.get(p)?;
            p += 1;
            len = (len << 7) | (b & 0x7f) as usize;
            if b & 0x80 == 0 {
                break;
            }
        }
        match tag {
            0x05 => return d.get(p..p + len).map(<[u8]>::to_vec),
            0x03 => p += 3,
            0x04 => p += 13,
            _ => p += len,
        }
    }
    None
}

fn length_prefixed_to_annexb(raw: &[u8], nal_len: usize, key: bool, param_sets: &[&[u8]]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    if key {
        for n in param_sets {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
    }
    let mut p = 0;
    while p + nal_len <= raw.len() {
        let len = raw[p..p + nal_len].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        p += nal_len;
        let nal = raw.get(p..p + len).context("NAL hors échantillon")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        p += len;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::mp4::{write_mp4, AudioTrack, VideoTrack};
    use crate::ringbuf::Snapshot;

    #[test]
    fn roundtrip_through_muxer() {
        let video: Vec<Packet> = (0..120)
            .map(|i| {
                let mut d = Vec::new();
                if i % 60 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 60 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
                Packet { data: d.into(), pts: 3 * TICKS + i * TICKS / 60, duration: TICKS / 60, key: i % 60 == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let audio: Vec<Packet> = (0..90)
            .map(|i| Packet { data: vec![0x21, i as u8].into(), pts: 3 * TICKS + 2 * ad + i * ad, duration: ad, key: true })
            .collect();
        let path = std::env::temp_dir().join(format!("clipr_demux_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video: video.clone(), audio: audio.clone(), ..Default::default() },
            &VideoTrack { width: 1280, height: 720, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let d = demux(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(d.codec, VideoCodec::H264);
        assert_eq!((d.width, d.height), (1280, 720));
        assert_eq!(d.video.len(), 120);
        assert_eq!(d.audio_asc, vec![0x11, 0x90]);
        assert_eq!(d.audio.len(), 90);
        assert!(d.video[0].key && d.video[60].key && !d.video[1].key);
        assert!(d.video[0].pts.abs() < 2);
        assert!((d.video[60].pts - TICKS).abs() < 200);
        assert!((d.audio[0].pts - 2 * ad).abs() < TICKS / 1000, "audio pts {}", d.audio[0].pts);
        assert!(d.video[0].data.windows(5).any(|w| w == [0, 0, 1, 0x65, 1]));
        assert_eq!(&d.audio[5].data[..], &[0x21, 5]);
    }

    #[test]
    fn nominal_fps_ignores_static_gaps() {
        // Clip à cadence variable : 1 s animée à 60 i/s, puis 4 s figées (2 i/s).
        let mut pts: Vec<i64> = (0..60).map(|i| i * TICKS / 60).collect();
        pts.extend((0..8).map(|i| TICKS + i * TICKS / 2));
        let video: Vec<Packet> = pts
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
                Packet { data: d.into(), pts: p, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let path = std::env::temp_dir().join(format!("clipr_vfr_{}.mp4", std::process::id()));
        write_mp4(
            &path,
            &Snapshot { video, ..Default::default() },
            &VideoTrack { width: 1280, height: 720, skip: 0, codec: VideoCodec::H264 },
            None,
        )
        .unwrap();
        let fps = super::nominal_fps(&path);
        let _ = std::fs::remove_file(&path);
        assert!(fps.is_some_and(|f| (f - 60.0).abs() < 0.1), "{fps:?}");
        assert!(super::nominal_fps(std::path::Path::new("absent.mp4")).is_none());
    }

    #[test]
    fn window_reads_only_needed_gops() {
        // 6 s à 60 i/s, image-clé chaque seconde, audio continu.
        let video: Vec<Packet> = (0..360)
            .map(|i| {
                let mut d = Vec::new();
                if i % 60 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 60 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, (i >> 8) as u8 | 0x80]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i % 60 == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let audio: Vec<Packet> =
            (0..282).map(|i| Packet { data: vec![0x21, i as u8].into(), pts: i * ad, duration: ad, key: true }).collect();
        let path = std::env::temp_dir().join(format!("clipr_window_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video, audio, ..Default::default() },
            &VideoTrack { width: 1280, height: 720, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let full = demux(&path).unwrap();
        let w = super::demux_window(&path, Some((25 * TICKS / 10, 35 * TICKS / 10))).unwrap();
        let _ = std::fs::remove_file(&path);

        // De l'image-clé de 2 s à celle de 4 s (exclue) : 2 GOP sur 6.
        assert_eq!(w.video.len(), 120);
        assert!(w.video[0].key);
        assert_eq!(w.video[0].pts, full.video[120].pts);
        assert_eq!(w.video[119].data, full.video[239].data);
        assert_eq!(w.duration, full.duration);
        // Audio : de 2 s jusqu'à la fin demandée + 1 s de marge.
        assert!(w.audio.first().unwrap().pts + ad > w.video[0].pts);
        assert!(w.audio.first().unwrap().pts <= w.video[0].pts);
        assert!(w.audio.last().unwrap().pts < 45 * TICKS / 10);
        assert!(w.audio.len() < full.audio.len() / 2);
        let i = full.audio.iter().position(|a| a.pts == w.audio[0].pts).unwrap();
        assert_eq!(w.audio[0].data, full.audio[i].data);
    }

    #[test]
    fn video_range_aligns_on_keys() {
        let pts: Vec<i64> = (0..10).collect();
        let keys: Vec<bool> = (0..10).map(|i| i % 3 == 0).collect();
        assert_eq!(super::video_range(&pts, &keys, (4, 5)), (3, 6));
        assert_eq!(super::video_range(&pts, &keys, (0, 100)), (0, 10));
        assert_eq!(super::video_range(&pts, &keys, (7, 9)), (6, 9));
    }

    #[test]
    fn roundtrip_hevc_and_av1() {
        // HEVC roundtrip
        let hevc_video: Vec<Packet> = (0..10)
            .map(|i| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
                    d.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x78]);
                    d.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x26 } else { 0x02 }, 0x01, i as u8 | 1]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let p1 = std::env::temp_dir().join(format!("clipr_hevc_{}.mp4", std::process::id()));
        write_mp4(
            &p1,
            &Snapshot { video: hevc_video, ..Default::default() },
            &VideoTrack { width: 1920, height: 1080, skip: 0, codec: VideoCodec::Hevc },
            None,
        )
        .unwrap();
        let d1 = demux(&p1).unwrap();
        let _ = std::fs::remove_file(&p1);
        assert_eq!(d1.codec, VideoCodec::Hevc);
        assert_eq!(d1.video.len(), 10);
        assert!(super::super::avc::hevc_param_sets(&d1.video[0].data).is_some());

        // AV1 roundtrip
        let av1_video: Vec<Packet> = (0..10)
            .map(|i| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0x0A, 0x04, 0x08, 0x00, 0x00, 0x48]);
                }
                d.extend_from_slice(&[0x32, 0x02, i as u8, 0xCC]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let p2 = std::env::temp_dir().join(format!("clipr_av1_{}.mp4", std::process::id()));
        write_mp4(
            &p2,
            &Snapshot { video: av1_video, ..Default::default() },
            &VideoTrack { width: 1920, height: 1080, skip: 0, codec: VideoCodec::Av1 },
            None,
        )
        .unwrap();
        let d2 = demux(&p2).unwrap();
        let _ = std::fs::remove_file(&p2);
        assert_eq!(d2.codec, VideoCodec::Av1);
        assert_eq!(d2.video.len(), 10);
        assert!(super::super::avc::av1_sequence_header(&d2.video[0].data).is_some());
    }

    #[test]
    fn survives_truncation_and_corruption() {
        let video: Vec<Packet> = (0..60)
            .map(|i| {
                let mut d = Vec::new();
                if i % 30 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 7, 0x80]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i % 30 == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let audio: Vec<Packet> =
            (0..40).map(|i| Packet { data: vec![0x21, i as u8].into(), pts: i * ad, duration: ad, key: true }).collect();
        let path = std::env::temp_dir().join(format!("clipr_fuzz_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video, audio, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let good = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(demux_bytes(&good).is_ok());

        for len in 0..good.len() {
            let _ = demux_bytes(&good[..len]);
        }
        let limit = good.len().min(8192);
        let mut buf = good.clone();
        for i in 0..limit {
            for v in [0x00, 0xFF, 0x7F, 0x80] {
                let old = buf[i];
                buf[i] = v;
                let _ = demux_bytes(&buf);
                buf[i] = old;
            }
        }
    }

    #[test]
    fn roundtrip_with_game_and_mic_tracks() {
        let video: Vec<Packet> = (0..60)
            .map(|i| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, 3, 0x80]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let mk = |tag: u8| -> Vec<Packet> {
            (0..30).map(|i| Packet { data: vec![tag, i as u8].into(), pts: i * ad, duration: ad, key: true }).collect()
        };
        let path = std::env::temp_dir().join(format!("clipr_demux_mic_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video, audio: mk(0x21), game: mk(0x33), mic: mk(0x42), pins: Vec::new() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let presence = probe_audio_tracks(&path);
        assert!(presence.has_game_track && presence.has_mic_track);
        let d = demux(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((d.audio.len(), d.game.len(), d.mic.len()), (30, 30, 30));
        assert_eq!(&d.audio[3].data[..], &[0x21, 3]);
        assert_eq!(&d.game[3].data[..], &[0x33, 3]);
        assert_eq!(&d.mic[3].data[..], &[0x42, 3]);
    }

    #[test]
    fn probe_audio_tracks_handles_large_moov_and_short_hdlr() {
        let video: Vec<Packet> = (0..10)
            .map(|i| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, 3, 0x80]);
                Packet { data: d.into(), pts: i * TICKS / 60, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let mk = |tag: u8| -> Vec<Packet> {
            (0..5).map(|i| Packet { data: vec![tag, i as u8].into(), pts: i * ad, duration: ad, key: true }).collect()
        };
        let path = std::env::temp_dir().join(format!("clipr_bigmoov_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video, audio: mk(0x21), game: mk(0x33), mic: mk(0x42), pins: Vec::new() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let orig = std::fs::read(&path).unwrap();
        let ftyp_len = u32::from_be_bytes(orig[0..4].try_into().unwrap()) as usize;
        let pad_len: usize = 2_500_000;
        let mut padded = Vec::with_capacity(orig.len() + pad_len);
        padded.extend_from_slice(&orig[..ftyp_len]);
        padded.extend_from_slice(&(pad_len as u32).to_be_bytes());
        padded.extend_from_slice(b"free");
        padded.resize(ftyp_len + pad_len, 0);
        padded.extend_from_slice(&orig[ftyp_len..]);
        let path2 = std::env::temp_dir().join(format!("clipr_bigmoov_pad_{}.mp4", std::process::id()));
        std::fs::write(&path2, &padded).unwrap();
        let got = probe_audio_tracks(&path2);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
        assert!(got.has_game_track && got.has_mic_track);

        // Short 20-byte hdlr box must not panic.
        let mk_box = |fourcc: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(fourcc);
            v.extend_from_slice(body);
            v
        };
        let mut hdlr_body = vec![0u8; 20];
        hdlr_body[8..12].copy_from_slice(b"soun");
        let moov = mk_box(b"moov", &mk_box(b"trak", &mk_box(b"mdia", &mk_box(b"hdlr", &hdlr_body))));
        assert_eq!(probe_audio_tracks_bytes(&moov), AudioTrackPresence::default());
    }

    #[test]
    fn demux_survives_short_esds_and_zero_movie_timescale() {
        let mk_box = |fourcc: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(fourcc);
            v.extend_from_slice(body);
            v
        };
        // Short esds box (< 4 bytes body) must not panic.
        let mut mp4a_body = vec![0u8; 28];
        mp4a_body.extend_from_slice(&mk_box(b"esds", &[]));
        let mut stsd_body = vec![0u8; 8];
        stsd_body[7] = 1;
        stsd_body.extend_from_slice(&mk_box(b"mp4a", &mp4a_body));
        let mut hdlr_body = vec![0u8; 25];
        hdlr_body[8..12].copy_from_slice(b"soun");
        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        let mut mdia_body = mk_box(b"mdhd", &mdhd_body);
        mdia_body.extend_from_slice(&mk_box(b"hdlr", &hdlr_body));
        mdia_body.extend_from_slice(&mk_box(b"minf", &mk_box(b"stbl", &mk_box(b"stsd", &stsd_body))));
        let mut mvhd_body = vec![0u8; 24];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut moov_body = mk_box(b"mvhd", &mvhd_body);
        moov_body.extend_from_slice(&mk_box(b"trak", &mk_box(b"mdia", &mdia_body)));
        assert!(demux_bytes(&mk_box(b"moov", &moov_body)).is_err());

        // mvhd timescale == 0 with elst must not divide by zero.
        let video: Vec<Packet> = (0..10)
            .map(|i| {
                let mut d = Vec::new();
                if i == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, 3, 0x80]);
                Packet { data: d.into(), pts: 3 * TICKS + i * TICKS / 60, duration: TICKS / 60, key: i == 0 }
            })
            .collect();
        let ad = 1024 * TICKS / 48_000;
        let audio: Vec<Packet> = (0..10)
            .map(|i| Packet { data: vec![0x21, i as u8].into(), pts: 3 * TICKS + 2 * ad + i * ad, duration: ad, key: true })
            .collect();
        let path = std::env::temp_dir().join(format!("clipr_mvhd0_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &path,
            &Snapshot { video, audio, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let mvhd_pos = bytes.windows(4).position(|w| w == b"mvhd").unwrap();
        bytes[mvhd_pos + 16..mvhd_pos + 20].copy_from_slice(&0u32.to_be_bytes());
        assert!(demux_bytes(&bytes).is_ok());
    }
}
