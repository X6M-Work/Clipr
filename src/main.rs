// Pas de fenêtre console en release : l'appli vit dans la zone de notification.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio_mix;
mod clock;
mod config;
mod favorites;
mod gate;
mod icon;
mod logging;
mod mux;
mod packet;
mod paths;
mod retention;
mod ringbuf;
mod session;
mod sys;
mod tests_cli;
mod tray;
mod trim;
mod ui;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

use crate::app::Recorder;
use crate::config::Config;
use crate::sys::com::{ComGuard, MfGuard};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli_mode = !args.is_empty();
    if cli_mode {
        // En release (sous-système "windows"), rattache la sortie à la console
        // qui a lancé le programme pour les modes de test.
        // SAFETY: FFI simple ; échoue sans conséquence si aucune console parente.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    if let Err(e) = run(&args, cli_mode) {
        tracing::error!("erreur fatale : {e:#}");
        eprintln!("erreur : {e:#}");
        std::process::exit(1);
    }
}

fn run(args: &[String], cli_mode: bool) -> Result<()> {
    // Pixels physiques (un écran 1080p à 125 % n'est pas vu en 1536x864) :
    // conscience DPI par écran déclarée dans le manifeste (build.rs).
    let app_dir = paths::app_dir()?;
    logging::init(&app_dir, cli_mode || cfg!(debug_assertions))?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Clipr démarre");

    match args.first().map(String::as_str) {
        Some("--quit") => {
            if sys::ipc::send(sys::ipc::Cmd::Quit) {
                println!("arrêt demandé à l'instance en cours");
            } else {
                println!("aucune instance de Clipr en cours");
            }
            Ok(())
        }
        Some("--trim") => {
            let (src, a, b) = (args.get(1), args.get(2), args.get(3));
            let (Some(src), Some(a), Some(b)) = (src, a.and_then(|v| v.parse().ok()), b.and_then(|v| v.parse().ok())) else {
                anyhow::bail!("usage : clipr --trim <clip.mp4> <début_s> <fin_s>");
            };
            let src = std::path::Path::new(src);
            let dst = trim::output_path(src);
            let t = std::time::Instant::now();
            let st = trim::trim(src, &dst, a, b)?;
            println!("{} : {:.2} s, {} images, {:.1} Mo en {} ms", dst.display(), st.duration_s, st.video_frames, st.bytes as f64 / 1e6, t.elapsed().as_millis());
            Ok(())
        }
        Some("--compress") => {
            // clipr --compress <clip.mp4> [Mo] [début_s fin_s]
            let Some(src) = args.get(1).map(std::path::Path::new) else {
                anyhow::bail!("usage : clipr --compress <clip.mp4> [Mo=10] [début_s fin_s]");
            };
            let mb: u32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(10);
            let a: f64 = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let b: f64 = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let _com = sys::com::ComGuard::init_mta()?;
            let _mf = sys::com::MfGuard::start()?;
            let dst = sys::transcode::output_path(src, mb);
            let cancel_at: Option<f32> = std::env::var("CLIPR_TEST_CANCEL_AT").ok().and_then(|v| v.parse().ok());
            let t = std::time::Instant::now();
            let st = sys::transcode::compress(src, &dst, a, b, mb as u64 * 1_000_000, &|f| {
                // Test de l'annulation : CLIPR_TEST_CANCEL_AT=0.5 arrête à mi-parcours.
                cancel_at.is_none_or(|c| f < c)
            })?;
            println!(
                "{} : {:.2} Mo, {}x{} {} i/s, {} kbit/s, en {} ms",
                dst.display(),
                st.bytes as f64 / 1e6,
                st.width,
                st.height,
                st.fps,
                st.video_bps / 1000,
                t.elapsed().as_millis()
            );
            Ok(())
        }
        Some("--screenshot-test") => tests_cli::screenshot_test(&app_dir),
        Some("--mic-track-test") => {
            // Réécrit un clip avec une copie de sa piste audio en piste « micro
            // seul » : vérifie la compatibilité des lecteurs sans ouvrir le micro.
            let (Some(src), Some(dst)) = (args.get(1), args.get(2)) else {
                anyhow::bail!("usage : clipr --mic-track-test <source.mp4> <sortie.mp4>");
            };
            let d = mux::demux::demux(std::path::Path::new(src))?;
            let at = mux::mp4::AudioTrack {
                sample_rate: d.audio_rate,
                channels: d.audio_channels,
                asc: d.audio_asc.clone(),
                priming: 0,
                bitrate: 160_000,
            };
            let snap = ringbuf::Snapshot { game: d.audio.clone(), mic: d.audio.clone(), audio: d.audio, video: d.video };
            let vt = mux::mp4::VideoTrack { width: d.width, height: d.height, skip: 0, codec: d.codec };
            mux::mp4::write_mp4(std::path::Path::new(dst), &snap, &vt, Some(&at))?;
            println!("{dst} écrit (2 pistes audio)");
            Ok(())
        }
        Some("--panic-test") => panic!("panique de test"),
        Some("--monitors") => {
            for m in sys::capture::monitors() {
                println!(
                    "{}  {}x{}{}{}",
                    m.name,
                    m.width,
                    m.height,
                    if m.primary { "  (principal)" } else { "" },
                    if m.hdr { "  HDR" } else { "" }
                );
            }
            Ok(())
        }
        Some("--verify") => tests_cli::verify(args.get(1).map(String::as_str)),
        Some("--capture-test") => tests_cli::capture_test(parse_secs(args, 10)),
        Some("--encode-test") => tests_cli::encode_test(parse_secs(args, 10)),
        Some("--loopback-test") => tests_cli::loopback_test(parse_secs(args, 5), false),
        Some("--mic-test") => tests_cli::loopback_test(parse_secs(args, 5), true),
        Some("--aac-test") => tests_cli::aac_test(),
        Some("--sync-test") => tests_cli::sync_test(&app_dir, parse_secs(args, 8)),
        Some("--save-test") => tests_cli::save_test(&app_dir, parse_secs(args, 10)),
        Some("--ui") => ui::run(&app_dir, args.get(1).map(std::path::PathBuf::from)),
        Some("--background") => run_app(&app_dir, false),
        Some(other) => anyhow::bail!("option inconnue : {other}"),
        None => {
            // Double-clic sur l'exe : ouvre l'interface, et démarre
            // l'enregistreur s'il ne tourne pas déjà.
            if sys::ipc::recorder_running() {
                sys::shell::launch_ui();
                Ok(())
            } else {
                run_app(&app_dir, true)
            }
        }
    }
}

fn parse_secs(args: &[String], default: u64) -> u64 {
    args.get(1).and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// Enregistreur : capture en continu, raccourci global → clip, icône de
/// notification, commandes de l'interface.
fn run_app(app_dir: &std::path::Path, open_ui: bool) -> Result<()> {
    if !sys::single_instance() {
        tracing::warn!("Clipr est déjà lancé");
        sys::shell::launch_ui();
        return Ok(());
    }
    let _com = ComGuard::init_mta()?;
    let _mf = MfGuard::start()?;
    let cfg_path = Config::path(app_dir);
    let cfg = Config::load(app_dir);
    tracing::info!(?cfg, "configuration chargée");

    let ipc = sys::ipc::Server::new()?;
    // Le gestionnaire de raccourcis et l'icône créent des fenêtres cachées sur
    // ce thread : la boucle de messages ci-dessous doit tourner sur le même.
    let hotkeys = GlobalHotKeyManager::new().context("GlobalHotKeyManager")?;
    let mut hotkey = register_hotkey(&hotkeys, &cfg.hotkey, None);
    ipc.set_hotkey_failed(hotkey.is_none());
    let tray = tray::Tray::new(&cfg.hotkey, cfg.microphone)?;
    tray.set_hotkey(&cfg.hotkey, hotkey.is_some());
    let mut shot_hotkey = register_optional_hotkey(&hotkeys, &cfg.screenshot_hotkey, None);
    tray.set_screenshot_hotkey(&cfg.screenshot_hotkey, shot_hotkey.is_some() || cfg.screenshot_hotkey.is_empty());
    let mut mic_hotkey = register_optional_hotkey(&hotkeys, &cfg.mic_hotkey, None);
    tray.set_mic_hotkey(&cfg.mic_hotkey, mic_hotkey.is_some() || cfg.mic_hotkey.is_empty());
    let mut rec_hotkey = register_optional_hotkey(&hotkeys, &cfg.record_hotkey, None);
    tray.set_record_state(false, &cfg.record_hotkey, rec_hotkey.is_some() || cfg.record_hotkey.is_empty());

    let mut rec = Recorder::new(cfg);
    if let Err(e) = rec.start() {
        tracing::error!("démarrage de la capture impossible : {e:#}");
    }
    tray.set_state(!rec.is_paused(), &rec.status());
    ipc.set_paused(false);
    if open_ui {
        sys::shell::launch_ui();
    }
    // Exécutable déplacé : démarrage auto et menu Démarrer repointés (hors du
    // chemin critique du démarrage).
    let out_dir = rec.config().output_dir.clone();
    let _ = std::thread::Builder::new().name("clipr-integrations".into()).spawn(move || {
        if let Ok(_com) = sys::com::ComGuard::init_mta() {
            sys::shell::repair_integrations();
        }
        // Fichiers partiels d'un arrêt brutal pendant une écriture.
        let n = retention::remove_stale_parts(&out_dir);
        if n > 0 {
            tracing::info!(n, "fichiers partiels abandonnés supprimés");
        }
    });
    let started = std::time::Instant::now();
    let mut trimmed = false;
    let mut last_mem_log = Instant::now();
    let mut last_game_poll = Instant::now();

    loop {
        if !sys::pump_messages(Duration::from_millis(250)) {
            break; // WM_QUIT
        }
        let mut actions: Vec<tray::TrayAction> = Vec::new();
        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if ev.state() != HotKeyState::Pressed {
                continue;
            }
            if hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::SaveClip);
            } else if mic_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::ToggleMic);
            } else if shot_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::Screenshot);
            } else if rec_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::ToggleRecord);
            }
        }
        while let Some(a) = tray.poll() {
            actions.push(a);
        }
        for cmd in ipc.poll() {
            actions.push(match cmd {
                sys::ipc::Cmd::Quit => tray::TrayAction::Quit,
                sys::ipc::Cmd::Reload => tray::TrayAction::ReloadConfig,
                sys::ipc::Cmd::TogglePause => tray::TrayAction::TogglePause,
                sys::ipc::Cmd::SaveClip => tray::TrayAction::SaveClip,
                sys::ipc::Cmd::ToggleMic => tray::TrayAction::ToggleMic,
                sys::ipc::Cmd::ToggleRecord => tray::TrayAction::ToggleRecord,
            });
        }
        let mut quit = false;
        for action in actions {
            match action {
                tray::TrayAction::OpenUi => sys::shell::launch_ui(),
                tray::TrayAction::OpenLatest => sys::shell::open_latest_clip(&rec.config().output_dir),
                tray::TrayAction::SaveClip => {
                    if rec.is_paused() {
                        // En pause rien n'est enregistré : on le signale.
                        tracing::info!("clip demandé pendant la pause : ignoré");
                        sys::beep_error();
                    } else {
                        rec.save_clip();
                    }
                }
                tray::TrayAction::Screenshot => rec.screenshot(),
                tray::TrayAction::ToggleRecord => {
                    if let Err(e) = rec.toggle_session_recording() {
                        tracing::error!("session recording : {e:#}");
                        sys::beep_error();
                    }
                    tray.set_record_state(
                        rec.is_session_recording(),
                        &rec.config().record_hotkey,
                        rec_hotkey.is_some() || rec.config().record_hotkey.is_empty(),
                    );
                }
                tray::TrayAction::TogglePause => {
                    if let Err(e) = rec.set_paused(!rec.is_paused()) {
                        tracing::error!("reprise impossible : {e:#}");
                    }
                }
                tray::TrayAction::ToggleMic => {
                    let mut c = rec.config().clone();
                    c.microphone = !c.microphone;
                    if let Err(e) = c.save(&cfg_path) {
                        tracing::warn!("{e:#}");
                    }
                    tray.set_mic(c.microphone);
                    tracing::info!(on = c.microphone, "micro basculé");
                    // Retour sonore et visuel (utile en jeu, sans voir l'icône).
                    if c.sound_on_save {
                        if c.microphone {
                            sys::beep();
                        } else {
                            sys::beep_off();
                        }
                    }
                    sys::overlay::show_toast(
                        c.overlay_notifications,
                        if c.microphone { "Microphone ON" } else { "Microphone muted" },
                        "",
                        if c.microphone { sys::overlay::ToastKind::MicOn } else { sys::overlay::ToastKind::MicOff },
                    );
                    if let Err(e) = rec.apply_config(c) {
                        tracing::error!("{e:#}");
                    }
                }
                tray::TrayAction::OpenFolder => {
                    let dir = rec.config().output_dir.clone();
                    let _ = std::fs::create_dir_all(&dir);
                    sys::shell_open(&dir);
                }
                tray::TrayAction::ReloadConfig => {
                    let c = Config::load(app_dir);
                    tracing::info!(?c, "configuration rechargée");
                    // Raccourci changé, ou refusé jusqu'ici (l'autre appli a pu
                    // le libérer) : nouvelle tentative.
                    if c.hotkey != rec.config().hotkey || hotkey.is_none() {
                        hotkey = register_hotkey(&hotkeys, &c.hotkey, hotkey);
                        ipc.set_hotkey_failed(hotkey.is_none());
                        tray.set_hotkey(&c.hotkey, hotkey.is_some());
                    }
                    if c.screenshot_hotkey != rec.config().screenshot_hotkey || shot_hotkey.is_none() {
                        shot_hotkey = register_optional_hotkey(&hotkeys, &c.screenshot_hotkey, shot_hotkey);
                        tray.set_screenshot_hotkey(&c.screenshot_hotkey, shot_hotkey.is_some() || c.screenshot_hotkey.is_empty());
                    }
                    if c.mic_hotkey != rec.config().mic_hotkey || mic_hotkey.is_none() {
                        mic_hotkey = register_optional_hotkey(&hotkeys, &c.mic_hotkey, mic_hotkey);
                        tray.set_mic_hotkey(&c.mic_hotkey, mic_hotkey.is_some() || c.mic_hotkey.is_empty());
                    }
                    if c.record_hotkey != rec.config().record_hotkey || rec_hotkey.is_none() {
                        rec_hotkey = register_optional_hotkey(&hotkeys, &c.record_hotkey, rec_hotkey);
                        tray.set_record_state(
                            rec.is_session_recording(),
                            &c.record_hotkey,
                            rec_hotkey.is_some() || c.record_hotkey.is_empty(),
                        );
                    }
                    tray.set_mic(c.microphone);
                    if let Err(e) = rec.apply_config(c) {
                        tracing::error!("{e:#}");
                    }
                }
                tray::TrayAction::Quit => quit = true,
            }
            tray.set_state(!rec.is_paused(), &rec.status());
            ipc.set_paused(rec.is_paused());
            ipc.set_recording(rec.is_session_recording());
        }
        if quit {
            break;
        }
        if last_game_poll.elapsed() >= Duration::from_secs(1) {
            last_game_poll = Instant::now();
            if rec.tick_game_detection() {
                tray.set_state(!rec.is_paused(), &rec.status());
            }
        }
        rec.health_check();
        if !trimmed && started.elapsed() > Duration::from_secs(15) {
            sys::trim_working_set();
            trimmed = true;
        }
        // Bilan mémoire périodique : distingue le contenu du buffer (qui suit
        // la complexité de l'image) d'une éventuelle fuite.
        if last_mem_log.elapsed() > Duration::from_secs(600) {
            last_mem_log = Instant::now();
            let (commit, ws) = sys::process_memory();
            let ring = rec.buffered_bytes();
            tracing::info!(
                commit_mb = commit / 1_000_000,
                ws_mb = ws / 1_000_000,
                ring_mb = ring / 1_000_000,
                hors_buffer_mb = commit.saturating_sub(ring) / 1_000_000,
                "mémoire"
            );
        }
    }
    rec.stop();
    if let Some(h) = hotkey {
        let _ = hotkeys.unregister(h);
    }
    tracing::info!("Clipr quitte");
    Ok(())
}

/// Comme `register_hotkey`, un texte vide désactivant simplement le raccourci.
fn register_optional_hotkey(m: &GlobalHotKeyManager, text: &str, old: Option<HotKey>) -> Option<HotKey> {
    if text.trim().is_empty() {
        if let Some(o) = old {
            let _ = m.unregister(o);
        }
        return None;
    }
    register_hotkey(m, text, old)
}

/// (Ré)enregistre le raccourci global ; journalise les échecs sans bloquer
/// l'appli (le menu de l'icône permet toujours d'enregistrer un clip).
fn register_hotkey(m: &GlobalHotKeyManager, text: &str, old: Option<HotKey>) -> Option<HotKey> {
    if let Some(o) = old {
        let _ = m.unregister(o);
    }
    let hk: HotKey = match text.parse() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("raccourci invalide « {text} » : {e}");
            return None;
        }
    };
    match m.register(hk) {
        Ok(()) => {
            tracing::info!("raccourci {text} actif");
            Some(hk)
        }
        Err(e) => {
            tracing::error!("raccourci {text} indisponible (déjà pris par une autre appli ?) : {e}");
            None
        }
    }
}
