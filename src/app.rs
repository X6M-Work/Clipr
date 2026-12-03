//! Orchestration : pipelines de capture → ring buffer → sauvegarde MP4.

use std::sync::atomic::{AtomicU32, Ordering};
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

/// Plafond mémoire du buffer : 2× le volume théorique (débit max = 1,5×).
fn max_ring_bytes(cfg: &Config) -> usize {
    let bits = (cfg.video_bitrate_kbps as u64 + cfg.audio_bitrate_kbps as u64) * 1000 * cfg.buffer_seconds as u64;
    (bits / 8 * 2) as usize
}

pub struct Recorder {
    cfg: Config,
    ring: Arc<Mutex<Ring>>,
    /// Enregistrement continu sur disque (session complète), actif à la demande.
    session: Arc<Mutex<Option<SessionSpool>>>,
    session_started_at: Option<Instant>,
    video: Option<VideoPipeline>,
    video_info: Option<VideoInfo>,
    audio: Option<AudioPipeline>,
    paused: bool,
    /// En attente d'un jeu (quand `auto_record_games` est actif).
    waiting_for_game: bool,
    /// Jeu actuellement suivi (même brièvement en arrière-plan pendant `GAME_GRACE`).
    active_game: Option<ActiveGame>,
    last_game_seen: Option<Instant>,
    /// Cible vidéo actuellement ouverte.
    active_target: CaptureTarget,
    /// PID partagé avec le thread audio pour le WASAPI Process Loopback.
    target_pid: Arc<AtomicU32>,
    last_restart: Option<Instant>,
    /// Échecs consécutifs : espace les tentatives (5 s, 10 s, 20 s… 5 min).
    failures: u32,
}

impl Recorder {
    pub fn new(cfg: Config) -> Self {
        let ring = Ring::new(cfg.buffer_seconds as i64 * crate::clock::TICKS_PER_SEC, max_ring_bytes(&cfg));
        let active_target = CaptureTarget::Monitor(cfg.monitor.clone());
        Self {
            cfg,
            ring: Arc::new(Mutex::new(ring)),
            session: Arc::new(Mutex::new(None)),
            session_started_at: None,
            video: None,
            video_info: None,
            audio: None,
            paused: false,
            waiting_for_game: false,
            active_game: None,
            last_game_seen: None,
            active_target,
            target_pid: Arc::new(AtomicU32::new(0)),
            last_restart: None,
            failures: 0,
        }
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
            return format!("REC {:02}:{:02}", secs / 60, secs % 60);
        }
        if self.paused {
            return "paused".into();
        }
        if self.waiting_for_game {
            return "waiting for game".into();
        }
        match &self.video_info {
            Some(v) if self.video.is_some() => {
                let game_suffix = match (&self.active_target, &self.active_game) {
                    (CaptureTarget::Window(_), Some(g)) => format!(" • {}", g.name),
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
            if let Some(g) = detect_foreground_game() {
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
                return CaptureTarget::Window(g.hwnd);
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
        let started = VideoPipeline::start(make_cfg(target.clone()), move |p| {
            if let Ok(mut s) = sess.lock() {
                if let Some(spool) = s.as_mut() {
                    spool.push_video(&p);
                }
            }
            if let Ok(mut r) = ring.lock() {
                r.push_video(p);
            }
        });
        let (video, actual_target) = match started {
            Ok(v) => (v, target),
            Err(e) if matches!(target, CaptureTarget::Window(_)) => {
                // Certaines fenêtres protégées/exclusives refusent CreateForWindow :
                // on retombe proprement sur l'écran configuré.
                tracing::warn!("capture de la fenêtre du jeu impossible ({e:#}), repli sur l'écran");
                let fallback = CaptureTarget::Monitor(self.cfg.monitor.clone());
                let ring2 = self.ring.clone();
                let sess2 = self.session.clone();
                let v = VideoPipeline::start(make_cfg(fallback.clone()), move |p| {
                    if let Ok(mut s) = sess2.lock() {
                        if let Some(spool) = s.as_mut() {
                            spool.push_video(&p);
                        }
                    }
                    if let Ok(mut r) = ring2.lock() {
                        r.push_video(p);
                    }
                })?;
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
                if let Ok(mut s) = sess.lock() {
                    if let Some(spool) = s.as_mut() {
                        let tr = match kind {
                            AudioTrackKind::Main => TRACK_AUDIO,
                            AudioTrackKind::GameOnly => TRACK_GAME,
                            AudioTrackKind::MicOnly => TRACK_MIC,
                        };
                        spool.push_audio(tr, &p);
                    }
                }
                if let Ok(mut r) = ring.lock() {
                    match kind {
                        AudioTrackKind::Main => r.push_audio(p),
                        AudioTrackKind::GameOnly => r.push_game(p),
                        AudioTrackKind::MicOnly => r.push_mic(p),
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
    pub fn tick_game_detection(&mut self) -> bool {
        if self.paused {
            return false;
        }
        let need_game = self.cfg.auto_record_games || self.cfg.game_window_capture || self.cfg.game_audio_only;
        if !need_game {
            return false;
        }
        let mut changed = false;
        if let Some(g) = detect_foreground_game() {
            let new_game = self.active_game.as_ref().is_none_or(|prev| prev.hwnd != g.hwnd || prev.pid != g.pid);
            self.last_game_seen = Some(Instant::now());
            self.target_pid.store(g.pid, Ordering::Relaxed);
            if new_game {
                tracing::info!(game = %g.name, pid = g.pid, "jeu détecté au premier plan");
            }
            self.active_game = Some(g);
            if self.waiting_for_game || self.video.is_none() {
                let target = self.desired_target();
                if let Err(e) = self.start_with_target(target) {
                    tracing::error!("démarrage auto sur jeu impossible : {e:#}");
                } else {
                    changed = true;
                }
            } else if self.cfg.game_window_capture {
                let desired = self.desired_target();
                if desired != self.active_target {
                    if let Err(e) = self.start_with_target(desired) {
                        tracing::error!("bascule capture fenêtre jeu impossible : {e:#}");
                    } else {
                        changed = true;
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
                if self.cfg.auto_record_games {
                    if self.video.is_some() || !self.waiting_for_game {
                        self.stop();
                        self.waiting_for_game = true;
                        changed = true;
                    }
                } else if self.cfg.game_window_capture && matches!(self.active_target, CaptureTarget::Window(_)) {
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

    /// Applique une nouvelle configuration en redémarrant le strict nécessaire
    /// (le buffer vidéo est conservé si seuls l'audio ou la durée changent).
    pub fn apply_config(&mut self, new: Config) -> Result<()> {
        let old = std::mem::replace(&mut self.cfg, new);
        if let Ok(mut r) = self.ring.lock() {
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
            let spool = SessionSpool::create(&self.cfg.output_dir)?;
            if let Ok(mut s) = self.session.lock() {
                *s = Some(spool);
            }
            self.session_started_at = Some(Instant::now());
            tracing::info!("enregistrement de session complète démarré");
            if self.cfg.sound_on_save {
                crate::sys::beep();
            }
            show_toast(self.cfg.overlay_notifications, "Recording started", "Full session recording", ToastKind::Success);
            Ok(true)
        }
    }

    fn stop_session_recording(&mut self) -> Result<()> {
        let spool = self.session.lock().ok().and_then(|mut s| s.take());
        self.session_started_at = None;
        let Some(spool) = spool else {
            return Ok(());
        };
        let spool_path = spool.finish()?;
        let Some(info) = self.video_info.clone() else {
            let _ = std::fs::remove_file(&spool_path);
            return Ok(());
        };
        let cfg = self.cfg.clone();
        let base_prefix = cfg
            .name_by_game
            .then(|| self.active_game.as_ref().map(|g| g.name.clone()).or_else(crate::sys::shell::foreground_app_name))
            .flatten()
            .unwrap_or_else(|| "Clipr".into());
        let prefix = format!("{base_prefix}_Session");
        let audio = self.audio.as_ref().map(|a| AudioTrack {
            sample_rate: crate::audio_mix::RATE as u32,
            channels: crate::audio_mix::CHANNELS as u16,
            asc: AacEncoder::audio_specific_config(),
            priming: 0,
            bitrate: a.cfg.bitrate,
        });
        let spool_for_thread = spool_path.clone();
        let spawn = std::thread::Builder::new().name("clipr-session-mux".into()).spawn(move || {
            let _ = std::fs::create_dir_all(&cfg.output_dir);
            let dst = unique_path(&cfg.output_dir, &crate::paths::clip_file_name(&prefix));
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
                    let mins = (st.duration_s / 60.0).floor() as u64;
                    let secs = (st.duration_s % 60.0).round() as u64;
                    let sub = format!("{mins:02}:{secs:02} • {:.1} MB", st.bytes as f64 / 1e6);
                    show_toast(cfg.overlay_notifications, "Session saved", sub, ToastKind::Success);
                    crate::retention::enforce(&cfg.output_dir, cfg.max_storage_gb, &dst);
                }
                Err(e) => {
                    tracing::error!("échec finalisation session : {e:#}");
                    crate::sys::beep_error();
                    show_toast(cfg.overlay_notifications, "Session save failed", "", ToastKind::Error);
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
        if self.paused || self.waiting_for_game {
            return;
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
        if let Err(e) = std::fs::create_dir_all(&self.cfg.output_dir) {
            tracing::error!("dossier des clips : {e}");
            crate::sys::beep_error();
            return;
        }
        let name = crate::paths::clip_file_name(&prefix).replace(".mp4", ".png");
        if !v.screenshot(unique_path(&self.cfg.output_dir, &name), self.cfg.sound_on_save, self.cfg.overlay_notifications) {
            tracing::warn!("capture d'écran : aucune image reçue pour l'instant");
            crate::sys::beep_error();
            show_toast(self.cfg.overlay_notifications, "Screenshot failed", "No frame yet", ToastKind::Error);
        }
    }

    /// Copie instantanée du buffer puis muxage dans un thread séparé : la
    /// capture n'est jamais bloquée plus que le temps de cloner les `Arc`.
    pub fn save_clip(&self) {
        let t0 = Instant::now();
        let snap = match self.ring.lock() {
            Ok(r) => r.snapshot(),
            Err(_) => return,
        };
        let snap_us = t0.elapsed().as_micros();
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
        let spawn = std::thread::Builder::new().name("clipr-mux".into()).spawn(move || {
            match write_clip(&cfg, &snap, &info, audio.as_ref(), &prefix) {
                Ok((path, duration_s)) => {
                    tracing::info!(path = %path.display(), snapshot_us = snap_us, total_ms = t0.elapsed().as_millis(), "clip enregistré");
                    if cfg.sound_on_save {
                        crate::sys::beep();
                    }
                    let sub = format!("{:.0} s • {}", duration_s.round(), prefix);
                    show_toast(cfg.overlay_notifications, "Clip saved", sub, ToastKind::Success);
                    crate::retention::enforce(&cfg.output_dir, cfg.max_storage_gb, &path);
                }
                Err(e) => {
                    tracing::error!("échec de l'enregistrement du clip : {e:#}");
                    crate::sys::beep_error();
                    show_toast(cfg.overlay_notifications, "Clip failed", "", ToastKind::Error);
                }
            }
        });
        if let Err(e) = spawn {
            tracing::error!("thread de muxage : {e}");
        }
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
    std::fs::create_dir_all(&cfg.output_dir)?;
    let path = unique_path(&cfg.output_dir, &crate::paths::clip_file_name(prefix));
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

/// Ajoute _2, _3… si un clip du même nom existe déjà (deux clips dans la même seconde).
fn unique_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "mp4"));
    (2..1000)
        .map(|i| dir.join(format!("{stem}_{i}.{ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::retry_delay;
    use std::time::Duration;

    #[test]
    fn backoff_doubles_up_to_five_minutes() {
        let d: Vec<u64> = (0..9).map(|f| retry_delay(f).as_secs()).collect();
        assert_eq!(d, [5, 5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(300));
    }
}
