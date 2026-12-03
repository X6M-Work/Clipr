//! Muxer MP4 minimal (ISO BMFF), 100 % Rust safe.
//!
//! Supporte H.264 (`avc1`/`avcC`), HEVC (`hvc1`/`hvcC`) et AV1 (`av01`/`av1C`)
//! ainsi que jusqu'à 3 pistes audio AAC (`Clipr Audio` mix principal, `Clipr Game`
//! jeu seul, `Clipr Micro` micro seul).
//!
//! Le snapshot entier est en RAM : on écrit un MP4 classique (non fragmenté)
//! avec `moov` **avant** `mdat` (« faststart »), en deux passes.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};

use super::avc;
use crate::config::VideoCodec;
use crate::packet::Packet;
use crate::ringbuf::Snapshot;

const MOVIE_TS: u32 = 1000;
const VIDEO_TS: u32 = 90_000;
const TICKS: i64 = 10_000_000;

pub struct VideoTrack {
    pub width: u32,
    pub height: u32,
    /// Début de la présentation après la 1re image (100 ns) : découpe précise
    /// à l'image près sans réencodage, via l'edit list (`elst`). 0 = aucun.
    pub skip: i64,
    pub codec: VideoCodec,
}

pub struct AudioTrack {
    pub sample_rate: u32,
    pub channels: u16,
    /// AudioSpecificConfig (2 octets pour de l'AAC-LC).
    pub asc: Vec<u8>,
    /// Échantillons d'amorçage de l'encodeur AAC à masquer (edit list).
    pub priming: u32,
    pub bitrate: u32,
}

pub struct MuxStats {
    pub video_frames: usize,
    pub audio_frames: usize,
    pub duration_s: f64,
    pub bytes: u64,
}

/// Convertit une durée 100 ns vers une autre base de temps (arrondi).
fn rescale(t: i64, ts: u32) -> i64 {
    let n = t as i128 * ts as i128;
    ((n + if n >= 0 { TICKS as i128 / 2 } else { -(TICKS as i128) / 2 }) / TICKS as i128) as i64
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioRole {
    Main,
    GameOnly,
    MicOnly,
}

struct Track<'a> {
    packets: &'a [Packet],
    sizes: Vec<u32>,
    durations: Vec<u32>,
    /// Instant de début de chaque échantillon (100 ns, relatif au début du clip),
    /// pour l'entrelacement.
    starts: Vec<i64>,
    offsets: Vec<u64>,
    /// Offsets 64 bits si le fichier dépasse 4 Go.
    co64: bool,
    role: AudioRole,
}

enum VideoConfigBox {
    Avc(Vec<u8>),
    Hevc(Vec<u8>),
    Av1(Vec<u8>),
}

pub fn write_mp4(path: &Path, snap: &Snapshot, vt: &VideoTrack, at: Option<&AudioTrack>) -> Result<MuxStats> {
    let t_start = std::time::Instant::now();
    let video = &snap.video[..];
    anyhow::ensure!(!video.is_empty() && video[0].key, "aucune vidéo exploitable dans le buffer");

    let vcfg = match vt.codec {
        VideoCodec::H264 => {
            let (sps, pps) = avc::param_sets(&video[0].data).context("SPS/PPS H.264 absents de la 1re image-clé")?;
            VideoConfigBox::Avc(avc::avcc_record(&sps, &pps))
        }
        VideoCodec::Hevc => {
            let (vps, sps, pps) =
                avc::hevc_param_sets(&video[0].data).context("VPS/SPS/PPS HEVC absents de la 1re image-clé")?;
            VideoConfigBox::Hevc(avc::hvcc_record(&vps, &sps, &pps))
        }
        VideoCodec::Av1 => {
            let seq = avc::av1_sequence_header(&video[0].data).context("Sequence Header AV1 absent de la 1re image-clé")?;
            VideoConfigBox::Av1(avc::av1c_record(&seq))
        }
    };
    let base = video[0].pts;

    // --- Piste vidéo : tailles et durées (base 90 kHz, sans dérive d'arrondi).
    let vstarts: Vec<i64> = video.iter().map(|p| p.pts - base).collect();
    let mut vdur = Vec::with_capacity(video.len());
    for (i, p) in video.iter().enumerate() {
        let a = rescale(vstarts[i], VIDEO_TS);
        let b = match video.get(i + 1) {
            Some(n) => rescale(n.pts - base, VIDEO_TS),
            None => a + rescale(p.duration.max(1), VIDEO_TS),
        };
        vdur.push((b - a).max(1) as u32);
    }
    let vsizes: Vec<u32> = video
        .iter()
        .map(|p| match vt.codec {
            VideoCodec::H264 => avc::avcc_size(&p.data) as u32,
            VideoCodec::Hevc => avc::hvcc_size(&p.data) as u32,
            VideoCodec::Av1 => p.data.len() as u32,
        })
        .collect();
    let mut vtrack = Track {
        packets: video,
        sizes: vsizes,
        durations: vdur,
        starts: vstarts,
        offsets: vec![0; video.len()],
        co64: false,
        role: AudioRole::Main,
    };
    let video_len_ts: u64 = vtrack.durations.iter().map(|&d| d as u64).sum();

    // --- Pistes audio : Main (activée), puis optionnellement GameOnly et MicOnly (alternatives désactivées).
    let mut atracks: Vec<Track> = Vec::new();
    if at.is_some() {
        for (packets, role) in [
            (&snap.audio[..], AudioRole::Main),
            (&snap.game[..], AudioRole::GameOnly),
            (&snap.mic[..], AudioRole::MicOnly),
        ] {
            if !packets.is_empty() {
                atracks.push(Track {
                    packets,
                    sizes: packets.iter().map(|p| p.data.len() as u32).collect(),
                    durations: vec![1024; packets.len()],
                    starts: packets.iter().map(|p| p.pts - base).collect(),
                    offsets: vec![0; packets.len()],
                    co64: false,
                    role,
                });
            }
        }
    }

    let payload: u64 = vtrack.sizes.iter().map(|&s| s as u64).sum::<u64>()
        + atracks.iter().map(|a| a.sizes.iter().map(|&s| s as u64).sum::<u64>()).sum::<u64>();
    let co64 = payload > (u32::MAX as u64) - (64 << 20);
    vtrack.co64 = co64;
    for a in &mut atracks {
        a.co64 = co64;
    }

    let order = interleave(&vtrack, &atracks);

    // --- Passe 1 : moov avec offsets fictifs pour connaître sa taille.
    let ftyp = ftyp_box(vt.codec);
    let head_len = |moov_len: usize| (ftyp.len() + moov_len + 16) as u64; // mdat 64 bits
    let skip = vt.skip.clamp(0, (video_len_ts as i64 - 1).max(0) * TICKS / VIDEO_TS as i64);
    let build = |v: &Track, a: &[Track]| moov_box(v, a, vt, at, &vcfg, skip, video_len_ts);
    assign_offsets(&order, &mut vtrack, &mut atracks, 0);
    let moov_len = build(&vtrack, &atracks).len();
    assign_offsets(&order, &mut vtrack, &mut atracks, head_len(moov_len));
    let moov = build(&vtrack, &atracks);
    debug_assert_eq!(moov.len(), moov_len);

    let mdat_payload = payload;

    let t_prep = t_start.elapsed();
    // --- Passe 2 : écriture (fichier temporaire puis renommage atomique).
    let tmp = path.with_extension("mp4.part");
    let written = (|| -> Result<()> {
        let file = File::create(&tmp).with_context(|| format!("création de {}", tmp.display()))?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        w.write_all(&ftyp)?;
        w.write_all(&moov)?;
        w.write_all(&1u32.to_be_bytes())?; // taille 64 bits
        w.write_all(b"mdat")?;
        w.write_all(&(16 + mdat_payload).to_be_bytes())?;
        for &(t, i) in &order {
            match t {
                0 => match vt.codec {
                    VideoCodec::H264 => avc::write_avcc(&vtrack.packets[i].data, &mut w)?,
                    VideoCodec::Hevc => avc::write_hvcc(&vtrack.packets[i].data, &mut w)?,
                    VideoCodec::Av1 => w.write_all(&vtrack.packets[i].data)?,
                },
                k => w.write_all(&atracks[k - 1].packets[i].data)?,
            }
        }
        w.flush()?;
        drop(w);
        std::fs::rename(&tmp, path).with_context(|| format!("renommage vers {}", path.display()))?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let t_write = t_start.elapsed();
    tracing::info!(
        codec = ?vt.codec,
        prep_ms = t_prep.as_millis(),
        write_ms = (t_write - t_prep).as_millis(),
        "temps de muxage"
    );

    Ok(MuxStats {
        video_frames: video.len(),
        audio_frames: atracks.first().map_or(0, |a| a.packets.len()),
        duration_s: (video_len_ts as i64 - rescale(skip, VIDEO_TS)) as f64 / VIDEO_TS as f64,
        bytes: head_len(moov_len) + mdat_payload,
    })
}

/// Variante streaming sur disque pour les enregistrements de session longue :
/// construit `moov` depuis les index compacts puis copie chaque échantillon
/// directement du fichier spool vers `mdat` sans garder la vidéo en RAM.
#[allow(clippy::too_many_arguments)]
pub fn write_mp4_from_spool(
    spool_path: &Path,
    path: &Path,
    first_key_data: &[u8],
    video: &[crate::session::SpoolEntry],
    audio: &[crate::session::SpoolEntry],
    game: &[crate::session::SpoolEntry],
    mic: &[crate::session::SpoolEntry],
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
) -> Result<MuxStats> {
    use std::io::{Read, Seek, SeekFrom};

    anyhow::ensure!(!video.is_empty(), "aucune vidéo enregistrée dans la session");
    let vcfg = match vt.codec {
        VideoCodec::H264 => {
            let (sps, pps) = avc::param_sets(first_key_data).context("SPS/PPS H.264 absents")?;
            VideoConfigBox::Avc(avc::avcc_record(&sps, &pps))
        }
        VideoCodec::Hevc => {
            let (vps, sps, pps) = avc::hevc_param_sets(first_key_data).context("VPS/SPS/PPS HEVC absents")?;
            VideoConfigBox::Hevc(avc::hvcc_record(&vps, &sps, &pps))
        }
        VideoCodec::Av1 => {
            let seq = avc::av1_sequence_header(first_key_data).context("Sequence Header AV1 absent")?;
            VideoConfigBox::Av1(avc::av1c_record(&seq))
        }
    };
    let base = video[0].pts;
    let empty_pkts: [Packet; 0] = [];
    let dummy_keys: Vec<Packet> = video
        .iter()
        .map(|e| Packet { data: std::sync::Arc::from(&[][..]), pts: e.pts, duration: e.duration, key: e.key })
        .collect();

    let vstarts: Vec<i64> = video.iter().map(|e| e.pts - base).collect();
    let mut vdur = Vec::with_capacity(video.len());
    for (i, e) in video.iter().enumerate() {
        let a = rescale(vstarts[i], VIDEO_TS);
        let b = match video.get(i + 1) {
            Some(n) => rescale(n.pts - base, VIDEO_TS),
            None => a + rescale(e.duration.max(1), VIDEO_TS),
        };
        vdur.push((b - a).max(1) as u32);
    }
    let mut vtrack = Track {
        packets: &dummy_keys,
        sizes: video.iter().map(|e| e.mp4_size).collect(),
        durations: vdur,
        starts: vstarts,
        offsets: vec![0; video.len()],
        co64: false,
        role: AudioRole::Main,
    };
    let video_len_ts: u64 = vtrack.durations.iter().map(|&d| d as u64).sum();

    let mut asrc: Vec<&[crate::session::SpoolEntry]> = Vec::new();
    let mut atracks: Vec<Track> = Vec::new();
    if at.is_some() {
        for (entries, role) in [(audio, AudioRole::Main), (game, AudioRole::GameOnly), (mic, AudioRole::MicOnly)] {
            if !entries.is_empty() {
                asrc.push(entries);
                atracks.push(Track {
                    packets: &empty_pkts,
                    sizes: entries.iter().map(|e| e.mp4_size).collect(),
                    durations: vec![1024; entries.len()],
                    starts: entries.iter().map(|e| e.pts - base).collect(),
                    offsets: vec![0; entries.len()],
                    co64: false,
                    role,
                });
            }
        }
    }

    let payload: u64 = vtrack.sizes.iter().map(|&s| s as u64).sum::<u64>()
        + atracks.iter().map(|a| a.sizes.iter().map(|&s| s as u64).sum::<u64>()).sum::<u64>();
    let co64 = payload > (u32::MAX as u64) - (64 << 20);
    vtrack.co64 = co64;
    for a in &mut atracks {
        a.co64 = co64;
    }

    // Interleave basé sur les longueurs de `sizes` (car `atracks[k].packets` est vide).
    let order = {
        let mut lens = vec![vtrack.sizes.len()];
        lens.extend(atracks.iter().map(|t| t.sizes.len()));
        let total: usize = lens.iter().sum();
        let mut next = vec![0usize; lens.len()];
        let mut out = Vec::with_capacity(total);
        while out.len() < total {
            let t = (0..lens.len())
                .filter(|&t| next[t] < lens[t])
                .min_by_key(|&t| {
                    let s = if t == 0 { vtrack.starts[next[t]] } else { atracks[t - 1].starts[next[t]] };
                    (s, t)
                })
                .unwrap_or(0);
            out.push((t, next[t]));
            next[t] += 1;
        }
        out
    };

    let ftyp = ftyp_box(vt.codec);
    let head_len = |moov_len: usize| (ftyp.len() + moov_len + 16) as u64;
    let build = |v: &Track, a: &[Track]| moov_box(v, a, vt, at, &vcfg, 0, video_len_ts);
    assign_offsets(&order, &mut vtrack, &mut atracks, 0);
    let moov_len = build(&vtrack, &atracks).len();
    assign_offsets(&order, &mut vtrack, &mut atracks, head_len(moov_len));
    let moov = build(&vtrack, &atracks);
    debug_assert_eq!(moov.len(), moov_len);

    let tmp = path.with_extension("mp4.part");
    let written = (|| -> Result<()> {
        let mut src_file = File::open(spool_path).context("relecture du spool")?;
        let out_file = File::create(&tmp).with_context(|| format!("création de {}", tmp.display()))?;
        let mut w = BufWriter::with_capacity(1 << 20, out_file);
        w.write_all(&ftyp)?;
        w.write_all(&moov)?;
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&(16 + payload).to_be_bytes())?;

        let mut buf: Vec<u8> = Vec::new();
        for &(t, i) in &order {
            let e = if t == 0 { &video[i] } else { &asrc[t - 1][i] };
            src_file.seek(SeekFrom::Start(e.file_offset))?;
            buf.resize(e.raw_len as usize, 0);
            src_file.read_exact(&mut buf)?;
            match t {
                0 => match vt.codec {
                    VideoCodec::H264 => avc::write_avcc(&buf, &mut w)?,
                    VideoCodec::Hevc => avc::write_hvcc(&buf, &mut w)?,
                    VideoCodec::Av1 => w.write_all(&buf)?,
                },
                _ => w.write_all(&buf)?,
            }
        }
        w.flush()?;
        drop(w);
        std::fs::rename(&tmp, path).with_context(|| format!("renommage vers {}", path.display()))?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    Ok(MuxStats {
        video_frames: video.len(),
        audio_frames: asrc.first().map_or(0, |a| a.len()),
        duration_s: video_len_ts as f64 / VIDEO_TS as f64,
        bytes: head_len(moov_len) + payload,
    })
}

/// Fusion chronologique des pistes : (piste, index), piste 0 = vidéo.
fn interleave(v: &Track, a: &[Track]) -> Vec<(usize, usize)> {
    let tracks: Vec<&Track> = std::iter::once(v).chain(a.iter()).collect();
    let total = tracks.iter().map(|t| t.packets.len()).sum();
    let mut next = vec![0usize; tracks.len()];
    let mut out = Vec::with_capacity(total);
    while out.len() < total {
        let t = (0..tracks.len())
            .filter(|&t| next[t] < tracks[t].packets.len())
            .min_by_key(|&t| (tracks[t].starts[next[t]], t))
            .unwrap_or(0);
        out.push((t, next[t]));
        next[t] += 1;
    }
    out
}

fn assign_offsets<'a>(order: &[(usize, usize)], v: &mut Track<'a>, a: &mut [Track<'a>], start: u64) {
    let mut off = start;
    for &(t, i) in order {
        let track = if t == 0 { &mut *v } else { &mut a[t - 1] };
        track.offsets[i] = off;
        off += track.sizes[i] as u64;
    }
}

// ---------------------------------------------------------------------------
// Construction des boîtes

struct B(Vec<u8>);

impl B {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
    fn boxed(&mut self, t: &[u8; 4], f: impl FnOnce(&mut B)) -> &mut Self {
        let start = self.0.len();
        self.u32(0).bytes(t);
        f(self);
        let size = (self.0.len() - start) as u32;
        self.0[start..start + 4].copy_from_slice(&size.to_be_bytes());
        self
    }
    fn full(&mut self, t: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut B)) -> &mut Self {
        self.boxed(t, |b| {
            b.u32(((version as u32) << 24) | (flags & 0x00FF_FFFF));
            f(b);
        })
    }
    fn matrix(&mut self) -> &mut Self {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
        self
    }
}

fn ftyp_box(codec: VideoCodec) -> Vec<u8> {
    let brand: &[u8; 4] = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };
    let mut b = B(Vec::new());
    b.boxed(b"ftyp", |b| {
        b.bytes(b"isom").u32(0x200).bytes(b"isom").bytes(b"iso2").bytes(brand).bytes(b"mp41");
    });
    b.0
}

/// Secondes depuis 1904 (époque MP4).
fn mp4_now() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    (unix + 2_082_844_800) as u32
}

#[allow(clippy::too_many_arguments)]
fn moov_box(
    v: &Track,
    a: &[Track],
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
    vcfg: &VideoConfigBox,
    skip: i64,
    video_len_ts: u64,
) -> Vec<u8> {
    let now = mp4_now();
    let skip_ts = (rescale(skip, VIDEO_TS).max(0) as u64).min(video_len_ts.saturating_sub(1));
    let movie_dur = ((video_len_ts - skip_ts) * MOVIE_TS as u64 / VIDEO_TS as u64) as u32;
    let mut b = B(Vec::new());
    b.boxed(b"moov", |b| {
        b.full(b"mvhd", 0, 0, |b| {
            b.u32(now).u32(now).u32(MOVIE_TS).u32(movie_dur);
            b.u32(0x0001_0000).u16(0x0100).zeros(10).matrix().zeros(24);
            b.u32(2 + a.len() as u32); // prochain identifiant de piste
        });
        video_trak(b, v, vt, vcfg, now, movie_dur, video_len_ts, skip_ts);
        if let Some(at) = at {
            for (k, track) in a.iter().enumerate() {
                let role = if k == 0 { AudioRole::Main } else { track.role };
                audio_trak(b, track, at, 2 + k as u32, role, now, movie_dur, skip);
            }
        }
    });
    b.0
}

#[allow(clippy::too_many_arguments)]
fn video_trak(
    b: &mut B,
    v: &Track,
    vt: &VideoTrack,
    vcfg: &VideoConfigBox,
    now: u32,
    movie_dur: u32,
    len_ts: u64,
    skip_ts: u64,
) {
    let (sample_entry, cfg_box, cfg_bytes): (&[u8; 4], &[u8; 4], &[u8]) = match vcfg {
        VideoConfigBox::Avc(bytes) => (b"avc1", b"avcC", bytes),
        VideoConfigBox::Hevc(bytes) => (b"hvc1", b"hvcC", bytes),
        VideoConfigBox::Av1(bytes) => (b"av01", b"av1C", bytes),
    };
    b.boxed(b"trak", |b| {
        tkhd(b, 1, 3, 0, now, movie_dur, 0, vt.width, vt.height);
        b.boxed(b"edts", |b| {
            b.full(b"elst", 0, 0, |b| {
                b.u32(1).u32(movie_dur).u32(skip_ts as u32).u16(1).u16(0);
            });
        });
        b.boxed(b"mdia", |b| {
            mdhd(b, now, VIDEO_TS, len_ts);
            hdlr(b, b"vide", b"Clipr Video\0");
            b.boxed(b"minf", |b| {
                b.full(b"vmhd", 0, 1, |b| {
                    b.zeros(8);
                });
                dinf(b);
                b.boxed(b"stbl", |b| {
                    b.full(b"stsd", 0, 0, |b| {
                        b.u32(1);
                        b.boxed(sample_entry, |b| {
                            b.zeros(6).u16(1); // réservé + data_reference_index
                            b.zeros(16);
                            b.u16(vt.width as u16).u16(vt.height as u16);
                            b.u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1);
                            let mut name = [0u8; 32];
                            name[0] = 5;
                            name[1..6].copy_from_slice(b"Clipr");
                            b.bytes(&name).u16(0x0018).u16(0xFFFF);
                            b.boxed(cfg_box, |b| {
                                b.bytes(cfg_bytes);
                            });
                            // BT.709, plage limitée (16-235) : ce que produit le video processor.
                            b.boxed(b"colr", |b| {
                                b.bytes(b"nclx").u16(1).u16(1).u16(1).u8(0);
                            });
                        });
                    });
                    stts(b, &v.durations);
                    b.full(b"stss", 0, 0, |b| {
                        let keys: Vec<u32> =
                            v.packets.iter().enumerate().filter(|(_, p)| p.key).map(|(i, _)| i as u32 + 1).collect();
                        b.u32(keys.len() as u32);
                        for k in keys {
                            b.u32(k);
                        }
                    });
                    sample_tables(b, v);
                });
            });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn audio_trak(b: &mut B, a: &Track, at: &AudioTrack, id: u32, role: AudioRole, now: u32, movie_dur: u32, skip: i64) {
    let rate = at.sample_rate;
    let len_ts: u64 = a.durations.iter().map(|&d| d as u64).sum();
    let first = rescale(a.starts[0] - skip, rate);
    let mut media_time = at.priming as i64;
    let mut empty_movie = 0u32;
    if first < 0 {
        media_time += -first;
    } else {
        empty_movie = (first as u64 * MOVIE_TS as u64 / rate as u64) as u32;
    }
    let remaining = (len_ts as i64 - media_time).max(0) as u64;
    let edit_dur = ((remaining * MOVIE_TS as u64 / rate as u64) as u32).min(movie_dur.saturating_sub(empty_movie));
    let label: &[u8] = match role {
        AudioRole::Main => b"Clipr Audio\0",
        AudioRole::GameOnly => b"Clipr Game\0",
        AudioRole::MicOnly => b"Clipr Micro\0",
    };
    b.boxed(b"trak", |b| {
        // Drapeaux : 1 = activée, 2 = dans le film, 4 = dans l'aperçu.
        let flags = if role == AudioRole::Main { 7 } else { 6 };
        tkhd(b, id, flags, 1, now, empty_movie + edit_dur, 0x0100, 0, 0);
        b.boxed(b"edts", |b| {
            b.full(b"elst", 0, 0, |b| {
                if empty_movie > 0 {
                    b.u32(2).u32(empty_movie).u32(u32::MAX).u16(1).u16(0); // -1 = vide
                } else {
                    b.u32(1);
                }
                b.u32(edit_dur).u32(media_time as u32).u16(1).u16(0);
            });
        });
        b.boxed(b"mdia", |b| {
            mdhd(b, now, rate, len_ts);
            hdlr(b, b"soun", label);
            b.boxed(b"minf", |b| {
                b.full(b"smhd", 0, 0, |b| {
                    b.u32(0);
                });
                dinf(b);
                b.boxed(b"stbl", |b| {
                    b.full(b"stsd", 0, 0, |b| {
                        b.u32(1);
                        b.boxed(b"mp4a", |b| {
                            b.zeros(6).u16(1).zeros(8);
                            b.u16(at.channels).u16(16).u16(0).u16(0).u32(rate << 16);
                            esds(b, at);
                        });
                    });
                    stts(b, &a.durations);
                    sample_tables(b, a);
                });
            });
        });
    });
}

fn esds(b: &mut B, at: &AudioTrack) {
    fn desc(b: &mut B, tag: u8, body: &[u8]) {
        let n = body.len() as u32;
        b.u8(tag).u8(0x80 | ((n >> 21) & 0x7F) as u8).u8(0x80 | ((n >> 14) & 0x7F) as u8);
        b.u8(0x80 | ((n >> 7) & 0x7F) as u8).u8((n & 0x7F) as u8).bytes(body);
    }
    let mut dsi = B(Vec::new());
    desc(&mut dsi, 0x05, &at.asc);
    let mut dcd = B(Vec::new());
    dcd.u8(0x40).u8(0x15).u8(0).u16(0x1800).u32(at.bitrate).u32(at.bitrate).bytes(&dsi.0);
    let mut dcd_full = B(Vec::new());
    desc(&mut dcd_full, 0x04, &dcd.0);
    let mut sl = B(Vec::new());
    desc(&mut sl, 0x06, &[0x02]);
    let mut es = B(Vec::new());
    es.u16(2).u8(0).bytes(&dcd_full.0).bytes(&sl.0);
    b.full(b"esds", 0, 0, |b| desc(b, 0x03, &es.0));
}

#[allow(clippy::too_many_arguments)]
fn tkhd(b: &mut B, id: u32, flags: u32, group: u16, now: u32, dur: u32, volume: u16, w: u32, h: u32) {
    b.full(b"tkhd", 0, flags, |b| {
        b.u32(now).u32(now).u32(id).u32(0).u32(dur).zeros(8);
        b.u16(0).u16(group).u16(volume).u16(0).matrix();
        b.u32(w << 16).u32(h << 16);
    });
}

fn mdhd(b: &mut B, now: u32, ts: u32, dur: u64) {
    b.full(b"mdhd", 0, 0, |b| {
        b.u32(now).u32(now).u32(ts).u32(dur as u32).u16(0x55C4).u16(0);
    });
}

fn hdlr(b: &mut B, kind: &[u8; 4], name: &[u8]) {
    b.full(b"hdlr", 0, 0, |b| {
        b.u32(0).bytes(kind).zeros(12).bytes(name);
    });
}

fn dinf(b: &mut B) {
    b.boxed(b"dinf", |b| {
        b.full(b"dref", 0, 0, |b| {
            b.u32(1);
            b.full(b"url ", 0, 1, |_| {});
        });
    });
}

fn stts(b: &mut B, durs: &[u32]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durs {
        match runs.last_mut() {
            Some((n, rd)) if *rd == d => *n += 1,
            _ => runs.push((1, d)),
        }
    }
    b.full(b"stts", 0, 0, |b| {
        b.u32(runs.len() as u32);
        for (n, d) in runs {
            b.u32(n).u32(d);
        }
    });
}

fn sample_tables(b: &mut B, t: &Track) {
    b.full(b"stsc", 0, 0, |b| {
        b.u32(1).u32(1).u32(1).u32(1);
    });
    b.full(b"stsz", 0, 0, |b| {
        b.u32(0).u32(t.sizes.len() as u32);
        for &s in &t.sizes {
            b.u32(s);
        }
    });
    if t.co64 {
        b.full(b"co64", 0, 0, |b| {
            b.u32(t.offsets.len() as u32);
            for &o in &t.offsets {
                b.u64(o);
            }
        });
    } else {
        b.full(b"stco", 0, 0, |b| {
            b.u32(t.offsets.len() as u32);
            for &o in &t.offsets {
                b.u32(o as u32);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::Packet;

    const S: i64 = TICKS;

    fn video_pkt(i: i64) -> Packet {
        let mut d = vec![0, 0, 0, 1, 9, 0xF0];
        if i % 60 == 0 {
            d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAA, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
        }
        d.extend_from_slice(&[0, 0, 1, if i % 60 == 0 { 0x65 } else { 0x41 }]);
        d.extend((0..(i % 7 + 3)).map(|k| (i + k) as u8 | 1));
        Packet { data: d.into(), pts: 5 * S + i * S / 60, duration: S / 60, key: i % 60 == 0 }
    }

    fn boxes(b: &[u8], start: usize, end: usize) -> Vec<([u8; 4], usize, usize)> {
        let mut out = Vec::new();
        let mut p = start;
        while p + 8 <= end {
            let mut size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
            let t: [u8; 4] = b[p + 4..p + 8].try_into().unwrap();
            let mut hdr = 8;
            if size == 1 {
                size = u64::from_be_bytes(b[p + 8..p + 16].try_into().unwrap()) as usize;
                hdr = 16;
            }
            out.push((t, p + hdr, p + size));
            p += size;
        }
        assert_eq!(p, end, "tailles de boîtes incohérentes");
        out
    }

    fn find(b: &[u8], start: usize, end: usize, path: &[&[u8; 4]]) -> (usize, usize) {
        let (t, s, e) = boxes(b, start, end).into_iter().find(|(t, _, _)| t == path[0]).unwrap();
        let _ = t;
        if path.len() == 1 {
            (s, e)
        } else {
            find(b, s, e, &path[1..])
        }
    }

    #[test]
    fn failed_write_leaves_no_part_file() {
        let dir = std::env::temp_dir().join(format!("clipr-part-{}", std::process::id()));
        let dst = dir.join("clip.mp4");
        std::fs::create_dir_all(&dst).unwrap();
        let key = [0u8, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0, 0, 0, 1, 0x65, 1, 0x80];
        let video = vec![Packet { data: key.to_vec().into(), pts: 0, duration: TICKS / 60, key: true }];
        let r = write_mp4(
            &dst,
            &Snapshot { video, ..Default::default() },
            &VideoTrack { width: 64, height: 64, skip: 0, codec: VideoCodec::H264 },
            None,
        );
        assert!(r.is_err());
        assert!(!dir.join("clip.mp4.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_consistent_faststart_mp4() {
        let video: Vec<Packet> = (0..150).map(video_pkt).collect();
        let ad = 1024 * S / 48_000;
        let audio: Vec<Packet> = (0..110)
            .map(|i| Packet { data: vec![0x21, i as u8, 7].into(), pts: 5 * S - ad / 2 + i * ad, duration: ad, key: true })
            .collect();
        let snap = Snapshot { video: video.clone(), audio, ..Default::default() };
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let path = std::env::temp_dir().join(format!("clipr_test_{}.mp4", std::process::id()));
        let stats = write_mp4(
            &path,
            &snap,
            &VideoTrack { width: 1280, height: 720, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let b = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(stats.bytes as usize, b.len());
        let top: Vec<[u8; 4]> = boxes(&b, 0, b.len()).iter().map(|x| x.0).collect();
        assert_eq!(top, vec![*b"ftyp", *b"moov", *b"mdat"]);
        assert!((stats.duration_s - 2.5).abs() < 0.01);

        let (ms, me) = find(&b, 0, b.len(), &[b"moov"]);
        let traks: Vec<_> = boxes(&b, ms, me).into_iter().filter(|x| &x.0 == b"trak").collect();
        assert_eq!(traks.len(), 2);
        let (vs, ve) = (traks[0].1, traks[0].2);
        let (cs, _) = find(&b, vs, ve, &[b"mdia", b"minf", b"stbl", b"stco"]);
        let n = u32::from_be_bytes(b[cs + 4..cs + 8].try_into().unwrap()) as usize;
        assert_eq!(n, 150);
        let off = u32::from_be_bytes(b[cs + 8..cs + 12].try_into().unwrap()) as usize;
        let mut expect = Vec::new();
        avc::write_avcc(&video[0].data, &mut expect).unwrap();
        assert_eq!(&b[off..off + expect.len()], &expect[..]);
        assert_eq!(expect[4], 0x65);

        let (ss, _) = find(&b, vs, ve, &[b"mdia", b"minf", b"stbl", b"stss"]);
        let keys: Vec<u32> =
            (0..3).map(|k| u32::from_be_bytes(b[ss + 8 + 4 * k..ss + 12 + 4 * k].try_into().unwrap())).collect();
        assert_eq!(keys, vec![1, 61, 121]);

        let (as_, ae) = (traks[1].1, traks[1].2);
        let (es, _) = find(&b, as_, ae, &[b"edts", b"elst"]);
        let entries = u32::from_be_bytes(b[es + 4..es + 8].try_into().unwrap());
        let media_time = i32::from_be_bytes(b[es + 12..es + 16].try_into().unwrap());
        assert_eq!(entries, 1);
        assert!((media_time - 512).abs() <= 1, "media_time {media_time}");
    }

    #[test]
    fn writes_separate_game_and_mic_tracks() {
        let video: Vec<Packet> = (0..60).map(video_pkt).collect();
        let ad = 1024 * S / 48_000;
        let mk = |tag: u8| -> Vec<Packet> {
            (0..40).map(|i| Packet { data: vec![tag, i as u8, 7, 7].into(), pts: 5 * S + i * ad, duration: ad, key: true }).collect()
        };
        let snap = Snapshot { video, audio: mk(0x21), game: mk(0x33), mic: mk(0x42) };
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let path = std::env::temp_dir().join(format!("clipr_mic_{}.mp4", std::process::id()));
        write_mp4(
            &path,
            &snap,
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        let b = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let (ms, me) = find(&b, 0, b.len(), &[b"moov"]);
        let traks: Vec<_> = boxes(&b, ms, me).into_iter().filter(|x| &x.0 == b"trak").collect();
        assert_eq!(traks.len(), 4);
        let tk = |t: &([u8; 4], usize, usize)| {
            let (s, _) = find(&b, t.1, t.2, &[b"tkhd"]);
            let flags = u32::from_be_bytes(b[s..s + 4].try_into().unwrap()) & 0xFF_FFFF;
            let id = u32::from_be_bytes(b[s + 12..s + 16].try_into().unwrap());
            let group = u16::from_be_bytes(b[s + 34..s + 36].try_into().unwrap());
            (id, flags, group)
        };
        assert_eq!(tk(&traks[0]), (1, 3, 0));
        assert_eq!(tk(&traks[1]), (2, 7, 1), "mixage : activé");
        assert_eq!(tk(&traks[2]), (3, 6, 1), "jeu seul : désactivé");
        assert_eq!(tk(&traks[3]), (4, 6, 1), "micro : désactivé");
        for (t, tag) in [(&traks[1], 0x21u8), (&traks[2], 0x33u8), (&traks[3], 0x42u8)] {
            let (cs, _) = find(&b, t.1, t.2, &[b"mdia", b"minf", b"stbl", b"stco"]);
            let off = u32::from_be_bytes(b[cs + 8..cs + 12].try_into().unwrap()) as usize;
            assert_eq!(&b[off..off + 2], &[tag, 0]);
        }
    }
}
