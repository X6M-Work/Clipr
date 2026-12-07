// Pas de fenêtre console en release : l'appli vit dans la zone de notification.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio_mix;
mod clock;
mod config;
mod diskring;
mod favorites;
mod gate;
mod icon;
mod inflight;
mod logging;
mod mux;
mod packet;
mod resume;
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

/// `clipr --help`.
const HELP: &str = "Clipr - instant replay & screen recorder

  clipr                         open the library (starts the recorder if needed)
  clipr <file>                  open a clip or screenshot in the library window
  clipr --ui [file]             open the library window only
  clipr --background            start the recorder only (Windows autostart)
  clipr --quit                  stop the running recorder

Editing (lossless unless noted):
  clipr --trim <clip.mp4> <start_s> <end_s>
  clipr --merge <a.mp4> <b.mp4> [...]      one chapter per clip
  clipr --gif <clip.mp4> <start_s> <end_s> animated GIF (480 px, 15 fps)
  clipr --edit <clip.mp4> <start_s> <end_s> [speed]   re-encoded
  clipr --compress <clip.mp4> [MB=10] [start_s end_s]  re-encoded

Diagnostics:
  clipr --monitors | --verify <clip.mp4> | --capture-test N | --encode-test N
  clipr --loopback-test N | --save-test N | --session-test N | --screenshot-test
  clipr --ui-probe <dir> [s=20] [file]   library window off-screen, memory in <dir>\\clipr.log

Settings: %APPDATA%\\Clipr\\config.toml  -  log: %APPDATA%\\Clipr\\clipr.log";

fn run(args: &[String], cli_mode: bool) -> Result<()> {
    // Pixels physiques (un écran 1080p à 125 % n'est pas vu en 1536x864) :
    // conscience DPI par écran déclarée dans le manifeste (build.rs).
    // `--ui-probe` : tout (config, log, caches) dans le dossier d'essai.
    let app_dir = match (args.first().map(String::as_str), args.get(1)) {
        (Some("--ui-probe"), Some(dir)) => {
            std::fs::create_dir_all(dir)?;
            paths::set_cache_root(std::path::PathBuf::from(dir).join("cache"));
            std::path::PathBuf::from(dir)
        }
        _ => paths::app_dir()?,
    };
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
        Some("--merge") => {
            // Fusion sans perte : clipr --merge <a.mp4> <b.mp4> [...] (écrit <a>_merged.mp4).
            let srcs: Vec<std::path::PathBuf> = args[1..].iter().map(std::path::PathBuf::from).collect();
            anyhow::ensure!(srcs.len() >= 2, "usage : clipr --merge <clip1.mp4> <clip2.mp4> [...]");
            let dst = trim::output_path_with_suffix(&srcs[0], "merged");
            let t = std::time::Instant::now();
            let st = trim::merge(&srcs, &dst)?;
            println!("{} : {:.2} s, {} images, {:.1} Mo en {} ms", dst.display(), st.duration_s, st.video_frames, st.bytes as f64 / 1e6, t.elapsed().as_millis());
            Ok(())
        }
        Some("--gif") => {
            let (src, a, b) = (args.get(1), args.get(2), args.get(3));
            let (Some(src), Some(a), Some(b)) = (src, a.and_then(|v| v.parse().ok()), b.and_then(|v| v.parse().ok())) else {
                anyhow::bail!("usage : clipr --gif <clip.mp4> <début_s> <fin_s>");
            };
            let src = std::path::Path::new(src);
            let dst = sys::gif::output_path(src);
            let _com = ComGuard::init_mta()?;
            let _mf = MfGuard::start()?;
            let t = std::time::Instant::now();
            let st = sys::gif::export_gif(src, &dst, &[(a, b)], 480, 15, &|_| true)?;
            println!("{} : {:.1} Mo en {} ms", dst.display(), st.bytes as f64 / 1e6, t.elapsed().as_millis());
            Ok(())
        }
        Some("--edit") => {
            // Export édité : extrait [a, b) à la vitesse donnée (ex. 0.5 = ralenti).
            let (src, a, b) = (args.get(1), args.get(2), args.get(3));
            let speed = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(1.0);
            let (Some(src), Some(a), Some(b)) = (src, a.and_then(|v| v.parse().ok()), b.and_then(|v| v.parse().ok())) else {
                anyhow::bail!("usage : clipr --edit <clip.mp4> <début_s> <fin_s> [vitesse]");
            };
            let src = std::path::Path::new(src);
            let dst = trim::output_path_with_suffix(src, "edit");
            let _com = ComGuard::init_mta()?;
            let _mf = MfGuard::start()?;
            let edit = sys::transcode::EditExport {
                segments: vec![(a, b)],
                speed,
                game_volume: 100,
                mic_volume: 100,
                use_separate_mix: false,
                watermark: None,
            };
            let t = std::time::Instant::now();
            let st = sys::transcode::export_edited(src, &dst, &edit, &|_| true)?;
            println!("{} : {:.1} Mo en {} ms", dst.display(), st.bytes as f64 / 1e6, t.elapsed().as_millis());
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
            let snap = ringbuf::Snapshot { game: d.audio.clone(), mic: d.audio.clone(), audio: d.audio, video: d.video, pins: Vec::new() };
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
        Some("--session-test") => tests_cli::session_test(&app_dir, parse_secs(args, 8)),
        Some("--recover-test") => {
            let dir = paths::test_output_dir();
            let per_game = std::env::var_os("CLIPR_PER_GAME").is_some();
            for (p, st) in session::recover_orphans(&dir, true, per_game) {
                println!("récupérée : {} ({:.1} s)", p.display(), st.duration_s);
            }
            Ok(())
        }
        Some("--ui") => ui::run(&app_dir, args.get(1).map(std::path::PathBuf::from)),
        // Mesure mémoire de la fenêtre, hors écran, avec un dossier d'essai.
        Some("--ui-probe") => {
            args.get(1).context("--ui-probe <dossier> [s] [fichier]")?;
            let secs = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
            ui::probe(&app_dir, secs, args.get(3).map(std::path::PathBuf::from))
        }
        Some("--background") => run_app(&app_dir, false),
        Some("--help" | "-h" | "/?") => {
            println!("{HELP}");
            Ok(())
        }
        // « Ouvrir avec » Clipr / glisser un fichier sur l'exe : le lecteur ou la visionneuse.
        Some(file) if !file.starts_with('-') && paths::is_media(std::path::Path::new(file)) && std::path::Path::new(file).is_file() => {
            ui::run(&app_dir, Some(std::path::PathBuf::from(file)))
        }
        Some(other) => anyhow::bail!("option inconnue : {other} (clipr --help pour la liste)"),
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
    tracing::info!(cfg = ?cfg.redacted(), "configuration chargée");
    if let Some(e) = Config::check(app_dir) {
        sys::overlay::show_toast(cfg.overlay_notifications, "config.toml has an error", format!("Default settings used: {e}"), sys::overlay::ToastKind::Error);
    }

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
    let mut mark_hotkey = register_optional_hotkey(&hotkeys, &cfg.bookmark_hotkey, None);
    let mut short_hotkey = register_optional_hotkey(&hotkeys, &cfg.short_clip_hotkey, None);
    let mut pause_hotkey = register_optional_hotkey(&hotkeys, &cfg.pause_hotkey, None);
    tray.set_pause_hotkey(&cfg.pause_hotkey, pause_hotkey.is_some());
    tray.set_short_clip(cfg.short_clip_seconds, &cfg.short_clip_hotkey, short_hotkey.is_some() || cfg.short_clip_hotkey.is_empty());
    tray.set_bookmark_hotkey(&cfg.bookmark_hotkey, mark_hotkey.is_some() || cfg.bookmark_hotkey.is_empty());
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
    let toasts = rec.config().overlay_notifications;
    let by_game = rec.config().name_by_game;
    let per_game = rec.config().folder_per_game;
    let limits = (rec.config().max_storage_gb, rec.config().max_age_days);
    let _ = std::thread::Builder::new().name("clipr-integrations".into()).spawn(move || {
        // Session interrompue (plantage, coupure de courant) : remuxée telle quelle.
        for (path, st) in session::recover_orphans(&out_dir, by_game, per_game) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let sub = format!("{} • {name}", app::toast_duration(st.duration_s));
            sys::overlay::show_toast(toasts, "Session recovered", sub, sys::overlay::ToastKind::Success);
        }
        if let Ok(_com) = sys::com::ComGuard::init_mta() {
            sys::shell::repair_integrations();
        }
        // Fichiers partiels d'un arrêt brutal pendant une écriture.
        let n = retention::remove_stale_parts(&out_dir);
        if n > 0 {
            tracing::info!(n, "fichiers partiels abandonnés supprimés");
        }
        // Limites de stockage (taille, âge) appliquées aussi au démarrage :
        // les clips trop vieux partent même sans nouvelle sauvegarde.
        retention::enforce(&out_dir, limits.0, limits.1, std::path::Path::new(""));
    });
    let started = std::time::Instant::now();
    let mut trimmed = false;
    let mut last_mem_log = Instant::now();
    let mut last_game_poll = Instant::now();
    let mut last_retention = Instant::now();
    // Jeu reconnu, partagé avec la fenêtre (fichier réécrit seulement s'il change).
    let mut shown_game: Option<String> = None;
    paths::write_current_game(app_dir, None);
    let mut tray_session = false;

    // Les commandes de l'interface, les raccourcis et le menu du tray
    // réveillent la boucle immédiatement ; le délai ne sert qu'aux tâches
    // périodiques : détection de jeu et santé du pipeline (1 s), rien en
    // pause (5 s).
    let ipc_handles = ipc.handles();
    loop {
        let mut wait = Duration::from_secs(if rec.is_paused() { 5 } else { 1 });
        if !trimmed {
            wait = wait.min(Duration::from_secs(15).saturating_sub(started.elapsed()).max(Duration::from_millis(50)));
        }
        let (alive, fired) = sys::pump_messages_or(wait, &ipc_handles);
        if !alive {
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
            } else if mark_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::Bookmark);
            } else if short_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::SaveShortClip);
            } else if pause_hotkey.is_some_and(|h| h.id() == ev.id()) {
                actions.push(tray::TrayAction::TogglePause);
            }
        }
        while let Some(a) = tray.poll() {
            actions.push(a);
        }
        for cmd in fired.and_then(|i| ipc.cmd_at(i)).into_iter().chain(ipc.poll()) {
            actions.push(match cmd {
                sys::ipc::Cmd::Quit => tray::TrayAction::Quit,
                sys::ipc::Cmd::Reload => tray::TrayAction::ReloadConfig,
                sys::ipc::Cmd::TogglePause => tray::TrayAction::TogglePause,
                sys::ipc::Cmd::SaveClip => tray::TrayAction::SaveClip,
                sys::ipc::Cmd::ToggleMic => tray::TrayAction::ToggleMic,
                sys::ipc::Cmd::ToggleRecord => tray::TrayAction::ToggleRecord,
                sys::ipc::Cmd::Bookmark => tray::TrayAction::Bookmark,
                sys::ipc::Cmd::SaveShortClip => tray::TrayAction::SaveShortClip,
            });
        }
        let mut quit = false;
        for action in actions {
            match action {
                tray::TrayAction::OpenUi => sys::shell::launch_ui(),
                tray::TrayAction::OpenLatest => sys::shell::open_latest_clip(&rec.config().output_dir),
                tray::TrayAction::SaveClip | tray::TrayAction::SaveShortClip => {
                    if rec.is_paused() {
                        // En pause rien n'est enregistré : on le signale.
                        tracing::info!("clip demandé pendant la pause : ignoré");
                        sys::beep_error();
                    } else if matches!(action, tray::TrayAction::SaveShortClip) {
                        rec.save_short_clip();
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
                tray::TrayAction::Bookmark => rec.bookmark(),
                tray::TrayAction::TogglePause => {
                    if let Err(e) = rec.set_paused(!rec.is_paused()) {
                        tracing::error!("reprise impossible : {e:#}");
                    }
                    // Retour visible en jeu (raccourci) : état après bascule.
                    let (title, sub) = if rec.is_paused() {
                        ("Recording paused", "Nothing is captured until you resume")
                    } else {
                        ("Recording resumed", "")
                    };
                    sys::overlay::show_toast(rec.config().overlay_notifications, title, sub, sys::overlay::ToastKind::Success);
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
                    tracing::info!(cfg = ?c.redacted(), "configuration rechargée");
                    if let Some(e) = Config::check(app_dir) {
                        sys::overlay::show_toast(c.overlay_notifications, "config.toml has an error", format!("Default settings used: {e}"), sys::overlay::ToastKind::Error);
                    }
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
                    if c.bookmark_hotkey != rec.config().bookmark_hotkey || mark_hotkey.is_none() {
                        mark_hotkey = register_optional_hotkey(&hotkeys, &c.bookmark_hotkey, mark_hotkey);
                        tray.set_bookmark_hotkey(&c.bookmark_hotkey, mark_hotkey.is_some() || c.bookmark_hotkey.is_empty());
                    }
                    if c.short_clip_hotkey != rec.config().short_clip_hotkey || short_hotkey.is_none() {
                        short_hotkey = register_optional_hotkey(&hotkeys, &c.short_clip_hotkey, short_hotkey);
                    }
                    if c.pause_hotkey != rec.config().pause_hotkey || pause_hotkey.is_none() {
                        pause_hotkey = register_optional_hotkey(&hotkeys, &c.pause_hotkey, pause_hotkey);
                    }
                    tray.set_pause_hotkey(&c.pause_hotkey, pause_hotkey.is_some());
                    tray.set_short_clip(c.short_clip_seconds, &c.short_clip_hotkey, short_hotkey.is_some() || c.short_clip_hotkey.is_empty());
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
        // Session arrêtée hors du menu (pause, fin du jeu) : menu à jour.
        if rec.is_session_recording() != tray_session {
            tray_session = rec.is_session_recording();
            let hk = &rec.config().record_hotkey;
            tray.set_record_state(tray_session, hk, rec_hotkey.is_some() || hk.is_empty());
            ipc.set_recording(tray_session);
        }
        if last_game_poll.elapsed() >= Duration::from_millis(900) {
            last_game_poll = Instant::now();
            if rec.tick_lock() {
                tray.set_state(!rec.is_paused(), &rec.status());
                ipc.set_paused(rec.is_paused());
            }
            if rec.tick_game_detection() {
                tray.set_state(!rec.is_paused(), &rec.status());
            } else {
                // Durée de session, jeu détecté ou quitté : envoyée si elle a changé.
                tray.set_tooltip(&rec.status());
            }
            let game = rec.game_name().filter(|_| !rec.is_paused()).map(str::to_owned);
            if game != shown_game {
                paths::write_current_game(app_dir, game.as_deref());
                shown_game = game;
            }
        }
        rec.health_check();
        if !trimmed && started.elapsed() > Duration::from_secs(15) {
            sys::trim_working_set();
            trimmed = true;
        }
        // Âge max des clips : revérifié toutes les 6 h quand l'enregistreur
        // tourne des jours sans sauvegarder (hors boucle : lecture du dossier).
        if last_retention.elapsed() > Duration::from_secs(6 * 3600) {
            last_retention = Instant::now();
            let c = rec.config();
            if c.max_age_days > 0 {
                let (dir, gb, days) = (c.output_dir.clone(), c.max_storage_gb, c.max_age_days);
                let _ = std::thread::Builder::new()
                    .name("clipr-retention".into())
                    .spawn(move || retention::enforce(&dir, gb, days, std::path::Path::new("")));
            }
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
    paths::write_current_game(app_dir, None);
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
