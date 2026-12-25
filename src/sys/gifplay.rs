//! Lecture animée des GIF dans la visionneuse : un thread décode les images
//! une à une (WIC), les compose sur le canevas (position, transparence,
//! effacement) et les passe à l'interface. Canal d'une place : le thread
//! n'avance qu'au rythme de l'affichage, deux ou trois images en mémoire.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapDecoder, IWICImagingFactory,
    IWICMetadataQueryReader, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantToUInt32, PROPVARIANT};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

/// Image composée, prête à afficher (RGBA, taille du canevas).
pub struct Frame {
    pub rgba: Vec<u8>,
    pub delay: Duration,
}

/// Animation en cours ; le thread s'arrête quand elle est lâchée.
pub struct GifAnim {
    rx: Receiver<Frame>,
    stop: Arc<AtomicBool>,
    pub size: (u32, u32),
}

impl GifAnim {
    /// `None` si le fichier n'est pas un GIF animé (une seule image) ou si
    /// son canevas dépasse `max` (la visionneuse l'affiche alors réduit, figé).
    pub fn start(path: &Path, max: (u32, u32)) -> Option<Self> {
        // SAFETY: appels COM séquentiels sur le thread appelant (MTA).
        let (count, size) = unsafe { probe(path) }.ok()?;
        // Fichier lu en mémoire par le thread : taille bornée.
        let small = std::fs::metadata(path).is_ok_and(|m| m.len() <= 256 << 20);
        if !small || count < 2 || size.0 == 0 || size.1 == 0 || size.0 > max.0 || size.1 > max.1 {
            return None;
        }
        let (tx, rx) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let path: PathBuf = path.to_path_buf();
        std::thread::Builder::new()
            .name("clipr-gif".into())
            .spawn(move || {
                let Ok(_com) = super::com::ComGuard::init_mta() else { return };
                if let Err(e) = play(&path, size, &tx, &flag) {
                    tracing::debug!("lecture GIF : {e:#}");
                }
            })
            .ok()?;
        Some(Self { rx, stop, size })
    }

    /// Image suivante si le thread l'a déjà prête.
    pub fn try_next(&self) -> Option<Frame> {
        self.rx.try_recv().ok()
    }
}

impl Drop for GifAnim {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Nombre d'images et taille du canevas (écran logique du GIF).
unsafe fn probe(path: &Path) -> Result<(u32, (u32, u32))> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder: IWICBitmapDecoder = factory
            .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .context("ouverture du GIF")?;
        let count = decoder.GetFrameCount()?;
        let md = decoder.GetMetadataQueryReader()?;
        let w = read_u32(&md, w!("/logscrdesc/Width")).context("largeur du GIF")?;
        let h = read_u32(&md, w!("/logscrdesc/Height")).context("hauteur du GIF")?;
        Ok((count, (w, h)))
    }
}

unsafe fn read_u32(md: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u32> {
    unsafe {
        let mut v = PROPVARIANT::default();
        md.GetMetadataByName(name, &mut v).ok()?;
        PropVariantToUInt32(&v).ok()
    }
}

/// Délai d'affichage d'une image : comme les navigateurs, moins de 20 ms
/// (souvent 0, « au plus vite ») vaut 100 ms.
fn frame_delay(cs: u32) -> Duration {
    if cs < 2 {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(u64::from(cs) * 10)
    }
}

/// Pose `src` (RGBA, `sw` × `sh`) en (`x`, `y`) sur `canvas` ; les pixels
/// transparents laissent voir l'image précédente.
fn composite(canvas: &mut [u8], cw: u32, ch: u32, src: &[u8], (x, y, sw, sh): (u32, u32, u32, u32)) {
    for row in 0..sh {
        let cy = y + row;
        if cy >= ch {
            break;
        }
        for col in 0..sw {
            let cx = x + col;
            if cx >= cw {
                break;
            }
            let s = ((row * sw + col) * 4) as usize;
            if src[s + 3] == 0 {
                continue;
            }
            let d = ((cy * cw + cx) * 4) as usize;
            canvas[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

/// Efface un rectangle du canevas (méthode d'effacement 2 : fond transparent).
fn clear_rect(canvas: &mut [u8], cw: u32, ch: u32, (x, y, w, h): (u32, u32, u32, u32)) {
    if x >= cw || y >= ch || w == 0 || h == 0 {
        return;
    }
    let x1 = x.saturating_add(w).min(cw);
    let y1 = y.saturating_add(h).min(ch);
    for cy in y..y1 {
        let a = ((cy * cw + x) * 4) as usize;
        let b = ((cy * cw + x1) * 4) as usize;
        canvas[a..b].fill(0);
    }
}

/// Boucle de lecture : rejoue le GIF jusqu'à l'arrêt de l'animation.
fn play(path: &Path, (cw, ch): (u32, u32), tx: &SyncSender<Frame>, stop: &AtomicBool) -> Result<()> {
    // SAFETY: appels COM séquentiels sur ce thread ; tampons de taille exacte
    // (pas × hauteur) passés à CopyPixels.
    // Lu en mémoire : le fichier reste libre (renommer, supprimer pendant l'affichage).
    let data = std::fs::read(path).context("lecture du GIF")?;
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(&data)?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let count = decoder.GetFrameCount()?;
        if count == 0 {
            return Ok(());
        }
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let mut canvas = vec![0u8; (cw * ch * 4) as usize];
            for i in 0..count {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let frame = decoder.GetFrame(i)?;
                let md = frame.GetMetadataQueryReader()?;
                let x = read_u32(&md, w!("/imgdesc/Left")).unwrap_or(0);
                let y = read_u32(&md, w!("/imgdesc/Top")).unwrap_or(0);
                let delay = frame_delay(read_u32(&md, w!("/grctlext/Delay")).unwrap_or(0));
                let disposal = read_u32(&md, w!("/grctlext/Disposal")).unwrap_or(0);
                let conv = factory.CreateFormatConverter()?;
                conv.Initialize(&frame, &GUID_WICPixelFormat32bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
                let (mut fw, mut fh) = (0u32, 0u32);
                conv.GetSize(&mut fw, &mut fh)?;
                // Image annoncée bien plus grande que le canevas (fichier
                // abîmé ou piégé) : pas d'allocation démesurée.
                anyhow::ensure!(fw <= cw.max(2048) && fh <= ch.max(2048), "image {fw}×{fh} hors du canevas {cw}×{ch}");
                let mut px = vec![0u8; fw as usize * fh as usize * 4];
                conv.CopyPixels(std::ptr::null(), fw * 4, &mut px)?;
                // Effacement 3 : le canevas revient à son état d'avant cette image.
                let before = (disposal == 3).then(|| canvas.clone());
                let rect = (x, y, fw, fh);
                composite(&mut canvas, cw, ch, &px, rect);
                if tx.send(Frame { rgba: canvas.clone(), delay }).is_err() {
                    return Ok(()); // visionneuse fermée
                }
                match (disposal, before) {
                    (2, _) => clear_rect(&mut canvas, cw, ch, rect),
                    (3, Some(b)) => canvas = b,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn composite_keeps_transparent_pixels_and_clips() {
        // Canevas 3 × 2 rouge ; image 2 × 2 en (2, 1) : un pixel vert opaque, un transparent.
        let mut canvas: Vec<u8> = [255, 0, 0, 255].repeat(6);
        let src = [0, 255, 0, 255, 9, 9, 9, 0, 0, 0, 255, 255, 0, 0, 255, 255];
        super::composite(&mut canvas, 3, 2, &src, (2, 1, 2, 2));
        assert_eq!(&canvas[20..24], &[0, 255, 0, 255], "(2,1) recouvert");
        assert_eq!(&canvas[..20], [255, 0, 0, 255].repeat(5).as_slice(), "le reste intact, hors canevas ignoré");
        super::clear_rect(&mut canvas, 3, 2, (1, 0, 5, 1));
        assert_eq!(&canvas[..4], &[255, 0, 0, 255]);
        assert_eq!(&canvas[4..12], &[0; 8]);
    }

    /// `cargo test --release gifplay::tests::ffmpeg -- --ignored` : demande ffmpeg
    /// (GIF optimisé : sous-rectangles et transparence entre images).
    #[test]
    #[ignore]
    fn ffmpeg_gif_frames_match_its_decoder() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let dir = crate::paths::test_output_dir().join(format!("gifplay-ff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gif = dir.join("ff.gif");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x90:rate=10:duration=1"])
            .arg(&gif)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg");
        // Référence : chaque image complète, décodée par ffmpeg.
        let raw = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&gif)
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
            .output()
            .unwrap()
            .stdout;
        let anim = super::GifAnim::start(&gif, (1000, 1000)).expect("GIF animé");
        let n = raw.len() / (160 * 90 * 4);
        let mut got = Vec::new();
        let t = std::time::Instant::now();
        while got.len() < n && t.elapsed() < std::time::Duration::from_secs(10) {
            match anim.try_next() {
                Some(f) => got.push(f.rgba),
                None => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
        drop(anim);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.len(), n);
        for (i, (a, b)) in got.iter().zip(raw.chunks(160 * 90 * 4)).enumerate() {
            let diff = a.iter().zip(b).filter(|(x, y)| x.abs_diff(**y) > 2).count();
            assert!(diff < a.len() / 100, "image {i} : {diff} octets différents");
        }
    }

    #[test]
    fn delays_follow_browsers() {
        assert_eq!(super::frame_delay(0), std::time::Duration::from_millis(100));
        assert_eq!(super::frame_delay(1), std::time::Duration::from_millis(100));
        assert_eq!(super::frame_delay(5), std::time::Duration::from_millis(50));
    }

    #[test]
    fn plays_a_clipr_gif_in_a_loop() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let dir = crate::paths::test_output_dir().join(format!("gifplay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("anim.gif");
        let (w, h) = (8u16, 4u16);
        {
            use std::io::Write;
            let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            crate::sys::gif::write_gif_header(&mut f, w, h).unwrap();
            for c in [[250u8, 10, 10], [10, 250, 10]] {
                let rgb: Vec<u8> = c.repeat(w as usize * h as usize);
                crate::sys::gif::write_gif_frame(&mut f, w, h, &rgb, 4).unwrap();
            }
            f.write_all(&[0x3B]).unwrap();
        }
        let still = super::GifAnim::start(&path, (4, 4)).is_none();
        let anim = super::GifAnim::start(&path, (100, 100)).expect("GIF animé");
        let mut frames = Vec::new();
        let t = std::time::Instant::now();
        while frames.len() < 3 && t.elapsed() < std::time::Duration::from_secs(5) {
            match anim.try_next() {
                Some(f) => frames.push(f),
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        drop(anim);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(still, "canevas plus grand que la limite : pas d'animation");
        assert_eq!(frames.len(), 3, "deux images puis la boucle");
        assert!(frames.iter().all(|f| f.rgba.len() == 8 * 4 * 4 && f.delay == std::time::Duration::from_millis(40)));
        let red = |f: &super::Frame| f.rgba[0] > 200 && f.rgba[1] < 60;
        assert!(red(&frames[0]) && !red(&frames[1]) && red(&frames[2]));
    }

    #[test]
    fn clear_rect_ignores_out_of_bounds_and_u32_overflow() {
        let mut canvas = vec![42u8; 2 * 2 * 4];
        super::clear_rect(&mut canvas, 2, 2, (u32::MAX, 0, 1, 1));
        super::clear_rect(&mut canvas, 2, 2, (1, 0, u32::MAX, 1));
        assert_eq!(&canvas[..4], &[42; 4]);
        assert_eq!(&canvas[4..8], &[0; 4]);
    }
}
