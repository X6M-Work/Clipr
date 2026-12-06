//! Pipeline vidéo complet : WGC → BGRA→NV12 (GPU) → H.264 QuickSync → paquets.
//!
//! Deux contextes d'exécution :
//! - le callback WGC (thread du pool système) garde la dernière frame reçue
//!   (`LastFrame`) et incrémente un compteur, sans travail GPU ;
//! - le thread `clipr-video` cadence l'encodeur à fps fixe : à chaque tick il
//!   convertit en NV12 la frame la plus récente si elle est nouvelle (une seule
//!   conversion par image encodée, même si l'écran rafraîchit plus vite), sinon
//!   soumet une copie GPU de la précédente ; le GOP fait exactement 1 s.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::Result;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::IMFSample;

use super::capture::{resolve, Capture, CaptureTarget};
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
    /// Temps passé dans le callback de capture, en µs.
    pub callback_us: AtomicU64,
    pub captured: AtomicU64,
    /// Frames converties en NV12 (au plus une par tick).
    pub converted: AtomicU64,
    pub capture_dropped: AtomicU64,
    pub encoded: AtomicU64,
    pub duplicated: AtomicU64,
    /// Ticks sans nouvelle image non encodés (écran figé, cadence variable).
    pub skipped: AtomicU64,
    /// Images-clés imposées pour garder des GOP d'environ 1 s malgré les ticks sautés.
    pub forced_keys: AtomicU64,
    /// Pool NV12 : pic de samples en usage simultané et refus (pool vide).
    pub pool_peak: AtomicU64,
    pub pool_empty: AtomicU64,
    pub late_ticks: AtomicU64,
}

struct NvFrame {
    sample: IMFSample,
    texture: ID3D11Texture2D,
    sub: u32,
}

pub struct VideoPipeline {
    stop: Arc<AtomicBool>,
    /// Pipeline abandonné (encodeur bloqué) : ses paquets éventuels sont jetés.
    detached: Arc<AtomicBool>,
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
        let detached = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(VideoStats::default());
        let (tx, rx) = mpsc::channel();
        let last_frame = super::capture::LastFrame::default();
        let (stop2, stats2, last2) = (stop.clone(), stats.clone(), last_frame.clone());
        let detached2 = detached.clone();
        let mut sink = sink;
        let sink = move |p: Packet| {
            if !detached2.load(Ordering::Acquire) {
                sink(p)
            }
        };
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
            Ok(Ok(info)) => Ok(Self { stop, detached, thread: Some(thread), info, stats, last_frame }),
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

    /// Capture d'écran (PNG ou JPEG selon `path`) de l'image affichée (pleine
    /// résolution, avant mise à l'échelle), écrite en arrière-plan, copiée
    /// dans le presse-papiers si `copy` ; faux si aucune image reçue.
    pub fn screenshot(&self, path: std::path::PathBuf, beep: bool, overlay: bool, copy: bool) -> bool {
        super::screenshot::take(&self.last_frame, path, beep, overlay, copy)
    }

    /// Faux si le thread s'est arrêté sur erreur (ex. device GPU perdu).
    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Images encodées depuis le démarrage (progression du pipeline).
    pub fn encoded(&self) -> u64 {
        self.stats.encoded.load(Ordering::Relaxed)
    }

    /// Abandonne un pipeline bloqué (encodeur qui ne rend plus d'événement) :
    /// demande l'arrêt sans attendre le thread, qui ne pourrait pas être
    /// rejoint ; s'il se débloque plus tard, il s'arrête sans rien livrer.
    pub fn abandon(mut self) {
        self.detached.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Relaxed);
        drop(self.thread.take());
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        let s = &self.stats;
        tracing::info!(
            captured = s.captured.load(Ordering::Relaxed),
            converted = s.converted.load(Ordering::Relaxed),
            encoded = s.encoded.load(Ordering::Relaxed),
            duplicated = s.duplicated.load(Ordering::Relaxed),
            skipped = s.skipped.load(Ordering::Relaxed),
            forced_keys = s.forced_keys.load(Ordering::Relaxed),
            pool_peak = s.pool_peak.load(Ordering::Relaxed),
            pool_max = NV12_POOL,
            pool_empty = s.pool_empty.load(Ordering::Relaxed),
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

/// Écran figé : au plus une image encodée par `KEEPALIVE` (100 ns). Borne
/// aussi l'écart entre la dernière image et l'instant d'une sauvegarde.
pub const KEEPALIVE: i64 = TICKS_PER_SEC / 2;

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
    let target = resolve(&cfg.target)?;
    let ((cw, ch), hdr) = (target.size()?, target.hdr);
    let (w, h) = output_size((cw, ch), cfg.height, cfg.upscale);
    let fps = cfg.fps.clamp(1, 240);
    let mgr = device_manager(&d3d)?;
    let pool = Arc::new(Agile(Nv12Pool::new(&mgr, w, h, fps, NV12_POOL)?));
    let usage = pool.0.usage();
    let enc = H264Encoder::new(&mgr, H264Config { width: w, height: h, fps, bitrate: cfg.bitrate, codec: cfg.codec })?;

    let mut conv = Converter::new(&d3d, (cw, ch), (w, h), fps, hdr)?;
    // Numéro de la dernière frame WGC publiée dans `last_frame`.
    let frame_seq = Arc::new(AtomicU64::new(0));
    let capture = {
        let (stats, seq) = (stats.clone(), frame_seq.clone());
        Capture::start(&d3d.winrt_device()?, target, fps, Some(last_frame.clone()), move |_frame| {
            let _guard = CbTimer(&stats, std::time::Instant::now());
            stats.captured.fetch_add(1, Ordering::Relaxed);
            seq.fetch_add(1, Ordering::Release);
        })?
    };
    let mut seen_seq = 0u64;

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
    // Cadence variable sur écran figé : un tick sans nouvelle image n'est
    // encodé que si la dernière image soumise date de `KEEPALIVE`. Les images
    // gardent l'horodatage de leur tick ; le muxer déduit les durées des écarts.
    // Une image-clé est imposée dès que 1 s passe sans clé (GOP en images sinon
    // étirés), et la cadence fixe revient si l'encodeur ignore cette demande.
    let period = TICKS_PER_SEC / fps as i64;
    let mut vfr = std::env::var_os("CLIPR_CFR").is_none();
    let mut last_submit: Option<i64> = None;
    let mut last_key_out: Option<i64> = None;
    let mut forced_at: Option<i64> = None;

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
                let seq = frame_seq.load(Ordering::Acquire);
                if seq != seen_seq {
                    // Nouvelle image : conversion de la plus récente seulement.
                    match pool.0.get()? {
                        Some(nv) => {
                            let held = last_frame.lock().ok();
                            let res = match held.as_ref().and_then(|h| h.as_ref()) {
                                Some(f) => conv.convert(&f.texture, (f.width, f.height), f.hdr, &nv.texture, nv.subresource),
                                None => Err(anyhow::anyhow!("aucune frame gardée")),
                            };
                            drop(held);
                            match res {
                                Ok(()) => {
                                    seen_seq = seq;
                                    stats.converted.fetch_add(1, Ordering::Relaxed);
                                    cur = Some(Agile(NvFrame { sample: nv.sample, texture: nv.texture, sub: nv.subresource }));
                                    cur_sent = false;
                                }
                                Err(e) => tracing::warn!("conversion NV12 : {e:#}"),
                            }
                        }
                        // Encodeur en retard : l'image attend le tick suivant.
                        None => {
                            stats.capture_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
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
                let ts_here = tick(t0v, n);
                if cur_sent && vfr && last_submit.is_some_and(|t| ts_here - t < KEEPALIVE) {
                    stats.skipped.fetch_add(1, Ordering::Relaxed);
                    n += 1;
                    continue;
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
                if vfr && forced_at.is_none() && last_key_out.is_some_and(|k| ts - k >= TICKS_PER_SEC - period / 2) {
                    if enc.force_key() {
                        forced_at = Some(ts);
                        stats.forced_keys.fetch_add(1, Ordering::Relaxed);
                    } else {
                        tracing::warn!("image-clé imposée refusée par l'encodeur : cadence fixe");
                        vfr = false;
                    }
                }
                enc.push(&sample)?;
                last_submit = Some(ts);
                n += 1;
                break;
            },
            EncEvent::HaveOutput => {
                if let Some(f) = enc.pull()? {
                    stats.encoded.fetch_add(1, Ordering::Relaxed);
                    stats.pool_peak.store(usage.peak.load(Ordering::Relaxed), Ordering::Relaxed);
                    stats.pool_empty.store(usage.empty.load(Ordering::Relaxed), Ordering::Relaxed);
                    if f.key {
                        last_key_out = Some(f.pts);
                    }
                    if let Some(t) = forced_at.filter(|&t| f.pts >= t) {
                        forced_at = None;
                        if !f.key && f.pts == t {
                            tracing::warn!("image-clé imposée ignorée par l'encodeur : cadence fixe");
                            vfr = false;
                        }
                    }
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
    /// Banc d'essai de l'encodeur matériel sans capture d'écran : images NV12
    /// 1080p60 d'une fractale animée (générées par ffmpeg), encodées pour chaque
    /// réglage qualité/vitesse ; temps CPU du processus, débit et SSIM.
    /// `cargo test --release encoder_qvs_bench -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore]
    fn encoder_qvs_bench() {
        use super::*;
        use std::io::{Read, Seek, Write};
        let frames = std::env::var("CLIPR_BENCH_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(180usize);
        let (w, h, fps) = (1920u32, 1080u32, 60u32);
        let src = format!("mandelbrot=s={w}x{h}:rate={fps}:end_scale=0.01");
        let _com = ComGuard::init_mta().unwrap();
        let _mf = super::super::com::MfGuard::start().unwrap();
        let dir = std::env::temp_dir().join(format!("clipr-qvs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let proc_ms = || {
            use windows::Win32::Foundation::FILETIME;
            use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
            let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            // SAFETY: pointeurs de sortie valides, processus courant.
            let _ = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
            let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) / 10_000;
            t(k) + t(u)
        };
        // Source brute générée une fois (relue depuis le cache disque) : le
        // débit mesuré est celui de l'encodeur, pas celui de ffmpeg.
        let yuv = dir.join("src.yuv");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", &src, "-frames:v", &frames.min(180).to_string()])
            .args(["-pix_fmt", "nv12", "-f", "rawvideo"])
            .arg(&yuv)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg requis");
        let raw_args = ["-f", "rawvideo", "-pix_fmt", "nv12", "-s", "1920x1080", "-r", "60", "-i"];
        let codec = match std::env::var("CLIPR_CODEC").as_deref() {
            Ok("hevc") => crate::config::VideoCodec::Hevc,
            _ => crate::config::VideoCodec::H264,
        };
        let ext = if codec == crate::config::VideoCodec::Hevc { "hevc" } else { "h264" };
        // CLIPR_QVS_LIST=0,100 : réglages à mesurer (par défaut 0, 33, 100).
        let list: Vec<u32> = std::env::var("CLIPR_QVS_LIST")
            .ok()
            .map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect())
            .filter(|l: &Vec<u32>| !l.is_empty())
            .unwrap_or_else(|| vec![0, 33, 100]);
        for qvs in list {
            std::env::set_var("CLIPR_QVS", qvs.to_string());
            let mut raw = std::io::BufReader::new(std::fs::File::open(&yuv).unwrap());
            let d3d = D3d::new().unwrap();
            let mgr = device_manager(&d3d).unwrap();
            let pool = Nv12Pool::new(&mgr, w, h, fps, 8).unwrap();
            let enc = H264Encoder::new(&mgr, H264Config { width: w, height: h, fps, bitrate: 12_000_000, codec }).unwrap();
            let out_path = dir.join(format!("qvs{qvs}.{ext}"));
            let mut out = std::io::BufWriter::new(std::fs::File::create(&out_path).unwrap());
            let mut buf = vec![0u8; (w * h * 3 / 2) as usize];
            let (mut sent, mut got, mut bytes, mut cpu_feed) = (0usize, 0usize, 0u64, 0u64);
            let (c0, t0) = (proc_ms(), std::time::Instant::now());
            let mut draining = false;
            while got < frames {
                match enc.next_event().unwrap() {
                    EncEvent::NeedInput if !draining => {
                        if sent == frames {
                            enc.drain().unwrap();
                            draining = true;
                            continue;
                        }
                        let f0 = proc_ms();
                        // Source de 180 images relue en boucle pour les mesures longues.
                        if raw.read_exact(&mut buf).is_err() {
                            raw.seek(std::io::SeekFrom::Start(0)).unwrap();
                            raw.read_exact(&mut buf).unwrap();
                        }
                        let nv = loop {
                            if let Some(nv) = pool.get().unwrap() {
                                break nv;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        };
                        // SAFETY: tampon NV12 complet (Y puis UV entrelacé, pas = largeur).
                        unsafe { d3d.context.UpdateSubresource(&nv.texture, nv.subresource, None, buf.as_ptr() as _, w, 0) };
                        cpu_feed += proc_ms() - f0;
                        let ts = sent as i64 * TICKS_PER_SEC / fps as i64;
                        // SAFETY: sample du pool, attributs de temps simples.
                        unsafe {
                            nv.sample.SetSampleTime(ts).unwrap();
                            nv.sample.SetSampleDuration(TICKS_PER_SEC / fps as i64).unwrap();
                        }
                        enc.push(&nv.sample).unwrap();
                        sent += 1;
                    }
                    EncEvent::HaveOutput => {
                        if let Some(f) = enc.pull().unwrap() {
                            out.write_all(&f.data).unwrap();
                            bytes += f.data.len() as u64;
                            got += 1;
                        }
                    }
                    EncEvent::DrainComplete => break,
                    _ => {}
                }
            }
            let (wall, cpu) = (t0.elapsed().as_millis(), proc_ms() - c0);
            drop(out);
            let ssim = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-i"])
                .arg(&out_path)
                .args(raw_args)
                .arg(&yuv)
                .args(["-lavfi", "[0:v][1:v]ssim=shortest=1", "-f", "null", "-"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stderr).lines().rev().find(|l| l.contains("All:")).unwrap_or_default().to_string())
                .unwrap_or_default();
            let all = ssim.split("All:").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or("?");
            println!(
                "QVS {qvs:3} : {got} images en {wall} ms ({:.1} i/s), CPU processus {cpu} ms dont alimentation {cpu_feed} ms, {:.2} Mbit/s, SSIM {all}",
                got as f64 * 1000.0 / wall as f64,
                bytes as f64 * 8.0 * fps as f64 / got as f64 / 1e6,
            );
        }
        std::env::remove_var("CLIPR_QVS");
        let _ = std::fs::remove_dir_all(&dir);
    }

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
