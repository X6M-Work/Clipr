//! Lecteur vidéo basé sur `IMFMediaEngine` (le moteur du lecteur Windows et
//! de la balise <video> d'Edge) en mode « frame server » :
//! - décodage matériel (DXVA via notre device D3D11), son, synchro A/V et
//!   recherche sont gérés par Windows ;
//! - à chaque image d'interface, on demande la dernière image décodée, mise à
//!   l'échelle par le GPU (`TransferVideoFrame`) à la taille d'affichage, puis
//!   relue côté CPU pour être affichée par egui (≤ 1280×720 → ~3,7 Mo/image).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use windows::core::{implement, BSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use super::d3d::D3d;
use super::mf::device_manager;

#[derive(Default)]
struct State {
    error: AtomicBool,
}

/// Reçoit les événements du moteur (sur ses threads internes).
#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<State>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _p1: usize, _p2: u32) -> windows::core::Result<()> {
        if MF_MEDIA_ENGINE_EVENT(event as i32) == MF_MEDIA_ENGINE_EVENT_ERROR { self.0.error.store(true, Ordering::Relaxed) }
        Ok(())
    }
}

/// Cible de rendu + une texture de relecture : l'image copiée à un appel est
/// relue à un appel suivant, dès que le GPU a fini (`Map` avec DO_NOT_WAIT),
/// et la copie suivante n'est lancée qu'une fois la précédente relue — une
/// seule copie est donc en vol. Coût : une image de latence d'affichage.
struct Target {
    w: u32,
    h: u32,
    rt: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    /// Une copie lancée dans `staging`, pas encore relue.
    pending: bool,
    /// Cible neuve (taille changée, ex. passage en pause) : l'image courante
    /// est recopiée même si le moteur n'en signale pas de nouvelle.
    refresh: bool,
}

pub struct Player {
    engine: IMFMediaEngine,
    d3d: D3d,
    _mgr: IMFDXGIDeviceManager,
    state: Arc<State>,
    target: Option<Target>,
    last_pts: i64,
}

/// Image RGBA opaque, ligne par ligne, prête pour egui.
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// Un pixel RGBA par `u32` (octets dans l'ordre R, G, B, A en mémoire).
    pub rgba: Vec<u32>,
}

impl Player {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let d3d = D3d::new()?;
        let mgr = device_manager(&d3d)?;
        let state = Arc::new(State::default());
        let notify: IMFMediaEngineNotify = Notify(state.clone()).into();
        // SAFETY: appels COM séquentiels sur des objets créés ici.
        unsafe {
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .context("IMFMediaEngineClassFactory")?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs = attrs.context("attributs nuls")?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &mgr)?;
            // RGBA : l'ordre attendu par egui, la relecture se réduit à des memcpy.
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32)?;
            let engine = factory.CreateInstance(0, &attrs).context("CreateInstance (media engine)")?;
            engine.SetSource(&BSTR::from(path.as_os_str().to_string_lossy().as_ref())).context("SetSource")?;
            engine.SetAutoPlay(true)?;
            Ok(Self { engine, d3d, _mgr: mgr, state, target: None, last_pts: -1 })
        }
    }

    pub fn failed(&self) -> bool {
        self.state.error.load(Ordering::Relaxed)
    }

    pub fn play(&self) {
        // SAFETY: méthodes COM sans pointeur.
        let _ = unsafe { self.engine.Play() };
    }

    pub fn pause(&self) {
        // SAFETY: idem.
        let _ = unsafe { self.engine.Pause() };
    }

    pub fn is_paused(&self) -> bool {
        // SAFETY: idem.
        unsafe { self.engine.IsPaused().as_bool() || self.engine.IsEnded().as_bool() }
    }

    /// Boucle native du moteur (clip entier) : il repart du début sans
    /// passer par « fini », sans seek côté interface.
    pub fn set_loop(&self, on: bool) {
        // SAFETY: méthode COM sans pointeur.
        let _ = unsafe { self.engine.SetLoop(on) };
    }

    pub fn is_ended(&self) -> bool {
        // SAFETY: méthode COM sans pointeur.
        unsafe { self.engine.IsEnded().as_bool() }
    }

    pub fn toggle(&self) {
        if self.is_paused() {
            // En fin de vidéo, « lecture » repart du début.
            // SAFETY: idem.
            if unsafe { self.engine.IsEnded().as_bool() } {
                self.seek(0.0);
            }
            self.play();
        } else {
            self.pause();
        }
    }

    pub fn seek(&self, seconds: f64) {
        // SAFETY: idem.
        let _ = unsafe { self.engine.SetCurrentTime(seconds.max(0.0)) };
    }

    pub fn position(&self) -> f64 {
        // SAFETY: idem.
        unsafe { self.engine.GetCurrentTime() }
    }

    pub fn duration(&self) -> f64 {
        // SAFETY: idem.
        let d = unsafe { self.engine.GetDuration() };
        if d.is_finite() { d } else { 0.0 }
    }

    pub fn set_volume(&self, v: f64) {
        // SAFETY: idem.
        let _ = unsafe { self.engine.SetVolume(v.clamp(0.0, 1.0)) };
    }

    pub fn set_playback_rate(&self, rate: f64) {
        let r = rate.clamp(0.25, 2.0);
        // SAFETY: méthodes COM sans pointeur.
        unsafe {
            let _ = self.engine.SetDefaultPlaybackRate(r);
            let _ = self.engine.SetPlaybackRate(r);
        }
    }

    pub fn video_size(&self) -> Option<(u32, u32)> {
        let (mut w, mut h) = (0u32, 0u32);
        // SAFETY: pointeurs de sortie valides.
        unsafe { self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) }.ok()?;
        (w > 0 && h > 0).then_some((w, h))
    }

    /// Image à afficher (mise à l'échelle à `w`×`h`), ou `None` si rien de
    /// nouveau n'est prêt.
    pub fn frame(&mut self, w: u32, h: u32) -> Result<Option<VideoFrame>> {
        let (w, h) = (w.max(2) & !1, h.max(2) & !1);
        if self.target.as_ref().is_none_or(|t| t.w != w || t.h != h) {
            self.target = Some(self.make_target(w, h)?);
            self.last_pts = -1;
        }
        // SAFETY: OnVideoStreamTick n'a pas de précondition ; le reste manipule
        // des textures que nous avons créées sur le device du moteur, et lit
        // la mémoire mappée dans les bornes (pitch × hauteur) entre Map et Unmap.
        unsafe {
            let Some(t) = self.target.as_mut() else { return Ok(None) };
            let ctx = &self.d3d.context;
            // 1. Lit l'image copiée lors d'un appel précédent, si le GPU a fini.
            let mut out = None;
            if t.pending {
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                match ctx.Map(&t.staging, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut map)) {
                    Ok(()) => {
                        let mut rgba: Vec<u32> = Vec::with_capacity((w * h) as usize);
                        for y in 0..h as usize {
                            let row = std::slice::from_raw_parts(
                                (map.pData as *const u8).add(y * map.RowPitch as usize) as *const u32,
                                w as usize,
                            );
                            rgba.extend_from_slice(row);
                        }
                        ctx.Unmap(&t.staging, 0);
                        t.pending = false;
                        out = Some(VideoFrame { width: w, height: h, rgba });
                    }
                    Err(e) if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING => {}
                    Err(e) => return Err(e).context("Map"),
                }
            }
            // 2. Lance la copie de la nouvelle image (lue au prochain appel).
            if !t.pending {
                let tick = self.engine.OnVideoStreamTick().ok();
                let pts = tick.unwrap_or(self.last_pts);
                if t.refresh || tick.is_some_and(|p| p != self.last_pts) {
                    {
                        let dst = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
                        let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
                        if self.engine.TransferVideoFrame(&t.rt, None, &dst, Some(&black)).is_ok() {
                            self.last_pts = pts;
                            t.refresh = false;
                            ctx.CopyResource(&t.staging, &t.rt);
                            ctx.Flush();
                            t.pending = true;
                        }
                    }
                }
            }
            Ok(out)
        }
    }

    fn make_target(&self, w: u32, h: u32) -> Result<Target> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let (mut rt, mut staging) = (None, None);
        // SAFETY: descriptions locales valides, pointeurs de sortie valides.
        unsafe {
            self.d3d.device.CreateTexture2D(&desc, None, Some(&mut rt))?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            self.d3d.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        Ok(Target {
            w,
            h,
            rt: rt.context("texture nulle")?,
            staging: staging.context("texture nulle")?,
            pending: false,
            refresh: true,
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: arrêt explicite du moteur (libère ses threads et le fichier).
        let _ = unsafe { self.engine.Shutdown() };
    }
}

/// Décode l'image exacte (pleine résolution) à `pos_s` secondes et l'enregistre en PNG.
pub fn save_frame_png(src: &std::path::Path, pos_s: f64, dst: &std::path::Path) -> Result<(u32, u32)> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Variant::VT_I8;

    let target_ts = (pos_s.max(0.0) * 10_000_000.0) as i64;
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

        if target_ts > 0 {
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_I8;
            (*pv.Anonymous.Anonymous).Anonymous.hVal = target_ts;
            let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pv);
        }

        let cur = reader.GetCurrentMediaType(video)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as u32, size as u32);
        let top_down = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(true, |s| (s as i32) > 0);

        let mut chosen: Option<IMFSample> = None;
        for _ in 0..180 {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample = None;
            reader.ReadSample(video, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if let Some(s) = sample {
                chosen = Some(s);
                if ts + 100_000 >= target_ts {
                    break;
                }
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        let sample = chosen.context("aucune image décodée")?;
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut bgra = vec![0u8; (fw * fh * 4) as usize];
        let stride = fw as usize * 4;
        match buf.cast::<IMF2DBuffer>() {
            Ok(b2) => {
                let (mut p0, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p0, &mut pitch)?;
                for y in 0..fh as usize {
                    let row = std::slice::from_raw_parts(p0.offset(y as isize * pitch as isize), stride);
                    let out = &mut bgra[y * stride..(y + 1) * stride];
                    out.copy_from_slice(row);
                    for px in out.as_chunks_mut::<4>().0 {
                        px[3] = 255;
                    }
                }
                b2.Unlock2D()?;
            }
            Err(_) => {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                anyhow::ensure!(len as usize >= stride * fh as usize, "buffer RGB32 trop petit");
                for y in 0..fh as usize {
                    let line = if top_down { y } else { fh as usize - 1 - y };
                    let row = std::slice::from_raw_parts(p.add(line * stride), stride);
                    let out = &mut bgra[y * stride..(y + 1) * stride];
                    out.copy_from_slice(row);
                    for px in out.as_chunks_mut::<4>().0 {
                        px[3] = 255;
                    }
                }
                buf.Unlock()?;
            }
        }
        super::screenshot::encode_png(&bgra, fw, fh, dst)?;
        Ok((fw, fh))
    }
}

#[cfg(test)]
mod tests {
    /// `cargo test --release plays_frames_headless -- --ignored` : demande
    /// ffmpeg (clip de test généré) et un GPU.
    #[test]
    #[ignore]
    fn plays_frames_headless() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let path = std::env::temp_dir().join(format!("clipr-player-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=30:duration=3"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let mut p = super::Player::open(&path).unwrap();
        let (mut frames, mut last) = (0, None);
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(4) && frames < 30 {
            if let Some(f) = p.frame(160, 120).unwrap() {
                frames += 1;
                last = Some(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // En pause, une nouvelle taille de relecture donne quand même l'image courante.
        p.pause();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let t1 = std::time::Instant::now();
        let mut paused = None;
        while paused.is_none() && t1.elapsed() < std::time::Duration::from_secs(2) {
            paused = p.frame(320, 240).unwrap().filter(|f| f.width == 320);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(paused.is_some(), "image relue en pause après changement de taille");
        drop(p);
        let _ = std::fs::remove_file(&path);
        let f = last.expect("aucune image");
        assert!(frames >= 30, "{frames} images en 4 s");
        assert_eq!((f.width, f.height, f.rgba.len()), (160, 120, 160 * 120));
        assert!(f.rgba.iter().any(|&px| px != f.rgba[0]), "image uniforme");
    }

    /// `cargo test --release pause_before_load -- --ignored` : la reprise d'un
    /// long clip met en pause dès l'ouverture, puis saute et relance une fois
    /// la durée connue (demande ffmpeg ; vidéo sans son).
    #[test]
    #[ignore]
    fn pause_before_load_then_seek() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let dir = crate::paths::test_output_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clipr-resume-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=30:duration=10"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let p = super::Player::open(&path).unwrap();
        p.pause();
        let t0 = std::time::Instant::now();
        while p.duration() <= 0.0 && t0.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        let (dur, idle, paused) = (p.duration(), p.position(), p.is_paused());
        p.seek(6.0);
        p.play();
        std::thread::sleep(std::time::Duration::from_millis(600));
        let after = p.position();
        drop(p);
        let _ = std::fs::remove_file(&path);
        assert!(dur > 9.0, "durée {dur}");
        assert!(paused && idle < 0.1, "resté en pause au début : {idle} s");
        assert!((6.0..8.0).contains(&after), "reprise à {after} s");
    }

    /// `cargo test --release loops_after_end -- --ignored` : la boucle du
    /// lecteur repère la fin puis relance depuis le début (demande ffmpeg).
    #[test]
    #[ignore]
    fn loops_after_end() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let dir = crate::paths::test_output_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clipr-loop-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=30:duration=1"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let mut p = super::Player::open(&path).unwrap();
        let t0 = std::time::Instant::now();
        while !p.is_ended() && t0.elapsed() < std::time::Duration::from_secs(5) {
            let _ = p.frame(160, 120);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let ended = p.is_ended();
        p.seek(0.0);
        p.play();
        // Combien de temps le moteur signale encore « fini » après le seek
        // (l'interface ne doit pas relancer la boucle pendant ce temps).
        let t1 = std::time::Instant::now();
        let mut stale = 0;
        while t1.elapsed() < std::time::Duration::from_millis(300) {
            stale += p.is_ended() as u32;
            let _ = p.frame(160, 120);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        println!("encore « fini » sur {stale} lectures après le seek");
        let (again, pos) = (!p.is_paused() && !p.is_ended(), p.position());
        drop(p);
        let _ = std::fs::remove_file(&path);
        assert!(ended, "fin du clip détectée");
        assert!(again && pos > 0.0 && pos < 0.9, "relancé depuis le début : {pos} s");
    }

    /// `cargo test --release native_loop -- --ignored --nocapture` : avec
    /// `set_loop`, la lecture repart au début sans jamais être « finie ».
    #[test]
    #[ignore]
    fn native_loop_wraps_without_ending() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let dir = crate::paths::test_output_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clipr-nloop-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=30:duration=1"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let mut p = super::Player::open(&path).unwrap();
        p.set_loop(true);
        let (t0, mut last, mut wraps, mut ended, mut frames) = (std::time::Instant::now(), 0.0, 0, false, 0);
        while t0.elapsed() < std::time::Duration::from_millis(2600) {
            frames += p.frame(160, 120).ok().flatten().is_some() as u32;
            let pos = p.position();
            wraps += (pos + 0.5 < last) as u32;
            ended |= p.is_ended();
            last = pos;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(p);
        let _ = std::fs::remove_file(&path);
        println!("{wraps} retours au début, {frames} images en 2,6 s");
        assert!(!ended && wraps >= 1, "boucle native : {wraps} retours, fini = {ended}");
    }

    /// `cargo test --release mark_while_open -- --ignored` : marquer le clip
    /// (favori, reprise) pendant la lecture garde sa date (demande ffmpeg).
    #[test]
    #[ignore]
    fn mark_while_open_keeps_date() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let dir = crate::paths::test_output_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clipr-mark-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=30:duration=2"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut p = super::Player::open(&path).unwrap();
        let t0 = std::time::Instant::now();
        while p.duration() <= 0.0 && t0.elapsed() < std::time::Duration::from_secs(5) {
            let _ = p.frame(160, 120);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let r = crate::favorites::set_favorite(&path, true);
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        drop(p);
        let _ = crate::favorites::set_favorite(&path, false);
        let _ = std::fs::remove_file(&path);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, before, "date du clip changée");
    }

    /// `cargo test --release readback_cost -- --ignored --nocapture` : coût CPU
    /// de la relecture d'une vidéo 1080p60 à 1080p puis 720p (demande ffmpeg).
    #[test]
    #[ignore]
    fn readback_cost() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let _mf = crate::sys::com::MfGuard::start().unwrap();
        let path = std::env::temp_dir().join(format!("clipr-rb-{}.mp4", std::process::id()));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60:duration=4"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        for (w, h) in [(1920u32, 1080u32), (1280, 720)] {
            let mut p = super::Player::open(&path).unwrap();
            let (c0, t0) = (crate::sys::thread_cpu_ms(), std::time::Instant::now());
            let mut frames = 0;
            while t0.elapsed() < std::time::Duration::from_secs(3) {
                if p.frame(w, h).unwrap().is_some() {
                    frames += 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            let cpu = crate::sys::thread_cpu_ms() - c0;
            println!("{w}x{h} : {frames} images, {cpu} ms CPU (thread UI) en 3 s");
        }
        let _ = std::fs::remove_file(&path);
    }
}
