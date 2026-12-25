//! Orchestration : pipelines de capture → ring buffer → sauvegarde MP4.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::Config;
use crate::mux::mp4::{self, AudioTrack, VideoTrack};
use crate::ringbuf::{Ring, Snapshot};
use crate::session::{SessionSpool, TRACK_AUDIO, TRACK_GAME, TRACK_MIC};
use crate::sys::aac::AacEncoder;
use crate::sys::audio::{AudioConfig, AudioPipeline, AudioTrackKind};
use crate::sys::capture::CaptureTarget;
use crate::sys::game::{detect_foreground_game, ActiveGame};
use crate::sys::overlay::{show_toast, ToastKind};
use crate::sys::video::{VideoConfig, VideoInfo, VideoPipeline};

/// Délai de grâce avant d'arrêter l'auto-enregistrement sur un Alt-Tab bref.
const GAME_GRACE: Duration = Duration::from_secs(5);

/// Plafond mémoire du buffer : 2× le volume théorique (débit max = 1,5×),
/// en comptant toutes les pistes audio (mix + jeu seul + micro seul).
fn max_ring_bytes(cfg: &Config) -> usize {
    let tracks = if cfg.separate_mic_track && cfg.system_audio && cfg.microphone { 3 } else { 1 };
    let kbps = cfg.video_bitrate_kbps as u64 + tracks * cfg.audio_bitrate_kbps as u64;
    (kbps * 1000 * cfg.buffer_seconds as u64 / 8 * 2) as usize
}

pub struct Recorder {
    cfg: Config,
    ring: Arc<Mutex<Ring>>,
    /// Enregistrement continu sur disque (session complète), actif à la demande.
    session: Arc<Mutex<Option<SessionSpool>>>,
    session_started_at: Option<Instant>,
    last_disk_check: Option<Instant>,
    /// Session démarrée automatiquement pour ce processus de jeu.
    auto_session_pid: Option<u32>,
    /// Dernier jeu vu pendant la session (nom du fichier, même s'il est
    /// fermé au moment de l'arrêt).
    session_game: Option<String>,
    video: Option<VideoPipeline>,
    video_info: Option<VideoInfo>,
    audio: Option<AudioPipeline>,
    paused: bool,
    /// Pause posée automatiquement au verrouillage de Windows (levée au retour).
    lock_paused: bool,
    /// En attente d'un jeu (quand `auto_record_games` est actif).
    waiting_for_game: bool,
    /// Jeu actuellement suivi (même brièvement en arrière-plan pendant `GAME_GRACE`).
    active_game: Option<ActiveGame>,
    last_game_seen: Option<Instant>,
    /// Cible vidéo actuellement ouverte.
    active_target: CaptureTarget,
    /// Fenêtre de jeu qui a refusé la capture (repli sur l'écran) : on ne la
    /// retente pas à chaque sondage, ce qui redémarrerait le pipeline (et
    /// viderait le replay) toutes les secondes. Un nouveau HWND est retenté.
    window_refused: Option<isize>,
    /// PID partagé avec le thread audio pour le WASAPI Process Loopback.
    target_pid: Arc<AtomicU32>,
    last_restart: Option<Instant>,
    /// Replay lu dans le spool de la session complète (`replay_during_session`
    /// désactivé) : le ring ne garde que des localisateurs, sans seconde copie.
    ring_off: Arc<AtomicBool>,
    /// Surveillance de l'encodeur : (images encodées, instant du dernier
    /// changement, instant du dernier contrôle).
    video_progress: Option<(u64, Instant, Instant)>,
    /// Échecs consécutifs : espace les tentatives (5 s, 10 s, 20 s… 5 min).
    failures: u32,
}

impl Recorder {
    pub fn new(cfg: Config) -> Self {
        let mut ring = Ring::new(cfg.buffer_seconds as i64 * crate::clock::TICKS_PER_SEC, max_ring_bytes(&cfg));
        if cfg.replay_on_disk {
            if let Err(e) = ring.set_disk(Some(&crate::paths::replay_disk_dir())) {
                tracing::error!("replay sur disque indisponible, replay en RAM : {e:#}");
            }
        }
        let active_target = CaptureTarget::Monitor(cfg.monitor.clone());
        Self {
            cfg,
            ring: Arc::new(Mutex::new(ring)),
            session: Arc::new(Mutex::new(None)),
            session_started_at: None,
            last_disk_check: None,
            auto_session_pid: None,
            session_game: None,
            video: None,
            video_info: None,
            audio: None,
            paused: false,
            lock_paused: false,
            waiting_for_game: false,
            active_game: None,
            last_game_seen: None,
            active_target,
            window_refused: None,
            target_pid: Arc::new(AtomicU32::new(0)),
            last_restart: None,
            ring_off: Arc::new(AtomicBool::new(false)),
            video_progress: None,
            failures: 0,
        }
    }

    /// Jeu reconnu au premier plan (détection active seulement).
    pub fn game_name(&self) -> Option<&str> {
        self.active_game.as_ref().map(|g| g.name.as_str())
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn is_session_recording(&self) -> bool {
        self.session.lock().map(|s| s.is_some()).unwrap_or(false)
    }

    /// Tray tooltip summary.
    pub fn status(&self) -> String {
        if self.is_session_recording() {
            let secs = self.session_started_at.map_or(0, |t| t.elapsed().as_secs());
            let written = self.session.lock().ok().and_then(|s| s.as_ref().map(|sp| sp.bytes_written())).unwrap_or(0);
            return session_status(secs, written, self.session_game.as_deref());
        }
        if self.paused {
            return if self.lock_paused { "paused while Windows is locked" } else { "paused" }.into();
        }
        if self.waiting_for_game {
            return "waiting for game".into();
        }
        match &self.video_info {
            Some(v) if self.video.is_some() => {
                // Jeu reconnu (utile pour régler les listes « Always / Never a game »).
                let game_suffix = match (&self.active_target, &self.active_game) {
                    (CaptureTarget::Window(_), Some(g)) => format!(" • {} window", g.name),
                    (_, Some(g)) => format!(" • {}", g.name),
                    _ => String::new(),
                };
                format!(
                    "{} s @ {}x{} {} fps{}{}",
                    self.cfg.buffer_seconds,
                    v.width,
                    v.height,
                    v.fps,
                    if self.audio.is_some() { " + audio" } else { "" },
                    game_suffix,
                )
            }
            _ => "capture unavailable".into(),
        }
    }

    /// Octets de paquets encodés actuellement dans le buffer.
    pub fn buffered_bytes(&self) -> usize {
        self.ring.lock().map(|r| r.bytes()).unwrap_or(0)
    }

    /// Démarre l'enregistreur (ou passe en attente si `auto_record_games` est actif sans jeu).
    pub fn start(&mut self) -> Result<()> {
        self.paused = false;
        if self.cfg.auto_record_games || self.cfg.game_window_capture || self.cfg.game_audio_only {
            if let Some(g) = detect_foreground_game(&self.cfg.always_games, &self.cfg.never_games) {
                self.target_pid.store(g.pid, Ordering::Relaxed);
                self.active_game = Some(g);
                self.last_game_seen = Some(Instant::now());
            } else {
                self.target_pid.store(0, Ordering::Relaxed);
                self.active_game = None;
                self.last_game_seen = None;
            }
        }
        if self.cfg.auto_record_games && self.active_game.is_none() {
            self.stop();
            self.waiting_for_game = true;
            tracing::info!("auto-enregistrement actif : en attente d'un jeu");
            return Ok(());
        }
        self.waiting_for_game = false;
        let target = self.desired_target();
        self.start_with_target(target)
    }

    fn desired_target(&self) -> CaptureTarget {
        if self.cfg.game_window_capture {
            if let Some(g) = &self.active_game {
                if self.window_refused != Some(g.hwnd) {
                    return CaptureTarget::Window(g.hwnd);
                }
            }
        }
        CaptureTarget::Monitor(self.cfg.monitor.clone())
    }

    fn start_with_target(&mut self, target: CaptureTarget) -> Result<()> {
        self.stop();
        let make_cfg = |t: CaptureTarget| VideoConfig {
            fps: self.cfg.fps,
            bitrate: self.cfg.video_bitrate_kbps * 1000,
            height: self.cfg.output_height,
            target: t,
            codec: self.cfg.video_codec,
            upscale: std::env::var_os("CLIPR_ALLOW_UPSCALE").is_some(),
        };
        let ring = self.ring.clone();
        let sess = self.session.clone();
        let started = VideoPipeline::start(make_cfg(target.clone()), move |p| video_sink(&ring, &sess, p));
        let (video, actual_target) = match started {
            Ok(v) => (v, target),
            Err(e) if matches!(target, CaptureTarget::Window(_)) => {
                // Certaines fenêtres protégées/exclusives refusent CreateForWindow :
                // on retombe proprement sur l'écran configuré.
                tracing::warn!("capture de la fenêtre du jeu impossible ({e:#}), repli sur l'écran");
                if let CaptureTarget::Window(h) = target {
                    self.window_refused = Some(h);
                }
                let fallback = CaptureTarget::Monitor(self.cfg.monitor.clone());
                let (ring2, sess2) = (self.ring.clone(), self.session.clone());
                let v = VideoPipeline::start(make_cfg(fallback.clone()), move |p| video_sink(&ring2, &sess2, p))?;
                (v, fallback)
            }
            Err(e) => return Err(e),
        };
        self.active_target = actual_target;
        self.video_info = Some(video.info.clone());
        self.video = Some(video);
        self.start_audio();
        self.paused = false;
        self.waiting_for_game = false;
        Ok(())
    }

    fn start_audio(&mut self) {
        self.audio = None;
        if !(self.cfg.system_audio || self.cfg.microphone) {
            return;
        }
        let ring = self.ring.clone();
        let sess = self.session.clone();
        let cfg = AudioConfig {
            system: self.cfg.system_audio,
            microphone: self.cfg.microphone,
            bitrate: self.cfg.audio_bitrate_kbps * 1000,
            separate_mic: self.cfg.separate_mic_track,
            output_device: self.cfg.audio_output_device.clone(),
            mic_device: self.cfg.mic_device.clone(),
            game_audio_only: self.cfg.game_audio_only,
            extra_audio_apps: self.cfg.extra_audio_apps.clone(),
            mic_ptt_key: self.cfg.mic_ptt_key.clone(),
        };
        match AudioPipeline::start(
            cfg,
            (self.cfg.system_volume, self.cfg.mic_volume, self.cfg.mic_noise_gate),
            self.target_pid.clone(),
            move |p, kind| {
                let tr = match kind {
                    AudioTrackKind::Main => TRACK_AUDIO,
                    AudioTrackKind::GameOnly => TRACK_GAME,
                    AudioTrackKind::MicOnly => TRACK_MIC,
                };
                let loc = sess.lock().ok().and_then(|mut s| s.as_mut().and_then(|spool| spool.push_audio(tr, &p)));
                if let Ok(mut r) = ring.lock() {
                    if let Some(p) = r.route(p, loc) {
                        match kind {
                            AudioTrackKind::Main => r.push_audio(p),
                            AudioTrackKind::GameOnly => r.push_game(p),
                            AudioTrackKind::MicOnly => r.push_mic(p),
                        }
                    }
                }
            },
        ) {
            Ok(a) => self.audio = Some(a),
            // L'audio est secondaire : on enregistre quand même la vidéo.
            Err(e) => tracing::error!("audio indisponible : {e:#}"),
        }
    }

    /// Sondage périodique (~1×/s) : met à jour le PID de jeu pour l'audio par jeu,
    /// gère l'auto-enregistrement et bascule sur la fenêtre du jeu si configuré.
    /// Renvoie `true` si l'état (tooltip/icône) a changé.
    /// Pause du replay pendant que Windows est verrouillé (`pause_when_locked`),
    /// reprise au déverrouillage. Une session complète n'est jamais interrompue,
    /// et une pause manuelle reste en place. Vrai si l'état a changé.
    pub fn tick_lock(&mut self) -> bool {
        if !self.cfg.pause_when_locked && !self.lock_paused {
            return false;
        }
        let locked = crate::sys::desktop_locked();
        match lock_step(locked, self.lock_paused, self.paused, self.is_session_recording(), self.cfg.pause_when_locked) {
            LockStep::Pause => {
                tracing::info!("Windows verrouillé : replay en pause");
                self.lock_paused = self.set_paused(true).is_ok();
                true
            }
            LockStep::Resume => {
                self.lock_paused = false;
                tracing::info!("Windows déverrouillé : reprise du replay");
                if let Err(e) = self.set_paused(false) {
                    tracing::error!("reprise après verrouillage : {e:#}");
                }
                true
            }
            LockStep::Forget => {
                self.lock_paused = false;
                false
            }
            LockStep::Nothing => false,
        }
    }

    pub fn tick_game_detection(&mut self) -> bool {
        if self.paused {
            return false;
        }
        let need_game = self.cfg.auto_record_games
            || self.cfg.game_window_capture
            || self.cfg.game_audio_only
            || self.cfg.auto_session_games;
        if !need_game {
            return false;
        }
        let mut changed = self.tick_auto_session_end();
        if let Some(g) = detect_foreground_game(&self.cfg.always_games, &self.cfg.never_games) {
            let new_game = self.active_game.as_ref().is_none_or(|prev| prev.hwnd != g.hwnd || prev.pid != g.pid);
            self.last_game_seen = Some(Instant::now());
            self.target_pid.store(g.pid, Ordering::Relaxed);
            if new_game {
                tracing::info!(game = %g.name, pid = g.pid, "jeu détecté au premier plan");
            }
            let pid = g.pid;
            if self.is_session_recording() {
                self.session_game = Some(g.name.clone());
                if let Ok(Some(sp)) = self.session.lock().as_deref_mut().map(Option::as_mut) {
                    sp.set_game(&g.name);
                }
            }
            self.active_game = Some(g);
            if self.waiting_for_game || self.video.is_none() {
                let target = self.desired_target();
                if let Err(e) = self.start_with_target(target) {
                    tracing::error!("démarrage auto sur jeu impossible : {e:#}");
                } else {
                    changed = true;
                }
            } else if self.cfg.game_window_capture && !self.is_session_recording() {
                let desired = self.desired_target();
                if desired != self.active_target {
                    if let Err(e) = self.start_with_target(desired) {
                        tracing::error!("bascule capture fenêtre jeu impossible : {e:#}");
                    } else {
                        changed = true;
                    }
                }
            }
            if self.cfg.auto_session_games && !self.is_session_recording() && self.auto_session_pid.is_none() {
                match self.toggle_session_recording() {
                    Ok(_) => {
                        tracing::info!(pid, "session complète démarrée automatiquement pour le jeu");
                        self.auto_session_pid = Some(pid);
                        changed = true;
                    }
                    Err(e) => {
                        tracing::error!("session automatique impossible : {e:#}");
                        // Pas de nouvel essai en boucle pour ce jeu.
                        self.auto_session_pid = Some(pid);
                    }
                }
            }
        } else {
            let expired = self.last_game_seen.is_none_or(|t| t.elapsed() >= GAME_GRACE);
            if expired && (self.active_game.is_some() || self.target_pid.load(Ordering::Relaxed) != 0) {
                if let Some(prev) = self.active_game.take() {
                    tracing::info!(game = %prev.name, "jeu quitté");
                }
                self.last_game_seen = None;
                self.target_pid.store(0, Ordering::Relaxed);
                // Session en cours (manuelle ou automatique) : un Alt-Tab ne la
                // coupe jamais ; seule la fin du processus arrête une auto-session.
                let session_alive = self.is_session_recording();
                if self.cfg.auto_record_games && !session_alive {
                    if self.video.is_some() || !self.waiting_for_game {
                        self.stop();
                        self.waiting_for_game = true;
                        changed = true;
                    }
                } else if !session_alive
                    && self.cfg.game_window_capture
                    && matches!(self.active_target, CaptureTarget::Window(_))
                {
                    let monitor = CaptureTarget::Monitor(self.cfg.monitor.clone());
                    if let Err(e) = self.start_with_target(monitor) {
                        tracing::error!("retour sur capture écran impossible : {e:#}");
                    } else {
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// Pendant une session complète avec `replay_during_session` désactivé,
    /// le replay ne garde plus de copie des paquets : il lit les derniers
    /// instants dans le fichier de la session (localisateurs de 16 octets).
    /// Il repart de la clé suivante à chaque bascule (début et fin de session).
    fn sync_ring_off(&self) {
        let reader = (!self.cfg.replay_during_session)
            .then(|| self.session.lock().ok().and_then(|s| s.as_ref().and_then(|sp| sp.reader())))
            .flatten();
        let off = reader.is_some();
        if self.ring_off.swap(off, Ordering::Relaxed) != off {
            if let Ok(mut r) = self.ring.lock() {
                r.set_spool(reader);
            }
        }
    }

    /// Applique une nouvelle configuration en redémarrant le strict nécessaire
    /// (le buffer vidéo est conservé si seuls l'audio ou la durée changent).
    pub fn apply_config(&mut self, new: Config) -> Result<()> {
        let old = std::mem::replace(&mut self.cfg, new);
        self.sync_ring_off();
        if let Ok(mut r) = self.ring.lock() {
            if old.replay_on_disk != self.cfg.replay_on_disk {
                let dir = self.cfg.replay_on_disk.then(crate::paths::replay_disk_dir);
                match r.set_disk(dir.as_deref()) {
                    Ok(()) => tracing::info!(disk = self.cfg.replay_on_disk, "stockage du replay changé (buffer vidé)"),
                    Err(e) => tracing::error!("replay sur disque indisponible, replay en RAM : {e:#}"),
                }
            }
            r.set_limits(self.cfg.buffer_seconds as i64 * crate::clock::TICKS_PER_SEC, max_ring_bytes(&self.cfg));
        }
        if self.paused {
            return Ok(());
        }
        let video_changed = old.fps != self.cfg.fps
            || old.video_bitrate_kbps != self.cfg.video_bitrate_kbps
            || old.output_height != self.cfg.output_height
            || old.monitor != self.cfg.monitor
            || old.video_codec != self.cfg.video_codec
            || old.auto_record_games != self.cfg.auto_record_games
            || old.game_window_capture != self.cfg.game_window_capture;
        let audio_changed = old.system_audio != self.cfg.system_audio
            || old.microphone != self.cfg.microphone
            || old.audio_bitrate_kbps != self.cfg.audio_bitrate_kbps
            || old.separate_mic_track != self.cfg.separate_mic_track
            || old.audio_output_device != self.cfg.audio_output_device
            || old.mic_device != self.cfg.mic_device
            || old.game_audio_only != self.cfg.game_audio_only
            || old.extra_audio_apps != self.cfg.extra_audio_apps
            || old.mic_ptt_key != self.cfg.mic_ptt_key;
        if video_changed {
            self.start()?;
        } else if audio_changed && !self.waiting_for_game {
            self.start_audio();
        } else if let Some(a) = &self.audio {
            // Volumes : appliqués sans couper la capture.
            a.set_volumes(self.cfg.system_volume, self.cfg.mic_volume, self.cfg.mic_noise_gate);
        }
        Ok(())
    }

    /// Arrête la capture et vide le buffer (libère la mémoire).
    pub fn stop(&mut self) {
        if self.is_session_recording() {
            let _ = self.stop_session_recording();
        }
        self.audio = None;
        self.video = None;
        if let Ok(mut r) = self.ring.lock() {
            r.clear();
        }
    }

    /// Démarre ou arrête l'enregistrement continu (session complète sur disque).
    /// Renvoie `true` si l'enregistrement vient de démarrer, `false` s'il vient d'être arrêté.
    pub fn toggle_session_recording(&mut self) -> Result<bool> {
        if self.is_session_recording() {
            self.stop_session_recording()?;
            Ok(false)
        } else {
            // S'assure que le pipeline vidéo tourne même si on était en pause / attente jeu.
            if self.video.is_none() || self.paused || self.waiting_for_game {
                let target = self.desired_target();
                self.start_with_target(target)?;
            }
            let _ = std::fs::create_dir_all(&self.cfg.output_dir);
            if let Some(free) = crate::sys::free_disk_bytes(&self.cfg.output_dir).filter(|&f| f < SESSION_MIN_FREE) {
                show_toast(
                    self.cfg.overlay_notifications,
                    "Not enough disk space",
                    format!("{:.1} GB free; full recording needs at least 2 GB", free as f64 / 1e9),
                    ToastKind::Error,
                );
                anyhow::bail!("espace disque insuffisant pour une session ({free} octets libres)");
            }
            let mut spool = SessionSpool::create(&self.cfg.output_dir)?;
            if let Some(info) = &self.video_info {
                let vt = VideoTrack { width: info.width, height: info.height, skip: 0, codec: info.codec };
                spool.write_info(&vt, self.session_audio_track().as_ref());
            }
            if let Some(g) = &self.active_game {
                spool.set_game(&g.name);
            }
            if let Ok(mut s) = self.session.lock() {
                *s = Some(spool);
            }
            self.session_started_at = Some(Instant::now());
            self.session_game = self.active_game.as_ref().map(|g| g.name.clone());
            self.sync_ring_off();
            tracing::info!(replay = self.cfg.replay_during_session, "enregistrement de session complète démarré");
            if self.cfg.sound_on_save {
                crate::sys::beep();
            }
            let sub = match &self.active_game {
                Some(g) => format!("Full session recording • {}", g.name.replace('_', " ")),
                None => "Full session recording".to_string(),
            };
            show_toast(self.cfg.overlay_notifications, "Recording started", sub, ToastKind::Success);
            Ok(true)
        }
    }

    fn session_audio_track(&self) -> Option<AudioTrack> {
        self.audio.as_ref().map(|a| AudioTrack {
            sample_rate: crate::audio_mix::RATE as u32,
            channels: crate::audio_mix::CHANNELS as u16,
            asc: AacEncoder::audio_specific_config(),
            priming: 0,
            bitrate: a.cfg.bitrate,
        })
    }

    /// Jeu de la session automatique terminé : la session s'arrête et
    /// s'enregistre. Renvoie `true` si l'état a changé.
    fn tick_auto_session_end(&mut self) -> bool {
        let Some(pid) = self.auto_session_pid else { return false };
        if crate::sys::process_alive(pid) {
            return false;
        }
        self.auto_session_pid = None;
        if !self.is_session_recording() {
            return false;
        }
        tracing::info!(pid, "jeu terminé : fin de la session automatique");
        if let Err(e) = self.stop_session_recording() {
            tracing::error!("fin de session automatique : {e:#}");
        }
        true
    }

    /// Session en cours : s'arrête (et se finalise) tant que le disque peut
    /// encore recevoir le MP4 final, qui occupe à peu près la taille du spool.
    fn check_session_disk(&mut self) {
        if !self.is_session_recording() || self.last_disk_check.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        self.last_disk_check = Some(Instant::now());
        let written = self.session.lock().ok().and_then(|s| s.as_ref().map(|sp| sp.bytes_written())).unwrap_or(0);
        let Some(free) = crate::sys::free_disk_bytes(&self.cfg.output_dir) else { return };
        if !disk_too_low(free, written) {
            return;
        }
        tracing::warn!(free, written, "disque presque plein : session arrêtée pour pouvoir la finaliser");
        crate::sys::beep_error();
        show_toast(self.cfg.overlay_notifications, "Recording stopped", "Disk almost full: saving the session now", ToastKind::Error);
        if let Err(e) = self.stop_session_recording() {
            tracing::error!("arrêt de session : {e:#}");
        }
    }

    fn stop_session_recording(&mut self) -> Result<()> {
        let spool = self.session.lock().ok().and_then(|mut s| s.take());
        self.session_started_at = None;
        self.auto_session_pid = None;
        let session_game = self.session_game.take();
        self.sync_ring_off();
        let Some(spool) = spool else {
            return Ok(());
        };
        let spool_path = spool.finish_at(Some(crate::clock::now_100ns()))?;
        let Some(info) = self.video_info.clone() else {
            let _ = std::fs::remove_file(&spool_path);
            return Ok(());
        };
        let cfg = self.cfg.clone();
        let prefix = session_prefix(
            cfg.name_by_game,
            self.active_game.as_ref().map(|g| g.name.clone()),
            session_game,
            crate::sys::shell::foreground_app_name,
        );
        let audio = self.session_audio_track();
        let spool_for_thread = spool_path.clone();
        let spawn = std::thread::Builder::new().name("clipr-session-mux".into()).spawn(move || {
            let dir = crate::paths::game_dir(&cfg.output_dir, &prefix, cfg.folder_per_game);
            let dir = crate::paths::usable_dir(&dir, &cfg.output_dir).unwrap_or(dir);
            let dst = crate::paths::unique_path(&dir, &crate::paths::clip_file_name(&prefix));
            let vt = VideoTrack { width: info.width, height: info.height, skip: 0, codec: info.codec };
            match crate::session::mux_spool_to_mp4(&spool_for_thread, &dst, &vt, audio.as_ref()) {
                Ok(st) => {
                    tracing::info!(
                        path = %dst.display(),
                        duration_s = st.duration_s,
                        mb = st.bytes as f64 / 1e6,
                        "session complète enregistrée"
                    );
                    if cfg.sound_on_save {
                        crate::sys::beep();
                    }
                    let mut sub = format!("{} • {:.1} MB", toast_duration(st.duration_s), st.bytes as f64 / 1e6);
                    if let Some(note) = dst.parent().and_then(crate::sys::low_disk_note) {
                        sub.push_str(&format!(" • {note}"));
                    }
                    show_toast(cfg.overlay_notifications, "Session saved", sub, ToastKind::Success);
                    crate::retention::enforce(&cfg.output_dir, cfg.max_storage_gb, cfg.max_age_days, &dst);
                }
                Err(e) => {
                    tracing::error!("échec finalisation session : {e:#}");
                    crate::sys::beep_error();
                    show_toast(cfg.overlay_notifications, "Session save failed", crate::sys::write_failure_hint(&cfg.output_dir, &e), ToastKind::Error);
                }
            }
        });
        if let Err(e) = spawn {
            tracing::error!("thread muxage session : {e}");
            let _ = std::fs::remove_file(&spool_path);
        }
        Ok(())
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if paused {
            self.stop();
            self.paused = true;
            self.waiting_for_game = false;
            tracing::info!("enregistrement en pause");
        } else {
            self.start()?;
            tracing::info!("enregistrement repris");
        }
        Ok(())
    }

    /// Redémarre le pipeline s'il s'est arrêté sur erreur (GPU réinitialisé,
    /// veille, changement d'écran…). Tentatives espacées de 5 s, doublées à
    /// chaque échec consécutif jusqu'à 5 min.
    pub fn health_check(&mut self) {
        self.check_session_disk();
        if self.paused || self.waiting_for_game {
            return;
        }
        let video_dead = self.video.as_ref().is_none_or(|v| !v.is_alive());
        if !video_dead && self.video_stalled() {
            tracing::warn!("encodeur vidéo bloqué (aucune image depuis {} s) : pipeline abandonné", STALL.as_secs());
            if let Some(v) = self.video.take() {
                v.abandon();
            }
        }
        let video_dead = self.video.as_ref().is_none_or(|v| !v.is_alive());
        let audio_dead = self.audio.as_ref().is_some_and(|a| !a.is_alive());
        if !(video_dead || audio_dead) {
            if self.failures > 0 && self.last_restart.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
                self.failures = 0;
            }
            return;
        }
        if self.last_restart.is_some_and(|t| t.elapsed() < retry_delay(self.failures)) {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        self.last_restart = Some(Instant::now());
        if video_dead {
            tracing::warn!("pipeline vidéo arrêté : redémarrage complet");
            if let Err(e) = self.start() {
                tracing::error!("redémarrage impossible : {e:#}");
            }
        } else {
            tracing::warn!("pipeline audio arrêté : redémarrage de l'audio");
            self.start_audio();
        }
    }

    /// Vrai si l'encodeur n'a plus produit d'image depuis `STALL` alors qu'il
    /// en produisait (cadence fixe : même un écran figé donne des images
    /// dupliquées). Un trou entre deux contrôles (veille, boucle principale
    /// occupée) remet la référence à zéro au lieu de compter comme un blocage.
    fn video_stalled(&mut self) -> bool {
        let Some(v) = self.video.as_ref() else {
            self.video_progress = None;
            return false;
        };
        let (next, stalled) = stall_step(self.video_progress, v.encoded(), Instant::now());
        self.video_progress = next;
        stalled
    }

    /// Capture d'écran PNG de la prochaine image, à côté des clips.
    pub fn screenshot(&self) {
        let Some(v) = self.video.as_ref().filter(|_| !self.paused) else {
            tracing::warn!("capture d'écran impossible : enregistrement arrêté");
            crate::sys::beep_error();
            show_toast(self.cfg.overlay_notifications, "Screenshot unavailable", "Recorder is idle", ToastKind::Error);
            return;
        };
        let prefix = self
            .cfg
            .name_by_game
            .then(crate::sys::shell::foreground_app_name)
            .flatten()
            .unwrap_or_else(|| "Clipr".into());
        let want = crate::paths::game_dir(&self.cfg.output_dir, &prefix, self.cfg.folder_per_game);
        let dir = match crate::paths::usable_dir(&want, &crate::paths::default_output_dir()) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("dossier des clips : {e}");
                crate::sys::beep_error();
                show_toast(self.cfg.overlay_notifications, "Screenshot failed", "Clips folder is unavailable", ToastKind::Error);
                return;
            }
        };
        let name = crate::paths::clip_file_name(&prefix).replace(".mp4", &format!(".{}", self.cfg.screenshot_format.ext()));
        let shot = crate::paths::unique_path(&dir, &name);
        if dir != want {
            if let Ok(app) = crate::paths::app_dir() {
                crate::paths::note_fallback_save(&app, &shot);
            }
        }
        if !v.screenshot(shot, self.cfg.sound_on_save, self.cfg.overlay_notifications, self.cfg.copy_screenshots) {
            tracing::warn!("capture d'écran : aucune image reçue pour l'instant");
            crate::sys::beep_error();
            show_toast(self.cfg.overlay_notifications, "Screenshot failed", "No frame yet", ToastKind::Error);
        }
    }

    /// Raccourci « repère » : chapitre à l'instant dans la session en cours.
    pub fn bookmark(&self) {
        let title = self.session.lock().ok().and_then(|mut s| s.as_mut().map(|sp| sp.mark(BOOKMARK_LOOKBACK, crate::session::MarkKind::Bookmark)));
        match title {
            Some(Some(title)) => {
                tracing::info!(%title, "repère posé dans la session");
                if self.cfg.sound_on_save {
                    crate::sys::beep();
                }
                show_toast(self.cfg.overlay_notifications, "Bookmarked", format!("Session chapter “{title}”"), ToastKind::Success);
            }
            // Pas encore d'image dans la session, ou écriture du spool en échec.
            Some(None) => show_toast(self.cfg.overlay_notifications, "Bookmark not added", "Session not ready yet", ToastKind::Error),
            None => {
                crate::sys::beep_error();
                show_toast(self.cfg.overlay_notifications, "No session recording", "Bookmarks mark full recordings", ToastKind::Error);
            }
        }
    }

    /// Copie instantanée du buffer puis muxage dans un thread séparé : la
    /// capture n'est jamais bloquée plus que le temps de cloner les `Arc`.
    pub fn save_clip(&self) {
        self.save_clip_last(None);
    }

    /// Clip court : seulement les `short_clip_seconds` dernières secondes.
    pub fn save_short_clip(&self) {
        self.save_clip_last(Some(Duration::from_secs(self.cfg.short_clip_seconds.into())));
    }

    fn save_clip_last(&self, last: Option<Duration>) {
        // Hotkey martelé ou disque lent : chaque sauvegarde en cours garde son
        // snapshot (les paquets restent vivants pendant que le ring avance).
        // La place est réservée avant le snapshot ; au-delà, on refuse.
        static SAVES: crate::inflight::Slots = crate::inflight::Slots::new(2);
        let Some(slot) = SAVES.try_take() else {
            tracing::warn!("sauvegarde ignorée : {} déjà en cours d'écriture", SAVES.max());
            crate::sys::beep_error();
            show_toast(self.cfg.overlay_notifications, "Clip already saving", "Try again in a moment", ToastKind::Error);
            return;
        };
        let t0 = Instant::now();
        let (ring, session, ring_off) = (self.ring.clone(), self.session.clone(), self.ring_off.clone());
        // Snapshot à l'appui : le début du clip ne dépend pas du post-roll.
        let Some(mut snap) = grab_snapshot(&ring, &session, &ring_off) else { return };
        let snap_us = t0.elapsed().as_micros();
        let post = Duration::from_secs(self.cfg.clip_after_seconds.into());
        let Some(info) = self.video_info.clone() else {
            tracing::warn!("aucun pipeline vidéo : rien à sauvegarder");
            crate::sys::beep_error();
            show_toast(self.cfg.overlay_notifications, "Clip unavailable", "Recorder is idle", ToastKind::Error);
            return;
        };
        let cfg = self.cfg.clone();
        let prefix = cfg
            .name_by_game
            .then(|| self.active_game.as_ref().map(|g| g.name.clone()).or_else(crate::sys::shell::foreground_app_name))
            .flatten()
            .unwrap_or_else(|| "Clipr".into());
        let audio = self.audio.as_ref().map(|a| AudioTrack {
            sample_rate: crate::audio_mix::RATE as u32,
            channels: crate::audio_mix::CHANNELS as u16,
            asc: AacEncoder::audio_specific_config(),
            priming: 0,
            bitrate: a.cfg.bitrate,
        });
        if !post.is_zero() {
            show_toast(cfg.overlay_notifications, "Saving clip…", format!("Recording {} more seconds", post.as_secs()), ToastKind::Success);
        }
        let spawn = std::thread::Builder::new().name("clipr-mux".into()).spawn(move || {
            let _slot = slot;
            // Post-roll : on laisse filer puis on ajoute les paquets arrivés depuis.
            if !post.is_zero() {
                std::thread::sleep(post);
                if let Some(later) = grab_snapshot(&ring, &session, &ring_off) {
                    snap.extend_with(later);
                }
            }
            if let Some(d) = last {
                snap.keep_last((d + post).as_nanos() as i64 / 100);
            }
            if snap.video.is_empty() {
                crate::sys::beep_error();
                show_toast(cfg.overlay_notifications, "Clip failed", "Recording stopped before the clip ended", ToastKind::Error);
                return;
            }
            // Session en cours : repère (chapitre) au début de ce clip.
            let mut chapter = None;
            if let (Some(first), Some(last)) = (snap.video.first(), snap.video.last()) {
                let span = last.pts - first.pts;
                if let Ok(Some(sp)) = session.lock().as_deref_mut().map(Option::as_mut) {
                    chapter = sp.mark(span, crate::session::MarkKind::Clip);
                }
            }
            // Écran figé (cadence variable) : la dernière image peut dater de
            // `KEEPALIVE` ; elle reste affichée jusqu'à l'instant de la sauvegarde.
            if let Some(last) = snap.video.last_mut() {
                let shown = (crate::clock::now_100ns() - last.pts).min(crate::sys::video::KEEPALIVE);
                last.duration = last.duration.max(shown);
            }
            // Replay sur disque : le muxage relit les paquets un à un (hors verrou du ring).
            match write_clip(&cfg, &snap, &info, audio.as_ref(), &prefix) {
                Ok((path, duration_s)) => {
                    tracing::info!(path = %path.display(), snapshot_us = snap_us, total_ms = t0.elapsed().as_millis(), "clip enregistré");
                    if cfg.sound_on_save {
                        crate::sys::beep();
                    }
                    let mut sub = format!("{:.0} s • {}", duration_s.round(), prefix);
                    if let Some(title) = chapter {
                        sub.push_str(&format!(" • chapter “{title}”"));
                    }
                    if !path.starts_with(&cfg.output_dir) {
                        sub.push_str(r" • clips folder unavailable, saved to Videos\Clipr");
                    }
                    if let Some(note) = path.parent().and_then(crate::sys::low_disk_note) {
                        sub.push_str(&format!(" • {note}"));
                    }
                    show_toast(cfg.overlay_notifications, "Clip saved", sub, ToastKind::Success);
                    crate::retention::enforce(&cfg.output_dir, cfg.max_storage_gb, cfg.max_age_days, &path);
                }
                Err(e) => {
                    tracing::error!("échec de l'enregistrement du clip : {e:#}");
                    crate::sys::beep_error();
                    show_toast(cfg.overlay_notifications, "Clip failed", crate::sys::write_failure_hint(&cfg.output_dir, &e), ToastKind::Error);
                }
            }
        });
        if let Err(e) = spawn {
            tracing::error!("thread de muxage : {e}");
        }
    }
}

/// Copie instantanée du replay. Replay lu dans la session : ses derniers
/// paquets peuvent encore être dans le tampon d'écriture du spool, vidé ici.
fn grab_snapshot(ring: &Mutex<Ring>, session: &Mutex<Option<SessionSpool>>, ring_off: &AtomicBool) -> Option<Snapshot> {
    let snap = ring.lock().ok()?.snapshot();
    if ring_off.load(Ordering::Relaxed) {
        if let Some(Err(e)) = session.lock().ok().and_then(|mut s| s.as_mut().map(|sp| sp.flush())) {
            tracing::warn!("spool de session : {e}");
        }
    }
    Some(snap)
}

/// Paquet vidéo encodé : écrit dans la session complète si elle tourne, puis
/// poussé dans le replay (son localisateur dans la session en mode session seule).
fn video_sink(ring: &Mutex<Ring>, sess: &Mutex<Option<SessionSpool>>, p: crate::packet::Packet) {
    let loc = sess.lock().ok().and_then(|mut s| s.as_mut().and_then(|spool| spool.push_video(&p)));
    if let Ok(mut r) = ring.lock() {
        if let Some(p) = r.route(p, loc) {
            r.push_video(p);
        }
    }
}

/// Sans nouvelle image encodée pendant ce délai, l'encodeur est jugé bloqué.
const STALL: Duration = Duration::from_secs(10);

type Progress = Option<(u64, Instant, Instant)>;

/// Une étape de surveillance : `n` images encodées à `now`. Renvoie le nouvel
/// état et vrai si aucune image n'est sortie depuis `STALL` (contrôles
/// rapprochés de moins de 2 s, et au moins une image déjà encodée).
fn stall_step(prev: Progress, n: u64, now: Instant) -> (Progress, bool) {
    match prev {
        Some((last, changed, checked)) if n == last && n > 0 && now - checked < Duration::from_secs(2) => {
            if now - changed >= STALL {
                (None, true)
            } else {
                (Some((n, changed, now)), false)
            }
        }
        _ => (Some((n, now, now)), false),
    }
}

/// Délai avant la tentative suivante après `failures` échecs consécutifs.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((5u64 << failures.saturating_sub(1).min(6)).min(300))
}

pub fn write_clip(
    cfg: &Config,
    snap: &Snapshot,
    info: &VideoInfo,
    audio: Option<&AudioTrack>,
    prefix: &str,
) -> Result<(std::path::PathBuf, f64)> {
    let want = crate::paths::game_dir(&cfg.output_dir, prefix, cfg.folder_per_game);
    let dir = crate::paths::usable_dir(&want, &crate::paths::default_output_dir())?;
    let path = crate::paths::unique_path(&dir, &crate::paths::clip_file_name(prefix));
    if dir != want {
        if let Ok(app) = crate::paths::app_dir() {
            crate::paths::note_fallback_save(&app, &path);
        }
    }
    let stats = mp4::write_mp4(
        &path,
        snap,
        &VideoTrack { width: info.width, height: info.height, skip: 0, codec: info.codec },
        audio,
    )?;
    tracing::info!(
        frames = stats.video_frames,
        audio_frames = stats.audio_frames,
        duration_s = stats.duration_s,
        mb = stats.bytes as f64 / 1e6,
        "MP4 écrit"
    );
    Ok((path, stats.duration_s))
}

#[derive(Debug, PartialEq)]
enum LockStep {
    Pause,
    Resume,
    /// Reprise manuelle pendant le verrouillage : on ne gère plus cette pause.
    Forget,
    Nothing,
}

fn lock_step(locked: bool, lock_paused: bool, paused: bool, session: bool, enabled: bool) -> LockStep {
    match (locked, lock_paused) {
        (true, false) if enabled && !paused && !session => LockStep::Pause,
        (false, true) if paused => LockStep::Resume,
        (_, true) if !paused => LockStep::Forget,
        (false, true) => LockStep::Forget,
        _ => LockStep::Nothing,
    }
}

/// Durée d'une session dans une notification : `00:59`, `12:05`, `1:02:03`
/// (arrondie à la seconde d'un bloc : 59,6 s donne `01:00`, pas `00:60`).
pub fn toast_duration(secs: f64) -> String {
    let t = secs.max(0.0).round() as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{:02}:{:02}", t / 60, t % 60)
    }
}

/// Infobulle pendant une session : « REC 1:02:03 • 1.2 GB • Jeu ».
fn session_status(secs: u64, bytes: u64, game: Option<&str>) -> String {
    let mut s = format!("REC {}:{:02}:{:02} • ", secs / 3600, secs / 60 % 60, secs % 60);
    if bytes >= 1_000_000_000 {
        s.push_str(&format!("{:.1} GB", bytes as f64 / 1e9));
    } else {
        s.push_str(&format!("{} MB", bytes / 1_000_000));
    }
    if let Some(g) = game {
        s.push_str(&format!(" • {g}"));
    }
    s
}

/// Préfixe du fichier de session : jeu au premier plan à l'arrêt, sinon le
/// dernier jeu vu pendant la session, sinon l'appli au premier plan.
fn session_prefix(
    by_game: bool,
    active: Option<String>,
    seen: Option<String>,
    foreground: impl FnOnce() -> Option<String>,
) -> String {
    let base = by_game.then(|| active.or(seen).or_else(foreground)).flatten();
    format!("{}_Session", base.as_deref().unwrap_or("Clipr"))
}

/// Un repère commence un peu avant l'appui : on le pose juste après l'action.
const BOOKMARK_LOOKBACK: i64 = 10 * crate::clock::TICKS_PER_SEC;

/// Espace libre minimal pour démarrer une session complète.
const SESSION_MIN_FREE: u64 = 2_000_000_000;
/// Marge gardée en plus du MP4 final (système, autres écritures).
const SESSION_DISK_MARGIN: u64 = 512 << 20;

/// Le MP4 final (≈ taille du spool) ne tiendrait bientôt plus.
fn disk_too_low(free: u64, spool_bytes: u64) -> bool {
    free < spool_bytes.saturating_add(SESSION_DISK_MARGIN)
}

#[cfg(test)]
mod tests {

    #[test]
    fn lock_pause_rules() {
        use super::{lock_step, LockStep::*};
        assert_eq!(lock_step(true, false, false, false, true), Pause);
        assert_eq!(lock_step(true, false, false, true, true), Nothing, "session complète : jamais en pause");
        assert_eq!(lock_step(true, false, true, false, true), Nothing, "déjà en pause (manuelle)");
        assert_eq!(lock_step(true, false, false, false, false), Nothing, "option désactivée");
        assert_eq!(lock_step(false, true, true, false, true), Resume);
        assert_eq!(lock_step(false, true, true, false, false), Resume, "option coupée pendant le verrouillage");
        assert_eq!(lock_step(true, true, false, false, true), Forget, "reprise manuelle");
        assert_eq!(lock_step(false, false, true, false, true), Nothing, "pause manuelle conservée");
    }

    #[test]
    fn toast_duration_rounds_as_a_whole() {
        assert_eq!(super::toast_duration(59.6), "01:00");
        assert_eq!(super::toast_duration(725.2), "12:05");
        assert_eq!(super::toast_duration(3723.0), "1:02:03");
        assert_eq!(super::toast_duration(-1.0), "00:00");
    }

    #[test]
    fn session_tooltip_shows_time_size_and_game() {
        assert_eq!(super::session_status(5, 3_400_000, None), "REC 0:00:05 • 3 MB");
        assert_eq!(super::session_status(3723, 1_250_000_000, Some("VALORANT")), "REC 1:02:03 • 1.2 GB • VALORANT");
    }
    #[test]
    fn session_named_after_its_game() {
        use super::session_prefix as p;
        let s = |v: &str| Some(v.to_string());
        assert_eq!(p(true, s("VALORANT"), s("CS2"), || s("explorer")), "VALORANT_Session");
        assert_eq!(p(true, None, s("CS2"), || s("explorer")), "CS2_Session", "jeu fermé avant l'arrêt");
        assert_eq!(p(true, None, None, || s("explorer")), "explorer_Session");
        assert_eq!(p(false, s("VALORANT"), None, || panic!("pas consulté")), "Clipr_Session");
    }

    #[test]
    fn session_stops_while_final_mux_still_fits() {
        use super::disk_too_low;
        assert!(!disk_too_low(50 << 30, 10 << 30));
        assert!(disk_too_low(10 << 30, 10 << 30), "MP4 final + marge > libre");
        assert!(disk_too_low(100 << 20, 0));
        assert!(!disk_too_low(u64::MAX, u64::MAX - 1));
    }

    #[test]
    fn auto_session_ends_with_its_game_only() {
        let dir = crate::paths::test_output_dir().join(format!("auto-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::config::Config { auto_session_games: true, output_dir: dir.clone(), ..Default::default() };
        let mut r = super::Recorder::new(cfg);
        *r.session.lock().unwrap() = Some(crate::session::SessionSpool::create(&dir).unwrap());
        // Jeu encore en vie (ce processus) : la session continue.
        r.auto_session_pid = Some(std::process::id());
        assert!(!r.tick_auto_session_end());
        assert!(r.is_session_recording());
        // Jeu terminé : la session s'arrête et la place est libérée pour le suivant.
        r.auto_session_pid = Some(99_999_999);
        assert!(r.tick_auto_session_end());
        let stopped = !r.is_session_recording() && r.auto_session_pid.is_none();
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(stopped);
    }

    #[test]
    fn session_only_mode_turns_replay_off_and_back_on() {
        use std::sync::atomic::Ordering;
        let dir = crate::paths::test_output_dir().join(format!("ring-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::config::Config { replay_during_session: false, output_dir: dir.clone(), ..Default::default() };
        let mut r = super::Recorder::new(cfg);
        r.sync_ring_off();
        assert!(!r.ring_off.load(Ordering::Relaxed), "pas de session : replay actif");
        *r.session.lock().unwrap() = Some(crate::session::SessionSpool::create(&dir).unwrap());
        r.sync_ring_off();
        assert!(r.ring_off.load(Ordering::Relaxed), "session sans replay séparé");
        assert!(r.ring.lock().unwrap().is_spool(), "replay lu dans le spool de la session");
        // Paquets de la session : le replay n'en garde que des localisateurs,
        // relus à la sauvegarde après vidage du tampon d'écriture.
        let pk = |i: i64, n: usize| crate::packet::Packet {
            data: std::sync::Arc::from(vec![(i % 200) as u8 + 1; n]),
            pts: i * 333_333,
            duration: 333_333,
            key: i % 30 == 0,
        };
        for i in 0..60 {
            super::video_sink(&r.ring, &r.session, pk(i, 4000));
        }
        let snap = r.ring.lock().unwrap().snapshot();
        assert_eq!(snap.video.len(), 60);
        assert!(snap.video.iter().all(|p| p.data.len() == 16));
        r.session.lock().unwrap().as_mut().unwrap().flush().unwrap();
        for (i, p) in snap.video.iter().enumerate() {
            assert_eq!(snap.bytes(p).unwrap(), pk(i as i64, 4000).data);
        }
        let mut c = r.cfg.clone();
        c.replay_during_session = true;
        r.cfg = c;
        r.sync_ring_off();
        assert!(!r.ring_off.load(Ordering::Relaxed), "option réactivée en cours de session");
        assert!(!r.ring.lock().unwrap().is_spool());
        // Session finie et spool supprimé pendant qu'une sauvegarde le lit encore.
        let spool = r.session.lock().unwrap().take().unwrap();
        std::fs::remove_file(spool.finish().unwrap()).expect("spool supprimable malgré la lecture en cours");
        assert_eq!(snap.bytes(&snap.video[59]).unwrap(), pk(59, 4000).data);
        drop(snap);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn stall_needs_steady_checks_without_progress() {
        use super::{stall_step, Duration, Instant, STALL};
        let t = Instant::now();
        let ms = |m: u64| t + Duration::from_millis(m);
        // Pas encore d'image encodée : jamais « bloqué ».
        let mut st = None;
        for i in 0..100 {
            let (s, b) = stall_step(st, 0, ms(i * 250));
            assert!(!b);
            st = s;
        }
        // Progression puis arrêt : bloqué après STALL de contrôles rapprochés.
        let (mut st, _) = stall_step(None, 5, t);
        let mut fired = None;
        for i in 1..=60 {
            let (s, b) = stall_step(st, 5, ms(i * 250));
            st = s;
            if b {
                fired = Some(i * 250);
                break;
            }
        }
        assert_eq!(fired, Some(STALL.as_millis() as u64));
        // Un trou (veille) entre deux contrôles remet la référence à zéro.
        let (st, _) = stall_step(None, 7, t);
        let (st, b) = stall_step(st, 7, t + STALL + Duration::from_secs(5));
        assert!(!b);
        let (_, b) = stall_step(st, 7, t + STALL + Duration::from_secs(6));
        assert!(!b);
    }
    #[test]
    fn refused_game_window_is_not_retried() {
        let cfg = crate::config::Config { game_window_capture: true, ..Default::default() };
        let mut r = super::Recorder::new(cfg);
        let game = |hwnd| crate::sys::game::ActiveGame { hwnd, pid: 1, name: "g".into() };
        r.active_game = Some(game(42));
        assert!(matches!(r.desired_target(), super::CaptureTarget::Window(42)));
        r.window_refused = Some(42);
        assert!(matches!(r.desired_target(), super::CaptureTarget::Monitor(_)), "même fenêtre : écran");
        r.active_game = Some(game(43));
        assert!(matches!(r.desired_target(), super::CaptureTarget::Window(43)), "nouvelle fenêtre : retentée");
    }

    use super::retry_delay;
    use std::time::Duration;

    #[test]
    fn backoff_doubles_up_to_five_minutes() {
        let d: Vec<u64> = (0..9).map(|f| retry_delay(f).as_secs()).collect();
        assert_eq!(d, [5, 5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(300));
    }
}
