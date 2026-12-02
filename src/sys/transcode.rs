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
        let fps = snap_fps((rate >> 32) as f64 / (rate as u32).max(1) as f64);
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

/// `Clip.mp4` → `Clip_10Mo.mp4` (puis `_10Mo_2`…).
pub fn output_path(src: &Path, target_mb: u32) -> std::path::PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let dir = src.parent().unwrap_or(Path::new("."));
    let first = dir.join(format!("{stem}_{target_mb}MB.mp4"));
    if !first.exists() {
        return first;
    }
    (2..1000).map(|i| dir.join(format!("{stem}_{target_mb}MB_{i}.mp4"))).find(|p| !p.exists()).unwrap_or(first)
}

#[cfg(test)]
mod tests {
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
}
