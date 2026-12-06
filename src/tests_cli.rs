//! Modes de test manuels lancés en ligne de commande (`clipr --xxx-test`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::sys::{capture::Capture, com::ComGuard, d3d::D3d};

/// Étape 2 : capture WGC seule, affiche les FPS capturés chaque seconde.
pub fn capture_test(secs: u64) -> Result<()> {
    let _com = ComGuard::init_mta()?;
    let d3d = D3d::new()?;
    let frames = Arc::new(AtomicU64::new(0));
    let last_time = Arc::new(AtomicU64::new(0));
    let (f, t) = (frames.clone(), last_time.clone());
    let capture = Capture::start_primary(&d3d.winrt_device()?, 60, move |frame| {
        f.fetch_add(1, Ordering::Relaxed);
        t.store(frame.time_100ns as u64, Ordering::Relaxed);
    })?;

    println!("Capture pendant {secs} s (bouge une fenêtre ou lance un jeu)...");
    let start = Instant::now();
    let mut prev = 0;
    let mut total_lag = 0i64;
    let mut lag_samples = 0i64;
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        let n = frames.load(Ordering::Relaxed);
        let lag = crate::clock::now_100ns() - last_time.load(Ordering::Relaxed) as i64;
        if n > prev {
            total_lag += lag;
            lag_samples += 1;
        }
        println!("FPS capturés : {:3}   (âge de la dernière frame : {:.1} ms)", n - prev, lag as f64 / 1e4);
        prev = n;
    }
    drop(capture);
    let n = frames.load(Ordering::Relaxed);
    println!(
        "Total : {n} frames en {:.1} s → {:.1} FPS moyens",
        start.elapsed().as_secs_f64(),
        n as f64 / start.elapsed().as_secs_f64()
    );
    if lag_samples > 0 {
        tracing::info!(avg_age_ms = total_lag as f64 / lag_samples as f64 / 1e4, "horloge WGC cohérente avec QPC");
    }
    Ok(())
}

/// Étape 3 : capture + encodage matériel, écrit N secondes dans un .h264 brut.
pub fn encode_test(secs: u64) -> Result<()> {
    use crate::packet::Packet;
    use crate::sys::com::MfGuard;
    use crate::sys::video::{VideoConfig, VideoPipeline};
    use std::sync::Mutex;

    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let packets: Arc<Mutex<Vec<Packet>>> = Arc::new(Mutex::new(Vec::new()));
    let p2 = packets.clone();
    let video = VideoPipeline::start(VideoConfig {
            fps: 60,
            bitrate: 12_000_000,
            height: std::env::var("CLIPR_HEIGHT").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            target: crate::sys::capture::CaptureTarget::default(),
            codec: match std::env::var("CLIPR_CODEC").as_deref() {
                Ok("hevc") => crate::config::VideoCodec::Hevc,
                Ok("av1") => crate::config::VideoCodec::Av1,
                _ => crate::config::VideoCodec::H264,
            },
            upscale: true,
        }, move |p| {
        if let Ok(mut v) = p2.lock() {
            v.push(p);
        }
    })?;
    println!("Encodeur : {} — {}x{} @ {} fps", video.info.encoder, video.info.width, video.info.height, video.info.fps);
    println!("Encodage pendant {secs} s...");
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        let s = &video.stats;
        println!(
            "capturées {:5}  encodées {:5}  dupliquées {:5}  perdues {:3}  ticks en retard {:3}",
            s.captured.load(Ordering::Relaxed),
            s.encoded.load(Ordering::Relaxed),
            s.duplicated.load(Ordering::Relaxed),
            s.capture_dropped.load(Ordering::Relaxed),
            s.late_ticks.load(Ordering::Relaxed),
        );
    }
    let fps = video.info.fps;
    drop(video);

    let packets = std::mem::take(&mut *packets.lock().map_err(|_| anyhow::anyhow!("mutex empoisonné"))?);
    anyhow::ensure!(!packets.is_empty(), "aucun paquet encodé");
    let dir = crate::paths::test_output_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("encode_test.h264");
    let mut out = Vec::new();
    for p in &packets {
        out.extend_from_slice(&p.data);
    }
    std::fs::write(&path, &out)?;

    let keys: Vec<usize> = packets.iter().enumerate().filter(|(_, p)| p.key).map(|(i, _)| i).collect();
    let span = (packets.last().map_or(0, |p| p.pts + p.duration) - packets[0].pts) as f64 / 1e7;
    let gaps: Vec<usize> = keys.windows(2).map(|w| w[1] - w[0]).collect();
    println!("Fichier : {} ({:.1} Mo)", path.display(), out.len() as f64 / 1e6);
    println!("Paquets : {}  durée {:.2} s  débit moyen {:.2} Mbit/s", packets.len(), span, out.len() as f64 * 8.0 / span / 1e6);
    println!("Images-clés : {} — écarts (en images) : {:?} (attendu : {fps})", keys.len(), gaps);
    println!("Premier paquet = image-clé : {}", packets[0].key);
    let nal_types: Vec<u8> = first_nal_types(&packets[0].data);
    println!("NAL du 1er paquet : {nal_types:?} (7=SPS, 8=PPS, 5=IDR)");
    Ok(())
}

fn first_nal_types(d: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            v.push(d[i + 3] & 0x1f);
            i += 3;
        }
        i += 1;
    }
    v
}

/// Étape 4 : enregistre pendant N s puis déclenche une sauvegarde comme le raccourci.
pub fn save_test(app_dir: &std::path::Path, secs: u64) -> Result<()> {
    use crate::sys::com::MfGuard;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let mut cfg = crate::config::Config::load(app_dir);
    // Test automatisé : jamais le micro (son système seul).
    cfg.microphone = false;
    // Ni notification ni bip sur l'écran de l'utilisateur pendant les tests.
    cfg.overlay_notifications = false;
    cfg.sound_on_save = false;
    cfg.output_dir = crate::paths::test_output_dir();
    if std::env::var_os("CLIPR_REPLAY_DISK").is_some() {
        cfg.replay_on_disk = true;
    }
    match std::env::var("CLIPR_CODEC").as_deref() {
        Ok("hevc") => cfg.video_codec = crate::config::VideoCodec::Hevc,
        Ok("av1") => cfg.video_codec = crate::config::VideoCodec::Av1,
        Ok("h264") => cfg.video_codec = crate::config::VideoCodec::H264,
        _ => {}
    }
    // Post-roll : N secondes enregistrées après l'appui.
    if let Some(n) = std::env::var("CLIPR_AFTER").ok().and_then(|v| v.parse::<u32>().ok()) {
        cfg.clip_after_seconds = n;
    }
    // Un dossier par jeu (préfixe = appli au premier plan).
    if std::env::var_os("CLIPR_PER_GAME").is_some() {
        cfg.folder_per_game = true;
        cfg.name_by_game = true;
    }
    // Clip court : seulement les N dernières secondes.
    let short = std::env::var("CLIPR_SHORT_CLIP").ok().and_then(|v| v.parse::<u32>().ok());
    if let Some(n) = short {
        cfg.short_clip_seconds = n;
    }
    println!("Clip écrit dans {}", cfg.output_dir.display());
    let mut rec = crate::app::Recorder::new(cfg);
    rec.start()?;
    println!("Enregistrement pendant {secs} s puis sauvegarde...");
    std::thread::sleep(Duration::from_secs(secs));
    if short.is_some() {
        rec.save_short_clip();
    } else {
        rec.save_clip();
    }
    // Laisse le thread de muxage finir (il logue le chemin et la durée).
    std::thread::sleep(Duration::from_secs(3 + u64::from(rec.config().clip_after_seconds)));
    rec.stop();
    Ok(())
}

/// Session complète sans replay RAM : enregistre `secs` s sur disque, vérifie
/// que la sauvegarde de replay est refusée pendant la session, puis finalise.
pub fn session_test(app_dir: &std::path::Path, secs: u64) -> Result<()> {
    use crate::sys::com::MfGuard;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let mut cfg = crate::config::Config::load(app_dir);
    cfg.microphone = false;
    // Ni notification ni bip sur l'écran de l'utilisateur pendant les tests.
    cfg.overlay_notifications = false;
    cfg.sound_on_save = false;
    cfg.output_dir = crate::paths::test_output_dir();
    cfg.replay_during_session = false;
    println!("Session écrite dans {}", cfg.output_dir.display());
    let mut rec = crate::app::Recorder::new(cfg);
    rec.start()?;
    anyhow::ensure!(rec.toggle_session_recording()?, "la session n'a pas démarré");
    std::thread::sleep(Duration::from_secs(secs));
    println!("Replay pendant la session (lu dans le fichier de session) :");
    rec.save_clip();
    // Laisse la sauvegarde lire le spool pendant que la session continue.
    std::thread::sleep(Duration::from_secs(1));
    println!("Repère (chapitre « Bookmark 1 ») :");
    rec.bookmark();
    std::thread::sleep(Duration::from_secs(1));
    anyhow::ensure!(!rec.toggle_session_recording()?, "la session ne s'est pas arrêtée");
    // Laisse le thread de muxage de la session finir.
    std::thread::sleep(Duration::from_secs(4));
    rec.stop();
    Ok(())
}

/// Mesure du délai d'amorçage AAC : 1 s de silence avec un clic à 0,5 s,
/// encodé puis écrit en ADTS (à décoder avec ffmpeg pour situer le clic).
pub fn aac_test() -> Result<()> {
    use crate::sys::aac::AacEncoder;
    use crate::sys::com::MfGuard;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let mut enc = AacEncoder::new(160_000)?;
    let mut pcm = vec![0i16; 48_000 * 2];
    for i in 24_000..24_048 {
        pcm[i * 2] = 20_000;
        pcm[i * 2 + 1] = 20_000;
    }
    let mut frames = Vec::new();
    for (k, chunk) in pcm.chunks(960).enumerate() {
        enc.encode(chunk, 1_000_000_000 + k as i64 * 100_000, &mut frames)?;
    }
    let mut adts = Vec::new();
    for f in &frames {
        let len = f.data.len() + 7;
        adts.extend_from_slice(&[
            0xFF, 0xF1, 0x4C, 0x80 | ((len >> 11) & 3) as u8, ((len >> 3) & 0xFF) as u8,
            (((len & 7) << 5) | 0x1F) as u8, 0xFC,
        ]);
        adts.extend_from_slice(&f.data[..]);
    }
    let path = crate::paths::test_output_dir().join("aac_test.aac");
    std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")))?;
    std::fs::write(&path, adts)?;
    println!("{} trames ; 1er pts sortie - 1er pts entrée = {} (100 ns) ; fichier {}",
        frames.len(), frames.first().map_or(0, |f| f.pts - 1_000_000_000), path.display());
    for f in frames.iter().take(3) {
        println!("  pts {} durée {} taille {}", f.pts, f.duration, f.data.len());
    }
    Ok(())
}

/// Diagnostic audio : lit le loopback pendant N s, affiche le retard des
/// horodatages WASAPI et écrit le PCM brut mixé dans loopback_test.wav.
pub fn loopback_test(secs: u64, mic: bool) -> Result<()> {
    use crate::audio_mix::{ticks_to_index, MixBuf, CHANNELS, RATE};
    use crate::sys::wasapi::{AudioSource, SourceKind};
    let _com = ComGuard::init_mta()?;
    let kind = if mic { SourceKind::Microphone } else { SourceKind::SystemLoopback };
    let mut src = AudioSource::open(kind, "")?;
    let mut mix = MixBuf::new(ticks_to_index(crate::clock::now_100ns()) - RATE / 5);
    let mut pcm: Vec<i16> = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(10));
        src.read_into(&mut mix, None, 100, false, false)?;
        let upto = ticks_to_index(crate::clock::now_100ns()) - RATE / 5;
        mix.take_until(upto, &mut pcm);
    }
    let peak = pcm.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    println!("{} trames, pic {}", pcm.len() / CHANNELS, peak);
    let path = crate::paths::test_output_dir().join(if mic { "mic_test.wav" } else { "loopback_test.wav" });
    let data: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&(CHANNELS as u16).to_le_bytes());
    wav.extend_from_slice(&(RATE as u32).to_le_bytes());
    wav.extend_from_slice(&(RATE as u32 * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    std::fs::write(&path, wav)?;
    println!("écrit {}", path.display());
    Ok(())
}

/// Lit un clip avec Media Foundation (comme le lecteur Windows) et le décode entièrement.
pub fn verify(path: Option<&str>) -> Result<()> {
    use crate::sys::com::MfGuard;
    let path = path.context_none("usage : clipr --verify <fichier.mp4>")?;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let (v, a) = crate::sys::verify::decode_file(std::path::Path::new(path))?;
    let span = |r: &crate::sys::verify::StreamReport| {
        if r.samples == 0 { 0.0 } else { (r.last - r.first) as f64 / 1e7 }
    };
    println!("Vidéo : {} images décodées, de {:.3} s à {:.3} s ({:.2} s)", v.samples, v.first as f64 / 1e7, v.last as f64 / 1e7, span(&v));
    println!("Audio : {} blocs PCM décodés, de {:.3} s à {:.3} s ({:.2} s)", a.samples, a.first as f64 / 1e7, a.last as f64 / 1e7, span(&a));
    println!("OK : Windows démultiplexe et décode le clip sans erreur.");
    Ok(())
}

trait ContextNone<T> {
    fn context_none(self, msg: &'static str) -> Result<T>;
}
impl<T> ContextNone<T> for Option<T> {
    fn context_none(self, msg: &'static str) -> Result<T> {
        self.ok_or_else(|| anyhow::anyhow!(msg))
    }
}

/// Synchro A/V de bout en bout : enregistre pendant que Clipr joue lui-même
/// une mire flash + bip, puis sauvegarde le clip (à analyser avec tools/avsync.py).
pub fn sync_test(app_dir: &std::path::Path, secs: u64) -> Result<()> {
    use crate::sys::com::MfGuard;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let mut cfg = crate::config::Config::load(app_dir);
    cfg.system_audio = true;
    cfg.microphone = false;
    // Ni notification ni bip sur l'écran de l'utilisateur pendant les tests.
    cfg.overlay_notifications = false;
    cfg.sound_on_save = false;
    cfg.sound_on_save = false;
    cfg.output_dir = crate::paths::test_output_dir();
    println!("Clip écrit dans {}", cfg.output_dir.display());
    let mut rec = crate::app::Recorder::new(cfg);
    rec.start()?;
    std::thread::sleep(Duration::from_secs(2));
    println!("Mire pendant {secs} s (plein écran + bip)...");
    crate::sys::synctest::run(secs)?;
    std::thread::sleep(Duration::from_millis(500));
    rec.save_clip();
    std::thread::sleep(Duration::from_secs(3));
    rec.stop();
    Ok(())
}

/// Capture d'écran via le pipeline réel (fichier dans le dossier de test).
pub fn screenshot_test(app_dir: &std::path::Path) -> Result<()> {
    use crate::sys::com::MfGuard;
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let mut cfg = crate::config::Config::load(app_dir);
    cfg.output_dir = crate::paths::test_output_dir();
    cfg.sound_on_save = false;
    cfg.microphone = false;
    // Ni notification ni bip sur l'écran de l'utilisateur pendant les tests.
    cfg.overlay_notifications = false;
    cfg.sound_on_save = false;
    // Le presse-papiers de l'utilisateur n'est jamais touché par un test.
    cfg.copy_screenshots = false;
    // CLIPR_SHOT_FORMAT=jpg : captures en JPEG.
    if std::env::var("CLIPR_SHOT_FORMAT").is_ok_and(|v| v.eq_ignore_ascii_case("jpg")) {
        cfg.screenshot_format = crate::config::ScreenshotFormat::Jpg;
    }
    let mut rec = crate::app::Recorder::new(cfg);
    rec.start()?;
    std::thread::sleep(Duration::from_millis(500));
    // CLIPR_SHOTS=n : rafale de n captures espacées d'une seconde.
    let shots = std::env::var("CLIPR_SHOTS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1).max(1);
    let t0 = std::time::Instant::now();
    for i in 0..shots {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        rec.screenshot();
    }
    std::thread::sleep(Duration::from_secs(3));
    rec.stop();
    println!("demande traitée en {} ms max (voir le journal)", t0.elapsed().as_millis());
    Ok(())
}
