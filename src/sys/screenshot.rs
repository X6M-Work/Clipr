//! Capture d'écran PNG à la demande, prise dans le flux WGC déjà actif.
//!
//! La capture garde la dernière image WGC reçue (un écran immobile n'en livre
//! plus de nouvelle) : on en fait une copie GPU vers une texture « staging »
//! (quelques dizaines de µs), puis la relecture CPU (avec tone-mapping HDR → SDR
//! si la surface est FP16) et l'encodage PNG (WIC) se font dans un thread à part.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use super::capture::LastFrame;
use super::d3d::D3d;
use super::overlay::{show_toast, ToastKind};
use super::Agile;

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
        let mut staging = None;
        d3d.device.CreateTexture2D(&desc, None, Some(&mut staging)).context("texture de capture")?;
        let staging = staging.context("texture nulle")?;
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        d3d.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, src, 0, Some(&region));
        d3d.context.Flush();
        Ok(staging)
    }
}

/// Relit la texture et l'écrit en PNG (opaque, tone-mappée SDR si HDR FP16).
pub fn write_png(d3d: &D3d, staging: &ID3D11Texture2D, w: u32, h: u32, hdr: bool, path: &Path) -> Result<()> {
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    // SAFETY: Map en lecture d'une texture staging ; lecture bornée par RowPitch × h avant Unmap.
    unsafe {
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).context("lecture de la capture")?;
        if hdr {
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), w as usize * 8);
                let out = &mut pixels[y * w as usize * 4..(y + 1) * w as usize * 4];
                tonemap_fp16_row_to_bgra(row, out);
            }
        } else {
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), w as usize * 4);
                let out = &mut pixels[y * w as usize * 4..(y + 1) * w as usize * 4];
                out.copy_from_slice(row);
                for px in out.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        d3d.context.Unmap(staging, 0);
    }
    encode_png(&pixels, w, h, path)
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
    for (src, dst) in src_rgba16f.chunks_exact(8).zip(dst_bgra8.chunks_exact_mut(4)) {
        let r = f16_to_f32(u16::from_le_bytes([src[0], src[1]]));
        let g = f16_to_f32(u16::from_le_bytes([src[2], src[3]]));
        let b = f16_to_f32(u16::from_le_bytes([src[4], src[5]]));
        dst[0] = (tonemap_hdr_channel(b) * 255.0 + 0.5) as u8;
        dst[1] = (tonemap_hdr_channel(g) * 255.0 + 0.5) as u8;
        dst[2] = (tonemap_hdr_channel(r) * 255.0 + 0.5) as u8;
        dst[3] = 255;
    }
}

/// Encode des pixels BGRA en PNG via WIC (COM initialisé sur le thread).
pub fn encode_png(bgra: &[u8], w: u32, h: u32, path: &Path) -> Result<()> {
    let part = path.with_extension("png.part");
    let r = write_png_file(bgra, w, h, &part).and_then(|()| std::fs::rename(&part, path).context("renommage de la capture"));
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    r
}

fn write_png_file(bgra: &[u8], w: u32, h: u32, part: &Path) -> Result<()> {
    // SAFETY: appels COM séquentiels ; `bgra` couvre exactement w × h × 4 octets.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).context("WIC")?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(part.as_os_str()), GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.context("image PNG nulle")?;
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        anyhow::ensure!(format == GUID_WICPixelFormat32bppBGRA, "format de pixels refusé par l'encodeur PNG");
        frame.WritePixels(h, w * 4, bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

/// Capture d'écran de la dernière image reçue, écrite en arrière-plan dans
/// `path` (bip + toast à la fin). Faux si aucune image n'a encore été reçue.
pub fn take(last: &LastFrame, path: PathBuf, beep: bool, overlay: bool) -> bool {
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
        let (d3d, staging) = (&d3d, &staging);
        let t0 = std::time::Instant::now();
        let r = super::com::ComGuard::init_mta().and_then(|_com| write_png(&d3d.0, &staging.0, w, h, hdr, &path));
        match r {
            Ok(()) => {
                tracing::info!(path = %path.display(), w, h, hdr, ms = t0.elapsed().as_millis(), "capture d'écran enregistrée");
                if beep {
                    super::beep();
                }
                show_toast(overlay, "Screenshot saved", format!("{w}x{h} PNG"), ToastKind::Success);
            }
            Err(e) => {
                tracing::error!("capture d'écran : {e:#}");
                super::beep_error();
                show_toast(overlay, "Screenshot failed", "", ToastKind::Error);
            }
        }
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
