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

/// Cible de rendu + deux textures de relecture : on copie l'image N dans
/// l'une pendant qu'on lit l'image N-1 dans l'autre, sans jamais attendre le
/// GPU (`Map` avec DO_NOT_WAIT). Coût : une image de latence d'affichage.
struct Target {
    w: u32,
    h: u32,
    rt: ID3D11Texture2D,
    staging: [ID3D11Texture2D; 2],
    next: usize,
    pending: Option<usize>,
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
            if let Some(i) = t.pending {
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                match ctx.Map(&t.staging[i], 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut map)) {
                    Ok(()) => {
                        let mut rgba: Vec<u32> = Vec::with_capacity((w * h) as usize);
                        for y in 0..h as usize {
                            let row = std::slice::from_raw_parts(
                                (map.pData as *const u8).add(y * map.RowPitch as usize) as *const u32,
                                w as usize,
                            );
                            rgba.extend_from_slice(row);
                        }
                        ctx.Unmap(&t.staging[i], 0);
                        t.pending = None;
                        out = Some(VideoFrame { width: w, height: h, rgba });
                    }
                    Err(e) if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING => {}
                    Err(e) => return Err(e).context("Map"),
                }
            }
            // 2. Lance la copie de la nouvelle image (lue au prochain appel).
            if t.pending.is_none() {
                if let Ok(pts) = self.engine.OnVideoStreamTick() {
                    if pts != self.last_pts {
                        let dst = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
                        let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
                        if self.engine.TransferVideoFrame(&t.rt, None, &dst, Some(&black)).is_ok() {
                            self.last_pts = pts;
                            ctx.CopyResource(&t.staging[t.next], &t.rt);
                            ctx.Flush();
                            t.pending = Some(t.next);
                            t.next ^= 1;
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
        let (mut rt, mut s0, mut s1) = (None, None, None);
        // SAFETY: descriptions locales valides, pointeurs de sortie valides.
        unsafe {
            self.d3d.device.CreateTexture2D(&desc, None, Some(&mut rt))?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            self.d3d.device.CreateTexture2D(&desc, None, Some(&mut s0))?;
            self.d3d.device.CreateTexture2D(&desc, None, Some(&mut s1))?;
        }
        Ok(Target {
            w,
            h,
            rt: rt.context("texture nulle")?,
            staging: [s0.context("texture nulle")?, s1.context("texture nulle")?],
            next: 0,
            pending: None,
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
                    for px in out.chunks_exact_mut(4) {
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
                    for px in out.chunks_exact_mut(4) {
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
