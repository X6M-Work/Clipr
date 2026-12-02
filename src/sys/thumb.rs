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

/// Extrait `frame_count` vignettes espacées (filmstrip), la forme d'onde normalisée
/// (`peak_buckets` barres dans 0..=1) et détecte une 2e piste audio (micro seul).
pub fn analyze_timeline(
    path: &std::path::Path,
    frame_count: usize,
    peak_buckets: usize,
) -> Result<TimelineData> {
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
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        if reader.SetStreamSelection(video, true).is_ok() {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            if reader.SetCurrentMediaType(video, None, &t).is_ok() {
                let cur = reader.GetCurrentMediaType(video)?;
                let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let (fw, fh) = ((size >> 32) as u32, size as u32);
                let top_down = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(true, |s| (s as i32) > 0);
                let count = frame_count.max(1);
                for i in 0..count {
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
                        if let Ok(rgba) = sample_to_rgba(&s, fw, fh, top_down, frame_w, frame_h) {
                            frames.push(rgba);
                        }
                    }
                }
            }
        }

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

/// Décode une image (WIC) en BGRX plein format : (largeur, hauteur, pixels).
fn decode_bgrx(path: &std::path::Path) -> Result<(u32, u32, Vec<u8>)> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGR, IWICImagingFactory, WICBitmapDitherTypeNone,
        WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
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
        let stride = w as usize * 4;
        let mut buf = vec![0u8; stride * h as usize];
        conv.CopyPixels(std::ptr::null(), stride as u32, &mut buf)?;
        Ok((w, h, buf))
    }
}

/// Miniature d'une image (captures d'écran PNG), décodée par WIC.
pub fn image_thumbnail(path: &std::path::Path, tw: u32, th: u32) -> Result<Thumbnail> {
    let (w, h, buf) = decode_bgrx(path)?;
    let stride = w as usize * 4;
    let rgba = downscale(w, h, tw, th, |y| &buf[y as usize * stride..(y as usize + 1) * stride]);
    Ok(Thumbnail { duration_s: 0.0, rgba })
}

/// Image RGBA pour l'affichage, réduite (ratio conservé) pour tenir dans
/// `max_w` × `max_h` : (largeur, hauteur, pixels).
pub fn decode_image(path: &std::path::Path, max_w: u32, max_h: u32) -> Result<(u32, u32, Vec<u8>)> {
    let (w, h, buf) = decode_bgrx(path)?;
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let (dw, dh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
    let stride = w as usize * 4;
    let rgba = downscale(w, h, dw, dh, |y| &buf[y as usize * stride..(y as usize + 1) * stride]);
    Ok((dw, dh, rgba))
}

#[cfg(test)]
mod tests {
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
}
