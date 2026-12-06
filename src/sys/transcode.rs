//! Compression d'un clip (ou d'un extrait) pour tenir sous une taille donnée,
//! typiquement la limite d'envoi de Discord.
//!
//! Chaîne 100 % Media Foundation : Source Reader (décodage matériel, mise à
//! l'échelle par le video processor) → Sink Writer (encodeur H.264 matériel +
//! AAC, muxage MP4). Le débit vidéo est déduit de la taille visée et de la
//! durée ; la résolution et la cadence baissent avec le débit pour garder une
//! image nette. Si le fichier dépasse malgré tout, on recommence plus bas.

use std::path::Path;

use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantToUInt64, PROPVARIANT};
use windows::Win32::System::Variant::VT_I8;

const AUDIO_BPS: u32 = 96_000;

/// Un seul ré-encodage à la fois dans le processus : chaque chaîne Media
/// Foundation (décodeur + encodeur matériels, surfaces) coûte ~200 Mo. Une
/// compression lancée depuis la galerie pendant un export du lecteur (ou un
/// envoi Discord qui compresse) attend la fin de la précédente.
static SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Attend le créneau de ré-encodage ; `progress(0.0)` renvoyant faux annule.
fn wait_slot(progress: &dyn Fn(f32) -> bool) -> Result<std::sync::MutexGuard<'static, ()>> {
    let mut logged = false;
    loop {
        match SLOT.try_lock() {
            Ok(g) => return Ok(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if !logged {
            tracing::info!("ré-encodage en attente : un autre est en cours");
            logged = true;
        }
        if !progress(0.0) {
            anyhow::bail!("cancelled while waiting for the running export");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
const TICKS: i64 = 10_000_000;

pub struct Plan {
    pub video_bps: u32,
    pub height: u32,
    pub fps: u32,
}

/// Choisit débit, hauteur et cadence pour `target_bytes` sur `secs` secondes.
pub fn plan(target_bytes: u64, secs: f64, src_h: u32, src_fps: u32) -> Plan {
    // 6 % de marge pour le conteneur et les écarts du contrôle de débit.
    let total = (target_bytes as f64 * 8.0 * 0.94 / secs.max(0.5)) as u64;
    let video_bps = total.saturating_sub(AUDIO_BPS as u64).clamp(150_000, 50_000_000) as u32;
    let height = match video_bps {
        6_000_000.. => 1080,
        3_000_000.. => 720,
        1_500_000.. => 540,
        700_000.. => 480,
        _ => 360,
    }
    .min(src_h);
    let fps = if video_bps < 2_500_000 { src_fps.min(30) } else { src_fps };
    Plan { video_bps, height, fps }
}

pub struct Stats {
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bps: u32,
}

/// Compresse `[start_s, end_s]` de `src` dans `dst` pour viser `target_bytes`.
/// `progress` reçoit l'avancement (0..1) et renvoie faux pour annuler.
pub fn compress(
    src: &Path,
    dst: &Path,
    start_s: f64,
    end_s: f64,
    target_bytes: u64,
    progress: &dyn Fn(f32) -> bool,
) -> Result<Stats> {
    let (src_w, src_h, src_fps, dur) = probe(src)?;
    let end_s = if end_s <= 0.0 { dur } else { end_s.min(dur) };
    let secs = (end_s - start_s).max(0.1);
    let src_bytes = std::fs::metadata(src)?.len();
    let whole = start_s <= 0.0 && end_s >= dur - 0.05;
    if whole && src_bytes <= target_bytes {
        // Déjà sous la taille visée : simple copie, sans perte.
        std::fs::copy(src, dst).context("copie du clip")?;
        let _ = progress(1.0);
        tracing::info!(bytes = src_bytes, target_bytes, "compression inutile : copie");
        return Ok(Stats { bytes: src_bytes, width: src_w, height: src_h, fps: src_fps, video_bps: 0 });
    }
    let _slot = wait_slot(progress)?;
    // Jamais au-dessus du débit de la source : grossir le fichier n'apporte rien.
    let src_share = (src_bytes as f64 * secs / dur.max(0.1)) as u64;
    let target_bytes = target_bytes.min(src_share.max(200_000));
    let mut p = plan(target_bytes, secs, src_h, src_fps);
    for attempt in 0..3 {
        let height = p.height & !1;
        let width = ((src_w as u64 * height as u64 / src_h.max(1) as u64) as u32 + 1) & !1;
        let tmp = dst.with_extension("mp4.part");
        let r = run(src, &tmp, start_s, end_s, width, height, p.fps, p.video_bps, progress);
        if let Err(e) = r {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let bytes = std::fs::metadata(&tmp)?.len();
        tracing::info!(attempt, bytes, target_bytes, width, height, fps = p.fps, video_bps = p.video_bps, "compression");
        if bytes <= target_bytes || attempt == 2 {
            std::fs::rename(&tmp, dst).context("renommage du fichier compressé")?;
            return Ok(Stats { bytes, width, height, fps: p.fps, video_bps: p.video_bps });
        }
        // Dépassement : on réduit le débit d'autant (+10 %) et on recommence.
        let ratio = target_bytes as f64 / bytes as f64 * 0.9;
        p = plan((target_bytes as f64 * ratio.min(0.95)) as u64, secs, src_h, src_fps);
    }
    unreachable!()
}

/// Taille, cadence et durée (s) de la vidéo source.
fn probe(src: &Path) -> Result<(u32, u32, u32, f64)> {
    // SAFETY: appels COM séquentiels sur ce thread (MTA).
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), None).context("ouverture du clip")?;
        let t = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)?;
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let rate = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(60u64 << 32 | 1);
        let avg = (rate >> 32) as f64 / (rate as u32).max(1) as f64;
        // Cadence nominale (MP4 à cadence variable) plutôt que la moyenne.
        let fps = snap_fps(crate::mux::demux::nominal_fps(src).unwrap_or(avg).max(avg));
        let pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let dur = PropVariantToUInt64(&pv).unwrap_or(0) as f64 / TICKS as f64;
        Ok(((size >> 32) as u32, size as u32, fps.max(1), dur))
    }
}

/// La cadence déduite du MP4 est une moyenne (59,3…) : on la ramène à la
/// cadence standard la plus proche (à 5 % près).
fn snap_fps(f: f64) -> u32 {
    [24.0, 25.0, 30.0, 48.0, 50.0, 60.0, 90.0, 120.0, 144.0]
        .into_iter()
        .find(|&s| (f - s).abs() / s < 0.05)
        .unwrap_or(f.round())
        .max(1.0) as u32
}

fn attrs(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    // SAFETY: pointeur de sortie valide.
    unsafe { MFCreateAttributes(&mut a, n)? };
    a.context("attributs nuls")
}

#[allow(clippy::too_many_arguments)]
fn run(
    src: &Path,
    dst: &Path,
    start_s: f64,
    end_s: f64,
    w: u32,
    h: u32,
    fps: u32,
    video_bps: u32,
    progress: &dyn Fn(f32) -> bool,
) -> Result<()> {
    let (start, end) = ((start_s * TICKS as f64) as i64, (end_s * TICKS as f64) as i64);
    // SAFETY: appels COM séquentiels sur ce thread (MTA) ; les objets MF sont
    // possédés par ce thread jusqu'à Finalize.
    unsafe {
        // --- Lecture : décodage matériel + mise à l'échelle / cadence par le VP.
        let ra = attrs(2)?;
        ra.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &ra).context("ouverture du clip")?;
        let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let as_ = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(vs, true)?;
        let has_audio = reader.SetStreamSelection(as_, true).is_ok();

        let vin = MFCreateMediaType()?;
        vin.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vin.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        vin.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        vin.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        vin.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        vin.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        reader.SetCurrentMediaType(vs, None, &vin).context("mise à l'échelle NV12")?;

        let ain = MFCreateMediaType()?;
        if has_audio {
            ain.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            ain.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            ain.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            ain.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            ain.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            ain.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            ain.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;
            reader.SetCurrentMediaType(as_, None, &ain).context("décodage audio PCM")?;
        }

        if start > 0 {
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_I8;
            (*pv.Anonymous.Anonymous).Anonymous.hVal = start;
            reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv).context("positionnement")?;
        }

        // --- Écriture : encodeurs matériels, MP4.
        let wa = attrs(2)?;
        wa.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        wa.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wa).context("création du MP4")?;

        let vout = MFCreateMediaType()?;
        vout.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vout.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        vout.SetUINT32(&MF_MT_AVG_BITRATE, video_bps)?;
        vout.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        vout.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        vout.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        vout.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        vout.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        let wv = writer.AddStream(&vout).context("flux vidéo H.264")?;
        writer.SetInputMediaType(wv, &vin, None).context("entrée NV12 de l'encodeur")?;

        let wau = if has_audio {
            let aout = MFCreateMediaType()?;
            aout.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            aout.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            aout.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            aout.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            aout.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            aout.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BPS / 8)?;
            let s = writer.AddStream(&aout).context("flux audio AAC")?;
            writer.SetInputMediaType(s, &ain, None).context("entrée PCM de l'encodeur AAC")?;
            Some(s)
        } else {
            None
        };

        writer.BeginWriting()?;
        let span = (end - start).max(1);
        let vidx = video_stream_index(&reader)?;
        let (mut v_done, mut a_done) = (false, wau.is_none());
        while !(v_done && a_done) {
            let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
            let mut sample = None;
            reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut idx),
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample),
            )?;
            let is_video = idx == vidx;
            let eos = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            let past_end = ts >= end;
            if let Some(s) = sample.filter(|_| !past_end && ts >= start) {
                s.SetSampleTime(ts - start)?;
                let target = if is_video { wv } else { wau.unwrap_or(wv) };
                writer.WriteSample(target, &s)?;
                if is_video && !progress(((ts - start) as f32 / span as f32).clamp(0.0, 1.0)) {
                    anyhow::bail!("compression annulée");
                }
            }
            if eos || past_end {
                if is_video && !v_done {
                    v_done = true;
                    reader.SetStreamSelection(vs, false)?;
                } else if !is_video && !a_done {
                    a_done = true;
                    reader.SetStreamSelection(as_, false)?;
                }
            }
        }
        writer.Finalize().context("finalisation du MP4")?;
        let _ = progress(1.0);
    }
    Ok(())
}

/// Index réel du premier flux vidéo, pour reconnaître les échantillons
/// renvoyés par `ReadSample(ANY_STREAM)`.
fn video_stream_index(reader: &IMFSourceReader) -> Result<u32> {
    // SAFETY: lecture des types natifs, index bornés par l'erreur de fin.
    unsafe {
        for i in 0..16 {
            match reader.GetNativeMediaType(i, 0) {
                Ok(t) if t.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video => return Ok(i),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    anyhow::bail!("aucun flux vidéo")
}

/// `Clip.mp4` → `Clip_10MB.mp4` (puis `_10MB_2`…).
/// Suffixe de taille des fichiers compressés (`10MB`, `1GB`).
fn size_tag(target_mb: u32) -> String {
    if target_mb >= 1000 && target_mb.is_multiple_of(1000) {
        format!("{}GB", target_mb / 1000)
    } else {
        format!("{target_mb}MB")
    }
}

/// Version compressée déjà présente à côté de `src` et encore valable (plus
/// récente que la source, au plus `max_bytes`, et de même durée : un extrait
/// compressé depuis le lecteur porte le même nom) : `{nom}_{taille}.mp4` ou
/// `{nom}_{taille}_N.mp4`, limitée au suffixe `target_mb` s'il est donné. La
/// plus grande (meilleure qualité) est choisie. Évite de réencoder un clip
/// déjà compressé (partage répété, double clic).
pub fn reusable_output(src: &Path, max_bytes: u64, target_mb: Option<u32>) -> Option<(std::path::PathBuf, u64)> {
    let stem = src.file_stem()?.to_string_lossy().into_owned();
    let src_time = std::fs::metadata(src).ok()?.modified().ok()?;
    let want = target_mb.map(size_tag);
    let rd = std::fs::read_dir(src.parent().unwrap_or(Path::new("."))).ok()?;
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(&stem)?.strip_prefix('_')?;
            let rest = rest.strip_suffix(".mp4").or_else(|| rest.strip_suffix(".MP4"))?;
            let tag = rest.split_once('_').map_or(rest, |(t, n)| if n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() { t } else { "" });
            let digits = tag.strip_suffix("MB").or_else(|| tag.strip_suffix("GB"))?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || want.as_deref().is_some_and(|w| w != tag) {
                return None;
            }
            let m = e.metadata().ok()?;
            (m.is_file() && m.len() > 0 && m.len() <= max_bytes && m.modified().ok()? >= src_time).then(|| (e.path(), m.len()))
        })
        .filter(|(p, _)| {
            // Clip entier seulement (à une demi-seconde près), jamais un extrait.
            let src_dur = crate::mux::demux::video_duration_s(src);
            src_dur.zip(crate::mux::demux::video_duration_s(p)).is_some_and(|(a, b)| (a - b).abs() <= 0.5)
        })
        .max_by_key(|(_, n)| *n)
}

pub fn output_path(src: &Path, target_mb: u32) -> std::path::PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let dir = src.parent().unwrap_or(Path::new("."));
    let tag = size_tag(target_mb);
    let first = dir.join(format!("{stem}_{tag}.mp4"));
    if !first.exists() {
        return first;
    }
    (2..1000).map(|i| dir.join(format!("{stem}_{tag}_{i}.mp4"))).find(|p| !p.exists()).unwrap_or(first)
}

// ---------------------------------------------------------------------------
// Export édité : vitesse (0.25×–2×), mixage indépendant Jeu / Micro,
// découpe multi-segments et filigrane texte (watermark) directement en NV12.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatermarkCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl WatermarkCorner {
    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top-left",
            Self::TopRight => "Top-right",
            Self::BottomLeft => "Bottom-left",
            Self::BottomRight => "Bottom-right",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Watermark {
    pub text: String,
    pub corner: WatermarkCorner,
    pub opacity: f32,
}

#[derive(Clone, Debug)]
pub struct EditExport {
    pub segments: Vec<(f64, f64)>,
    pub speed: f64,
    pub game_volume: u32,
    pub mic_volume: u32,
    pub use_separate_mix: bool,
    pub watermark: Option<Watermark>,
}

/// Exporte un clip édité (vitesse, balance Jeu/Micro, watermark, multi-trim) en MP4 H.264/AAC.
pub fn export_edited(
    src: &Path,
    dst: &Path,
    edit: &EditExport,
    progress: &dyn Fn(f32) -> bool,
) -> Result<Stats> {
    let (src_w, src_h, src_fps, dur) = probe(src)?;
    let w = src_w & !1;
    let h = src_h & !1;
    let speed = edit.speed.clamp(0.25, 2.0);
    let segs: Vec<(f64, f64)> = if edit.segments.is_empty() {
        vec![(0.0, dur)]
    } else {
        edit.segments
            .iter()
            .map(|&(a, b)| (a.clamp(0.0, dur), b.clamp(0.0, dur)))
            .filter(|&(a, b)| b > a + 0.05)
            .collect()
    };
    anyhow::ensure!(!segs.is_empty(), "empty export range");
    let src_bytes = std::fs::metadata(src)?.len();
    let est_bps = ((src_bytes as f64 * 8.0 / dur.max(0.5)) as u32).clamp(4_000_000, 35_000_000);

    let wm_stamp = edit
        .watermark
        .as_ref()
        .filter(|wm| !wm.text.trim().is_empty())
        .map(|wm| (render_watermark_yuva(wm.text.trim(), wm.opacity.clamp(0.15, 1.0)), wm.corner));

    let _slot = wait_slot(progress)?;
    let tmp = dst.with_extension("mp4.part");
    let r = run_edited(src, &tmp, &segs, w, h, src_fps, est_bps, speed, edit, wm_stamp.as_ref(), progress);
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let bytes = std::fs::metadata(&tmp)?.len();
    std::fs::rename(&tmp, dst).context("renommage du clip édité")?;
    let _ = progress(1.0);
    Ok(Stats { bytes, width: w, height: h, fps: src_fps, video_bps: est_bps })
}

#[allow(clippy::too_many_arguments)]
fn run_edited(
    src: &Path,
    dst: &Path,
    segs: &[(f64, f64)],
    w: u32,
    h: u32,
    fps: u32,
    video_bps: u32,
    speed: f64,
    edit: &EditExport,
    wm_stamp: Option<&(WatermarkStamp, WatermarkCorner)>,
    progress: &dyn Fn(f32) -> bool,
) -> Result<()> {
    let total_s: f64 = segs.iter().map(|&(a, b)| b - a).sum::<f64>().max(0.1);
    // Audio mixé (Jeu * game_vol + Micro * mic_vol) + vitesse, produit par
    // blocs et écrit au fil de la vidéo : la mémoire ne dépend pas de la durée.
    let mut audio = EditAudio::new(src, segs, edit.game_volume, edit.mic_volume, edit.use_separate_mix, speed)?;
    let has_audio = audio.is_some();

    // SAFETY: appels COM/MF séquentiels sur ce thread MTA.
    unsafe {
        let ra = attrs(2)?;
        ra.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &ra).context("ouverture du clip")?;
        let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(vs, true)?;

        let vin = MFCreateMediaType()?;
        vin.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vin.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        vin.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        vin.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        vin.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        vin.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        reader.SetCurrentMediaType(vs, None, &vin).context("sortie NV12")?;

        let wa = attrs(2)?;
        wa.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        wa.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wa).context("création du MP4")?;

        let vout = MFCreateMediaType()?;
        vout.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vout.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        vout.SetUINT32(&MF_MT_AVG_BITRATE, video_bps)?;
        vout.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        vout.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        vout.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        vout.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        vout.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        let wv = writer.AddStream(&vout).context("flux vidéo H.264")?;
        writer.SetInputMediaType(wv, &vin, None).context("entrée NV12")?;

        let wau = if has_audio {
            let ain = MFCreateMediaType()?;
            ain.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            ain.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            ain.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            ain.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            ain.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            ain.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            ain.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;

            let aout = MFCreateMediaType()?;
            aout.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            aout.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            aout.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            aout.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            aout.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            aout.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 160_000 / 8)?;
            let s = writer.AddStream(&aout).context("flux audio AAC")?;
            writer.SetInputMediaType(s, &ain, None).context("entrée PCM")?;
            Some(s)
        } else {
            None
        };

        writer.BeginWriting()?;

        // Écrit la vidéo segment par segment avec remise à l'échelle temporelle `speed` et watermark NV12.
        let mut out_cursor: i64 = 0;
        let mut done_s = 0.0f64;
        for &(seg_a, seg_b) in segs {
            let start = (seg_a * TICKS as f64) as i64;
            let end = (seg_b * TICKS as f64) as i64;
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_I8;
            (*pv.Anonymous.Anonymous).Anonymous.hVal = start;
            let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);

            let mut seg_first_ts: Option<i64> = None;
            let mut last_out_ts = out_cursor - 1;
            let mut seg_max_out = out_cursor;

            loop {
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample = None;
                reader.ReadSample(vs, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || ts >= end {
                    break;
                }
                let Some(s) = sample.filter(|_| ts >= start) else { continue };
                let base = *seg_first_ts.get_or_insert(ts);
                let out_ts = out_cursor + (((ts - base) as f64 / speed).round() as i64);
                if out_ts <= last_out_ts {
                    continue;
                }
                last_out_ts = out_ts;
                let orig_dur = s.GetSampleDuration().unwrap_or(TICKS / fps as i64);
                let out_dur = ((orig_dur as f64 / speed).round() as i64).max(1);
                seg_max_out = out_ts + out_dur;

                if let Some((stamp, corner)) = wm_stamp {
                    blend_watermark_on_nv12_sample(&s, w, h, stamp, *corner);
                }
                s.SetSampleTime(out_ts)?;
                s.SetSampleDuration(out_dur)?;
                writer.WriteSample(wv, &s)?;
                if let (Some(a), Some(a_stream)) = (audio.as_mut(), wau) {
                    a.write_until(&writer, a_stream, out_ts + out_dur)?;
                }

                let frac = ((done_s + (ts - start).max(0) as f64 / TICKS as f64) / total_s).clamp(0.0, 0.92);
                if !progress(frac as f32) {
                    anyhow::bail!("export cancelled");
                }
            }
            out_cursor = seg_max_out;
            done_s += seg_b - seg_a;
        }

        // Reste de l'audio (au-delà de la dernière image).
        if let (Some(a), Some(a_stream)) = (audio.as_mut(), wau) {
            a.write_until(&writer, a_stream, i64::MAX)?;
        }

        writer.Finalize().context("finalisation du MP4")?;
    }
    Ok(())
}

/// Indices des flux audio natifs du fichier.
fn audio_stream_indices(src: &Path) -> Result<Vec<u32>> {
    // SAFETY: appels COM/MF séquentiels sur thread MTA.
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), None).context("ouverture audio")?;
        let mut v = Vec::new();
        for i in 0..16u32 {
            match reader.GetNativeMediaType(i, 0) {
                Ok(t) if t.GetGUID(&MF_MT_MAJOR_TYPE).is_ok_and(|g| g == MFMediaType_Audio) => v.push(i),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        Ok(v)
    }
}

/// Trames stéréo par bloc audio (21,3 ms à 48 kHz).
const AUDIO_BLOCK: usize = 1024;

/// Lecture PCM 16 bits / 48 kHz / stéréo d'un flux audio, bloc par bloc.
struct PcmReader {
    reader: IMFSourceReader,
    stream: u32,
    start: i64,
    end: i64,
    buf: std::collections::VecDeque<i16>,
    eof: bool,
}

impl PcmReader {
    fn open(src: &Path, stream: u32, start_s: f64, end_s: f64) -> Result<Self> {
        let start = (start_s * TICKS as f64) as i64;
        let end = (end_s * TICKS as f64) as i64;
        // SAFETY: appels COM/MF séquentiels sur thread MTA.
        let reader = unsafe {
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), None)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(stream, true)?;
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            reader.SetCurrentMediaType(stream, None, &mt)?;
            if start > 0 {
                let mut pv = PROPVARIANT::default();
                (*pv.Anonymous.Anonymous).vt = VT_I8;
                (*pv.Anonymous.Anonymous).Anonymous.hVal = start;
                let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);
            }
            reader
        };
        Ok(Self { reader, stream, start, end, buf: Default::default(), eof: false })
    }

    /// Ajoute à `out` jusqu'à `frames` trames ; renvoie le nombre ajouté (0 = fin).
    fn read(&mut self, frames: usize, out: &mut Vec<i16>) -> Result<usize> {
        while self.buf.len() < frames * 2 && !self.eof {
            let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
            // SAFETY: appels MF séquentiels ; le buffer est déverrouillé après copie.
            unsafe {
                self.reader.ReadSample(self.stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || ts >= self.end {
                    self.eof = true;
                    break;
                }
                let Some(s) = sample.filter(|_| ts + 250_000 >= self.start) else { continue };
                let buf = s.ConvertToContiguousBuffer()?;
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                self.buf.extend(std::slice::from_raw_parts(p as *const i16, len as usize / 2));
                buf.Unlock()?;
            }
        }
        let n = (frames * 2).min(self.buf.len()) & !1;
        out.extend(self.buf.drain(..n));
        Ok(n / 2)
    }
}

/// Rééchantillonnage linéaire stéréo en flux, identique à `resample_pcm_speed`
/// appliqué au signal entier, mais en ne gardant que quelques trames.
struct SpeedResampler {
    speed: f64,
    /// Trames d'entrée conservées, la première ayant l'indice absolu `base`.
    window: std::collections::VecDeque<[i16; 2]>,
    base: usize,
    in_total: usize,
    out_count: usize,
}

impl SpeedResampler {
    fn new(speed: f64) -> Self {
        Self { speed, window: Default::default(), base: 0, in_total: 0, out_count: 0 }
    }

    fn emit(&self, pos: f64, next_max: usize, out: &mut Vec<i16>) {
        let idx = pos.floor() as usize;
        let frac = pos - idx as f64;
        let next = (idx + 1).min(next_max);
        let (a, b) = (self.window[idx - self.base], self.window[next - self.base]);
        for ch in 0..2 {
            let (s0, s1) = (a[ch] as f64, b[ch] as f64);
            out.push((s0 + (s1 - s0) * frac).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
        }
    }

    fn push(&mut self, pcm: &[i16], out: &mut Vec<i16>) {
        for f in pcm.as_chunks::<2>().0 {
            self.window.push_back([f[0], f[1]]);
        }
        self.in_total += pcm.len() / 2;
        loop {
            let pos = self.out_count as f64 * self.speed;
            if pos.floor() as usize + 1 >= self.in_total {
                break;
            }
            self.emit(pos, self.in_total - 1, out);
            self.out_count += 1;
        }
        let keep_from = ((self.out_count as f64 * self.speed).floor() as usize).min(self.in_total.saturating_sub(1));
        while self.base < keep_from {
            self.window.pop_front();
            self.base += 1;
        }
    }

    fn finish(&mut self, out: &mut Vec<i16>) {
        if self.in_total < 2 {
            out.extend(self.window.drain(..).flatten());
            return;
        }
        let total = ((self.in_total as f64 / self.speed).round() as usize).max(1);
        while self.out_count < total {
            let pos = (self.out_count as f64 * self.speed).min((self.in_total - 1) as f64);
            self.emit(pos, self.in_total - 1, out);
            self.out_count += 1;
        }
    }
}

/// Audio d'un export édité : segments décodés, mixés et ralentis/accélérés
/// à la volée, écrits dans le Sink Writer au rythme de la vidéo.
struct EditAudio {
    src: std::path::PathBuf,
    segs: Vec<(f64, f64)>,
    next_seg: usize,
    /// Flux à mixer avec leur volume (%).
    tracks: Vec<(u32, u32)>,
    readers: Vec<(PcmReader, u32)>,
    resampler: Option<SpeedResampler>,
    pending: Vec<i16>,
    finished: bool,
    frames_written: u64,
}

impl EditAudio {
    fn new(src: &Path, segs: &[(f64, f64)], game_vol: u32, mic_vol: u32, separate: bool, speed: f64) -> Result<Option<Self>> {
        let streams = audio_stream_indices(src)?;
        let tracks: Vec<(u32, u32)> = if streams.is_empty() {
            Vec::new()
        } else if separate && streams.len() >= 3 {
            // Piste 1 = Clipr Game, piste 2 = Clipr Micro (piste 0 = mix principal).
            [(streams[1], game_vol), (streams[2], mic_vol)].into_iter().filter(|t| t.1 > 0).collect()
        } else if game_vol > 0 {
            vec![(streams[0], game_vol)]
        } else {
            Vec::new()
        };
        if tracks.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            src: src.to_path_buf(),
            segs: segs.to_vec(),
            next_seg: 0,
            tracks,
            readers: Vec::new(),
            resampler: ((speed - 1.0).abs() > 0.01).then(|| SpeedResampler::new(speed)),
            pending: Vec::new(),
            finished: false,
            frames_written: 0,
        }))
    }

    /// Produit le bloc suivant dans `pending` ; faux quand tout est produit.
    fn produce(&mut self) -> Result<bool> {
        let mut a = Vec::with_capacity(AUDIO_BLOCK * 2);
        let mut b = Vec::with_capacity(AUDIO_BLOCK * 2);
        loop {
            if self.readers.is_empty() {
                let Some(&(sa, sb)) = self.segs.get(self.next_seg) else { break };
                self.next_seg += 1;
                for &(stream, vol) in &self.tracks {
                    self.readers.push((PcmReader::open(&self.src, stream, sa, sb)?, vol));
                }
            }
            a.clear();
            b.clear();
            let na = self.readers[0].0.read(AUDIO_BLOCK, &mut a)?;
            let nb = match self.readers.get_mut(1) {
                Some((r, _)) => r.read(AUDIO_BLOCK, &mut b)?,
                None => 0,
            };
            if na == 0 && nb == 0 {
                // Segment terminé (même longueur que la plus longue des pistes).
                self.readers.clear();
                continue;
            }
            let (va, vb) = (self.readers[0].1, self.readers.get(1).map_or(0, |r| r.1));
            let mixed = mix_pcm_tracks(&a, va, &b, vb);
            match self.resampler.as_mut() {
                Some(r) => r.push(&mixed, &mut self.pending),
                None => self.pending.extend_from_slice(&mixed),
            }
            return Ok(true);
        }
        if !self.finished {
            self.finished = true;
            if let Some(r) = self.resampler.as_mut() {
                r.finish(&mut self.pending);
            }
            return Ok(!self.pending.is_empty());
        }
        Ok(false)
    }

    /// Écrit l'audio jusqu'à l'instant `until` (100 ns) de la sortie.
    fn write_until(&mut self, writer: &IMFSinkWriter, stream: u32, until: i64) -> Result<()> {
        while (self.frames_written as i128 * TICKS as i128 / 48_000) < until as i128 {
            if self.pending.len() < AUDIO_BLOCK * 2 && !self.finished && self.produce()? {
                continue;
            }
            if self.pending.is_empty() && !self.produce()? {
                return Ok(());
            }
            let n = self.pending.len().min(AUDIO_BLOCK * 2) & !1;
            if n == 0 {
                continue;
            }
            let chunk: Vec<i16> = self.pending.drain(..n).collect();
            let frames = (n / 2) as u64;
            // SAFETY: buffer MF de la taille exacte copiée, déverrouillé avant l'écriture.
            unsafe {
                let byte_len = n * 2;
                let buf = MFCreateMemoryBuffer(byte_len as u32)?;
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(chunk.as_ptr() as *const u8, p, byte_len);
                buf.Unlock()?;
                buf.SetCurrentLength(byte_len as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                let ts = (self.frames_written as i128 * TICKS as i128 / 48_000) as i64;
                let dur = (frames as i128 * TICKS as i128 / 48_000) as i64;
                sample.SetSampleTime(ts)?;
                sample.SetSampleDuration(dur)?;
                writer.WriteSample(stream, &sample)?;
            }
            self.frames_written += frames;
        }
        Ok(())
    }
}

fn mix_pcm_tracks(a: &[i16], vol_a: u32, b: &[i16], vol_b: u32) -> Vec<i16> {
    let n = a.len().max(b.len());
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let sa = *a.get(i).unwrap_or(&0) as i64 * vol_a as i64 / 100;
        let sb = *b.get(i).unwrap_or(&0) as i64 * vol_b as i64 / 100;
        out.push((sa + sb).clamp(i16::MIN as i64, i16::MAX as i64) as i16);
    }
    out
}

/// Rééchantillonnage linéaire stéréo (2 canaux) pour aligner l'audio sur `speed`
/// (référence des tests de `SpeedResampler`).
#[cfg(test)]
fn resample_pcm_speed(pcm: &[i16], speed: f64) -> Vec<i16> {
    let in_frames = pcm.len() / 2;
    if in_frames < 2 {
        return pcm.to_vec();
    }
    let out_frames = ((in_frames as f64 / speed).round() as usize).max(1);
    let mut out = Vec::with_capacity(out_frames * 2);
    for i in 0..out_frames {
        let pos = (i as f64 * speed).min((in_frames - 1) as f64);
        let idx = pos.floor() as usize;
        let frac = pos - idx as f64;
        let next = (idx + 1).min(in_frames - 1);
        for ch in 0..2 {
            let s0 = pcm[idx * 2 + ch] as f64;
            let s1 = pcm[next * 2 + ch] as f64;
            out.push((s0 + (s1 - s0) * frac).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
        }
    }
    out
}

struct WatermarkStamp {
    w: usize,
    h: usize,
    /// Par pixel : (Y, U, V, alpha 0..255)
    yuva: Vec<[u8; 4]>,
}

/// Rend le texte du filigrane une seule fois via GDI sur un fond sombre semi-transparent.
fn render_watermark_yuva(text: &str, opacity: f32) -> WatermarkStamp {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::*;

    let w = (text.chars().count() as i32 * 11 + 28).clamp(96, 520);
    let h = 36i32;
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // SAFETY: DIB 32 bits top-down en mémoire + dessin texte GDI + libération propre.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        if let Ok(bmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let old = SelectObject(mem_dc, bmp.into());
                let slice = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                // Fond sombre #0C0C10
                for px in slice.as_chunks_mut::<4>().0 {
                    px[0] = 0x10;
                    px[1] = 0x0C;
                    px[2] = 0x0C;
                    px[3] = 0xFF;
                }
                let _ = SetBkMode(mem_dc, TRANSPARENT);
                let font = CreateFontW(
                    -19,
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                let old_f = SelectObject(mem_dc, font.into());
                let _ = SetTextColor(mem_dc, COLORREF(0x00FFFFFF));
                let mut tr = RECT { left: 10, top: 6, right: w - 10, bottom: h - 4 };
                let mut tw: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(mem_dc, &mut tw, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(mem_dc, old_f);
                let _ = DeleteObject(font.into());
                bgra.copy_from_slice(slice);
                SelectObject(mem_dc, old);
            }
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    let mut yuva = Vec::with_capacity((w * h) as usize);
    let base_a = (opacity * 210.0).clamp(0.0, 255.0);
    for py in 0..h {
        for px in 0..w {
            let i = ((py * w + px) * 4) as usize;
            let b = bgra[i] as f32;
            let g = bgra[i + 1] as f32;
            let r = bgra[i + 2] as f32;
            // Coins arrondis doux (rayon 8 px)
            let dx = ((px as f32 + 0.5) - w as f32 * 0.5).abs() - (w as f32 * 0.5 - 8.0);
            let dy = ((py as f32 + 0.5) - h as f32 * 0.5).abs() - (h as f32 * 0.5 - 8.0);
            let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - 8.0;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            let a = (cov * base_a).round() as u8;
            // Conversion BT.709 RGB → YUV studio
            let yv = (16.0 + 0.183 * r + 0.614 * g + 0.062 * b).clamp(16.0, 235.0) as u8;
            let uv = (128.0 - 0.101 * r - 0.339 * g + 0.439 * b).clamp(16.0, 240.0) as u8;
            let vv = (128.0 + 0.439 * r - 0.399 * g - 0.040 * b).clamp(16.0, 240.0) as u8;
            yuva.push([yv, uv, vv, a]);
        }
    }
    WatermarkStamp { w: w as usize, h: h as usize, yuva }
}

unsafe fn blend_watermark_on_nv12_sample(
    sample: &IMFSample,
    fw: u32,
    fh: u32,
    stamp: &WatermarkStamp,
    corner: WatermarkCorner,
) {
    let Ok(buf) = sample.ConvertToContiguousBuffer() else { return };
    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
    if buf.Lock(&mut p, None, Some(&mut len)).is_err() {
        return;
    }
    let w = fw as usize;
    let h = fh as usize;
    let y_size = w * h;
    if (len as usize) >= y_size + y_size / 2 {
        let data = std::slice::from_raw_parts_mut(p, len as usize);
        let pad = 18usize;
        let ox = match corner {
            WatermarkCorner::TopLeft | WatermarkCorner::BottomLeft => pad,
            WatermarkCorner::TopRight | WatermarkCorner::BottomRight => w.saturating_sub(stamp.w + pad),
        };
        let oy = match corner {
            WatermarkCorner::TopLeft | WatermarkCorner::TopRight => pad,
            WatermarkCorner::BottomLeft | WatermarkCorner::BottomRight => h.saturating_sub(stamp.h + pad),
        };
        let (y_plane, uv_plane) = data.split_at_mut(y_size);
        for sy in 0..stamp.h {
            let dy = oy + sy;
            if dy >= h {
                break;
            }
            for sx in 0..stamp.w {
                let dx = ox + sx;
                if dx >= w {
                    break;
                }
                let [yv, uv, vv, a] = stamp.yuva[sy * stamp.w + sx];
                if a == 0 {
                    continue;
                }
                let ai = a as u16;
                let inv = 255 - ai;
                let yi = dy * w + dx;
                y_plane[yi] = ((y_plane[yi] as u16 * inv + yv as u16 * ai) / 255) as u8;
                if (dy & 1) == 0 && (dx & 1) == 0 {
                    let uvi = (dy / 2) * w + (dx & !1);
                    if uvi + 1 < uv_plane.len() {
                        uv_plane[uvi] = ((uv_plane[uvi] as u16 * inv + uv as u16 * ai) / 255) as u8;
                        uv_plane[uvi + 1] = ((uv_plane[uvi + 1] as u16 * inv + vv as u16 * ai) / 255) as u8;
                    }
                }
            }
        }
    }
    let _ = buf.Unlock();
}

#[cfg(test)]
mod tests {
    #[test]
    fn reuses_fresh_compressed_sibling_only() {
        use crate::mux::mp4::{write_mp4, VideoTrack};
        let dir = std::env::temp_dir().join(format!("clipr-reuse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // MP4 H.264 factice de `frames` images à 60 i/s (+ `pad` octets par image).
        let mk = |name: &str, frames: i64, pad: usize| {
            let video = (0..frames)
                .map(|i| {
                    let mut d = vec![0, 0, 0, 1, 0x67, 100, 0, 40, 0xAA, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0, 0, 0, 1, 0x65];
                    d.extend(std::iter::repeat_n(0x55u8, pad));
                    crate::packet::Packet { data: d.into(), pts: i * 10_000_000 / 60, duration: 10_000_000 / 60, key: true }
                })
                .collect();
            let snap = crate::ringbuf::Snapshot { video, ..Default::default() };
            let p = dir.join(name);
            let vt = VideoTrack { width: 64, height: 64, skip: 0, codec: crate::config::VideoCodec::H264 };
            write_mp4(&p, &snap, &vt, None).unwrap();
            (p.clone(), std::fs::metadata(&p).unwrap().len())
        };
        let (src, _) = mk("Clipr_2026-01-01_00-00-00.mp4", 600, 100);
        let t0 = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&src).unwrap().set_modified(t0).unwrap();
        assert!(super::reusable_output(&src, u64::MAX, None).is_none());
        let (a, na) = mk("Clipr_2026-01-01_00-00-00_10MB.mp4", 600, 10);
        let (b, nb) = mk("Clipr_2026-01-01_00-00-00_20MB_2.mp4", 600, 20);
        mk("Clipr_2026-01-01_00-00-00_extrait.mp4", 600, 30);
        let (_, big) = mk("Clipr_2026-01-01_00-00-00_50MB.mp4", 600, 90);
        // Extrait compressé depuis le lecteur : même nom de taille, autre durée.
        mk("Clipr_2026-01-01_00-00-00_25MB.mp4", 60, 20);
        assert_eq!(super::reusable_output(&src, big - 1, None), Some((b.clone(), nb)));
        assert_eq!(super::reusable_output(&src, big - 1, Some(10)), Some((a.clone(), na)));
        assert!(super::reusable_output(&src, u64::MAX, Some(25)).is_none(), "extrait jamais réutilisé");
        // Source modifiée après la compression : plus valable.
        std::fs::File::options().write(true).open(&src).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)).unwrap();
        assert!(super::reusable_output(&src, u64::MAX, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_job_waits_for_slot_and_can_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let g = super::wait_slot(&|_| true).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let t = std::thread::spawn(move || super::wait_slot(&|_| !c2.load(Ordering::Relaxed)).map(|_| ()));
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(!t.is_finished(), "doit attendre le créneau occupé");
        cancel.store(true, Ordering::Relaxed);
        assert!(t.join().unwrap().is_err(), "annulation pendant l'attente");
        drop(g);
        let t = std::thread::spawn(|| super::wait_slot(&|_| true).map(|_| ()));
        assert!(t.join().unwrap().is_ok());
    }

    use super::*;

    #[test]
    fn plan_scales_with_budget() {
        // 30 s sous 10 Mo : ~2,4 Mbit/s → 540p30.
        let p = plan(10_000_000, 30.0, 1080, 60);
        assert!((2_200_000..2_600_000).contains(&p.video_bps), "{}", p.video_bps);
        assert_eq!((p.height, p.fps), (540, 30));
        // Extrait de 8 s : assez de débit pour 1080p60.
        let p = plan(10_000_000, 8.0, 1080, 60);
        assert_eq!((p.height, p.fps), (1080, 60));
        // Jamais au-dessus de la source.
        assert_eq!(plan(100_000_000, 10.0, 720, 60).height, 720);
        assert_eq!((snap_fps(59.3), snap_fps(29.97), snap_fps(37.0)), (60, 30, 37));
    }

    #[test]
    fn mixes_and_resamples_audio() {
        let a = vec![10_000i16, -10_000, 20_000, -20_000];
        let b = vec![5_000i16, 5_000, 20_000, -20_000];
        let m = mix_pcm_tracks(&a, 100, &b, 50);
        assert_eq!(m, vec![12_500, -7_500, 30_000, -30_000]);
        // Slow-mo 0.5x doubles frame count
        let slow = resample_pcm_speed(&a, 0.5);
        assert_eq!(slow.len(), 8);
        // 2x halves frame count
        let fast = resample_pcm_speed(&[100, 100, 200, 200, 300, 300, 400, 400], 2.0);
        assert_eq!(fast.len(), 4);
    }

    #[test]
    fn streaming_resampler_matches_whole_signal() {
        let pcm: Vec<i16> = (0..20_001).map(|i| ((i * 7919) % 65_536 - 32_768) as i16).collect();
        let pcm = &pcm[..pcm.len() & !1];
        for speed in [0.25, 0.5, 0.75, 1.5, 2.0] {
            let want = resample_pcm_speed(pcm, speed);
            for chunk in [2usize, 2048, 3000] {
                let mut r = SpeedResampler::new(speed);
                let mut got = Vec::new();
                for c in pcm.chunks(chunk) {
                    r.push(c, &mut got);
                }
                r.finish(&mut got);
                assert_eq!(got, want, "vitesse {speed}, blocs de {chunk}");
                assert!(r.window.len() <= chunk / 2 + 2, "fenêtre {} trames", r.window.len());
            }
        }
    }
}
