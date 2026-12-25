//! Pipeline audio : WASAPI (loopback ou process loopback + micro optionnel) → mixeur → AAC → paquets.
//!
//! Un seul thread `clipr-audio`, réveillé toutes les 20 ms.
//! - Supporte Push-to-Talk (avec queue de maintien de 250 ms pour ne pas couper les fins de mots).
//! - Lorsque `separate_mic` est actif avec jeu + micro, produit 3 pistes synchrones :
//!   `Main` (mix jeu + micro, lue par défaut partout), `GameOnly` (jeu seul, permet de
//!   retirer sa voix sans réencodage) et `MicOnly` (micro seul).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::aac::AacEncoder;
use super::com::ComGuard;
use super::timer::HiResTimer;
use super::wasapi::{default_device_id, AudioSource, SourceKind};
use crate::audio_mix::{index_to_ticks, ticks_to_index, MixBuf, RATE};
use crate::clock::now_100ns;
use crate::packet::Packet;

/// Retard de finalisation : un paquet WASAPI arrivé jusqu'à 80 ms après son
/// horodatage est encore mixé à sa place.
const LATENCY_FRAMES: i64 = RATE * 80 / 1000;

/// Période de réveil du thread audio (100 ns) : 20 ms, soit 50 réveils/s.
const POLL_100NS: i64 = 200_000;
/// Maintien après relâchement de la touche Push-to-Talk (évite de couper la fin d'un mot).
const PTT_RELEASE_TAIL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioTrackKind {
    Main,
    GameOnly,
    MicOnly,
}

#[derive(Clone, Debug)]
pub struct AudioConfig {
    pub system: bool,
    pub microphone: bool,
    pub bitrate: u32,
    /// Ajoute les pistes séparées « jeu seul » et « micro seul » en plus du mixage.
    pub separate_mic: bool,
    /// ID WASAPI du périphérique de sortie (vide = défaut).
    pub output_device: String,
    /// ID WASAPI du microphone (vide = défaut).
    pub mic_device: String,
    /// Capture uniquement l'audio du jeu ciblé (`target_pid`, Windows 11).
    pub game_audio_only: bool,
    /// Applications additionnelles incluses via Process Loopback (ex. Discord).
    pub extra_audio_apps: Vec<String>,
    /// Touche Push-to-Talk pour le micro (vide = micro ouvert en continu).
    pub mic_ptt_key: String,
}

/// Volumes en % (système, micro), modifiables à chaud.
#[derive(Default)]
pub struct Volumes {
    pub system: AtomicU32,
    pub mic: AtomicU32,
    pub mic_gate: AtomicBool,
}

#[derive(Default)]
pub struct AudioStats {
    pub frames: AtomicU64,
    pub reopen: AtomicU64,
}

pub struct AudioPipeline {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub stats: Arc<AudioStats>,
    pub cfg: AudioConfig,
    volumes: Arc<Volumes>,
}

impl AudioPipeline {
    pub fn start<S>(
        cfg: AudioConfig,
        (system_vol, mic_vol, gate): (u32, u32, bool),
        target_pid: Arc<AtomicU32>,
        sink: S,
    ) -> Result<Self>
    where
        S: FnMut(Packet, AudioTrackKind) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(AudioStats::default());
        let volumes = Arc::new(Volumes {
            system: AtomicU32::new(system_vol),
            mic: AtomicU32::new(mic_vol),
            mic_gate: AtomicBool::new(gate),
        });
        let (stop2, stats2, vol2, cfg2) = (stop.clone(), stats.clone(), volumes.clone(), cfg.clone());
        let thread = std::thread::Builder::new().name("clipr-audio".into()).spawn(move || {
            if let Err(e) = run(cfg2, &stop2, &stats2, &vol2, &target_pid, sink) {
                tracing::error!("pipeline audio arrêté : {e:#}");
            }
        })?;
        Ok(Self { stop, thread: Some(thread), stats, cfg, volumes })
    }

    /// Change les volumes sans interrompre la capture.
    pub fn set_volumes(&self, system: u32, mic: u32, gate: bool) {
        self.volumes.system.store(system, Ordering::Relaxed);
        self.volumes.mic.store(mic, Ordering::Relaxed);
        self.volumes.mic_gate.store(gate, Ordering::Relaxed);
    }

    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        tracing::info!(
            aac_frames = self.stats.frames.load(Ordering::Relaxed),
            reopen = self.stats.reopen.load(Ordering::Relaxed),
            "arrêt du pipeline audio"
        );
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Slot {
    kind: SourceKind,
    source: Option<AudioSource>,
    retry_at: Instant,
    /// PID ciblé pour le process loopback (0 = loopback système complet).
    active_pid: u32,
    /// Vrai uniquement si la source ouverte est réellement un Process Loopback
    /// (faux en cas de repli sur le loopback système complet).
    is_process_loopback: bool,
}

fn run<S: FnMut(Packet, AudioTrackKind)>(
    cfg: AudioConfig,
    stop: &AtomicBool,
    stats: &AudioStats,
    volumes: &Volumes,
    target_pid: &AtomicU32,
    mut sink: S,
) -> Result<()> {
    let _com = ComGuard::init_mta()?;
    let mut enc = AacEncoder::new(cfg.bitrate)?;
    // En mode sortie Windows par défaut (hors process loopback), on ajoute un
    // slot `CommunicationsLoopback` pour les casques double-canal (JBL Game/Chat,
    // SteelSeries, Astro…) : actif uniquement si eCommunications != eConsole.
    let auto_comm = cfg.system && !cfg.game_audio_only && cfg.output_device.is_empty();
    let mut slots: Vec<Slot> = [
        (cfg.system, SourceKind::SystemLoopback),
        (auto_comm, SourceKind::CommunicationsLoopback),
        (cfg.microphone, SourceKind::Microphone),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, kind)| Slot { kind, source: None, retry_at: Instant::now(), active_pid: 0, is_process_loopback: false })
    .collect();

    let ptt_vk = super::ptt::parse_vk(&cfg.mic_ptt_key);
    if let Some(vk) = ptt_vk {
        tracing::info!(key = %cfg.mic_ptt_key, vk, "Push-to-Talk actif sur le micro");
    }
    let mut ptt_hold_until: Option<Instant> = None;

    let timer = HiResTimer::new()?;
    let mut mix = MixBuf::new(ticks_to_index(now_100ns()) - LATENCY_FRAMES);
    // Pistes séparées (jeu seul + micro seul) uniquement quand les deux sources sont actives.
    let split_tracks = cfg.separate_mic && cfg.system && cfg.microphone;
    let mut game_track = if split_tracks {
        Some((MixBuf::new(mix.start()), AacEncoder::new(cfg.bitrate)?))
    } else {
        None
    };
    let mut mic_track = if split_tracks {
        Some((MixBuf::new(mix.start()), AacEncoder::new(cfg.bitrate)?))
    } else {
        None
    };
    let mut pcm: Vec<i16> = Vec::with_capacity(4096);
    let mut out = Vec::new();
    let mut logged_offset = false;
    let mut next_default_check = Instant::now();
    // Notifications Windows des changements de périphérique par défaut ; à
    // défaut, interrogation chaque seconde. Contrôle de secours toutes les 30 s.
    let watcher = match super::wasapi::DeviceWatcher::new() {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::debug!("notifications de périphériques audio indisponibles : {e:#}");
            None
        }
    };
    let default_id = |capture: bool, comm: bool| match &watcher {
        Some(w) => w.default_id(capture, comm),
        None => default_device_id(capture, comm),
    };
    let mut cur_console_id: Option<String> = None;
    let mut cur_comm_id: Option<String> = None;
    let mut cur_mic_id: Option<String> = None;
    let mut extra_sources: Vec<(u32, AudioSource)> = Vec::new();
    let mut next_extra_scan = Instant::now();
    let extra_targets = super::game::normalize_exe_names(&cfg.extra_audio_apps).len();

    while !stop.load(Ordering::Relaxed) {
        // 20 ms : le tampon WASAPI fait 200 ms et un bloc AAC 21,3 ms ; la
        // marge de 80 ms (LATENCY_FRAMES) couvre largement ce délai de lecture.
        timer.sleep_100ns(POLL_100NS);
        let now_inst = Instant::now();
        let notified = watcher.as_ref().is_some_and(|w| w.take_changed());
        if notified || now_inst >= next_default_check {
            let period = if watcher.is_some() { 30 } else { 1 };
            next_default_check = now_inst + Duration::from_secs(period);
            if cfg.system && cfg.output_device.is_empty() {
                cur_console_id = default_id(false, false);
                if auto_comm {
                    let comm = default_id(false, true);
                    cur_comm_id = comm.filter(|id| cur_console_id.as_deref() != Some(id.as_str()));
                }
            }
            if cfg.microphone && cfg.mic_device.is_empty() {
                cur_mic_id = default_id(true, false);
            }
        }
        let mic_muted = match ptt_vk {
            Some(vk) => {
                if super::ptt::is_vk_down(vk) {
                    ptt_hold_until = Some(now_inst + PTT_RELEASE_TAIL);
                    false
                } else {
                    ptt_hold_until.is_none_or(|until| now_inst > until)
                }
            }
            None => false,
        };

        let desired_pid = if cfg.game_audio_only { target_pid.load(Ordering::Relaxed) } else { 0 };
        // Repli « toutes les applications » actif : il couvre déjà la sortie
        // des communications, son loopback doublerait ce son.
        let all_apps = slots.iter().any(|s| s.source.as_ref().is_some_and(|s| s.all_apps));
        for slot in &mut slots {
            match slot.kind {
                SourceKind::SystemLoopback => {
                    if cfg.game_audio_only && slot.active_pid != desired_pid {
                        slot.source = None;
                        slot.retry_at = now_inst;
                    } else if !cfg.game_audio_only && cfg.output_device.is_empty() {
                        if let (Some(src), Some(want)) = (slot.source.as_ref(), cur_console_id.as_deref()) {
                            if !src.device_id.is_empty() && src.device_id != want {
                                tracing::info!("sortie audio par défaut changée, réouverture");
                                slot.source = None;
                                slot.retry_at = now_inst;
                                stats.reopen.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                SourceKind::CommunicationsLoopback => {
                    if all_apps {
                        slot.source = None;
                        continue;
                    }
                    // Ouvre uniquement si le périphérique de communication diffère de eConsole.
                    match (slot.source.as_ref(), cur_comm_id.as_deref()) {
                        (Some(_), None) => {
                            slot.source = None;
                            continue;
                        }
                        (None, None) => continue,
                        (Some(src), Some(want)) if !src.device_id.is_empty() && src.device_id != want => {
                            tracing::info!("sortie audio communication changée, réouverture");
                            slot.source = None;
                            slot.retry_at = now_inst;
                            stats.reopen.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
                SourceKind::Microphone => {
                    if cfg.mic_device.is_empty() {
                        if let (Some(src), Some(want)) = (slot.source.as_ref(), cur_mic_id.as_deref()) {
                            if !src.device_id.is_empty() && src.device_id != want {
                                tracing::info!("micro par défaut changé, réouverture");
                                slot.source = None;
                                slot.retry_at = now_inst;
                                stats.reopen.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
            if slot.source.is_none() && now_inst >= slot.retry_at {
                let opened = match slot.kind {
                    SourceKind::SystemLoopback if cfg.game_audio_only && desired_pid != 0 => {
                        match AudioSource::open_process_loopback(desired_pid) {
                            Ok(s) => {
                                slot.active_pid = desired_pid;
                                slot.is_process_loopback = true;
                                Ok(s)
                            }
                            Err(e) => {
                                tracing::warn!(pid = desired_pid, "process loopback indisponible ({e:#}), repli sur loopback système");
                                slot.active_pid = desired_pid;
                                slot.is_process_loopback = false;
                                AudioSource::open(SourceKind::SystemLoopback, &cfg.output_device)
                            }
                        }
                    }
                    SourceKind::SystemLoopback => {
                        slot.active_pid = 0;
                        slot.is_process_loopback = false;
                        AudioSource::open(SourceKind::SystemLoopback, &cfg.output_device).or_else(|e| {
                            tracing::warn!("loopback de la sortie refusé ({e:#}), repli sur le son de toutes les applications");
                            let mut s = AudioSource::open_all_apps_loopback()?;
                            // Sortie par défaut d'origine : en changer retente le loopback normal.
                            if cfg.output_device.is_empty() {
                                s.device_id = cur_console_id.clone().unwrap_or_default();
                            }
                            Ok(s)
                        })
                    }
                    SourceKind::CommunicationsLoopback => {
                        let Some(id) = cur_comm_id.as_deref() else { continue };
                        AudioSource::open(SourceKind::CommunicationsLoopback, id)
                    }
                    SourceKind::Microphone => AudioSource::open(SourceKind::Microphone, &cfg.mic_device),
                };
                match opened {
                    Ok(s) => slot.source = Some(s),
                    Err(e) => {
                        tracing::warn!("source audio {:?} indisponible : {e:#}", slot.kind);
                        slot.retry_at = now_inst + Duration::from_secs(2);
                    }
                }
            }
            if let Some(src) = slot.source.as_mut() {
                let (vol, gate, muted) = match slot.kind {
                    SourceKind::SystemLoopback | SourceKind::CommunicationsLoopback => {
                        (volumes.system.load(Ordering::Relaxed), false, false)
                    }
                    SourceKind::Microphone => (
                        volumes.mic.load(Ordering::Relaxed),
                        volumes.mic_gate.load(Ordering::Relaxed),
                        mic_muted,
                    ),
                };
                let also = match slot.kind {
                    SourceKind::SystemLoopback | SourceKind::CommunicationsLoopback => {
                        game_track.as_mut().map(|(m, _)| m)
                    }
                    SourceKind::Microphone => mic_track.as_mut().map(|(m, _)| m),
                };
                if let Err(e) = src.read_into(&mut mix, also, vol, gate, muted) {
                    tracing::warn!("source audio {:?} perdue : {e:#}", slot.kind);
                    slot.source = None;
                    slot.retry_at = now_inst + Duration::from_millis(500);
                    stats.reopen.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        // Multi-app Process Loopback : capture des apps additionnelles (ex. Discord)
        // uniquement quand la source principale tourne réellement en Process Loopback
        // (sinon le loopback système capture déjà toutes les apps et doublerait le son).
        let main_is_process_loopback = slots
            .iter()
            .any(|s| s.kind == SourceKind::SystemLoopback && s.source.is_some() && s.is_process_loopback);
        if cfg.system && cfg.game_audio_only && !cfg.extra_audio_apps.is_empty() && main_is_process_loopback {
            if now_inst >= next_extra_scan {
                let mut want_pids = super::game::find_pids_by_exe_names(&cfg.extra_audio_apps);
                if desired_pid != 0 {
                    want_pids.retain(|&p| p != desired_pid);
                }
                extra_sources.retain(|(p, _)| want_pids.contains(p));
                for pid in want_pids {
                    if !extra_sources.iter().any(|(p, _)| *p == pid) {
                        match AudioSource::open_process_loopback(pid) {
                            Ok(s) => extra_sources.push((pid, s)),
                            Err(e) => tracing::debug!(pid, "process loopback app additionnelle échoué : {e:#}"),
                        }
                    }
                }
                // Toutes les apps demandées sont captées : simple contrôle toutes
                // les 30 s (nouvelle instance, PID changé). Sinon on cherche toutes
                // les 2 s qu'elles démarrent ; une source fermée relance la recherche.
                let all_found = extra_sources.len() >= extra_targets;
                next_extra_scan = now_inst + Duration::from_secs(if all_found { 30 } else { 2 });
            }
            let sys_vol = volumes.system.load(Ordering::Relaxed);
            extra_sources.retain_mut(|(pid, src)| {
                let also = game_track.as_mut().map(|(m, _)| m);
                match src.read_into(&mut mix, also, sys_vol, false, false) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::debug!(pid = *pid, "source audio additionnelle fermée : {e:#}");
                        next_extra_scan = now_inst;
                        false
                    }
                }
            });
        } else if !extra_sources.is_empty() {
            extra_sources.clear();
            next_extra_scan = now_inst;
        }

        let upto = ticks_to_index(now_100ns()) - LATENCY_FRAMES;
        if !logged_offset {
            tracing::debug!(first_in = index_to_ticks(mix.start()), "horodatage AAC");
            logged_offset = true;
        }
        encode_until(&mut mix, &mut enc, upto, &mut pcm, &mut out, |f| {
            stats.frames.fetch_add(1, Ordering::Relaxed);
            sink(Packet { data: f.data, pts: f.pts, duration: f.duration, key: true }, AudioTrackKind::Main);
        })?;
        if let Some((gmix, genc)) = game_track.as_mut() {
            encode_until(gmix, genc, upto, &mut pcm, &mut out, |f| {
                sink(Packet { data: f.data, pts: f.pts, duration: f.duration, key: true }, AudioTrackKind::GameOnly);
            })?;
        }
        if let Some((mmix, menc)) = mic_track.as_mut() {
            encode_until(mmix, menc, upto, &mut pcm, &mut out, |f| {
                sink(Packet { data: f.data, pts: f.pts, duration: f.duration, key: true }, AudioTrackKind::MicOnly);
            })?;
        }
    }
    tracing::info!(thread_cpu_ms = super::thread_cpu_ms(), "thread audio terminé");
    Ok(())
}

/// Plus grand bloc PCM finalisé d'un coup (1 s, 192 Kio) : après une veille
/// ou un blocage, le silence de rattrapage est encodé par blocs au lieu d'être
/// matérialisé entièrement en mémoire.
const MAX_CHUNK_FRAMES: i64 = RATE;

/// Finalise `mix` jusqu'à `upto` et encode le résultat, par blocs bornés.
fn encode_until(
    mix: &mut MixBuf,
    enc: &mut AacEncoder,
    upto: i64,
    pcm: &mut Vec<i16>,
    out: &mut Vec<super::aac::AacFrame>,
    mut emit: impl FnMut(super::aac::AacFrame),
) -> Result<()> {
    while mix.start() < upto {
        let start = mix.start();
        pcm.clear();
        mix.take_until(upto.min(start + MAX_CHUNK_FRAMES), pcm);
        enc.encode(pcm, index_to_ticks(start), out)?;
        for f in out.drain(..) {
            emit(f);
        }
    }
    Ok(())
}
