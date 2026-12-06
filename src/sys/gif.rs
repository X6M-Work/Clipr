//! Export GIF animé 100 % natif (décodage Media Foundation + quantification
//! median-cut 256 couleurs + trame Bayer 4×4 + encodeur GIF89a LZW en Rust pur).
//!
//! Zéro dépendance externe (pas de ffmpeg), supporte le multi-trim (segments)
//! et l'annulation en cours de route.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use windows::core::{Interface, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantToUInt64, PROPVARIANT};
use windows::Win32::System::Variant::VT_I8;

const TICKS: f64 = 10_000_000.0;

pub struct GifPreset {
    pub label: &'static str,
    pub max_width: u32,
    pub fps: u32,
}

pub const GIF_PRESETS: [GifPreset; 3] = [
    GifPreset { label: "Compact  ·  480px · 12 fps", max_width: 480, fps: 12 },
    GifPreset { label: "Balanced  ·  640px · 15 fps", max_width: 640, fps: 15 },
    GifPreset { label: "Sharp  ·  800px · 20 fps", max_width: 800, fps: 20 },
];

pub struct GifStats {
    pub bytes: u64,
}

/// `Clip.mp4` → `Clip.gif` (puis `Clip_2.gif`, …) dans le même dossier.
pub fn output_path(src: &Path) -> PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let dir = src.parent().unwrap_or(Path::new("."));
    let first = dir.join(format!("{stem}.gif"));
    if !first.exists() {
        return first;
    }
    (2..1000).map(|i| dir.join(format!("{stem}_{i}.gif"))).find(|p| !p.exists()).unwrap_or(first)
}

/// Exporte un ou plusieurs segments `[start_s, end_s)` de `src` en GIF animé `dst`.
/// Si `segments` est vide, exporte tout le clip.
pub fn export_gif(
    src: &Path,
    dst: &Path,
    segments: &[(f64, f64)],
    max_width: u32,
    fps: u32,
    progress: &dyn Fn(f32) -> bool,
) -> Result<GifStats> {
    let fps = fps.clamp(5, 30);
    let step_ticks = (TICKS / fps as f64).round() as i64;

    // SAFETY: appels COM/MF séquentiels sur thread MTA ; buffers verrouillés/déverrouillés par paire.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("attributs nuls")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &attrs).context("ouverture du clip")?;
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;

        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(video, None, &mt).context("conversion RGB32")?;

        let cur = reader.GetCurrentMediaType(video)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as u32, size as u32);
        anyhow::ensure!(fw > 0 && fh > 0, "résolution vidéo invalide");
        let top_down = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(true, |s| (s as i32) > 0);

        let dur_pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let dur_s = (PropVariantToUInt64(&dur_pv).unwrap_or(0) as f64 / TICKS).max(0.1);

        let segs: Vec<(f64, f64)> = if segments.is_empty() {
            vec![(0.0, dur_s)]
        } else {
            segments.iter().map(|&(a, b)| (a.clamp(0.0, dur_s), b.clamp(0.0, dur_s))).filter(|&(a, b)| b > a + 0.05).collect()
        };
        anyhow::ensure!(!segs.is_empty(), "aucun segment à exporter en GIF");
        let total_s: f64 = segs.iter().map(|&(a, b)| b - a).sum::<f64>().max(0.1);

        let gw = fw.min(max_width).max(2) as u16;
        let gh = ((fh as u64 * gw as u64 / fw as u64) as u32).max(2).min(u16::MAX as u32) as u16;

        let tmp = dst.with_extension("gif.part");
        let res = (|| -> Result<usize> {
            let file = File::create(&tmp).with_context(|| format!("création de {}", tmp.display()))?;
            let mut w = BufWriter::with_capacity(256 << 10, file);
            write_gif_header(&mut w, gw, gh)?;

            let mut rgb = vec![0u8; gw as usize * gh as usize * 3];
            let mut written_frames = 0usize;
            let mut done_s = 0.0f64;
            // Fin (en centièmes de s depuis le début du GIF) de la dernière image
            // écrite : chaque délai va jusqu'à l'image suivante, ce qui garde la
            // durée exacte même si la source est à cadence variable (écran figé).
            let mut written_cs = 0i64;

            for &(seg_a, seg_b) in &segs {
                let start_t = (seg_a * TICKS) as i64;
                let end_t = (seg_b * TICKS) as i64;
                let seg0 = (done_s * TICKS) as i64 - start_t;
                let mut pv = PROPVARIANT::default();
                (*pv.Anonymous.Anonymous).vt = VT_I8;
                (*pv.Anonymous.Anonymous).Anonymous.hVal = start_t;
                let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);

                // Image retenue en attente de la suivante (qui fixe son délai).
                let mut pending: Option<IMFSample> = None;
                let mut emit = |s: &IMFSample, until: i64, rgb: &mut Vec<u8>, w: &mut _| -> Result<()> {
                    let end_cs = ((seg0 + until) as f64 / 100_000.0).round() as i64;
                    let delay = end_cs - written_cs;
                    if delay < 2 {
                        return Ok(()); // remplacée presque aussitôt (avant le début du segment)
                    }
                    sample_to_rgb(s, fw, fh, top_down, gw as u32, gh as u32, rgb)?;
                    write_gif_frame(w, gw, gh, rgb, delay.min(u16::MAX as i64) as u16)?;
                    written_cs = end_cs;
                    written_frames += 1;
                    Ok(())
                };
                let mut next_ts = start_t;
                loop {
                    let mut flags = 0u32;
                    let mut ts = 0i64;
                    let mut sample = None;
                    reader.ReadSample(video, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                        break;
                    }
                    let Some(s) = sample else { continue };
                    if ts >= end_t {
                        break;
                    }
                    if ts < next_ts {
                        // Avant le début : la plus récente est celle affichée à `start_t`.
                        if ts <= start_t {
                            pending = Some(s);
                        }
                        continue;
                    }
                    // Avance la grille cible (sans jamais sauter en arrière).
                    next_ts = (next_ts + step_ticks).max(ts + step_ticks / 2);
                    if let Some(p) = pending.take() {
                        emit(&p, ts.max(start_t), &mut rgb, &mut w)?;
                    }
                    pending = Some(s);

                    let frac = ((done_s + (ts - start_t).max(0) as f64 / TICKS) / total_s).clamp(0.0, 0.99);
                    if !progress(frac as f32) {
                        bail!("export GIF annulé");
                    }
                }
                if let Some(p) = pending.take() {
                    emit(&p, end_t, &mut rgb, &mut w)?;
                }
                done_s += seg_b - seg_a;
            }
            anyhow::ensure!(written_frames > 0, "aucune image décodée pour le GIF");
            w.write_all(&[0x3B])?; // GIF trailer
            w.flush()?;
            drop(w);
            std::fs::rename(&tmp, dst).context("renommage du GIF")?;
            Ok(written_frames)
        })();

        match res {
            Ok(frames) => {
                let bytes = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
                tracing::info!(path = %dst.display(), frames, width = gw, height = gh, bytes, "GIF exporté");
                let _ = progress(1.0);
                Ok(GifStats { bytes })
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

unsafe fn sample_to_rgb(
    sample: &IMFSample,
    fw: u32,
    fh: u32,
    top_down: bool,
    gw: u32,
    gh: u32,
    out_rgb: &mut [u8],
) -> Result<()> {
    let buf = sample.ConvertToContiguousBuffer()?;
    match buf.cast::<IMF2DBuffer>() {
        Ok(b2) => {
            let (mut p0, mut pitch) = (std::ptr::null_mut(), 0i32);
            b2.Lock2D(&mut p0, &mut pitch)?;
            downscale_bgrx_to_rgb(fw, fh, gw, gh, out_rgb, |y| {
                std::slice::from_raw_parts(p0.offset(y as isize * pitch as isize), fw as usize * 4)
            });
            b2.Unlock2D()?;
        }
        Err(_) => {
            let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
            buf.Lock(&mut p, None, Some(&mut len))?;
            let stride = fw as usize * 4;
            anyhow::ensure!(len as usize >= stride * fh as usize, "buffer RGB32 trop petit");
            downscale_bgrx_to_rgb(fw, fh, gw, gh, out_rgb, |y| {
                let line = if top_down { y as usize } else { fh as usize - 1 - y as usize };
                std::slice::from_raw_parts(p.add(line * stride), stride)
            });
            buf.Unlock()?;
        }
    }
    Ok(())
}

fn downscale_bgrx_to_rgb<'a>(
    fw: u32,
    fh: u32,
    gw: u32,
    gh: u32,
    out: &mut [u8],
    row: impl Fn(u32) -> &'a [u8],
) {
    for y in 0..gh {
        let sy0 = y * fh / gh;
        let sy1 = ((y + 1) * fh / gh).max(sy0 + 1).min(fh);
        let step_y = ((sy1 - sy0) / 2).max(1);
        for x in 0..gw {
            let sx0 = x * fw / gw;
            let sx1 = ((x + 1) * fw / gw).max(sx0 + 1).min(fw);
            let step_x = ((sx1 - sx0) / 2).max(1);
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            let mut sy = sy0;
            while sy < sy1 {
                let line = row(sy);
                let mut sx = sx0;
                while sx < sx1 {
                    let i = sx as usize * 4;
                    b += line[i] as u32;
                    g += line[i + 1] as u32;
                    r += line[i + 2] as u32;
                    n += 1;
                    sx += step_x;
                }
                sy += step_y;
            }
            let n = n.max(1);
            let o = ((y * gw + x) * 3) as usize;
            out[o] = (r / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (b / n) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Encodeur GIF89a pur Rust (palette median-cut 256 couleurs + Bayer 4×4 + LZW)

pub(crate) fn write_gif_header<W: Write>(w: &mut W, width: u16, height: u16) -> std::io::Result<()> {
    w.write_all(b"GIF89a")?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    // Pas de table globale (chaque frame a sa palette locale 256 couleurs optimale).
    w.write_all(&[0x70, 0x00, 0x00])?;
    // Extension NETSCAPE2.0 : boucle infinie (0 = infini).
    w.write_all(&[
        0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
        0x03, 0x01, 0x00, 0x00, 0x00,
    ])
}

/// Matrice Bayer 4×4 centrée (-7..+8) pour un tramage doux sans scintillement.
const BAYER4: [[i16; 4]; 4] = [
    [-7, 1, -5, 3],
    [5, -3, 7, -1],
    [-4, 4, -6, 2],
    [8, 0, 6, -2],
];

const LUT_EMPTY: u16 = u16::MAX;

/// Indice de la couleur de `palette` la plus proche de la cellule 5-5-5
/// `(r5, g5, b5)` (distance pondérée 2-4-1).
fn nearest(palette: &[[u8; 3]; 256], r5: usize, g5: usize, b5: usize) -> u8 {
    let r = ((r5 << 3) | (r5 >> 2)) as i32;
    let g = ((g5 << 3) | (g5 >> 2)) as i32;
    let b = ((b5 << 3) | (b5 >> 2)) as i32;
    let mut best_i = 0u8;
    let mut best_d = i32::MAX;
    for (i, &[pr, pg, pb]) in palette.iter().enumerate() {
        let dr = r - pr as i32;
        let dg = g - pg as i32;
        let db = b - pb as i32;
        let d = dr * dr * 2 + dg * dg * 4 + db * db;
        if d < best_d {
            best_d = d;
            best_i = i as u8;
        }
    }
    best_i
}

pub(crate) fn write_gif_frame<W: Write>(w: &mut W, width: u16, height: u16, rgb: &[u8], delay_cs: u16) -> std::io::Result<()> {
    let palette = median_cut_palette(rgb);
    // Table 5-5-5 bits → indice le plus proche dans `palette`, remplie à la
    // demande : seules les couleurs réellement rencontrées sont calculées
    // (une image en aplats n'en touche qu'une fraction des 32 768).
    let mut lut = vec![LUT_EMPTY; 32 * 32 * 32];
    let mut indices = Vec::with_capacity(width as usize * height as usize);
    for y in 0..height as usize {
        let row_bayer = BAYER4[y & 3];
        for x in 0..width as usize {
            let o = (y * width as usize + x) * 3;
            let d = row_bayer[x & 3];
            let r = (rgb[o] as i16 + d).clamp(0, 255) as usize >> 3;
            let g = (rgb[o + 1] as i16 + d).clamp(0, 255) as usize >> 3;
            let b = (rgb[o + 2] as i16 + d).clamp(0, 255) as usize >> 3;
            let k = (r << 10) | (g << 5) | b;
            if lut[k] == LUT_EMPTY {
                lut[k] = nearest(&palette, r, g, b) as u16;
            }
            indices.push(lut[k] as u8);
        }
    }

    // Graphics Control Extension (delay en 1/100 s)
    w.write_all(&[0x21, 0xF9, 0x04, 0x04])?;
    w.write_all(&delay_cs.to_le_bytes())?;
    w.write_all(&[0x00, 0x00])?;

    // Image Descriptor + Local Color Table (256 entrées = 2^(7+1))
    w.write_all(&[0x2C])?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    w.write_all(&[0x87])?; // local color table flag (1) + size=7 (256 colors)
    for &[r, g, b] in &palette {
        w.write_all(&[r, g, b])?;
    }

    // LZW Minimum Code Size = 8
    w.write_all(&[8])?;
    write_lzw(w, &indices)?;
    w.write_all(&[0x00]) // Block terminator
}

/// Quantification median-cut rapide sur un échantillon de pixels → 256 couleurs RGB.
fn median_cut_palette(rgb: &[u8]) -> [[u8; 3]; 256] {
    let pixel_count = rgb.len() / 3;
    let step = (pixel_count / 16_384).max(1);
    let mut samples: Vec<[u8; 3]> = Vec::with_capacity(pixel_count / step + 1);
    let mut i = 0;
    while i < pixel_count {
        let o = i * 3;
        samples.push([rgb[o], rgb[o + 1], rgb[o + 2]]);
        i += step;
    }
    if samples.is_empty() {
        return [[0, 0, 0]; 256];
    }

    // Chaque boîte référence une tranche [start, end) de `samples`.
    let mut boxes: Vec<(usize, usize)> = Vec::with_capacity(256);
    boxes.push((0, samples.len()));

    while boxes.len() < 256 {
        // Choisit la boîte ayant la plus grande étendue colorimétrique (pondérée par sa population).
        let mut best_idx = None;
        let mut best_score = 0u64;
        let mut best_chan = 0usize;
        for (bi, &(lo, hi)) in boxes.iter().enumerate() {
            if hi - lo < 2 {
                continue;
            }
            let (mut min, mut max) = ([255u8; 3], [0u8; 3]);
            for px in &samples[lo..hi] {
                for c in 0..3 {
                    min[c] = min[c].min(px[c]);
                    max[c] = max[c].max(px[c]);
                }
            }
            let ranges = [
                (max[0] - min[0]) as u64 * 2,
                (max[1] - min[1]) as u64 * 3,
                (max[2] - min[2]) as u64,
            ];
            let (chan, &span) = ranges.iter().enumerate().max_by_key(|&(_, &v)| v).unwrap();
            if span == 0 {
                continue;
            }
            let score = span * ((hi - lo) as u64);
            if score > best_score {
                best_score = score;
                best_idx = Some(bi);
                best_chan = chan;
            }
        }
        let Some(bi) = best_idx else { break };
        let (lo, hi) = boxes.swap_remove(bi);
        let mid = (lo + hi) / 2;
        samples[lo..hi].select_nth_unstable_by_key(mid - lo, |p| p[best_chan]);
        boxes.push((lo, mid));
        boxes.push((mid, hi));
    }

    let mut pal = [[0u8; 3]; 256];
    for (i, &(lo, hi)) in boxes.iter().enumerate().take(256) {
        let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
        let n = (hi - lo).max(1) as u64;
        for px in &samples[lo..hi] {
            r += px[0] as u64;
            g += px[1] as u64;
            b += px[2] as u64;
        }
        pal[i] = [(r / n) as u8, (g / n) as u8, (b / n) as u8];
    }
    pal
}

/// Encodeur LZW GIF standard (min_code_size = 8, table 4096 entrées, sous-blocs de 255 octets).
fn write_lzw<W: Write>(w: &mut W, indices: &[u8]) -> std::io::Result<()> {
    const CLEAR: u16 = 256;
    const EOI: u16 = 257;
    const MAX_CODE: u16 = 4095;
    const HASH_SIZE: usize = 8192;
    const EMPTY: u32 = u32::MAX;

    let mut keys = vec![EMPTY; HASH_SIZE];
    let mut vals = vec![0u16; HASH_SIZE];

    let mut bit_buf = 0u32;
    let mut bit_count = 0u32;
    let mut sub = Vec::with_capacity(255);

    let flush_sub = |w: &mut W, sub: &mut Vec<u8>| -> std::io::Result<()> {
        if !sub.is_empty() {
            w.write_all(&[sub.len() as u8])?;
            w.write_all(sub)?;
            sub.clear();
        }
        Ok(())
    };

    let mut emit = |w: &mut W, code: u16, code_size: u32| -> std::io::Result<()> {
        bit_buf |= (code as u32) << bit_count;
        bit_count += code_size;
        while bit_count >= 8 {
            sub.push((bit_buf & 0xFF) as u8);
            bit_buf >>= 8;
            bit_count -= 8;
            if sub.len() == 255 {
                flush_sub(w, &mut sub)?;
            }
        }
        Ok(())
    };

    let mut code_size = 9u32;
    let mut next_code = 258u16;
    emit(w, CLEAR, code_size)?;

    if let Some((&first, rest)) = indices.split_first() {
        let mut prefix = first as u16;
        for &byte in rest {
            let key = ((prefix as u32) << 8) | byte as u32;
            let mut slot = (((prefix as usize) << 5) ^ (byte as usize) ^ ((prefix as usize) >> 3)) & (HASH_SIZE - 1);
            let mut found = None;
            loop {
                let k = keys[slot];
                if k == EMPTY {
                    break;
                }
                if k == key {
                    found = Some(vals[slot]);
                    break;
                }
                slot = (slot + 1) & (HASH_SIZE - 1);
            }
            if let Some(code) = found {
                prefix = code;
            } else {
                emit(w, prefix, code_size)?;
                if next_code <= MAX_CODE {
                    keys[slot] = key;
                    vals[slot] = next_code;
                    next_code += 1;
                    if next_code > (1u16 << code_size) && code_size < 12 {
                        code_size += 1;
                    }
                } else {
                    emit(w, CLEAR, code_size)?;
                    keys.fill(EMPTY);
                    code_size = 9;
                    next_code = 258;
                }
                prefix = byte as u16;
            }
        }
        emit(w, prefix, code_size)?;
    }

    emit(w, EOI, code_size)?;
    if bit_count > 0 {
        sub.push((bit_buf & 0xFF) as u8);
    }
    flush_sub(w, &mut sub)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_animated_gif_readable_by_wic() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let (w, h) = (32u16, 18u16);
        let mut frame1 = vec![0u8; w as usize * h as usize * 3];
        let mut frame2 = vec![0u8; w as usize * h as usize * 3];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let o = (y * w as usize + x) * 3;
                // Frame 1 : moitié gauche rouge, moitié droite bleue
                if x < w as usize / 2 {
                    frame1[o] = 240;
                } else {
                    frame1[o + 2] = 240;
                }
                // Frame 2 : vert
                frame2[o + 1] = 220;
            }
        }
        let path = std::env::temp_dir().join(format!("clipr-test-{}.gif", std::process::id()));
        {
            let mut f = BufWriter::new(File::create(&path).unwrap());
            write_gif_header(&mut f, w, h).unwrap();
            write_gif_frame(&mut f, w, h, &frame1, 8).unwrap();
            write_gif_frame(&mut f, w, h, &frame2, 8).unwrap();
            f.write_all(&[0x3B]).unwrap();
            f.flush().unwrap();
        }
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(&raw[..6], b"GIF89a");
        assert_eq!(*raw.last().unwrap(), 0x3B);
        // Windows WIC doit décoder le GIF généré sans erreur et retrouver rouge à gauche / bleu à droite.
        let thumb = crate::sys::thumb::image_thumbnail(&path, 32, 18).unwrap();
        let _ = std::fs::remove_file(&path);
        let at = |x: usize, y: usize| &thumb.rgba[(y * 32 + x) * 4..(y * 32 + x) * 4 + 3];
        assert!(at(4, 9)[0] > 200 && at(4, 9)[2] < 40, "gauche rouge : {:?}", at(4, 9));
        assert!(at(28, 9)[2] > 200 && at(28, 9)[0] < 40, "droite bleue : {:?}", at(28, 9));
    }
}
