//! Miniature et durée d'un clip, via le lecteur de sources Media Foundation.
//!
//! On se place sur une image-clé (seconde entière) au tiers du clip : une seule
//! image à décoder. La conversion YUV → RGB32 est faite par MF
//! (`ENABLE_VIDEO_PROCESSING`), la réduction à la taille de vignette en Rust.

use anyhow::{Context, Result};
use windows::core::{Interface, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantToUInt64, PROPVARIANT};
use windows::Win32::System::Variant::VT_I8;

pub struct Thumbnail {
    pub duration_s: f64,
    pub rgba: Vec<u8>,
}

pub fn thumbnail(path: &std::path::Path, tw: u32, th: u32) -> Result<Thumbnail> {
    // SAFETY: appels COM séquentiels (thread MTA) ; la mémoire du buffer est lue
    // entre Lock2D et Unlock2D, dans les bornes |pitch| × hauteur.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("attributs nuls")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).context("ouverture du clip")?;
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(video, None, &t).context("conversion RGB32")?;

        let dur_pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let duration = PropVariantToUInt64(&dur_pv).unwrap_or(0) as i64;
        // Seconde entière (= image-clé dans un clip Clipr) au tiers du clip.
        let target = (duration / 3 / 10_000_000) * 10_000_000;
        if target > 0 {
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_I8;
            (*pv.Anonymous.Anonymous).Anonymous.hVal = target;
            let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);
        }

        let cur = reader.GetCurrentMediaType(video)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as u32, size as u32);
        // Sens des lignes : le pas par défaut est négatif pour une image de bas
        // en haut (DIB). Constaté : le convertisseur MF produit du haut en bas.
        let top_down = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(true, |s| (s as i32) > 0);
        let mut sample = None;
        for _ in 0..120 {
            let mut flags = 0u32;
            reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if sample.is_some() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        let sample: IMFSample = sample.context("aucune image décodée")?;
        let rgba = sample_to_rgba(&sample, fw, fh, top_down, tw, th)?;
        Ok(Thumbnail { duration_s: duration as f64 / 1e7, rgba })
    }
}

unsafe fn sample_to_rgba(
    sample: &IMFSample,
    fw: u32,
    fh: u32,
    top_down: bool,
    tw: u32,
    th: u32,
) -> Result<Vec<u8>> {
    let buf = sample.ConvertToContiguousBuffer()?;
    match buf.cast::<IMF2DBuffer>() {
        // Lock2D renvoie toujours la 1re ligne affichée et un pas signé.
        Ok(b2) => {
            let (mut p0, mut pitch) = (std::ptr::null_mut(), 0i32);
            b2.Lock2D(&mut p0, &mut pitch)?;
            let out = downscale(fw, fh, tw, th, |y| {
                std::slice::from_raw_parts(p0.offset(y as isize * pitch as isize), fw as usize * 4)
            });
            b2.Unlock2D()?;
            Ok(out)
        }
        Err(_) => {
            let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
            buf.Lock(&mut p, None, Some(&mut len))?;
            let stride = fw as usize * 4;
            anyhow::ensure!(len as usize >= stride * fh as usize, "buffer trop petit");
            let out = downscale(fw, fh, tw, th, |y| {
                let line = if top_down { y as usize } else { fh as usize - 1 - y as usize };
                std::slice::from_raw_parts(p.add(line * stride), stride)
            });
            buf.Unlock()?;
            Ok(out)
        }
    }
}

/// Données de timeline d'un clip pour l'éditeur (pellicule d'aperçus + forme d'onde).
pub struct TimelineData {
    pub frames: Vec<Vec<u8>>,
    pub frame_w: u32,
    pub frame_h: u32,
    pub peaks: Vec<f32>,
    pub has_game_track: bool,
    pub has_mic_track: bool,
}

/// Analyses de timeline récentes (lecteur rouvert sur le même clip) : clé
/// chemin + taille + date de modification, au plus `TIMELINE_CACHE` entrées
/// (~250 Ko chacune), vidées avec les miniatures quand la fenêtre est réduite.
type TimelineKey = (std::path::PathBuf, u64, std::time::SystemTime);
static TIMELINES: std::sync::Mutex<std::collections::VecDeque<(TimelineKey, std::sync::Arc<TimelineData>)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
const TIMELINE_CACHE: usize = 3;

fn timeline_key(path: &std::path::Path) -> Option<TimelineKey> {
    let m = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), m.len(), m.modified().ok()?))
}

/// Analyse de timeline de `path`, depuis le cache si le fichier n'a pas changé.
pub fn timeline_cached(
    path: &std::path::Path,
    frame_count: usize,
    peak_buckets: usize,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<std::sync::Arc<TimelineData>> {
    let key = timeline_key(path);
    if let (Some(k), Ok(cache)) = (&key, TIMELINES.lock()) {
        if let Some((_, d)) = cache.iter().find(|(c, _)| c == k) {
            return Ok(d.clone());
        }
    }
    let data = std::sync::Arc::new(analyze_timeline(path, frame_count, peak_buckets, cancel)?);
    if let (Some(k), Ok(mut cache)) = (key, TIMELINES.lock()) {
        cache.retain(|(c, _)| c.0 != k.0);
        cache.push_back((k, data.clone()));
        while cache.len() > TIMELINE_CACHE {
            cache.pop_front();
        }
    }
    Ok(data)
}

/// Vide le cache des timelines ; renvoie le nombre d'entrées libérées.
pub fn release_timelines() -> usize {
    TIMELINES.lock().map(|mut c| std::mem::take(&mut *c).len()).unwrap_or(0)
}

/// Extrait `frame_count` vignettes espacées (filmstrip), la forme d'onde normalisée
/// (`peak_buckets` barres dans 0..=1) et détecte une 2e piste audio (micro seul).
/// `count` images RGBA (`out` = largeur, hauteur) réparties sur `duration`
/// (unités de 100 ns), chacune au milieu de sa tranche, passées à `sink`
/// (rang, pixels) dès qu'elles sont décodées.
///
/// # Safety
/// `reader` est utilisé depuis ce seul thread (MTA).
unsafe fn spaced_frames(
    reader: &IMFSourceReader,
    duration: i64,
    count: usize,
    (out_w, out_h): (u32, u32),
    cancel: &std::sync::atomic::AtomicBool,
    coarse_first: bool,
    mut sink: impl FnMut(usize, Vec<u8>),
) -> Result<()> {
    use std::sync::atomic::Ordering;
    // SAFETY: appels MF séquentiels sur ce thread.
    unsafe {
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        if reader.SetStreamSelection(video, true).is_err() {
            return Ok(());
        }
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        if reader.SetCurrentMediaType(video, None, &t).is_err() {
            return Ok(());
        }
        let cur = reader.GetCurrentMediaType(video)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as u32, size as u32);
        let top_down = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(true, |s| (s as i32) > 0);
        let count = count.max(1);
        let order: Vec<usize> = if coarse_first { coarse_order(count) } else { (0..count).collect() };
        for i in order {
            // Lecteur fermé, autre clip ouvert ou survolé : inutile de continuer.
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("lecture des images annulée");
            }
            let target = if duration > 0 {
                let raw = duration * (2 * i as i64 + 1) / (2 * count as i64);
                // Aligne sur la seconde entière si le clip est assez long (image-clé directe).
                if duration >= count as i64 * 10_000_000 {
                    (raw / 10_000_000) * 10_000_000
                } else {
                    raw
                }
            } else {
                0
            };
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_I8;
            (*pv.Anonymous.Anonymous).Anonymous.hVal = target;
            let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);
            let mut sample = None;
            for _ in 0..45 {
                let mut flags = 0u32;
                if reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample)).is_err() {
                    break;
                }
                if sample.is_some() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
            if let Some(s) = sample {
                if let Ok(rgba) = sample_to_rgba(&s, fw, fh, top_down, out_w, out_h) {
                    sink(i, rgba);
                }
            }
        }
    }
    Ok(())
}

/// Rangs `0..n` du grossier au fin (0, n/2, n/4, 3n/4…) : quelle que soit la
/// position survolée, une image proche est prête tôt.
fn coarse_order(n: usize) -> Vec<usize> {
    let mut out = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut step = n.next_power_of_two();
    while step >= 1 {
        for i in (0..n).step_by(step) {
            if !seen[i] {
                seen[i] = true;
                out.push(i);
            }
        }
        step /= 2;
    }
    out
}

/// Aperçu au survol (carte de la galerie, timeline du lecteur) : `count`
/// images de `w` × `h` réparties sur le clip, décodées du grossier au fin et
/// passées une à une à `sink` (rang, pixels).
pub fn preview_frames(
    path: &std::path::Path,
    count: usize,
    (w, h): (u32, u32),
    cancel: &std::sync::atomic::AtomicBool,
    sink: impl FnMut(usize, Vec<u8>),
) -> Result<()> {
    // SAFETY: appels COM/MF séquentiels sur le thread appelant (MTA).
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("attributs nuls")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).context("ouverture du clip")?;
        let dur_pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let duration = PropVariantToUInt64(&dur_pv).unwrap_or(0) as i64;
        spaced_frames(&reader, duration, count, (w, h), cancel, true, sink)
    }
}

pub fn analyze_timeline(
    path: &std::path::Path,
    frame_count: usize,
    peak_buckets: usize,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<TimelineData> {
    use std::sync::atomic::Ordering;
    let frame_w = 96u32;
    let frame_h = 54u32;
    // SAFETY: appels COM/MF séquentiels sur thread MTA ; buffers verrouillés/déverrouillés par paire.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("attributs nuls")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
            .context("ouverture du clip pour la timeline")?;

        let dur_pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let duration = PropVariantToUInt64(&dur_pv).unwrap_or(0) as i64;

        // Compte les pistes audio natives et inspecte le `moov` pour distinguer Game vs Micro.
        let mut audio_streams = 0u32;
        for idx in 0..8u32 {
            match reader.GetNativeMediaType(idx, 0) {
                Ok(mt) => {
                    if mt.GetGUID(&MF_MT_MAJOR_TYPE).is_ok_and(|g| g == MFMediaType_Audio) {
                        audio_streams += 1;
                    }
                }
                Err(_) => break,
            }
        }
        let presence = crate::mux::demux::probe_audio_tracks(path);
        let has_game_track = presence.has_game_track;
        let has_mic_track = presence.has_mic_track || (!has_game_track && audio_streams >= 2);

        // 1) Pellicule d'images (filmstrip)
        let mut frames = Vec::with_capacity(frame_count);
        spaced_frames(&reader, duration, frame_count, (frame_w, frame_h), cancel, false, |_, f| frames.push(f))?;

        // 2) Forme d'onde audio (pics PCM 16 bits sur `peak_buckets` tranches)
        let mut peaks = Vec::new();
        if audio_streams > 0 && duration > 0 && peak_buckets > 0 {
            let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            if reader.SetStreamSelection(audio, true).is_ok() {
                let mut pv = PROPVARIANT::default();
                (*pv.Anonymous.Anonymous).vt = VT_I8;
                (*pv.Anonymous.Anonymous).Anonymous.hVal = 0;
                let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);

                let mt = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                if reader.SetCurrentMediaType(audio, None, &mt).is_ok() {
                    let mut buckets = vec![0u32; peak_buckets];
                    let mut global_max = 0u32;
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            anyhow::bail!("analyse de la timeline annulée");
                        }
                        let mut flags = 0u32;
                        let mut ts = 0i64;
                        let mut sample = None;
                        if reader
                            .ReadSample(audio, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
                            .is_err()
                        {
                            break;
                        }
                        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                            break;
                        }
                        if let Some(s) = sample {
                            if let Ok(buf) = s.ConvertToContiguousBuffer() {
                                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                                if buf.Lock(&mut p, None, Some(&mut len)).is_ok() {
                                    let sample_count = (len as usize) / 2;
                                    if sample_count > 0 {
                                        let pcm = std::slice::from_raw_parts(p as *const i16, sample_count);
                                        let dur_sample = s.GetSampleDuration().unwrap_or(0).max(0);
                                        // Répartit le bloc PCM sur les tranches qu'il couvre.
                                        let b0 = ((ts.max(0) as i128 * peak_buckets as i128) / duration as i128)
                                            .clamp(0, peak_buckets as i128 - 1) as usize;
                                        let b1 = ((((ts + dur_sample).max(ts)) as i128 * peak_buckets as i128)
                                            / duration as i128)
                                            .clamp(b0 as i128, peak_buckets as i128 - 1)
                                            as usize;
                                        let span = (b1 - b0 + 1).max(1);
                                        let chunk = (sample_count / span).max(1);
                                        for (k, b_idx) in (b0..=b1).enumerate() {
                                            let lo = (k * chunk).min(sample_count);
                                            let hi = if k + 1 == span { sample_count } else { ((k + 1) * chunk).min(sample_count) };
                                            let mut peak = 0u32;
                                            for &v in pcm[lo..hi].iter().step_by(4) {
                                                let a = v.unsigned_abs() as u32;
                                                if a > peak {
                                                    peak = a;
                                                }
                                            }
                                            if peak > buckets[b_idx] {
                                                buckets[b_idx] = peak;
                                                if peak > global_max {
                                                    global_max = peak;
                                                }
                                            }
                                        }
                                    }
                                    let _ = buf.Unlock();
                                }
                            }
                        }
                    }
                    let norm = (global_max.max(2048)) as f32;
                    peaks = buckets.into_iter().map(|v| (v as f32 / norm).clamp(0.0, 1.0)).collect();
                }
            }
        }

        Ok(TimelineData { frames, frame_w, frame_h, peaks, has_game_track, has_mic_track })
    }
}

/// Réduction par moyenne de blocs (BGRX → RGBA), avec bandes noires pour
/// conserver le ratio.
fn downscale<'a>(fw: u32, fh: u32, tw: u32, th: u32, row: impl Fn(u32) -> &'a [u8]) -> Vec<u8> {
    let mut out = vec![0u8; (tw * th * 4) as usize];
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let scale = (tw as f64 / fw as f64).min(th as f64 / fh as f64);
    let (dw, dh) = (((fw as f64 * scale) as u32).max(1), ((fh as f64 * scale) as u32).max(1));
    let (ox, oy) = ((tw - dw) / 2, (th - dh) / 2);
    for y in 0..dh {
        let (sy0, sy1) = (y * fh / dh, ((y + 1) * fh / dh).max(y * fh / dh + 1));
        for x in 0..dw {
            let (sx0, sx1) = (x * fw / dw, ((x + 1) * fw / dw).max(x * fw / dw + 1));
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            // Échantillonne au plus 4×4 points par bloc (assez pour une vignette).
            let stepy = ((sy1 - sy0) / 4).max(1);
            let stepx = ((sx1 - sx0) / 4).max(1);
            let mut sy = sy0;
            while sy < sy1.min(fh) {
                let line = row(sy);
                let mut sx = sx0;
                while sx < sx1.min(fw) {
                    let i = sx as usize * 4;
                    b += line[i] as u32;
                    g += line[i + 1] as u32;
                    r += line[i + 2] as u32;
                    n += 1;
                    sx += stepx;
                }
                sy += stepy;
            }
            let o = (((y + oy) * tw + x + ox) * 4) as usize;
            let n = n.max(1);
            out[o] = (r / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (b / n) as u8;
        }
    }
    out
}

/// Décode une image (WIC) en BGRX, réduite si besoin (ratio conservé) pour
/// tenir dans `max_w` × `max_h` : (largeur, hauteur, pixels). La réduction est
/// faite par le scaler WIC dans le pipeline de décodage, ligne par ligne : une
/// capture 4K n'est jamais matérialisée en entier (33 Mo) pour une vignette.
fn decode_bgrx_fit(path: &std::path::Path, max_w: u32, max_h: u32) -> Result<(u32, u32, Vec<u8>)> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGR, IWICBitmapSource, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    // SAFETY: appels COM séquentiels (thread MTA) ; tampon de sortie de taille
    // exacte (pas × hauteur) passé à CopyPixels.
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory
            .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .context("ouverture de l'image")?;
        let frame = decoder.GetFrame(0)?;
        let conv = factory.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0u32, 0u32);
        conv.GetSize(&mut w, &mut h)?;
        anyhow::ensure!(w > 0 && h > 0 && (w as u64 * h as u64) < 200_000_000, "taille d'image invalide");
        let (dw, dh) = fit((w, h), (max_w, max_h));
        let src: IWICBitmapSource = if (dw, dh) == (w, h) {
            conv.cast()?
        } else {
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(&conv, dw, dh, WICBitmapInterpolationModeFant)?;
            scaler.cast()?
        };
        let stride = dw as usize * 4;
        let mut buf = vec![0u8; stride * dh as usize];
        src.CopyPixels(std::ptr::null(), stride as u32, &mut buf)?;
        Ok((dw, dh, buf))
    }
}

/// Ouvre une image avec WIC, convertie en BGRX 32 bits.
unsafe fn open_bgrx(
    path: &std::path::Path,
) -> Result<(windows::Win32::Graphics::Imaging::IWICImagingFactory, windows::Win32::Graphics::Imaging::IWICFormatConverter)> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGR, IWICImagingFactory, WICBitmapDitherTypeNone,
        WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let decoder = factory
        .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .context("ouverture de l'image")?;
    let conv = factory.CreateFormatConverter()?;
    conv.Initialize(&decoder.GetFrame(0)?, &GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    Ok((factory, conv))
}

/// Taille d'origine d'une image (en-tête seulement, rien n'est décodé).
pub fn image_size(path: &std::path::Path) -> Result<(u32, u32)> {
    // SAFETY: appels COM séquentiels sur ce thread.
    unsafe {
        let (_, conv) = open_bgrx(path)?;
        let (mut w, mut h) = (0u32, 0u32);
        conv.GetSize(&mut w, &mut h)?;
        Ok((w, h))
    }
}

/// Rectangle en pixels de l'image d'origine pour une sélection normalisée
/// (0..1), borné à l'image et d'au moins 1 × 1 pixel.
pub fn crop_pixels(size: (u32, u32), (x0, y0, x1, y1): (f32, f32, f32, f32)) -> (u32, u32, u32, u32) {
    let px = |v: f32, n: u32| ((v.clamp(0.0, 1.0) * n as f32).round() as u32).min(n);
    let (l, r) = (px(x0.min(x1), size.0), px(x0.max(x1), size.0));
    let (t, b) = (px(y0.min(y1), size.1), px(y0.max(y1), size.1));
    let l = l.min(size.0.saturating_sub(1));
    let t = t.min(size.1.saturating_sub(1));
    (l, t, (r - l.min(r)).max(1).min(size.0 - l), (b - t.min(b)).max(1).min(size.1 - t))
}

/// Écrit en PNG la partie `(x, y, w, h)` (pixels d'origine) d'une image :
/// seule cette zone est décodée.
pub fn crop_image(src: &std::path::Path, (x, y, w, h): (u32, u32, u32, u32), dst: &std::path::Path) -> Result<()> {
    use windows::Win32::Graphics::Imaging::WICRect;
    let mut buf = vec![0u8; w as usize * h as usize * 4];
    // SAFETY: appels COM séquentiels ; tampon de taille exacte (w × 4 × h).
    unsafe {
        let (factory, conv) = open_bgrx(src)?;
        let (mut iw, mut ih) = (0u32, 0u32);
        conv.GetSize(&mut iw, &mut ih)?;
        anyhow::ensure!(w > 0 && h > 0 && x + w <= iw && y + h <= ih, "zone hors de l'image");
        let clip = factory.CreateBitmapClipper()?;
        clip.Initialize(&conv, &WICRect { X: x as i32, Y: y as i32, Width: w as i32, Height: h as i32 })?;
        clip.CopyPixels(std::ptr::null(), w * 4, &mut buf)?;
    }
    for px in buf.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    crate::sys::screenshot::encode_png(&buf, w, h, dst)
}

/// Taille réduite (ratio conservé, jamais agrandie) pour tenir dans `max`.
fn fit((w, h): (u32, u32), (max_w, max_h): (u32, u32)) -> (u32, u32) {
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * scale).round() as u32).clamp(1, w), ((h as f64 * scale).round() as u32).clamp(1, h))
}

/// Miniature d'une image (captures d'écran PNG), décodée par WIC.
pub fn image_thumbnail(path: &std::path::Path, tw: u32, th: u32) -> Result<Thumbnail> {
    let (w, h, buf) = decode_bgrx_fit(path, tw, th)?;
    let stride = w as usize * 4;
    // Déjà à la bonne taille : `downscale` ne fait que centrer (bandes noires).
    let rgba = downscale(w, h, tw, th, |y| &buf[y as usize * stride..(y as usize + 1) * stride]);
    Ok(Thumbnail { duration_s: 0.0, rgba })
}

/// Image RGBA pour l'affichage, réduite (ratio conservé) pour tenir dans
/// `max_w` × `max_h` : (largeur, hauteur, pixels).
pub fn decode_image(path: &std::path::Path, max_w: u32, max_h: u32) -> Result<(u32, u32, Vec<u8>)> {
    let (w, h, mut buf) = decode_bgrx_fit(path, max_w, max_h)?;
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }
    Ok((w, h, buf))
}

#[cfg(test)]
mod tests {
    fn peak_mb() -> f64 {
        use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        // SAFETY: structure de la bonne taille, processus courant.
        let _ = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.PeakWorkingSetSize as f64 / 1e6
    }

    #[test]
    fn crops_only_the_chosen_area() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let dir = crate::paths::test_output_dir().join(format!("crop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 4 × 3, pixel (x, y) = bleu x*60, vert y*80, rouge 7.
        let (w, h) = (4u32, 3u32);
        let bgra: Vec<u8> = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8 * 60, y as u8 * 80, 7, 255])).collect();
        let src = dir.join("shot.png");
        crate::sys::screenshot::encode_png(&bgra, w, h, &src).unwrap();
        let dst = dir.join("shot_crop.png");
        super::crop_image(&src, (1, 1, 2, 2), &dst).unwrap();
        let size = super::image_size(&dst).unwrap();
        let (_, _, rgba) = super::decode_image(&dst, 100, 100).unwrap();
        let out_of_bounds = super::crop_image(&src, (3, 2, 2, 2), &dir.join("bad.png")).is_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(size, (2, 2));
        // RGBA : (1,1) puis (2,1), (1,2), (2,2).
        assert_eq!(rgba, [7, 80, 60, 255, 7, 80, 120, 255, 7, 160, 60, 255, 7, 160, 120, 255]);
        assert!(out_of_bounds);
    }

    /// `cargo test --release timeline_cache_reuses -- --ignored` : demande ffmpeg.
    #[test]
    #[ignore]
    fn timeline_cache_reuses_until_file_changes() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let path = std::env::temp_dir().join(format!("clipr-tl-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=30:duration=4"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=4"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let a = super::timeline_cached(&path, 12, 120, &cancel).unwrap();
        assert_eq!(a.frames.len(), 12);
        assert!(a.peaks.iter().any(|&p| p > 0.1), "forme d'onde vide");
        let b = super::timeline_cached(&path, 12, 120, &cancel).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b), "2e ouverture servie par le cache");
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
        let c = super::timeline_cached(&path, 12, 120, &cancel).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c), "fichier modifié : nouvelle analyse");
        assert!(super::release_timelines() >= 1);
        let _ = std::fs::remove_file(&path);
    }

    /// `cargo test --release thumb_4k_peak -- --ignored --nocapture` (seul).
    #[test]
    #[ignore]
    fn thumb_4k_peak() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let (w, h) = (3840u32, 2160u32);
        // Fichier gardé entre deux lancements : le 2e mesure sans le pic de génération.
        let path = std::env::temp_dir().join("clipr-4k-bench.png");
        if !path.exists() {
            let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i % 241) as u8, (i % 239) as u8, 255]).collect();
            crate::sys::screenshot::encode_png(&px, w, h, &path).unwrap();
        }
        let base = peak_mb();
        let t = std::time::Instant::now();
        let thumb = super::image_thumbnail(&path, 320, 180).unwrap();
        eprintln!("vignette 320x180 : {} ms, pic {:.1} Mo (avant {:.1})", t.elapsed().as_millis(), peak_mb(), base);
        drop(thumb);
        let t = std::time::Instant::now();
        let (fw, fh, full) = super::decode_image(&path, 4000, 4000).unwrap();
        eprintln!("pleine taille {fw}x{fh} : {} ms, pic {:.1} Mo", t.elapsed().as_millis(), peak_mb());
        drop(full);
    }

    #[test]
    fn png_thumbnail() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let (w, h) = (128u32, 64u32);
        // Moitié gauche rouge, moitié droite bleue (BGRA).
        let px: Vec<u8> = (0..w * h).flat_map(|i| if i % w < w / 2 { [0, 0, 255, 255] } else { [255, 0, 0, 255] }).collect();
        let path = std::env::temp_dir().join(format!("clipr-thumb-{}.png", std::process::id()));
        crate::sys::screenshot::encode_png(&px, w, h, &path).unwrap();
        let t = super::image_thumbnail(&path, 32, 18).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(t.rgba.len(), 32 * 18 * 4);
        // Image 2:1 dans 32×18 : 32×16 centrée, bandes noires en haut/bas.
        let at = |x: usize, y: usize| &t.rgba[(y * 32 + x) * 4..(y * 32 + x) * 4 + 3];
        assert_eq!(at(4, 9), [255, 0, 0], "gauche rouge");
        assert_eq!(at(28, 9), [0, 0, 255], "droite bleue");
        assert_eq!(at(16, 0), [0, 0, 0], "bande noire");
        // Visionneuse : ratio conservé, pas de bandes, jamais agrandie.
        crate::sys::screenshot::encode_png(&px, w, h, &path).unwrap();
        let (vw, vh, v) = super::decode_image(&path, 32, 32).unwrap();
        assert_eq!((vw, vh, v.len()), (32, 16, 32 * 16 * 4));
        assert_eq!(super::decode_image(&path, 4000, 4000).unwrap().0, 128);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn coarse_order_visits_every_slot_once() {
        assert_eq!(super::coarse_order(10), vec![0, 8, 4, 2, 6, 1, 3, 5, 7, 9]);
        for n in [1, 2, 7, 30, 64] {
            let mut o = super::coarse_order(n);
            o.sort_unstable();
            assert_eq!(o, (0..n).collect::<Vec<_>>());
        }
    }

    /// `cargo test --release preview_frames -- --ignored --nocapture` : aperçu
    /// au survol d'une carte (demande ffmpeg).
    #[test]
    #[ignore]
    fn preview_frames_are_spread_over_the_clip() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let dir = crate::paths::test_output_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clipr-scrub-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1920x1080:rate=60:duration=30"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "60"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let t = std::time::Instant::now();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut frames = Vec::new();
        let mut first = None;
        let mut slots: Vec<Option<Vec<u8>>> = vec![None; 10];
        super::preview_frames(&path, 10, (320, 180), &cancel, |i, f| {
            first.get_or_insert(t.elapsed());
            assert!(slots[i].replace(f).is_none(), "rang {i} reçu deux fois");
        })
        .unwrap();
        frames.extend(slots.into_iter().flatten());
        eprintln!("10 images 320×180 d'un clip 1080p60 de 30 s : {:?} (1re après {:?})", t.elapsed(), first.unwrap());
        let _ = std::fs::remove_file(&path);
        assert_eq!(frames.len(), 10);
        assert!(frames.iter().all(|f| f.len() == 320 * 180 * 4));
        let distinct = frames.windows(2).filter(|w| w[0] != w[1]).count();
        assert_eq!(distinct, 9, "images toutes différentes");
    }
}
