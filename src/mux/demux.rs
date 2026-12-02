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
    let Ok(mut f) = std::fs::File::open(path) else {
        return AudioTrackPresence::default();
    };
    use std::io::Read;
    // Les clips Clipr sont faststart : `moov` est dans les premiers Mo.
    let mut head = vec![0u8; 2 * 1024 * 1024];
    let n = f.read(&mut head).unwrap_or(0);
    head.truncate(n);
    probe_audio_tracks_bytes(&head)
}

fn probe_audio_tracks_bytes(data: &[u8]) -> AudioTrackPresence {
    let r = Reader { b: data };
    let mut p = 0usize;
    let mut moov = None;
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
        if &t == b"moov" {
            let end = (p as u64 + size) as usize;
            if end <= data.len() {
                moov = Some((p + hdr, end));
            }
            break;
        }
        let next = p as u64 + size;
        if next >= data.len() as u64 {
            break;
        }
        p = next as usize;
    }
    let Some((ms, me)) = moov else {
        return AudioTrackPresence::default();
    };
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
        if hs + 20 > he {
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

pub fn demux(path: &std::path::Path) -> Result<Demuxed> {
    let data = std::fs::read(path).with_context(|| format!("lecture de {}", path.display()))?;
    demux_bytes(&data)
}

/// Démultiplexe un MP4 déjà en mémoire. Ne panique jamais sur une entrée invalide.
pub fn demux_bytes(data: &[u8]) -> Result<Demuxed> {
    let r = Reader { b: data };
    let (ms, me) = r
        .children(0, data.len())?
        .into_iter()
        .find(|c| &c.0 == b"moov")
        .map(|c| (c.1, c.2))
        .context("boîte moov absente")?;
    let movie_ts = match r.child(ms, me, b"mvhd")? {
        Some((s, _)) if r.u8(s)? == 1 => r.u32(s + 20)?,
        Some((s, _)) => r.u32(s + 12)?,
        None => 1000,
    };

    let mut tracks = Vec::new();
    for (t, s, e) in r.children(ms, me)? {
        if &t == b"trak" {
            tracks.push(parse_trak(&r, s, e, movie_ts)?);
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
        duration: 0,
    };
    for t in tracks {
        let to100 = |v: i64| (v as i128 * TICKS as i128 / t.timescale as i128) as i64 + t.shift;
        match &t.codec {
            Codec::Avc { width, height, nal_len, sps, pps } if out.video.is_empty() => {
                out.codec = VideoCodec::H264;
                out.width = *width;
                out.height = *height;
                let sets: Vec<&[u8]> = sps.iter().chain(pps).map(Vec::as_slice).collect();
                for (i, &(off, size, pts, key)) in t.samples.iter().enumerate() {
                    let raw = data.get(off as usize..(off as usize).saturating_add(size as usize)).context("échantillon hors fichier")?;
                    let annexb = length_prefixed_to_annexb(raw, *nal_len, key, &sets)?;
                    out.video.push(Packet { data: annexb.into(), pts: to100(pts), duration: to100(t.durations[i]) - t.shift, key });
                }
            }
            Codec::Hevc { width, height, nal_len, param_sets } if out.video.is_empty() => {
                out.codec = VideoCodec::Hevc;
                out.width = *width;
                out.height = *height;
                let sets: Vec<&[u8]> = param_sets.iter().map(Vec::as_slice).collect();
                for (i, &(off, size, pts, key)) in t.samples.iter().enumerate() {
                    let raw = data.get(off as usize..(off as usize).saturating_add(size as usize)).context("échantillon hors fichier")?;
                    let annexb = length_prefixed_to_annexb(raw, *nal_len, key, &sets)?;
                    out.video.push(Packet { data: annexb.into(), pts: to100(pts), duration: to100(t.durations[i]) - t.shift, key });
                }
            }
            Codec::Av1 { width, height, config_obus } if out.video.is_empty() => {
                out.codec = VideoCodec::Av1;
                out.width = *width;
                out.height = *height;
                for (i, &(off, size, pts, key)) in t.samples.iter().enumerate() {
                    let raw = data.get(off as usize..(off as usize).saturating_add(size as usize)).context("échantillon hors fichier")?;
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
                let first = out.audio.is_empty();
                if !first && (*rate != out.audio_rate || *channels != out.audio_channels || *asc != out.audio_asc) {
                    continue;
                }
                let dst = if first {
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
                    let raw = data.get(off as usize..(off as usize).saturating_add(size as usize)).context("échantillon hors fichier")?;
                    dst.push(Packet {
                        data: Arc::from(raw),
                        pts: to100(pts),
                        duration: to100(t.durations[i]) - t.shift,
                        key: true,
                    });
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(!out.video.is_empty(), "aucune piste vidéo exploitable");
    out.duration = out.video.last().map_or(0, |p| p.pts + p.duration);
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
        let mut empty = 0i64;
        for _ in 0..n {
            let (dur, mt) = if v1 {
                (r.u64(p)? as i64, r.u64(p + 8)? as i64)
            } else {
                (r.u32(p)? as i64, r.u32(p + 4)? as i32 as i64)
            };
            p += if v1 { 20 } else { 12 };
            if mt == -1 {
                empty += dur;
            } else {
                shift = empty * TICKS / movie_ts as i64 - mt * TICKS / timescale as i64;
                break;
            }
        }
    }

    let codec = parse_stsd(r, st_s, st_e)?;
    let tbl = |t: &[u8; 4]| r.child(st_s, st_e, t);

    let (zs, _) = tbl(b"stsz")?.context("stsz absent")?;
    let uniform = r.u32(zs + 4)?;
    let count = r.u32(zs + 8)? as usize;
    anyhow::ensure!(count <= r.b.len(), "nombre d'échantillons incohérent ({count})");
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
                Some((ds, de)) => find_dsi(&r.b[ds + 4..de]).unwrap_or_default(),
                None => Vec::new(),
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
            &Snapshot { video, audio: mk(0x21), game: mk(0x33), mic: mk(0x42) },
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
}
