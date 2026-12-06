//! Capture d'écran PNG à la demande, prise dans le flux WGC déjà actif.
//!
//! La capture garde la dernière image WGC reçue (un écran immobile n'en livre
//! plus de nouvelle) : on en fait une copie GPU vers une texture « staging »
//! (quelques dizaines de µs), puis la relecture CPU (avec tone-mapping HDR → SDR
//! si la surface est FP16) et l'encodage PNG (WIC) se font dans un thread à part.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use super::capture::LastFrame;
use super::d3d::D3d;
use super::overlay::{show_toast, ToastKind};
use super::Agile;

/// Dernière texture staging libérée, gardée quelques secondes pour la capture
/// suivante d'une rafale (même taille, même device) au lieu d'en allouer une
/// nouvelle (~33 Mo en 4K) à chaque fois.
struct Spare {
    w: u32,
    h: u32,
    hdr: bool,
    tex: ID3D11Texture2D,
    gen: u64,
}
static SPARE: Mutex<Option<Agile<Spare>>> = Mutex::new(None);
static SPARE_GEN: AtomicU64 = AtomicU64::new(0);
/// Durée de vie de la texture gardée après la dernière capture.
const SPARE_IDLE: Duration = Duration::from_secs(5);

fn take_spare(device: &ID3D11Device, w: u32, h: u32, hdr: bool) -> Option<ID3D11Texture2D> {
    let s = SPARE.lock().ok()?.take()?.0;
    // SAFETY: GetDevice sur une texture valide.
    let same_device = unsafe { s.tex.GetDevice() }.is_ok_and(|d| &d == device);
    let hit = (s.w, s.h, s.hdr) == (w, h, hdr) && same_device;
    tracing::debug!(hit, "texture de capture gardée");
    hit.then_some(s.tex)
}

/// Rend une texture staging au cache ; elle est libérée après `SPARE_IDLE`
/// si aucune capture ne l'a reprise entre-temps (appel bloquant : à faire
/// depuis le thread de la capture, une fois son créneau rendu).
fn recycle_spare(tex: ID3D11Texture2D, w: u32, h: u32, hdr: bool) {
    let gen = SPARE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    if let Ok(mut g) = SPARE.lock() {
        *g = Some(Agile(Spare { w, h, hdr, tex, gen }));
    } else {
        return; // texture libérée tout de suite
    }
    std::thread::sleep(SPARE_IDLE);
    if let Ok(mut g) = SPARE.lock() {
        if g.as_ref().is_some_and(|s| s.0.gen == gen) {
            *g = None;
        }
    }
}

/// Copie GPU de la zone utile de `src` dans une texture lisible par le CPU.
pub fn grab(d3d: &D3d, src: &ID3D11Texture2D, w: u32, h: u32, hdr: bool) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: if hdr { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    // SAFETY: description valide ; la copie reste dans les bornes de la zone
    // utile (`w`×`h` ≤ taille de la surface WGC) ; device multithread protégé.
    unsafe {
        let staging = match take_spare(&d3d.device, w, h, hdr) {
            Some(t) => t,
            None => {
                let mut staging = None;
                d3d.device.CreateTexture2D(&desc, None, Some(&mut staging)).context("texture de capture")?;
                staging.context("texture nulle")?
            }
        };
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        d3d.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, src, 0, Some(&region));
        d3d.context.Flush();
        Ok(staging)
    }
}

/// Lignes converties et encodées à la fois : la relecture passe par un tampon
/// de quelques lignes (~2 Mo en 4K) au lieu d'une copie BGRA de l'écran entier.
const BAND_ROWS: usize = 64;

/// Relit la texture et l'écrit en PNG (opaque, tone-mappée SDR si HDR FP16),
/// par bandes de lignes envoyées directement à l'encodeur.
pub fn write_png(d3d: &D3d, staging: &ID3D11Texture2D, w: u32, h: u32, hdr: bool, path: &Path) -> Result<()> {
    let (wu, hu) = (w as usize, h as usize);
    let mut band = vec![0u8; wu * 4 * BAND_ROWS.min(hu.max(1))];
    // SAFETY: Map en lecture d'une texture staging ; chaque ligne lue est
    // bornée par RowPitch × h ; Unmap après l'encodage, succès ou échec.
    unsafe {
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).context("lecture de la capture")?;
        let (base, pitch) = (map.pData as *const u8, map.RowPitch as usize);
        let r = encode_png_with(w, h, path, |frame| {
            let mut y0 = 0;
            while y0 < hu {
                let n = BAND_ROWS.min(hu - y0);
                let out = &mut band[..n * wu * 4];
                for (i, dst) in out.chunks_exact_mut(wu * 4).enumerate() {
                    let src = base.add((y0 + i) * pitch);
                    if hdr {
                        tonemap_fp16_row_to_bgra(std::slice::from_raw_parts(src, wu * 8), dst);
                    } else {
                        dst.copy_from_slice(std::slice::from_raw_parts(src, wu * 4));
                        for px in dst.as_chunks_mut::<4>().0 {
                            px[3] = 255;
                        }
                    }
                }
                frame.write(n as u32, out)?;
                y0 += n;
            }
            Ok(())
        });
        d3d.context.Unmap(staging, 0);
        r
    }
}

/// Décodage IEEE-754 float16 (binary16) vers f32.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) & 1) as u32;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;
    let f_bits = if exp == 0 {
        if frac == 0 {
            sign << 31
        } else {
            let mut m = frac;
            let mut e = -14i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            (sign << 31) | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        (sign << 31) | (0xFF << 23) | (frac << 13)
    } else {
        (sign << 31) | ((exp + 112) << 23) | (frac << 13)
    };
    f32::from_bits(f_bits)
}

/// Tone-mapping ACES filmic doux + encodage sRGB (scRGB linéaire → 0..255).
fn tonemap_hdr_channel(x: f32) -> f32 {
    if !x.is_finite() || x <= 0.0 {
        return 0.0;
    }
    // Conserve fidèlement les tons SDR (< 0.8) tout en comprimant doucement les pics HDR (> 1.0).
    let mapped = if x <= 0.8 {
        x
    } else {
        let excess = x - 0.8;
        0.8 + 0.2 * (excess / (excess + 0.4))
    };
    let c = mapped.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn tonemap_fp16_row_to_bgra(src_rgba16f: &[u8], dst_bgra8: &mut [u8]) {
    for (src, dst) in src_rgba16f.as_chunks::<8>().0.iter().zip(dst_bgra8.as_chunks_mut::<4>().0) {
        let r = f16_to_f32(u16::from_le_bytes([src[0], src[1]]));
        let g = f16_to_f32(u16::from_le_bytes([src[2], src[3]]));
        let b = f16_to_f32(u16::from_le_bytes([src[4], src[5]]));
        dst[0] = (tonemap_hdr_channel(b) * 255.0 + 0.5) as u8;
        dst[1] = (tonemap_hdr_channel(g) * 255.0 + 0.5) as u8;
        dst[2] = (tonemap_hdr_channel(r) * 255.0 + 0.5) as u8;
        dst[3] = 255;
    }
}

/// Encode des pixels BGRA en PNG (ou JPEG si `path` finit par .jpg) via WIC
/// (COM initialisé sur le thread).
pub fn encode_png(bgra: &[u8], w: u32, h: u32, path: &Path) -> Result<()> {
    encode_png_with(w, h, path, |frame| frame.write(h, bgra))
}

/// Qualité JPEG (0..1) : à peine discernable de l'original sur une capture.
const JPEG_QUALITY: f32 = 0.92;

/// Image en cours d'encodage : reçoit des lignes BGRA, converties en BGR
/// pour le JPEG (sans canal alpha).
pub struct Rows<'a> {
    frame: &'a IWICBitmapFrameEncode,
    w: u32,
    bgr: Option<Vec<u8>>,
}

impl Rows<'_> {
    /// Ajoute `rows` lignes BGRA (w × 4 octets chacune).
    pub fn write(&mut self, rows: u32, bgra: &[u8]) -> Result<()> {
        anyhow::ensure!(bgra.len() == rows as usize * self.w as usize * 4, "taille de bande invalide");
        // SAFETY: tampons de rows × pas octets, comme annoncé à WritePixels.
        unsafe {
            match &mut self.bgr {
                None => self.frame.WritePixels(rows, self.w * 4, bgra)?,
                Some(buf) => {
                    buf.clear();
                    buf.extend(bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]));
                    self.frame.WritePixels(rows, self.w * 3, buf)?;
                }
            }
        }
        Ok(())
    }
}

fn is_jpeg(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("jpeg"))
}

/// Écrit une image BGRA w × h dans `path`, en PNG ou en JPEG selon son
/// extension (via `.<ext>.part` puis renommage) ; `write` fournit les lignes.
fn encode_png_with(w: u32, h: u32, path: &Path, write: impl FnOnce(&mut Rows) -> Result<()>) -> Result<()> {
    let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("png");
    let part = path.with_extension(format!("{ext}.part"));
    let r = write_png_file(w, h, &part, is_jpeg(path), write).and_then(|()| std::fs::rename(&part, path).context("renommage de la capture"));
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    r
}

fn write_png_file(w: u32, h: u32, part: &Path, jpeg: bool, write: impl FnOnce(&mut Rows) -> Result<()>) -> Result<()> {
    use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2};
    use windows::Win32::System::Variant::VARIANT;
    // SAFETY: appels COM séquentiels sur des interfaces valides ; le nom de
    // propriété (HSTRING) vit jusqu'à la fin de l'appel Write.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).context("WIC")?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(part.as_os_str()), GENERIC_WRITE.0)?;
        let container = if jpeg { GUID_ContainerFormatJpeg } else { GUID_ContainerFormatPng };
        let encoder = factory.CreateEncoder(&container, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut props: Option<IPropertyBag2> = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.context("image nulle")?;
        if let (true, Some(bag)) = (jpeg, &props) {
            let name = HSTRING::from("ImageQuality");
            let prop = PROPBAG2 { pstrName: windows::core::PWSTR(name.as_ptr() as *mut u16), ..Default::default() };
            if let Err(e) = bag.Write(1, &prop, &VARIANT::from(JPEG_QUALITY)) {
                tracing::debug!("qualité JPEG : {e}");
            }
        }
        frame.Initialize(props.as_ref())?;
        frame.SetSize(w, h)?;
        let want = if jpeg { GUID_WICPixelFormat24bppBGR } else { GUID_WICPixelFormat32bppBGRA };
        let mut format = want;
        frame.SetPixelFormat(&mut format)?;
        anyhow::ensure!(format == want, "format de pixels refusé par l'encodeur");
        write(&mut Rows { frame: &frame, w, bgr: jpeg.then(Vec::new) })?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

/// Au plus 3 captures en cours d'encodage (chacune tient une copie pleine
/// résolution de l'écran : ~33 Mo en 4K, ~66 Mo en HDR).
static IN_FLIGHT: crate::inflight::Slots = crate::inflight::Slots::new(3);

/// Capture d'écran de la dernière image reçue, écrite en arrière-plan dans
/// `path` (bip + toast à la fin), puis copiée dans le presse-papiers si
/// `copy`. Faux si aucune image n'a encore été reçue.
pub fn take(last: &LastFrame, path: PathBuf, beep: bool, overlay: bool, copy: bool) -> bool {
    // Rafale de raccourcis : au-delà de quelques captures en cours, on refuse
    // plutôt que d'accumuler des copies pleine résolution en mémoire.
    let Some(slot_guard) = IN_FLIGHT.try_take() else {
        tracing::warn!("capture d'écran ignorée : {} déjà en cours d'enregistrement", IN_FLIGHT.max());
        super::beep_error();
        return true;
    };
    let grabbed = {
        let Ok(slot) = last.lock() else { return false };
        let Some(held) = slot.as_ref() else { return false };
        // SAFETY: interfaces COM valides tant que `held` est verrouillé.
        let d3d = unsafe {
            held.texture.GetDevice().and_then(|device| device.GetImmediateContext().map(|context| D3d { device, context }))
        };
        d3d.map_err(anyhow::Error::from).and_then(|d3d| {
            grab(&d3d, &held.texture, held.width, held.height, held.hdr)
                .map(|t| (d3d, t, held.width, held.height, held.hdr))
        })
    };
    let (d3d, staging, w, h, hdr) = match grabbed {
        Ok(g) => (Agile(g.0), Agile(g.1), g.2, g.3, g.4),
        Err(e) => {
            tracing::error!("capture d'écran : {e:#}");
            super::beep_error();
            show_toast(overlay, "Screenshot failed", "", ToastKind::Error);
            return true;
        }
    };
    let spawn = std::thread::Builder::new().name("clipr-screenshot".into()).spawn(move || {
        let slot = slot_guard;
        // Structures entières (Send) empruntées : la fermeture les possède.
        let (d3d_ref, staging_ref) = (&d3d, &staging);
        let t0 = std::time::Instant::now();
        let r = super::com::ComGuard::init_mta().and_then(|_com| write_png(&d3d_ref.0, &staging_ref.0, w, h, hdr, &path));
        match r {
            Ok(()) => {
                tracing::info!(path = %path.display(), w, h, hdr, ms = t0.elapsed().as_millis(), "capture d'écran enregistrée");
                if beep {
                    super::beep();
                }
                let kind = if is_jpeg(&path) { "JPG" } else { "PNG" };
                let mut sub = format!("{w}x{h} {kind}");
                if let Some(note) = path.parent().and_then(super::low_disk_note) {
                    sub.push_str(&format!(" • {note}"));
                }
                // Copie du fichier (comme Ctrl+C dans l'Explorateur) : à coller dans Discord.
                let copied = copy
                    && super::shell::copy_file_to_clipboard(&path)
                        .inspect_err(|e| tracing::warn!("capture d'écran : copie impossible : {e:#}"))
                        .is_ok();
                let title = if copied { "Screenshot saved & copied" } else { "Screenshot saved" };
                show_toast(overlay, title, sub, ToastKind::Success);
            }
            Err(e) => {
                tracing::error!("capture d'écran : {e:#}");
                super::beep_error();
                let dir = path.parent().unwrap_or(std::path::Path::new("."));
                show_toast(overlay, "Screenshot failed", super::write_failure_hint(dir, &e), ToastKind::Error);
            }
        }
        // Le créneau est rendu et ce thread ne garde plus rien d'autre que la
        // texture confiée au cache : pendant l'attente de `recycle_spare`,
        // une texture remplacée par une capture plus récente est libérée.
        drop(slot);
        drop(d3d);
        let Agile(tex) = staging;
        recycle_spare(tex, w, h, hdr);
    });
    if let Err(e) = spawn {
        tracing::error!("thread de capture d'écran : {e}");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_png() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let (w, h) = (64u32, 32u32);
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 256) as u8, 40, 200, 255]).collect();
        let path = std::env::temp_dir().join(format!("clipr-shot-{}.png", std::process::id()));
        encode_png(&px, w, h, &path).unwrap();
        let b = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(b[16..20].try_into().unwrap()), w);
        assert_eq!(u32::from_be_bytes(b[20..24].try_into().unwrap()), h);
    }

    #[test]
    fn writes_jpeg_by_extension() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        // Dégradé 256 × 128 : un JPEG bien plus petit qu'un PNG, couleurs proches.
        let (w, h) = (256u32, 128u32);
        let px: Vec<u8> = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, (y * 2) as u8, 128, 255])).collect();
        let dir = crate::paths::test_output_dir().join(format!("jpeg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpg = dir.join("shot.jpg");
        encode_png(&px, w, h, &jpg).unwrap();
        let head = std::fs::read(&jpg).unwrap();
        let (dw, dh, rgba) = crate::sys::thumb::decode_image(&jpg, w, h).unwrap();
        let part_left = dir.join("shot.jpg.part").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(&head[..3], [0xFF, 0xD8, 0xFF], "en-tête JPEG");
        assert_eq!((dw, dh), (w, h));
        assert!(!part_left);
        // Pixel (100, 50) : B = 100, V = 100, R = 128 (RGBA en sortie), à ±6 près.
        let i = (50 * w as usize + 100) * 4;
        for (got, want) in rgba[i..i + 3].iter().zip([128u8, 100, 100]) {
            assert!(got.abs_diff(want) <= 6, "{:?}", &rgba[i..i + 4]);
        }
    }

    #[test]
    fn banded_writes_keep_row_order() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        // 150 lignes en bandes de BAND_ROWS : 64 + 64 + 22, ligne y = gris y.
        let (w, h) = (8u32, 150u32);
        let row = |y: usize| -> Vec<u8> { (0..w).flat_map(|_| [y as u8, y as u8, y as u8, 255]).collect() };
        let path = std::env::temp_dir().join(format!("clipr-band-{}.png", std::process::id()));
        encode_png_with(w, h, &path, |frame| {
            let mut y0 = 0;
            while y0 < h as usize {
                let n = BAND_ROWS.min(h as usize - y0);
                let band: Vec<u8> = (y0..y0 + n).flat_map(row).collect();
                frame.write(n as u32, &band)?;
                y0 += n;
            }
            Ok(())
        })
        .unwrap();
        let (dw, dh, rgba) = crate::sys::thumb::decode_image(&path, w, h).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((dw, dh), (w, h));
        for y in [0usize, 63, 64, 127, 128, 149] {
            assert_eq!(rgba[y * w as usize * 4], y as u8, "ligne {y}");
        }
    }

    #[test]
    fn hdr_fp16_tonemap_to_bgra() {
        // 0.0 -> 0x0000, 0.5 -> 0x3800, 1.0 -> 0x3C00, 4.0 -> 0x4400
        let mut src = Vec::new();
        for &(r, g, b, a) in &[
            (0x0000u16, 0x0000, 0x0000, 0x3C00),
            (0x3800, 0x3C00, 0x4400, 0x3C00),
        ] {
            for v in [r, g, b, a] {
                src.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut out = [0u8; 8];
        tonemap_fp16_row_to_bgra(&src, &mut out);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        // Pixel 2 : B (4.0) > G (1.0) > R (0.5) et alpha opaque.
        assert!(out[4] > out[5] && out[5] > out[6]);
        assert_eq!(out[7], 255);
    }
}
