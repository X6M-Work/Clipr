//! Vue Paramètres : catégories style Medal, thème monochrome WinRust Plus,
//! édition d'une copie de la config et rechargement à chaud de l'enregistreur.

use eframe::egui::{self, Align, Color32, CornerRadius, Key, Layout, RichText, Sense, Stroke, StrokeKind};

use super::style::{self, ACCENT, BORDER, BORDER_HOVER, CARD, CARD_HOVER, MUTED, OK, PANEL, TEXT};
use super::Toasts;
use crate::config::{Config, UploadProvider, VideoCodec};

/// Préréglage de qualité vidéo (hauteur encodée, cadence, débit).
struct Preset {
    name: &'static str,
    summary: &'static str,
    hint: &'static str,
    height: u32,
    fps: u32,
    kbps: u32,
}

const PRESETS: [Preset; 3] = [
    Preset {
        name: "Light",
        summary: "720p · 30 fps · 5 Mbps",
        hint: "Small files (~19 MB per 30 s)",
        height: 720,
        fps: 30,
        kbps: 5_000,
    },
    Preset {
        name: "Balanced",
        summary: "1080p · 60 fps · 12 Mbps",
        hint: "Recommended (~46 MB per 30 s)",
        height: 1080,
        fps: 60,
        kbps: 12_000,
    },
    Preset {
        name: "High quality",
        summary: "1080p · 60 fps · 20 Mbps",
        hint: "Fast-paced games (~76 MB per 30 s)",
        height: 1080,
        fps: 60,
        kbps: 20_000,
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Recording,
    Audio,
    Hotkeys,
    Storage,
}

impl SettingsTab {
    const ALL: [Self; 4] = [Self::Recording, Self::Audio, Self::Hotkeys, Self::Storage];
    fn label(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Audio => "Audio",
            Self::Hotkeys => "Hotkeys",
            Self::Storage => "Storage & Share",
        }
    }
}

pub struct SettingsView {
    pub draft: Config,
    saved: Config,
    tab: SettingsTab,
    autostart: bool,
    open_with: bool,
    start_menu: bool,
    /// Date du fichier de config lors de la dernière lecture.
    disk_mtime: Option<std::time::SystemTime>,
    /// Raccourci en cours de saisie : 0 = clip, 1 = capture d'écran, 2 = micro.
    capturing_hotkey: Option<u8>,
    /// Touche Push-to-Talk en cours de saisie (clavier ou bouton souris).
    capturing_ptt: bool,
    /// Listes matérielles chargées à la première ouverture de leur onglet
    /// (énumérer GPU, codecs et périphériques audio coûte du temps et de la
    /// mémoire, inutile si la page Réglages n'est jamais ouverte).
    hardware_loaded: bool,
    audio_loaded: bool,
    /// Écrans branchés.
    monitors: Vec<crate::sys::capture::MonitorDesc>,
    /// Codecs vidéo matériels disponibles sur ce GPU.
    hw_codecs: Vec<VideoCodec>,
    /// Périphériques audio actifs (sorties et micros).
    output_devices: Vec<crate::sys::wasapi::AudioDevice>,
    mic_devices: Vec<crate::sys::wasapi::AudioDevice>,
    /// Applications ouvertes (pour le sélecteur multi-app audio).
    running_apps: Vec<String>,
    new_audio_app: String,
    new_always_game: String,
    new_never_game: String,
    /// Connexion OAuth YouTube en cours (récepteur du refresh_token + flag d'annulation).
    yt_auth: Option<(std::sync::mpsc::Receiver<anyhow::Result<String>>, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

impl SettingsView {
    pub fn new(cfg: Config) -> Self {
        Self {
            draft: cfg.clone(),
            saved: cfg,
            tab: SettingsTab::Recording,
            autostart: crate::sys::shell::autostart_enabled(),
            open_with: crate::sys::shell::open_with_enabled(),
            start_menu: crate::sys::shell::start_menu_enabled(),
            disk_mtime: None,
            capturing_hotkey: None,
            capturing_ptt: false,
            hardware_loaded: false,
            audio_loaded: false,
            monitors: Vec::new(),
            hw_codecs: Vec::new(),
            output_devices: Vec::new(),
            mic_devices: Vec::new(),
            running_apps: Vec::new(),
            new_audio_app: String::new(),
            new_always_game: String::new(),
            new_never_game: String::new(),
            yt_auth: None,
        }
    }

    /// Un raccourci est en cours de saisie : toutes les touches lui reviennent.
    pub fn capturing_key(&self) -> bool {
        self.capturing_hotkey.is_some() || self.capturing_ptt
    }

    pub fn saved(&self) -> &Config {
        &self.saved
    }

    /// Relit la configuration sur disque (modifiée par l'enregistreur : micro
    /// basculé depuis l'icône ou un raccourci). Les modifications non
    /// enregistrées de la page sont conservées.
    pub fn sync_from_disk(&mut self, app_dir: &std::path::Path) {
        let mtime = std::fs::metadata(Config::path(app_dir)).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime == self.disk_mtime {
            return;
        }
        self.disk_mtime = mtime;
        let disk = Config::load(app_dir);
        if self.draft == self.saved {
            self.draft = disk.clone();
        }
        self.saved = disk;
    }

    /// Renvoie vrai si la configuration a été enregistrée.
    pub fn ui(&mut self, ui: &mut egui::Ui, app_dir: &std::path::Path, toasts: &mut Toasts) -> bool {
        let mut saved = false;

        if let Some((rx, _)) = &self.yt_auth {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            if let Ok(res) = rx.try_recv() {
                self.yt_auth = None;
                match res {
                    Ok(refresh_token) => {
                        // Persiste uniquement les champs YouTube sur `saved` sans écraser ni
                        // valider silencieusement d'autres modifications en attente dans `draft`.
                        self.draft.youtube_refresh_token = refresh_token.clone();
                        let mut to_save = self.saved.clone();
                        to_save.youtube_client_id = self.draft.youtube_client_id.clone();
                        to_save.youtube_client_secret = self.draft.youtube_client_secret.clone();
                        to_save.youtube_refresh_token = refresh_token;
                        to_save.youtube_privacy = self.draft.youtube_privacy.clone();
                        to_save.upload_provider = self.draft.upload_provider;
                        if let Err(e) = to_save.save(&Config::path(app_dir)) {
                            toasts.err(format!("Signed in, but failed to save config: {e:#}"));
                        } else {
                            self.saved = to_save;
                            self.disk_mtime = std::fs::metadata(Config::path(app_dir)).and_then(|m| m.modified()).ok();
                            saved = true;
                            toasts.ok("Signed in to YouTube!");
                        }
                    }
                    Err(e) => toasts.err(format!("YouTube sign-in failed: {e:#}")),
                }
            }
        }

        // --- Header + Medal-style tabs
        ui.horizontal(|ui| {
            ui.label(RichText::new("Settings").size(22.0).strong().color(Color32::WHITE));
        });
        ui.add_space(4.0);
        ui.label(RichText::new("Configure video quality, audio, hotkeys, and storage.").color(MUTED));
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for t in SettingsTab::ALL {
                if tab_button(ui, t.label(), self.tab == t) {
                    self.tab = t;
                    self.capturing_hotkey = None;
                    self.capturing_ptt = false;
                }
            }
        });
        let sep = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [egui::pos2(sep.left(), sep.top()), egui::pos2(sep.right(), sep.top())],
            Stroke::new(1.0, BORDER),
        );
        ui.add_space(14.0);

        let footer_h = 56.0;
        let body_h = (ui.available_height() - footer_h).max(120.0);
        egui::ScrollArea::vertical()
            .max_height(body_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(780.0);
                match self.tab {
                    SettingsTab::Recording => self.recording_tab(ui),
                    SettingsTab::Audio => self.audio_tab(ui),
                    SettingsTab::Hotkeys => self.hotkeys_tab(ui, toasts),
                    SettingsTab::Storage => self.storage_tab(ui, app_dir, toasts),
                }
            });

        // --- Sticky bottom bar (WinRust Setup style)
        ui.add_space(6.0);
        let dirty = self.draft != self.saved;
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if dirty {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, ACCENT);
                        ui.label(RichText::new("Unsaved changes").color(TEXT));
                    } else {
                        ui.label(RichText::new("Settings up to date").color(MUTED));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add_enabled(dirty, style::primary("Save")).clicked() {
                            match self.draft.save(&Config::path(app_dir)) {
                                Ok(()) => {
                                    self.draft = Config::load(app_dir);
                                    self.saved = self.draft.clone();
                                    saved = true;
                                    if crate::sys::ipc::send(crate::sys::ipc::Cmd::Reload) {
                                        toasts.ok("Settings applied");
                                    } else {
                                        toasts.ok("Settings saved (will apply on next start)");
                                    }
                                }
                                Err(e) => toasts.err(format!("{e:#}")),
                            }
                        }
                        if ui.add_enabled(dirty, egui::Button::new("Cancel")).clicked() {
                            self.draft = self.saved.clone();
                            self.capturing_hotkey = None;
                        }
                        if ui
                            .button("Reset to defaults")
                            .on_hover_text("Keeps your clips folder and upload accounts (webhook, Catbox, YouTube) — click Save to apply")
                            .clicked()
                        {
                            self.draft = self.draft.defaults_keeping_accounts();
                            self.capturing_hotkey = None;
                        }
                    });
                });
            });

        saved
    }

    fn recording_tab(&mut self, ui: &mut egui::Ui) {
        if !self.hardware_loaded {
            self.hardware_loaded = true;
            self.monitors = crate::sys::capture::monitors();
            self.hw_codecs = crate::sys::h264::available_hw_codecs();
        }
        section(ui, "Quick preset", |ui| {
            let gap = 10.0;
            let card_w = ((ui.available_width() - gap * 2.0) / 3.0).max(160.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for p in PRESETS {
                    let on = self.draft.output_height == p.height
                        && self.draft.fps == p.fps
                        && self.draft.video_bitrate_kbps == p.kbps;
                    if preset_card(ui, card_w, p.name, p.summary, p.hint, on) {
                        self.draft.output_height = p.height;
                        self.draft.fps = p.fps;
                        self.draft.video_bitrate_kbps = p.kbps;
                    }
                }
            });
        });

        section(ui, "Quality & capture", |ui| {
            row(ui, "Replay duration", |ui| {
                ui.add(egui::Slider::new(&mut self.draft.buffer_seconds, 5..=300).suffix(" s"));
            });
            row(ui, "Keep recording after hotkey", |ui| {
                for s in [0u32, 3, 5, 10] {
                    let label = if s == 0 { "Off".to_string() } else { format!("+{s} s") };
                    if pill_choice(ui, self.draft.clip_after_seconds == s, &label) {
                        self.draft.clip_after_seconds = s;
                    }
                }
            });
            if self.draft.clip_after_seconds > 0 {
                ui.label(
                    RichText::new(format!(
                        "Clips keep the full replay before the hotkey plus {} s after it (saved once that time has passed).",
                        self.draft.clip_after_seconds
                    ))
                    .small()
                    .color(MUTED),
                );
            }
            row(ui, "Frame rate", |ui| {
                for fps in [30u32, 60, 120] {
                    if pill_choice(ui, self.draft.fps == fps, &format!("{fps} fps")) {
                        self.draft.fps = fps;
                    }
                }
            });
            row(ui, "Resolution", |ui| {
                let label = |h: u32| if h == 0 { "Native (screen)".to_string() } else { format!("{h}p") };
                egui::ComboBox::from_id_salt("res")
                    .selected_text(label(self.draft.output_height))
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        for h in [0, 2160, 1440, 1080, 720, 480] {
                            ui.selectable_value(&mut self.draft.output_height, h, label(h));
                        }
                    });
            });
            row(ui, "Video bitrate", |ui| {
                let mut mbps = self.draft.video_bitrate_kbps as f32 / 1000.0;
                if ui.add(egui::Slider::new(&mut mbps, 2.0..=50.0).step_by(1.0).suffix(" Mbps")).changed() {
                    self.draft.video_bitrate_kbps = (mbps * 1000.0) as u32;
                }
            });
            row(ui, "Video codec", |ui| {
                for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
                    let supported = self.hw_codecs.contains(&codec) || codec == VideoCodec::H264;
                    let resp = ui.add_enabled_ui(supported, |ui| {
                        pill_choice(ui, self.draft.video_codec == codec, codec.short_name())
                    });
                    if resp.inner {
                        self.draft.video_codec = codec;
                    }
                    if !supported {
                        resp.response.on_disabled_hover_text(format!(
                            "No hardware {} encoder detected on this GPU",
                            codec.short_name()
                        ));
                    } else {
                        resp.response.on_hover_text(codec.label());
                    }
                }
            });
            row(ui, "Capture monitor", |ui| {
                let label = |name: &str| -> String {
                    self.monitors
                        .iter()
                        .enumerate()
                        .find(|(_, m)| if name.is_empty() { m.primary } else { m.name.eq_ignore_ascii_case(name) })
                        .map(|(i, m)| {
                            format!("Monitor {} — {}×{}{}", i + 1, m.width, m.height, if m.primary { " (primary)" } else { "" })
                        })
                        .unwrap_or_else(|| if name.is_empty() { "Primary".into() } else { format!("{name} (disconnected)") })
                };
                let current = label(&self.draft.monitor);
                egui::ComboBox::from_id_salt("monitor").selected_text(current).width(280.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.draft.monitor, String::new(), "Primary (follows Windows setting)");
                    for m in self.monitors.clone() {
                        let text = label(&m.name);
                        ui.selectable_value(&mut self.draft.monitor, m.name.clone(), text);
                    }
                });
            });
            let chosen = self.monitors.iter().find(|m| {
                if self.draft.monitor.is_empty() { m.primary } else { m.name.eq_ignore_ascii_case(&self.draft.monitor) }
            });
            if chosen.is_some_and(|m| m.hdr) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("● HDR display detected: automatic GPU HDR → SDR tone-mapping is active.")
                        .small()
                        .color(OK),
                );
            }
            ui.add_space(6.0);
            let mb = (self.draft.video_bitrate_kbps + self.draft.audio_bitrate_kbps) as f64
                * self.draft.buffer_seconds as f64
                / 8000.0;
            ui.label(RichText::new(format!("Estimated RAM / full clip size: ≈ {mb:.0} MB")).small().color(MUTED));

            let eff_h = if self.draft.output_height == 0 {
                chosen.map_or(1080, |m| m.height)
            } else {
                self.draft.output_height
            };
            if let Some((msg, suggested_mbps)) =
                bitrate_advisory(eff_h, self.draft.fps, self.draft.video_codec, self.draft.video_bitrate_kbps)
            {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(msg).small().color(Color32::from_rgb(245, 190, 90)));
                    if ui.small_button(format!("Set to {suggested_mbps} Mbps")).clicked() {
                        self.draft.video_bitrate_kbps = suggested_mbps * 1000;
                    }
                });
            }
        });

        section(ui, "Replay storage", |ui| {
            ui.checkbox(&mut self.draft.replay_on_disk, "Keep the replay buffer on disk instead of in RAM");
            let tracks = if self.draft.separate_mic_track && self.draft.system_audio && self.draft.microphone { 3 } else { 1 };
            let kbps = self.draft.video_bitrate_kbps as f64 + (self.draft.audio_bitrate_kbps * tracks) as f64;
            let ram_mb = kbps * 1000.0 / 8.0 * self.draft.buffer_seconds as f64 / 1e6;
            let gb_per_hour = kbps * 1000.0 / 8.0 * 3600.0 / 1e9;
            ui.label(
                RichText::new(format!(
                    "Saves about {ram_mb:.0} MB of RAM at the current settings, but writes about {gb_per_hour:.1} GB per hour of recording to the temp folder (SSD wear). Switching empties the replay buffer.",
                ))
                .small()
                .color(MUTED),
            );
        });

        section(ui, "Full session recording", |ui| {
            ui.checkbox(&mut self.draft.replay_during_session, "Keep a separate replay buffer while recording a full session");
            ui.label(
                RichText::new(
                    "Off: during a full session, the save-clip hotkey reads the last seconds back from the session file instead of keeping a second copy, saving the replay buffer's memory.",
                )
                .small()
                .color(MUTED),
            );
        });

        section(ui, "Game detection & overlay", |ui| {
            ui.checkbox(&mut self.draft.auto_record_games, "Auto-record only when a game is running");
            ui.label(
                RichText::new("Starts replay automatically when a fullscreen/borderless game launches, and stops 5 s after leaving it.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(4.0);
            row(ui, "Always a game", |ui| {
                app_list(
                    ui,
                    "always_games",
                    &mut self.draft.always_games,
                    &mut self.running_apps,
                    &mut self.new_always_game,
                    "e.g. Minecraft",
                    "Detected even in a window (games you don't play fullscreen).",
                );
            });
            row(ui, "Never a game", |ui| {
                app_list(
                    ui,
                    "never_games",
                    &mut self.draft.never_games,
                    &mut self.running_apps,
                    &mut self.new_never_game,
                    "e.g. PotPlayerMini64",
                    "Fullscreen apps that aren't games (video players, viewers…).",
                );
            });
            ui.add_space(6.0);
            ui.checkbox(&mut self.draft.pause_when_locked, "Pause the replay while Windows is locked")
                .on_hover_text("Resumes when you unlock. A full recording in progress is never paused.");
            ui.add_space(6.0);
            ui.checkbox(&mut self.draft.auto_session_games, "Full-record whole game sessions automatically");
            ui.label(
                RichText::new("Starts a full recording when a game launches and saves it when the game closes (Alt-Tabs don't end it). Uses disk space: about 1 GB per 15 min at 10 Mbps.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(6.0);
            ui.checkbox(&mut self.draft.game_window_capture, "Capture game window only (hide desktop & Alt-Tabs)");
            ui.label(
                RichText::new("Targets the active game window instead of the full monitor whenever a game is detected.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(6.0);
            ui.checkbox(&mut self.draft.overlay_notifications, "In-game toast notifications (clip saved, screenshot, mic toggle)");
            ui.label(
                RichText::new("Discreet click-through Windows overlay in the top-right corner — zero game hooking, anti-cheat safe.")
                    .small()
                    .color(MUTED),
            );
        });
    }

    fn audio_tab(&mut self, ui: &mut egui::Ui) {
        if !self.audio_loaded {
            self.audio_loaded = true;
            self.output_devices = crate::sys::wasapi::list_devices(false);
            self.mic_devices = crate::sys::wasapi::list_devices(true);
            self.running_apps = crate::sys::game::list_running_apps();
        }
        section(ui, "Audio sources", |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.draft.system_audio, "System audio (game, Discord, music…)");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Refresh devices").clicked() {
                        self.output_devices = crate::sys::wasapi::list_devices(false);
                        self.mic_devices = crate::sys::wasapi::list_devices(true);
                        self.running_apps = crate::sys::game::list_running_apps();
                    }
                });
            });
            row(ui, "Output device", |ui| {
                let label = |id: &str| -> String {
                    if id.is_empty() {
                        return "Windows default".into();
                    }
                    self.output_devices
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| "Selected device (disconnected)".into())
                };
                let cur = label(&self.draft.audio_output_device);
                ui.add_enabled_ui(self.draft.system_audio && !self.draft.game_audio_only, |ui| {
                    egui::ComboBox::from_id_salt("audio_output_device")
                        .selected_text(cur)
                        .width(300.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.draft.audio_output_device, String::new(), "Windows default");
                            for d in self.output_devices.clone() {
                                let text = if d.default { format!("{} (default)", d.name) } else { d.name.clone() };
                                ui.selectable_value(&mut self.draft.audio_output_device, d.id, text);
                            }
                        });
                });
            });
            ui.add_enabled(
                self.draft.system_audio,
                egui::Checkbox::new(
                    &mut self.draft.game_audio_only,
                    "Game audio only (Windows 11 process loopback — excludes music & browser)",
                ),
            );
            if self.draft.system_audio && self.draft.game_audio_only {
                ui.add_space(4.0);
                row(ui, "Also include apps", |ui| {
                    app_list(
                        ui,
                        "extra_audio_app",
                        &mut self.draft.extra_audio_apps,
                        &mut self.running_apps,
                        &mut self.new_audio_app,
                        "e.g. Discord",
                        "Include voice chat apps (e.g. Discord) alongside your game while keeping Spotify/browser out.",
                    );
                });
            }
            row(ui, "System volume", |ui| {
                ui.add_enabled(
                    self.draft.system_audio,
                    egui::Slider::new(&mut self.draft.system_volume, 0..=200).step_by(5.0).suffix(" %"),
                );
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            ui.checkbox(&mut self.draft.microphone, "Microphone (mixed into main track)");
            row(ui, "Microphone device", |ui| {
                let label = |id: &str| -> String {
                    if id.is_empty() {
                        return "Windows default".into();
                    }
                    self.mic_devices
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| "Selected microphone (disconnected)".into())
                };
                let cur = label(&self.draft.mic_device);
                ui.add_enabled_ui(self.draft.microphone, |ui| {
                    egui::ComboBox::from_id_salt("mic_device")
                        .selected_text(cur)
                        .width(300.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.draft.mic_device, String::new(), "Windows default");
                            for d in self.mic_devices.clone() {
                                let text = if d.default { format!("{} (default)", d.name) } else { d.name.clone() };
                                ui.selectable_value(&mut self.draft.mic_device, d.id, text);
                            }
                        });
                });
            });
            row(ui, "Mic volume", |ui| {
                ui.add_enabled(
                    self.draft.microphone,
                    egui::Slider::new(&mut self.draft.mic_volume, 0..=300).step_by(5.0).suffix(" %"),
                );
            });
            if self.capturing_ptt {
                match capture_ptt_key(ui) {
                    CaptureEvent::Cancelled => self.capturing_ptt = false,
                    CaptureEvent::Captured(k) => {
                        self.capturing_ptt = false;
                        self.draft.mic_ptt_key = k;
                    }
                    CaptureEvent::Pending => {}
                }
            }
            row(ui, "Push-to-Talk", |ui| {
                ui.add_enabled_ui(self.draft.microphone, |ui| {
                    let cur = &self.draft.mic_ptt_key;
                    let active = self.capturing_ptt;
                    let text = if active {
                        "Press key or Mouse4/5…".to_string()
                    } else if cur.is_empty() {
                        "Disabled (always on)".to_string()
                    } else {
                        cur.clone()
                    };
                    let mut btn = egui::Button::new(
                        RichText::new(text)
                            .monospace()
                            .color(if active { Color32::WHITE } else if cur.is_empty() { MUTED } else { TEXT }),
                    )
                    .min_size(egui::vec2(210.0, 28.0));
                    if active {
                        btn = btn.fill(Color32::from_rgb(28, 28, 34)).stroke(Stroke::new(1.5, ACCENT));
                    }
                    if ui.add(btn).clicked() {
                        self.capturing_ptt = !active;
                    }
                    if active && ui.button("Cancel").clicked() {
                        self.capturing_ptt = false;
                    }
                    if !active && !cur.is_empty() && ui.button("Disable").clicked() {
                        self.draft.mic_ptt_key.clear();
                    }
                });
            });
            ui.add_enabled(
                self.draft.microphone,
                egui::Checkbox::new(&mut self.draft.mic_noise_gate, "Noise gate (cuts keyboard & background hum between speech)"),
            );
            ui.add_enabled(
                self.draft.microphone,
                egui::Checkbox::new(
                    &mut self.draft.separate_mic_track,
                    "Separate Game & Mic tracks (remove your voice from clips after recording)",
                ),
            );
        });

        section(ui, "AAC encoding", |ui| {
            row(ui, "Audio quality", |ui| {
                for k in [96u32, 128, 160, 192] {
                    if pill_choice(ui, self.draft.audio_bitrate_kbps == k, &format!("{k} kbps")) {
                        self.draft.audio_bitrate_kbps = k;
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(RichText::new("AAC-LC stereo 48 kHz (192 kbps is Windows Media Foundation's native cap).").small().color(MUTED));
        });
    }

    fn hotkeys_tab(&mut self, ui: &mut egui::Ui, toasts: &mut Toasts) {
        if let Some(which) = self.capturing_hotkey {
            match capture_hotkey(ui) {
                CaptureEvent::Cancelled => self.capturing_hotkey = None,
                CaptureEvent::Captured(h) => {
                    self.capturing_hotkey = None;
                    let all = [
                        &self.draft.hotkey,
                        &self.draft.screenshot_hotkey,
                        &self.draft.mic_hotkey,
                        &self.draft.record_hotkey,
                        &self.draft.bookmark_hotkey,
                        &self.draft.short_clip_hotkey,
                        &self.draft.pause_hotkey,
                    ];
                    let taken = all
                        .iter()
                        .enumerate()
                        .any(|(i, k)| i != which as usize && !k.is_empty() && crate::config::same_hotkey(k, &h));
                    match h.parse::<global_hotkey::hotkey::HotKey>() {
                        Ok(_) if taken => toasts.err(format!("{h} is already used by another Clipr hotkey")),
                        Ok(_) if which == 0 => self.draft.hotkey = h,
                        Ok(_) if which == 1 => self.draft.screenshot_hotkey = h,
                        Ok(_) if which == 2 => self.draft.mic_hotkey = h,
                        Ok(_) if which == 3 => self.draft.record_hotkey = h,
                        Ok(_) if which == 4 => self.draft.bookmark_hotkey = h,
                        Ok(_) if which == 5 => self.draft.short_clip_hotkey = h,
                        Ok(_) => self.draft.pause_hotkey = h,
                        Err(e) => toasts.err(format!("Unsupported hotkey ({h}): {e}")),
                    }
                }
                CaptureEvent::Pending => {}
            }
        }

        let held_preview = ui.input(|i| format_held_modifiers(&i.modifiers));

        section(ui, "Global hotkeys", |ui| {
            for (which, label) in [
                (0u8, "Save clip"),
                (1u8, "Take screenshot"),
                (2u8, "Toggle microphone"),
                (3u8, "Start / stop full recording"),
                (4u8, "Bookmark (chapter in full recording)"),
                (5u8, "Save short clip (last seconds only)"),
                (6u8, "Pause / resume recording"),
            ] {
                row(ui, label, |ui| {
                    let current = match which {
                        0 => &self.draft.hotkey,
                        1 => &self.draft.screenshot_hotkey,
                        2 => &self.draft.mic_hotkey,
                        3 => &self.draft.record_hotkey,
                        4 => &self.draft.bookmark_hotkey,
                        5 => &self.draft.short_clip_hotkey,
                        _ => &self.draft.pause_hotkey,
                    };
                    let active = self.capturing_hotkey == Some(which);
                    let text = if active {
                        if held_preview.is_empty() {
                            "Press a key combo…".to_string()
                        } else {
                            format!("{held_preview}…")
                        }
                    } else if current.is_empty() {
                        "Disabled".to_string()
                    } else {
                        current.clone()
                    };
                    let mut btn = egui::Button::new(
                        RichText::new(text)
                            .monospace()
                            .color(if active { Color32::WHITE } else if current.is_empty() { MUTED } else { TEXT }),
                    )
                    .min_size(egui::vec2(240.0, 32.0));
                    if active {
                        btn = btn.fill(Color32::from_rgb(28, 28, 34)).stroke(Stroke::new(1.5, ACCENT));
                    }
                    if ui.add(btn).clicked() {
                        self.capturing_hotkey = if active { None } else { Some(which) };
                    }
                    if active && ui.button("Cancel").clicked() {
                        self.capturing_hotkey = None;
                    }
                    if which > 0 && self.capturing_hotkey.is_none() && !current.is_empty() && ui.button("Disable").clicked() {
                        match which {
                            1 => self.draft.screenshot_hotkey.clear(),
                            2 => self.draft.mic_hotkey.clear(),
                            3 => self.draft.record_hotkey.clear(),
                            4 => self.draft.bookmark_hotkey.clear(),
                            5 => self.draft.short_clip_hotkey.clear(),
                            _ => self.draft.pause_hotkey.clear(),
                        }
                    }
                });
            }
            row(ui, "Screenshot format", |ui| {
                use crate::config::ScreenshotFormat;
                for (f, label) in [(ScreenshotFormat::Png, "PNG"), (ScreenshotFormat::Jpg, "JPG")] {
                    if pill_choice(ui, self.draft.screenshot_format == f, label) {
                        self.draft.screenshot_format = f;
                    }
                }
                let note = match self.draft.screenshot_format {
                    ScreenshotFormat::Png => "lossless; a 4K game screenshot is often 5–15 MB",
                    ScreenshotFormat::Jpg => "much smaller for game scenes (not for plain desktop or text)",
                };
                ui.label(RichText::new(note).small().color(MUTED));
            });
            row(ui, "Copy screenshots", |ui| {
                ui.checkbox(&mut self.draft.copy_screenshots, "Also copy each screenshot to the clipboard")
                    .on_hover_text("Ready to paste with Ctrl+V in Discord, a mail, Explorer…");
            });
            row(ui, "Short clip length", |ui| {
                for k in [10u32, 15, 30, 60] {
                    if pill_choice(ui, self.draft.short_clip_seconds == k, &format!("{k} s")) {
                        self.draft.short_clip_seconds = k;
                    }
                }
            });
            if !self.draft.short_clip_hotkey.is_empty() && self.draft.short_clip_seconds >= self.draft.buffer_seconds {
                ui.label(
                    RichText::new(format!(
                        "The replay only keeps {} s, so short clips will be as long as normal ones.",
                        self.draft.buffer_seconds
                    ))
                    .small()
                    .color(MUTED),
                );
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("Hold Ctrl, Alt, or Shift then press a key (or F1–F24 directly). Press Esc to cancel.")
                    .small()
                    .color(MUTED),
            );
        });

        section(ui, "Behavior", |ui| {
            ui.checkbox(&mut self.draft.sound_on_save, "Confirmation beep when saving a clip");
            ui.checkbox(&mut self.draft.name_by_game, "Name clips after the active game (e.g. VALORANT_2026-12-01_21-04-12)");
        });
    }

    fn storage_tab(&mut self, ui: &mut egui::Ui, app_dir: &std::path::Path, toasts: &mut Toasts) {
        section(ui, "Clip storage", |ui| {
            row(ui, "Clips folder", |ui| {
                ui.label(RichText::new(self.draft.output_dir.display().to_string()).monospace().color(TEXT));
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Change…").clicked() {
                    if let Some(p) = crate::sys::shell::pick_folder(Some(self.draft.output_dir.clone())) {
                        self.draft.output_dir = p;
                    }
                }
                if ui.button("Open").clicked() {
                    let _ = std::fs::create_dir_all(&self.draft.output_dir);
                    crate::sys::shell_open(&self.draft.output_dir);
                }
                if ui.button("Default").clicked() {
                    self.draft.output_dir = crate::paths::default_output_dir();
                }
            });
            ui.add_space(4.0);
            ui.checkbox(&mut self.draft.folder_per_game, "One subfolder per game")
                .on_hover_text(r"Clips, screenshots and full recordings of a game go to <clips folder>\<game>. The library still shows everything.");
            if self.draft.folder_per_game
                && ui
                    .small_button("Sort existing clips into game folders")
                    .on_hover_text("Moves Clipr recordings already in the clips folder into their game's subfolder (clips without a game stay put)")
                    .clicked()
            {
                match crate::paths::organize_by_game(&self.draft.output_dir) {
                    (n, None) => toasts.ok(format!("{n} file(s) moved into game folders")),
                    (n, Some(e)) => toasts.err(format!("{n} moved, then: {e}")),
                }
            }
            if !self.draft.folder_per_game
                && ui
                    .small_button("Move clips out of game folders")
                    .on_hover_text("Moves videos and screenshots from Clipr's game subfolders back to the clips folder (other subfolders are left alone)")
                    .clicked()
            {
                match crate::paths::flatten_game_folders(&self.draft.output_dir) {
                    (n, None) => toasts.ok(format!("{n} file(s) moved to the clips folder")),
                    (n, Some(e)) => toasts.err(format!("{n} moved, then: {e}")),
                }
            }
            ui.add_space(8.0);
            row(ui, "Maximum storage", |ui| {
                let mut limited = self.draft.max_storage_gb > 0;
                if ui.checkbox(&mut limited, "Limit").changed() {
                    self.draft.max_storage_gb = if limited { 20 } else { 0 };
                }
                if limited {
                    ui.add(egui::Slider::new(&mut self.draft.max_storage_gb, 1..=500).logarithmic(true).suffix(" GB"));
                }
            });
            row(ui, "Delete clips after", |ui| {
                let mut limited = self.draft.max_age_days > 0;
                if ui.checkbox(&mut limited, "Limit").changed() {
                    self.draft.max_age_days = if limited { 30 } else { 0 };
                }
                if limited {
                    ui.add(egui::Slider::new(&mut self.draft.max_age_days, 1..=365).logarithmic(true).suffix(" days"));
                }
            });
            if self.draft.max_storage_gb > 0 || self.draft.max_age_days > 0 {
                ui.label(
                    RichText::new("Older clips (excluding favorites) are moved to the Recycle Bin automatically.")
                        .small()
                        .color(MUTED),
                );
            }
        });

        section(ui, "Link sharing (Upload)", |ui| {
            row(ui, "Upload provider", |ui| {
                for p in [
                    UploadProvider::Litterbox,
                    UploadProvider::Catbox,
                    UploadProvider::Discord,
                    UploadProvider::Youtube,
                    UploadProvider::Custom,
                ] {
                    if pill_choice(ui, self.draft.upload_provider == p, p.short_name()) {
                        self.draft.upload_provider = p;
                    }
                    let _ = p.label();
                }
            });
            ui.add_space(4.0);
            match self.draft.upload_provider {
                UploadProvider::Litterbox => {
                    row(ui, "Link expiry", |ui| {
                        for exp in ["1h", "12h", "24h", "72h"] {
                            if pill_choice(ui, self.draft.upload_expiry == exp, exp) {
                                self.draft.upload_expiry = exp.into();
                            }
                        }
                    });
                    ui.label(
                        RichText::new("Free temporary hosting via litterbox.catbox.moe (no account, up to 1 GB). Link is copied automatically.")
                            .small()
                            .color(MUTED),
                    );
                }
                UploadProvider::Catbox => {
                    row(ui, "Userhash (optional)", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.upload_userhash)
                                .password(true)
                                .hint_text("Leave empty for anonymous upload")
                                .desired_width(300.0),
                        );
                    });
                    ui.label(
                        RichText::new("Permanent hosting via catbox.moe (no account needed, up to 200 MB). Link is copied automatically.")
                            .small()
                            .color(MUTED),
                    );
                }
                UploadProvider::Discord => {
                    row(ui, "Webhook URL", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.upload_url)
                                .hint_text("https://discord.com/api/webhooks/…")
                                .password(true)
                                .desired_width(380.0),
                        );
                    });
                    ui.label(
                        RichText::new("Sends clips directly to your Discord channel (auto-compresses MP4s > 9.5 MB) and copies the CDN link.")
                            .small()
                            .color(MUTED),
                    );
                }
                UploadProvider::Youtube => {
                    row(ui, "Default privacy", |ui| {
                        for (val, lbl) in [("unlisted", "Unlisted"), ("private", "Private"), ("public", "Public")] {
                            if pill_choice(ui, self.draft.youtube_privacy == val, lbl) {
                                self.draft.youtube_privacy = val.into();
                            }
                        }
                    });
                    row(ui, "OAuth Client ID", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.youtube_client_id)
                                .hint_text("1234567890-xxxx.apps.googleusercontent.com")
                                .desired_width(380.0),
                        );
                    });
                    row(ui, "OAuth Client Secret", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.youtube_client_secret)
                                .password(true)
                                .hint_text("GOCSPX-…")
                                .desired_width(380.0),
                        );
                    });
                    row(ui, "YouTube account", |ui| {
                        let signed_in = !self.draft.youtube_refresh_token.trim().is_empty();
                        if let Some((_, cancel)) = &self.yt_auth {
                            ui.spinner();
                            ui.label(RichText::new("Waiting for Google sign-in in browser…").color(TEXT));
                            if ui.button("Cancel").clicked() {
                                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        } else if signed_in {
                            ui.label(RichText::new("● Connected").color(OK).strong());
                            ui.add_space(6.0);
                            if ui.button("Sign out").clicked() {
                                self.draft.youtube_refresh_token.clear();
                                toasts.ok("Disconnected from YouTube (click Save to persist)");
                            }
                        } else {
                            let can_sign_in = !self.draft.youtube_client_id.trim().is_empty()
                                && !self.draft.youtube_client_secret.trim().is_empty();
                            let btn = egui::Button::new(RichText::new("Sign in with Google").color(Color32::BLACK).strong())
                                .fill(ACCENT);
                            if ui.add_enabled(can_sign_in, btn).clicked() {
                                let cid = self.draft.youtube_client_id.clone();
                                let csec = self.draft.youtube_client_secret.clone();
                                let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                                let c2 = cancel.clone();
                                let (tx, rx) = std::sync::mpsc::channel();
                                if std::thread::Builder::new()
                                    .name("clipr-yt-oauth".into())
                                    .spawn(move || {
                                        let r = crate::sys::upload::youtube_sign_in(&cid, &csec, &c2);
                                        let _ = tx.send(r);
                                    })
                                    .is_ok()
                                {
                                    self.yt_auth = Some((rx, cancel));
                                }
                            }
                        }
                        if ui.button("Google Cloud Console ↗").clicked() {
                            crate::sys::shell::open_url("https://console.cloud.google.com/apis/credentials");
                        }
                    });
                    ui.label(
                        RichText::new("Uses YouTube Data API v3 (Desktop OAuth client). Enable 'YouTube Data API v3' in Google Cloud, create an OAuth Desktop App credential, paste the ID & Secret above, and click Sign in. Uploaded videos copy a https://youtu.be/… link.")
                            .small()
                            .color(MUTED),
                    );
                }
                UploadProvider::Custom => {
                    row(ui, "POST endpoint URL", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.upload_url)
                                .hint_text("https://your-server.example/upload")
                                .desired_width(380.0),
                        );
                    });
                    ui.label(
                        RichText::new("Multipart POST (field \"file\"). Expects a plain URL or JSON {\"url\": \"...\"} in the response.")
                            .small()
                            .color(MUTED),
                    );
                }
            }
        });

        section(ui, "Windows integration", |ui| {
            if ui.checkbox(&mut self.start_menu, "Show Clipr in Start Menu").changed() {
                match crate::sys::shell::set_start_menu(self.start_menu) {
                    Ok(()) => toasts.ok(if self.start_menu { "Added Clipr to Start Menu" } else { "Removed Clipr from Start Menu" }),
                    Err(e) => {
                        self.start_menu = !self.start_menu;
                        toasts.err(format!("{e:#}"));
                    }
                }
            }
            if ui
                .checkbox(&mut self.open_with, "Show Clipr in \"Open with\" for MP4 videos and images")
                .on_hover_text("Right-click a clip or screenshot in File Explorer → Open with → Clipr (opens it in the library window)")
                .changed()
            {
                match crate::sys::shell::set_open_with(self.open_with) {
                    Ok(()) => toasts.ok(if self.open_with { "Clipr added to \"Open with\"" } else { "Clipr removed from \"Open with\"" }),
                    Err(e) => {
                        self.open_with = !self.open_with;
                        toasts.err(format!("{e:#}"));
                    }
                }
            }
            if ui.checkbox(&mut self.autostart, "Launch Clipr on Windows startup (background)").changed() {
                match crate::sys::shell::set_autostart(self.autostart) {
                    Ok(()) => toasts.ok(if self.autostart { "Autostart enabled" } else { "Autostart disabled" }),
                    Err(e) => {
                        self.autostart = !self.autostart;
                        toasts.err(format!("{e:#}"));
                    }
                }
            }
        });

        section(ui, "Diagnostics", |ui| {
            ui.label(
                RichText::new(format!(
                    "Config: {}\nLog: {}",
                    Config::path(app_dir).display(),
                    app_dir.join("clipr.log").display()
                ))
                .small()
                .monospace()
                .color(MUTED),
            );
            ui.horizontal(|ui| {
                let log = app_dir.join("clipr.log");
                if ui.add_enabled(log.is_file(), egui::Button::new("Open log")).clicked() {
                    crate::sys::shell_open(&log);
                }
                if ui.button("Show in folder").on_hover_text("Config, log and caches").clicked() {
                    crate::sys::shell_open(app_dir);
                }
            });
        });
    }
}

fn tab_button(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(14.0),
        if selected { Color32::WHITE } else { MUTED },
    );
    let size = egui::vec2(galley.size().x + 24.0, 34.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let color = if selected || resp.hovered() { Color32::WHITE } else { MUTED };
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(14.0), color);
    if selected {
        let line = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 8.0, rect.bottom() - 2.0),
            egui::pos2(rect.right() - 8.0, rect.bottom()),
        );
        ui.painter().rect_filled(line, CornerRadius::same(1), ACCENT);
    }
    resp.clicked()
}

fn preset_card(ui: &mut egui::Ui, w: f32, title: &str, summary: &str, hint: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 82.0), Sense::click());
    let hovered = resp.hovered();
    let fill = if selected {
        Color32::from_rgb(24, 24, 29)
    } else if hovered {
        CARD_HOVER
    } else {
        CARD
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT)
    } else if hovered {
        Stroke::new(1.0, BORDER_HOVER)
    } else {
        Stroke::new(1.0, BORDER)
    };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(10), fill);
    p.rect_stroke(rect, CornerRadius::same(10), stroke, StrokeKind::Inside);

    // Petit bouton radio minimaliste (style WinRust Setup).
    let rc = egui::pos2(rect.left() + 18.0, rect.top() + 22.0);
    p.circle_stroke(rc, 6.0, Stroke::new(1.4, if selected { Color32::WHITE } else { MUTED }));
    if selected {
        p.circle_filled(rc, 3.0, Color32::WHITE);
    }
    p.text(
        egui::pos2(rect.left() + 34.0, rect.top() + 22.0),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(14.5),
        if selected { Color32::WHITE } else { TEXT },
    );
    p.text(
        egui::pos2(rect.left() + 14.0, rect.top() + 45.0),
        egui::Align2::LEFT_CENTER,
        summary,
        egui::FontId::proportional(12.5),
        TEXT,
    );
    p.text(
        egui::pos2(rect.left() + 14.0, rect.top() + 64.0),
        egui::Align2::LEFT_CENTER,
        hint,
        egui::FontId::proportional(11.5),
        MUTED,
    );
    resp.clicked()
}

fn pill_choice(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let btn = egui::Button::new(RichText::new(label).color(if selected { Color32::WHITE } else { MUTED }))
        .fill(if selected { Color32::from_rgb(28, 28, 35) } else { CARD })
        .stroke(if selected { Stroke::new(1.4, ACCENT) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(CornerRadius::same(8));
    ui.add(btn).clicked()
}

/// Liste d'exécutables modifiable : puces (clic = retirer), ajout depuis les
/// applis ouvertes (listées à la première ouverture du menu) ou par nom.
fn app_list(
    ui: &mut egui::Ui,
    id: &str,
    list: &mut Vec<String>,
    running: &mut Vec<String>,
    new_name: &mut String,
    hint: &str,
    help: &str,
) {
    ui.vertical(|ui| {
        ui.horizontal_wrapped(|ui| {
            let mut remove_idx = None;
            for (i, app) in list.iter().enumerate() {
                let chip = egui::Button::new(RichText::new(format!("{app}  ×")).small().color(Color32::WHITE))
                    .fill(Color32::from_rgb(28, 28, 35))
                    .stroke(Stroke::new(1.0, BORDER_HOVER))
                    .corner_radius(CornerRadius::same(12));
                if ui.add(chip).on_hover_text("Remove").clicked() {
                    remove_idx = Some(i);
                }
            }
            if let Some(i) = remove_idx {
                list.remove(i);
            }
        });
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt(("pick_app", id)).selected_text("Add running app…").width(175.0).show_ui(ui, |ui| {
                if running.is_empty() {
                    *running = crate::sys::game::list_running_apps();
                }
                for app in running.iter() {
                    if !list.iter().any(|x| x.eq_ignore_ascii_case(app)) && ui.selectable_label(false, app).clicked() {
                        list.push(app.clone());
                    }
                }
            });
            ui.add(egui::TextEdit::singleline(new_name).hint_text(hint).desired_width(130.0));
            if ui.button("Add").clicked() {
                let clean = new_name.trim().trim_end_matches(".exe").to_string();
                if !clean.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(&clean)) {
                    list.push(clean);
                }
                new_name.clear();
            }
        });
        ui.label(RichText::new(help).small().color(MUTED));
    });
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(8.0);
            add(ui);
        });
    ui.add_space(12.0);
}

fn row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(180.0, 26.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(180.0);
            ui.label(RichText::new(label).color(MUTED));
        });
        add(ui);
    });
}

enum CaptureEvent {
    Pending,
    Cancelled,
    Captured(String),
}

/// Capture une touche simple ou un bouton de souris (Mouse3/Mouse4/Mouse5) pour le Push-to-Talk.
fn capture_ptt_key(ui: &egui::Ui) -> CaptureEvent {
    ui.input(|i| {
        for ev in &i.events {
            match ev {
                egui::Event::PointerButton { button, pressed: true, .. } => match button {
                    egui::PointerButton::Middle => return CaptureEvent::Captured("Mouse3".into()),
                    egui::PointerButton::Extra1 => return CaptureEvent::Captured("Mouse4".into()),
                    egui::PointerButton::Extra2 => return CaptureEvent::Captured("Mouse5".into()),
                    _ => {}
                },
                egui::Event::Key { key, pressed: true, .. } => {
                    if *key == Key::Escape {
                        return CaptureEvent::Cancelled;
                    }
                    if let Some(name) = ptt_key_name(*key) {
                        if crate::sys::ptt::parse_vk(&name).is_some() {
                            return CaptureEvent::Captured(name);
                        }
                    }
                }
                _ => {}
            }
        }
        CaptureEvent::Pending
    })
}

fn ptt_key_name(k: Key) -> Option<String> {
    match k {
        Key::AltLeft => Some("LeftAlt".into()),
        Key::AltRight => Some("RightAlt".into()),
        Key::ControlLeft => Some("LeftCtrl".into()),
        Key::ControlRight => Some("RightCtrl".into()),
        Key::ShiftLeft => Some("LeftShift".into()),
        Key::ShiftRight => Some("RightShift".into()),
        Key::CapsLock => Some("CapsLock".into()),
        Key::Tab => Some("Tab".into()),
        Key::Space => Some("Space".into()),
        Key::Num0 | Key::Num1 | Key::Num2 | Key::Num3 | Key::Num4 | Key::Num5 | Key::Num6 | Key::Num7 | Key::Num8 | Key::Num9 => {
            let n = k.name();
            Some(n[n.len() - 1..].to_string())
        }
        Key::Escape | Key::SuperLeft | Key::SuperRight | Key::Menu | Key::Fn => None,
        _ => Some(k.name().to_string()),
    }
}

fn format_held_modifiers(m: &egui::Modifiers) -> String {
    let mut s = String::new();
    if m.ctrl {
        s.push_str("Ctrl+");
    }
    if m.alt {
        s.push_str("Alt+");
    }
    if m.shift {
        s.push_str("Shift+");
    }
    s
}

/// Lit la prochaine combinaison tapée (au moins un modificateur, sauf F1-F24).
/// Les touches de modificateurs seules (Alt, Ctrl, Shift, Win) sont ignorées
/// afin de laisser le temps d'appuyer sur la touche principale (ex. Alt+F9).
fn capture_hotkey(ui: &egui::Ui) -> CaptureEvent {
    ui.input(|i| {
        for ev in &i.events {
            if let egui::Event::Key { key, pressed: true, modifiers, .. } = ev {
                let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                let alt = modifiers.alt || i.modifiers.alt;
                let shift = modifiers.shift || i.modifiers.shift;
                if *key == Key::Escape && !(ctrl || alt || shift) {
                    return CaptureEvent::Cancelled;
                }
                let Some(name) = key_name(*key) else {
                    continue;
                };
                let is_f = name.starts_with('F') && name.len() > 1 && name[1..].chars().all(|c| c.is_ascii_digit());
                if !(ctrl || alt || shift) && !is_f {
                    continue;
                }
                let mut s = String::new();
                if ctrl {
                    s.push_str("Ctrl+");
                }
                if alt {
                    s.push_str("Alt+");
                }
                if shift {
                    s.push_str("Shift+");
                }
                s.push_str(&name);
                return CaptureEvent::Captured(s);
            }
        }
        CaptureEvent::Pending
    })
}

fn key_name(k: Key) -> Option<String> {
    match k {
        // egui 0.37 émet des Event::Key distincts pour les modificateurs :
        // on les ignore pour ne pas interrompre la capture dès l'appui sur Alt/Ctrl/Shift.
        Key::ShiftLeft
        | Key::ShiftRight
        | Key::ControlLeft
        | Key::ControlRight
        | Key::AltLeft
        | Key::AltRight
        | Key::SuperLeft
        | Key::SuperRight
        | Key::CapsLock
        | Key::NumLock
        | Key::ScrollLock
        | Key::Menu
        | Key::Fn
        | Key::Escape
        | Key::Backspace
        | Key::Tab => None,
        Key::Num0
        | Key::Num1
        | Key::Num2
        | Key::Num3
        | Key::Num4
        | Key::Num5
        | Key::Num6
        | Key::Num7
        | Key::Num8
        | Key::Num9 => {
            let n = k.name();
            Some(format!("Digit{}", &n[n.len() - 1..]))
        }
        _ => {
            let n = k.name();
            if n.len() == 1 && n.chars().all(|c| c.is_ascii_alphabetic()) {
                Some(format!("Key{n}"))
            } else {
                Some(n.to_string())
            }
        }
    }
}

/// Renvoie un avertissement + bitrate conseillé (Mbps) si le débit choisi est
/// nettement trop haut ou trop bas pour `(height, fps, codec)`.
fn bitrate_advisory(height: u32, fps: u32, codec: VideoCodec, kbps: u32) -> Option<(String, u32)> {
    let mbps = (kbps as f64 / 1000.0).round() as u32;
    let pixel_scale = (height.max(240) as f64 / 1080.0).powi(2).clamp(0.2, 4.0);
    let fps_scale = match fps {
        0..=30 => 0.65,
        31..=60 => 1.0,
        _ => 1.55,
    };
    let codec_scale = match codec {
        VideoCodec::H264 => 1.0,
        VideoCodec::Hevc => 0.72,
        VideoCodec::Av1 => 0.65,
    };
    let scale = pixel_scale * fps_scale * codec_scale;
    let rec_min = (10.0 * scale).round().clamp(2.0, 40.0) as u32;
    let rec_max = ((20.0 * scale).round() as u32).clamp(rec_min + 2, 50);
    let sweet = ((14.0 * scale).round() as u32).clamp(rec_min, rec_max);
    let low = ((6.0 * scale).round() as u32).clamp(2, rec_min);
    let high = ((26.0 * scale).round() as u32).clamp((rec_max + 2).min(50), 50);

    if mbps > high && high < 50 {
        Some((
            format!(
                "⚠ High bitrate for {height}p {fps}fps {} — {rec_min}–{rec_max} Mbps gives similar quality with much smaller files.",
                codec.short_name()
            ),
            sweet,
        ))
    } else if mbps < low {
        Some((
            format!(
                "⚠ Low bitrate for {height}p {fps}fps {} — fast motion may look blocky (recommended: {rec_min}–{rec_max} Mbps).",
                codec.short_name()
            ),
            sweet,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_keys_do_not_terminate_hotkey_capture() {
        for k in [
            Key::AltLeft,
            Key::AltRight,
            Key::ControlLeft,
            Key::ControlRight,
            Key::ShiftLeft,
            Key::ShiftRight,
            Key::SuperLeft,
            Key::SuperRight,
        ] {
            assert_eq!(key_name(k), None, "le modificateur {k:?} doit être ignoré");
        }
        assert_eq!(key_name(Key::F9).as_deref(), Some("F9"));
        assert_eq!(key_name(Key::S).as_deref(), Some("KeyS"));
        assert_eq!(key_name(Key::Num5).as_deref(), Some("Digit5"));
        assert!("Alt+F9".parse::<global_hotkey::hotkey::HotKey>().is_ok());
    }

    #[test]
    fn bitrate_advisory_warns_when_overkill_or_too_low() {
        // 720p60 H.264 à 40 Mbps : trop haut
        let (msg, sug) = bitrate_advisory(720, 60, VideoCodec::H264, 40_000).unwrap();
        assert!(msg.contains("High bitrate"));
        assert!((5..=10).contains(&sug));
        // 720p60 H.264 à 8 Mbps : parfait
        assert!(bitrate_advisory(720, 60, VideoCodec::H264, 8_000).is_none());
        // 1080p60 H.264 à 12 Mbps et 20 Mbps (presets Balanced & High) : parfait
        assert!(bitrate_advisory(1080, 60, VideoCodec::H264, 12_000).is_none());
        assert!(bitrate_advisory(1080, 60, VideoCodec::H264, 20_000).is_none());
        // 1080p60 H.264 à 3 Mbps : trop bas
        let (msg, _) = bitrate_advisory(1080, 60, VideoCodec::H264, 3_000).unwrap();
        assert!(msg.contains("Low bitrate"));
        // 4K60 H.264 à 50 Mbps : jamais considéré trop haut
        assert!(bitrate_advisory(2160, 60, VideoCodec::H264, 50_000).is_none());
    }
}
