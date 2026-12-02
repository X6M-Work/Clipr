//! Pipeline vidéo complet : WGC → BGRA→NV12 (GPU) → H.264 QuickSync → paquets.
//!
//! Deux contextes d'exécution :
//! - le callback WGC (thread du pool système) convertit chaque frame capturée
//!   en NV12 dans une texture du pool et la publie comme « dernière frame » ;
//! - le thread `clipr-video` cadence l'encodeur à fps fixe : à chaque tick il
//!   soumet la dernière frame (ou une copie GPU de la précédente si l'écran n'a
//!   pas changé), ce qui garantit un GOP d'exactement 1 s.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::Result;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::IMFSample;

use super::capture::{target_info, Capture, CaptureTarget};
use super::com::ComGuard;
use super::convert::Converter;
use super::d3d::D3d;
use super::h264::{EncEvent, H264Config, H264Encoder};
use super::mf::{device_manager, Nv12Pool};
use super::timer::HiResTimer;
use super::Agile;
use crate::clock::{now_100ns, TICKS_PER_SEC};
use crate::packet::Packet;

/// Taille du pool NV12 : 1 en écriture + 1 « dernière » + 1 courante + ce que
/// l'encodeur garde en vol (2-4 en basse latence).
const NV12_POOL: u32 = 8;

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub fps: u32,
    pub bitrate: u32,
    /// Hauteur encodée ; 0 = taille de la cible.
    pub height: u32,
    /// Cible capturée : écran ou fenêtre de jeu.
    pub target: CaptureTarget,
    /// Codec matériel demandé (repli automatique sur H.264 si indisponible).
    pub codec: crate::config::VideoCodec,
    /// Autorise une hauteur encodée supérieure à celle de l'écran (mesures
    /// uniquement : agrandir n'ajoute aucun détail et coûte du débit).
    pub upscale: bool,
}

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder: String,
    pub codec: crate::config::VideoCodec,
}

/// Ajoute la durée du callback WGC aux stats à la sortie du scope.
struct CbTimer<'a>(&'a VideoStats, std::time::Instant);
impl Drop for CbTimer<'_> {
    fn drop(&mut self) {
        self.0.callback_us.fetch_add(self.1.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct VideoStats {
    /// Temps passé dans le callback de capture (conversion incluse), en µs.
    pub callback_us: AtomicU64,
    pub captured: AtomicU64,
    pub capture_dropped: AtomicU64,
    pub encoded: AtomicU64,
    pub duplicated: AtomicU64,
    pub late_ticks: AtomicU64,
}

struct NvFrame {
    sample: IMFSample,
    texture: ID3D11Texture2D,
    sub: u32,
}

pub struct VideoPipeline {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub info: VideoInfo,
    pub stats: Arc<VideoStats>,
    last_frame: super::capture::LastFrame,
}

impl VideoPipeline {
    pub fn start<S>(cfg: VideoConfig, sink: S) -> Result<Self>
    where
        S: FnMut(Packet) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(VideoStats::default());
        let (tx, rx) = mpsc::channel();
        let last_frame = super::capture::LastFrame::default();
        let (stop2, stats2, last2) = (stop.clone(), stats.clone(), last_frame.clone());
        let thread = std::thread::Builder::new()
            .name("clipr-video".into())
            .spawn(move || {
                let tx2 = tx.clone();
                if let Err(e) = run(cfg, stop2, stats2, last2, sink, tx) {
                    tracing::error!("pipeline vidéo arrêté : {e:#}");
                    let _ = tx2.send(Err(e));
                }
            })?;
        match rx.recv() {
            Ok(Ok(info)) => Ok(Self { stop, thread: Some(thread), info, stats, last_frame }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("le thread vidéo s'est terminé au démarrage")
            }
        }
    }

    /// Capture d'écran PNG de l'image affichée (pleine résolution, avant mise
    /// à l'échelle), écrite en arrière-plan ; faux si aucune image reçue.
    pub fn screenshot(&self, path: std::path::PathBuf, beep: bool, overlay: bool) -> bool {
        super::screenshot::take(&self.last_frame, path, beep, overlay)
    }

    /// Faux si le thread s'est arrêté sur erreur (ex. device GPU perdu).
    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        let s = &self.stats;
        tracing::info!(
            captured = s.captured.load(Ordering::Relaxed),
            encoded = s.encoded.load(Ordering::Relaxed),
            duplicated = s.duplicated.load(Ordering::Relaxed),
            capture_dropped = s.capture_dropped.load(Ordering::Relaxed),
            late_ticks = s.late_ticks.load(Ordering::Relaxed),
            callback_ms = s.callback_us.load(Ordering::Relaxed) / 1000,
            "arrêt du pipeline vidéo"
        );
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Taille encodée : celle de l'écran, ou ramenée à `height` en gardant le
/// ratio (jamais agrandie sauf `upscale`). H.264 4:2:0 exige des dimensions paires.
fn output_size((cw, ch): (u32, u32), height: u32, upscale: bool) -> (u32, u32) {
    if height == 0 || ch == 0 || (height >= ch && !upscale) {
        return (cw & !1, ch & !1);
    }
    let w = (cw as u64 * height as u64 / ch as u64) as u32;
    (w.max(2) & !1, height & !1)
}

fn run<S: FnMut(Packet)>(
    cfg: VideoConfig,
    stop: Arc<AtomicBool>,
    stats: Arc<VideoStats>,
    last_frame: super::capture::LastFrame,
    mut sink: S,
    ready: mpsc::Sender<Result<VideoInfo>>,
) -> Result<()> {
    let _com = ComGuard::init_mta()?;
    let d3d = D3d::new()?;
    let ((cw, ch), hdr) = target_info(&cfg.target)?;
    let (w, h) = output_size((cw, ch), cfg.height, cfg.upscale);
    let fps = cfg.fps.clamp(1, 240);
    let mgr = device_manager(&d3d)?;
    let pool = Arc::new(Agile(Nv12Pool::new(&mgr, w, h, fps, NV12_POOL)?));
    let enc = H264Encoder::new(&mgr, H264Config { width: w, height: h, fps, bitrate: cfg.bitrate, codec: cfg.codec })?;

    let latest: Arc<Mutex<Option<Agile<NvFrame>>>> = Arc::new(Mutex::new(None));
    let conv = Agile(Converter::new(&d3d, (cw, ch), (w, h), fps, hdr)?);
    let capture = {
        let (pool, latest, stats) = (pool.clone(), latest.clone(), stats.clone());
        let mut conv = conv;

        Capture::start(&d3d.winrt_device()?, &cfg.target, fps, Some(last_frame), move |frame| {
            let conv = &mut conv; // capture l'Agile entier (Send), pas son champ
            let t0 = std::time::Instant::now();
            let _guard = CbTimer(&stats, t0);
            stats.captured.fetch_add(1, Ordering::Relaxed);
            let nv = match pool.0.get() {
                Ok(Some(nv)) => nv,
                Ok(None) => {
                    // Encodeur en retard : on saute la frame plutôt que d'attendre.
                    stats.capture_dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Err(e) => {
                    tracing::warn!("pool NV12 : {e:#}");
                    return;
                }
            };
            if let Err(e) = conv.0.convert(frame.texture, (frame.width, frame.height), frame.hdr, &nv.texture, nv.subresource) {
                tracing::warn!("conversion NV12 : {e:#}");
                return;
            }
            if let Ok(mut l) = latest.lock() {
                *l = Some(Agile(NvFrame { sample: nv.sample, texture: nv.texture, sub: nv.subresource }));
            }
        })?
    };

    let info = VideoInfo { width: w, height: h, fps, encoder: enc.name.clone(), codec: enc.codec };
    tracing::info!(?info, bitrate = cfg.bitrate, "pipeline vidéo démarré");
    let _ = ready.send(Ok(info));

    let timer = HiResTimer::new()?;
    let tick = |t0: i64, n: i64| t0 + n * TICKS_PER_SEC / fps as i64;
    let mut t0: Option<i64> = None;
    let mut n: i64 = 0;
    let mut cur: Option<Agile<NvFrame>> = None;
    let mut cur_sent = false;
    let mut draining = false;

    loop {
        match enc.next_event()? {
            EncEvent::NeedInput if !draining => loop {
                if capture.is_closed() {
                    anyhow::bail!("écran capturé fermé (débranché ou désactivé)");
                }
                if stop.load(Ordering::Relaxed) {
                    enc.drain()?;
                    draining = true;
                    break;
                }
                let target = t0.map_or_else(now_100ns, |t0| tick(t0, n));
                timer.sleep_100ns(target - now_100ns());
                if let Some(f) = latest.lock().ok().and_then(|mut l| l.take()) {
                    cur = Some(f);
                    cur_sent = false;
                }
                let Some(c) = cur.as_ref() else {
                    // Aucune frame encore reçue : on attend une période.
                    timer.sleep_100ns(TICKS_PER_SEC / fps as i64);
                    continue;
                };
                let t0v = *t0.get_or_insert(target);
                // Si on a pris plus d'une période de retard, on saute les ticks
                // manqués au lieu d'encoder en rafale.
                let late = now_100ns() - tick(t0v, n);
                if late > TICKS_PER_SEC / fps as i64 {
                    let skip = late * fps as i64 / TICKS_PER_SEC;
                    n += skip;
                    stats.late_ticks.fetch_add(skip as u64, Ordering::Relaxed);
                }
                let sample = if !cur_sent {
                    cur_sent = true;
                    c.0.sample.clone()
                } else {
                    // Écran inchangé : copie GPU NV12 → nouveau sample (3 Mo en
                    // 1080p), on ne resoumet jamais un sample déjà en vol.
                    match pool.0.get()? {
                        Some(dup) => {
                            // SAFETY: deux textures NV12 de même taille du même device.
                            unsafe {
                                d3d.context.CopySubresourceRegion(
                                    &dup.texture, dup.subresource, 0, 0, 0, &c.0.texture, c.0.sub, None,
                                );
                                // Lance la copie tout de suite (voir Converter::convert).
                                d3d.context.Flush();
                            };
                            stats.duplicated.fetch_add(1, Ordering::Relaxed);
                            dup.sample
                        }
                        None => {
                            n += 1;
                            continue;
                        }
                    }
                };
                let (ts, next) = (tick(t0v, n), tick(t0v, n + 1));
                // SAFETY: attributs de temps sur un sample valide.
                unsafe {
                    sample.SetSampleTime(ts)?;
                    sample.SetSampleDuration(next - ts)?;
                }
                enc.push(&sample)?;
                n += 1;
                break;
            },
            EncEvent::HaveOutput => {
                if let Some(f) = enc.pull()? {
                    stats.encoded.fetch_add(1, Ordering::Relaxed);
                    sink(Packet { data: f.data, pts: f.pts, duration: f.duration, key: f.key });
                }
            }
            EncEvent::DrainComplete => break,
            _ => {}
        }
    }
    drop(capture);
    tracing::info!(thread_cpu_ms = super::thread_cpu_ms(), "pipeline vidéo arrêté proprement");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_size_keeps_ratio_and_parity() {
        use super::output_size as os;
        assert_eq!(os((1920, 1080), 0, false), (1920, 1080));
        // Écran 720p et préréglage 1080p : pas d'agrandissement…
        assert_eq!(os((1280, 720), 1080, false), (1280, 720));
        // …sauf pour les mesures.
        assert_eq!(os((1280, 720), 1080, true), (1920, 1080));
        assert_eq!(os((2560, 1440), 1080, false), (1920, 1080));
        assert_eq!(os((1366, 768), 0, false), (1366, 768));
        assert_eq!(os((1366, 768), 720, false), (1280, 720));
        assert_eq!(os((1365, 767), 0, false), (1364, 766));
    }
}
