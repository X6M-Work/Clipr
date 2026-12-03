//! Interface graphique (`clipr --ui`) : disposition inspirée de Medal.tv avec
//! thème sombre monochrome (style WinRust Plus). Processus séparé de
//! l'enregistreur : sa mémoire est entièrement rendue à la fermeture.

mod gallery;
mod image_view;
mod library;
mod player_view;
mod settings;
mod style;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Sense, Stroke, StrokeKind};

use crate::config::Config;
use crate::sys::ipc;
use library::Library;
use style::{fmt_size, ACCENT, BG, BORDER, BORDER_HOVER, CARD, CARD_HOVER, MUTED, OK, PANEL, REC, SIDEBAR, TEXT, WARN};

pub fn run(app_dir: &Path, open: Option<PathBuf>) -> Result<()> {
    if crate::sys::shell::focus_ui() {
        return Ok(()); // déjà ouverte : ramenée au premier plan
    }
    // MTA pour Media Foundation ; le glisser-déposer de winit (qui exige
    // OleInitialize en STA sur ce thread) est donc désactivé.
    let _com = crate::sys::com::ComGuard::init_mta()?;
    let _mf = crate::sys::com::MfGuard::start()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(crate::sys::shell::UI_TITLE)
            .with_inner_size([1240.0, 780.0])
            .with_min_inner_size([860.0, 540.0])
            .with_drag_and_drop(false)
            .with_icon(app_icon()),
        ..Default::default()
    };
    let dir = app_dir.to_path_buf();
    eframe::run_native(
        crate::sys::shell::UI_TITLE,
        options,
        Box::new(move |cc| {
            style::apply(&cc.egui_ctx);
            let mut app = ClipApp::new(dir, cc.egui_ctx.clone());
            if let Some(p) = open {
                app.open_clip(p);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("interface : {e}"))
}

fn app_icon() -> egui::IconData {
    const N: u32 = 64;
    egui::IconData { rgba: crate::icon::rgba(N, true), width: N, height: N }
}

// ---------------------------------------------------------------------------
// Notifications éphémères

pub struct Toasts(Vec<(String, bool, Instant)>);

impl Toasts {
    pub fn ok(&mut self, s: impl Into<String>) {
        self.0.push((s.into(), false, Instant::now()));
    }
    pub fn err(&mut self, s: impl Into<String>) {
        self.0.push((s.into(), true, Instant::now()));
    }
    fn show(&mut self, ctx: &egui::Context) {
        self.0.retain(|t| t.2.elapsed() < Duration::from_secs(if t.1 { 7 } else { 4 }));
        if self.0.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -18.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for (text, err, _) in &self.0 {
                    let accent = if *err { REC } else { OK };
                    egui::Frame::new()
                        .fill(PANEL)
                        .stroke(Stroke::new(1.0, if *err { REC.gamma_multiply(0.7) } else { BORDER_HOVER }))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_max_width(420.0);
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 4.0, accent);
                                ui.label(RichText::new(text).color(Color32::WHITE));
                            });
                        });
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq, Clone, Copy)]
enum Page {
    Clips,
    Player,
    Image,
    Settings,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum MediaFilter {
    All,
    Videos,
    Screenshots,
    Favorites,
}

pub(super) struct GalleryCompress {
    pub label: String,
    pub target_mb: u32,
    pub rx: Receiver<anyhow::Result<(PathBuf, u64)>>,
    pub progress: Arc<AtomicU32>,
    pub cancel: Arc<AtomicBool>,
}

pub(super) struct GalleryUpload {
    pub label: String,
    pub provider_name: &'static str,
    pub rx: Receiver<anyhow::Result<crate::sys::upload::UploadResult>>,
    pub progress: Arc<AtomicU32>,
    pub cancel: Arc<AtomicBool>,
}

struct ClipApp {
    app_dir: PathBuf,
    page: Page,
    library: Library,
    player: Option<player_view::PlayerView>,
    /// Capture d'écran affichée (page Image).
    image: Option<image_view::ImageView>,
    /// Contexte egui (chargement des textures hors de `ui`).
    ctx: egui::Context,
    settings: settings::SettingsView,
    toasts: Toasts,
    search: String,
    game: Option<String>,
    filter: MediaFilter,
    compact_grid: bool,
    volume: f32,
    recorder: (bool, bool), // (en cours, en pause)
    recording_session: bool,
    /// Le raccourci global a été refusé par Windows (pris par une autre appli).
    hotkey_failed: bool,
    /// Demandes « dernier clip » venues de l'icône de notification.
    inbox: Option<ipc::UiInbox>,
    /// Sélection multiple (Ctrl+clic) : copier ou mettre à la Corbeille d'un coup.
    selected: std::collections::HashSet<PathBuf>,
    /// Compression rapide en arrière-plan lancée depuis la galerie.
    compressing: Option<GalleryCompress>,
    /// Upload par lien en arrière-plan lancé depuis la galerie.
    uploading: Option<GalleryUpload>,
    last_status: Instant,
}

impl ClipApp {
    fn new(app_dir: PathBuf, ctx: egui::Context) -> Self {
        let cfg = Config::load(&app_dir);
        let mut library = Library::new(cfg.output_dir.clone());
        library.refresh(true);
        Self {
            app_dir,
            page: Page::Clips,
            library,
            player: None,
            image: None,
            ctx,
            settings: settings::SettingsView::new(cfg),
            toasts: Toasts(Vec::new()),
            search: String::new(),
            game: None,
            filter: MediaFilter::All,
            compact_grid: false,
            volume: 0.8,
            recorder: (ipc::recorder_running(), ipc::recorder_paused()),
            recording_session: ipc::recorder_recording(),
            hotkey_failed: ipc::recorder_hotkey_failed(),
            last_status: Instant::now(),
            inbox: ipc::UiInbox::new(),
            selected: Default::default(),
            compressing: None,
            uploading: None,
        }
    }

    fn upload_config(&self) -> crate::sys::upload::UploadConfig {
        let c = self.settings.saved();
        crate::sys::upload::UploadConfig {
            provider: c.upload_provider,
            expiry: c.upload_expiry.clone(),
            url: c.upload_url.clone(),
            userhash: c.upload_userhash.clone(),
            youtube_client_id: c.youtube_client_id.clone(),
            youtube_client_secret: c.youtube_client_secret.clone(),
            youtube_refresh_token: c.youtube_refresh_token.clone(),
            youtube_privacy: c.youtube_privacy.clone(),
        }
    }

    /// Lance un upload par lien depuis la galerie (puis copie le lien dans le presse-papiers).
    pub(super) fn start_gallery_upload(&mut self, src: PathBuf, provider: crate::config::UploadProvider) {
        if let Some(url) = crate::sys::upload::cached_link(&src, provider) {
            let _ = crate::sys::shell::copy_text_to_clipboard(&url);
            self.toasts.ok(format!("{} link copied (already uploaded)", provider.short_name()));
            return;
        }
        if self.uploading.is_some() {
            self.toasts.err("An upload is already running");
            return;
        }
        let mut cfg = self.upload_config();
        cfg.provider = provider;
        let provider_name = cfg.provider.short_name();
        let label = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
        let progress = Arc::new(AtomicU32::new(0f32.to_bits()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-upload".into()).spawn(move || {
            let r = crate::sys::upload::upload(&src, &cfg, &|f| {
                p2.store(f.to_bits(), Ordering::Relaxed);
                !c2.load(Ordering::Relaxed)
            });
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.uploading = Some(GalleryUpload { label, provider_name, rx, progress, cancel });
        }
    }

    /// Lance une compression rapide (ex. 10 Mo Discord) depuis la galerie puis copie le fichier.
    pub(super) fn start_gallery_compress(&mut self, src: PathBuf, target_mb: u32) {
        if self.compressing.is_some() {
            self.toasts.err("A compression is already running");
            return;
        }
        let label = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
        let progress = Arc::new(AtomicU32::new(0f32.to_bits()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-compress".into()).spawn(move || {
            let r = (|| {
                let _com = crate::sys::com::ComGuard::init_mta()?;
                let _mf = crate::sys::com::MfGuard::start()?;
                let dst = crate::sys::transcode::output_path(&src, target_mb);
                let st = crate::sys::transcode::compress(&src, &dst, 0.0, 0.0, target_mb as u64 * 1_000_000, &|f| {
                    p2.store(f.to_bits(), Ordering::Relaxed);
                    !c2.load(Ordering::Relaxed)
                })?;
                Ok((dst, st.bytes))
            })();
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.compressing = Some(GalleryCompress { label, target_mb, rx, progress, cancel });
        }
    }

    fn open_clip(&mut self, path: PathBuf) {
        if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("png") || x.eq_ignore_ascii_case("gif")) {
            self.image = Some(image_view::ImageView::open(path, &self.ctx));
            self.page = Page::Image;
            return;
        }
        self.player = Some(player_view::PlayerView::open(path, self.volume));
        self.page = Page::Player;
    }

    fn close_player(&mut self) {
        if let Some(p) = self.player.take() {
            self.volume = p.volume();
        }
        self.page = Page::Clips;
    }

    fn open_library(&mut self, filter: MediaFilter) {
        self.close_player();
        self.image = None;
        self.filter = filter;
        self.page = Page::Clips;
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        // Marque en haut : logo monochrome + « Clipr » + pastille version (style WinRust Plus).
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let (r, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), Sense::hover());
            style::paint_logo(ui.painter(), r);
            ui.add_space(4.0);
            ui.label(RichText::new("Clipr").size(19.0).strong().color(Color32::WHITE));
            egui::Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(env!("CARGO_PKG_VERSION")).size(11.0).color(MUTED));
                });
        });

        ui.add_space(18.0);
        ui.label(RichText::new("  LIBRARY").size(10.5).strong().color(MUTED));
        ui.add_space(4.0);

        let total = self.library.clips.len();
        let favs = self.library.clips.iter().filter(|c| c.favorite).count();
        let shots = self.library.clips.iter().filter(|c| c.is_image).count();
        let in_lib = matches!(self.page, Page::Clips | Page::Player | Page::Image);

        if nav_item(ui, "Clips", Some(total), in_lib && self.filter != MediaFilter::Favorites && self.filter != MediaFilter::Screenshots, NavIcon::Clips) {
            self.open_library(MediaFilter::All);
        }
        if nav_item(ui, "Favorites", Some(favs), in_lib && self.filter == MediaFilter::Favorites, NavIcon::Star) {
            self.open_library(MediaFilter::Favorites);
        }
        if nav_item(ui, "Screenshots", Some(shots), in_lib && self.filter == MediaFilter::Screenshots, NavIcon::Shot) {
            self.open_library(MediaFilter::Screenshots);
        }

        ui.add_space(10.0);
        let sep = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [egui::pos2(sep.left() + 4.0, sep.top()), egui::pos2(sep.right() - 4.0, sep.top())],
            Stroke::new(1.0, BORDER),
        );
        ui.add_space(10.0);

        if nav_item(ui, "Settings", None, self.page == Page::Settings, NavIcon::Settings) {
            if let Some(p) = &self.player {
                self.volume = p.volume();
            }
            self.player = None;
            self.image = None;
            if self.page != Page::Settings {
                self.settings.sync_from_disk(&self.app_dir);
            }
            self.page = Page::Settings;
        }

        // --- Bottom recorder status dock (Medal.tv layout)
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_space(10.0);
            let (running, paused) = self.recorder;
            let used_bytes = self.library.total_size();
            let used = fmt_size(used_bytes);
            let max_gb = self.settings.saved().max_storage_gb;

            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let cap = if max_gb == 0 { String::new() } else { format!(" / {max_gb} GB") };
                let noun = if total == 1 { "item" } else { "items" };
                ui.label(RichText::new(format!("{total} {noun} · {used}{cap}")).size(11.5).color(MUTED));
            });
            if max_gb > 0 {
                let frac = (used_bytes as f32 / (max_gb as f32 * 1e9)).clamp(0.0, 1.0);
                let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::same(2), CARD);
                let fill = egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height()));
                ui.painter().rect_filled(fill, CornerRadius::same(2), if frac > 0.9 { WARN } else { ACCENT });
                ui.add_space(4.0);
            }

            ui.add_space(8.0);

            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let cfg = self.settings.saved().clone();
                    let (dot, state_text) = match (running, paused, self.recording_session) {
                        (false, _, _) => (MUTED, "Recorder stopped"),
                        (true, _, true) => (REC, "Recording session"),
                        (true, true, false) => (WARN, "Paused"),
                        (true, false, false) => (REC, "Replay active"),
                    };
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, dot);
                        ui.label(RichText::new(state_text).strong().size(13.5).color(Color32::WHITE));
                        if running && !paused {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{}s · {}fps", cfg.buffer_seconds, cfg.fps))
                                        .size(11.5)
                                        .monospace()
                                        .color(MUTED),
                                );
                            });
                        }
                    });

                    if self.hotkey_failed {
                        ui.add_space(6.0);
                        let hk = &cfg.hotkey;
                        let invalid = hk.parse::<global_hotkey::hotkey::HotKey>().is_err();
                        let msg = if invalid {
                            format!("⚠ Invalid hotkey \"{hk}\"")
                        } else {
                            format!("⚠ {hk} already in use")
                        };
                        ui.label(RichText::new(msg).size(12.0).color(WARN).strong()).on_hover_text(
                            "Often used by NVIDIA Overlay (Alt+F10) or AMD. Pick another hotkey in Settings.",
                        );
                    }

                    ui.add_space(10.0);
                    if running {
                        let save_btn = ui.add_enabled_ui(!paused, |ui| {
                            ui.add_sized(
                                [ui.available_width(), 34.0],
                                style::primary(format!("Capture  ·  {}", cfg.hotkey)),
                            )
                        });
                        if save_btn.inner.clicked() && !ipc::send(ipc::Cmd::SaveClip) {
                            self.toasts.err("Recorder is not responding");
                        }

                        ui.add_space(6.0);
                        let rec_lbl = if self.recording_session { "■  Stop full recording" } else { "●  Start full recording" };
                        let rec_btn = egui::Button::new(
                            RichText::new(rec_lbl).color(if self.recording_session { Color32::WHITE } else { TEXT }),
                        )
                        .fill(if self.recording_session { Color32::from_rgb(72, 22, 24) } else { CARD })
                        .stroke(if self.recording_session { Stroke::new(1.4, REC) } else { Stroke::new(1.0, BORDER) });
                        if ui.add_sized([ui.available_width(), 30.0], rec_btn).clicked() {
                            ipc::send(ipc::Cmd::ToggleRecord);
                            self.last_status = Instant::now() - Duration::from_secs(10);
                        }

                        ui.add_space(6.0);
                        let half = (ui.available_width() - 6.0) / 2.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let pause_lbl = if paused { "▶ Resume" } else { "⏸ Pause" };
                            if ui.add_sized([half, 30.0], egui::Button::new(pause_lbl)).clicked() {
                                ipc::send(ipc::Cmd::TogglePause);
                                self.last_status = Instant::now() - Duration::from_secs(10);
                            }
                            let mic = cfg.microphone;
                            let (mrect, mresp) = ui.allocate_exact_size(egui::vec2(half, 30.0), Sense::click());
                            let mfill = if mresp.hovered() {
                                CARD_HOVER
                            } else if mic {
                                Color32::from_rgb(26, 26, 32)
                            } else {
                                CARD
                            };
                            let mstroke = if mic {
                                Stroke::new(1.0, BORDER_HOVER)
                            } else {
                                Stroke::new(1.0, BORDER)
                            };
                            let mp = ui.painter_at(mrect);
                            mp.rect_filled(mrect, CornerRadius::same(8), mfill);
                            mp.rect_stroke(mrect, CornerRadius::same(8), mstroke, StrokeKind::Inside);
                            let mc = if mic { Color32::WHITE } else { MUTED };
                            style::paint_mic_icon(&mp, egui::pos2(mrect.left() + 18.0, mrect.center().y), mc, !mic);
                            mp.text(
                                egui::pos2(mrect.left() + 32.0, mrect.center().y),
                                egui::Align2::LEFT_CENTER,
                                if mic { "Mic" } else { "Muted" },
                                egui::FontId::proportional(13.0),
                                mc,
                            );
                            if mresp.on_hover_text("Toggle microphone in clips").clicked() {
                                ipc::send(ipc::Cmd::ToggleMic);
                                self.last_status = Instant::now() - Duration::from_secs(10);
                            }
                        });
                    } else if ui
                        .add_sized([ui.available_width(), 34.0], style::primary("Start replay"))
                        .clicked()
                    {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::process::Command::new(exe).arg("--background").spawn();
                            self.last_status = Instant::now() - Duration::from_secs(10);
                        }
                    }
                });
        });
    }
}

/// File produced by "Compress": name ending in `_<n>MB`, `_<n>GB`, `_<n>Mo`, or `_<n>Go` (with optional `_<k>`).
fn is_compressed_name(name: &str) -> bool {
    name.split('_').any(|part| {
        part.len() > 2
            && (part.ends_with("MB") || part.ends_with("GB") || part.ends_with("Mo") || part.ends_with("Go"))
            && part[..part.len() - 2].bytes().all(|b| b.is_ascii_digit())
    })
}

enum NavIcon {
    Clips,
    Star,
    Shot,
    Settings,
}

fn nav_item(ui: &mut egui::Ui, label: &str, count: Option<usize>, selected: bool, icon: NavIcon) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 36.0), Sense::click());
    let hovered = resp.hovered();
    let fill = if selected {
        PANEL
    } else if hovered {
        Color32::from_rgb(16, 16, 19)
    } else {
        Color32::TRANSPARENT
    };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if selected {
        p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, BORDER_HOVER), StrokeKind::Inside);
        let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(1.0, 8.0), egui::vec2(2.5, 20.0));
        p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    }
    let fg = if selected {
        Color32::WHITE
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    let ic = egui::pos2(rect.left() + 20.0, rect.center().y);
    match icon {
        NavIcon::Clips => style::paint_clips_icon(&p, ic, fg),
        NavIcon::Star => {
            p.text(ic, egui::Align2::CENTER_CENTER, "★", egui::FontId::proportional(14.5), fg);
        }
        NavIcon::Shot => {
            let r = egui::Rect::from_center_size(ic, egui::vec2(14.0, 11.0));
            p.rect_stroke(r, CornerRadius::same(2), Stroke::new(1.4, fg), StrokeKind::Inside);
            p.circle_filled(ic + egui::vec2(-3.0, -1.8), 1.5, fg);
        }
        NavIcon::Settings => style::paint_settings_icon(&p, ic, fg),
    }
    p.text(
        egui::pos2(rect.left() + 38.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(14.0),
        fg,
    );
    if let Some(n) = count {
        p.text(
            egui::pos2(rect.right() - 12.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            n.to_string(),
            egui::FontId::proportional(12.0),
            if selected { TEXT } else { MUTED },
        );
    }
    resp.clicked()
}

impl eframe::App for ClipApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // État de l'enregistreur (événements nommés, interrogés 1×/s).
        if self.last_status.elapsed() > Duration::from_secs(1) {
            self.recorder = (ipc::recorder_running(), ipc::recorder_paused());
            self.recording_session = self.recorder.0 && ipc::recorder_recording();
            self.hotkey_failed = self.recorder.0 && ipc::recorder_hotkey_failed();
            self.settings.sync_from_disk(&self.app_dir);
            self.last_status = Instant::now();
            if self.inbox.as_ref().is_some_and(|i| i.open_latest_requested()) {
                self.library.refresh(true);
                if let Some(p) = self.library.clips.first().map(|c| c.path.clone()) {
                    self.open_clip(p);
                }
            }
        }
        self.library.set_dir(self.settings.saved().output_dir.clone());
        let newest_before = self.library.clips.first().map(|c| c.path.clone());
        self.library.refresh(false);
        let newest = self.library.clips.first();
        if let (Some(before), Some(now)) = (&newest_before, newest) {
            let fresh = now.modified.elapsed().is_ok_and(|d| d < Duration::from_secs(10));
            if &now.path != before
                && fresh
                && !now.name.contains("_trim")
                && !now.name.contains("_nomic")
                && !now.name.contains("_extrait")
                && !now.name.contains("_edit")
                && !now.name.contains("_frame_")
                && !is_compressed_name(&now.name)
            {
                let kind = if now.is_image { "New screenshot" } else { "New clip" };
                self.toasts.ok(format!("{kind}: {}", now.name));
            }
        }
        self.library.update_thumbs(&ctx);
        if let Some(job) = &self.compressing {
            let cancelled = job.cancel.load(Ordering::Relaxed);
            ctx.request_repaint_after(Duration::from_millis(200));
            if let Ok(r) = job.rx.try_recv() {
                self.compressing = None;
                match r {
                    Ok((dst, bytes)) => {
                        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        match crate::sys::shell::copy_file_to_clipboard(&dst) {
                            Ok(()) => self.toasts.ok(format!("{name} ({:.1} MB) copied — Ctrl+V in Discord", bytes as f64 / 1e6)),
                            Err(_) => self.toasts.ok(format!("{name} ({:.1} MB) saved", bytes as f64 / 1e6)),
                        }
                        self.library.refresh(true);
                    }
                    Err(_) if cancelled => self.toasts.ok("Compression cancelled"),
                    Err(e) => self.toasts.err(format!("Compression failed: {e:#}")),
                }
            }
        }
        if let Some(job) = &self.uploading {
            let cancelled = job.cancel.load(Ordering::Relaxed);
            ctx.request_repaint_after(Duration::from_millis(200));
            if let Ok(r) = job.rx.try_recv() {
                self.uploading = None;
                match r {
                    Ok(res) => {
                        if let Some(url) = &res.url {
                            let _ = crate::sys::shell::copy_text_to_clipboard(url);
                        }
                        self.toasts.ok(res.summary);
                    }
                    Err(_) if cancelled => self.toasts.ok("Upload cancelled"),
                    Err(e) => self.toasts.err(format!("Upload failed: {e:#}")),
                }
            }
        }
        ctx.request_repaint_after(Duration::from_secs(2));

        egui::Panel::left("nav")
            .exact_size(236.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .stroke(Stroke::new(1.0, BORDER))
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| self.sidebar(ui));

        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::same(22)))
            .show(ui, |ui| match self.page {
                Page::Clips => self.clips_page(ui),
                Page::Settings => {
                    if self.settings.ui(ui, &self.app_dir, &mut self.toasts) {
                        self.library.set_dir(self.settings.saved().output_dir.clone());
                        self.library.refresh(true);
                    }
                }
                Page::Image => {
                    let siblings: Vec<PathBuf> =
                        self.library.clips.iter().filter(|c| c.is_image).map(|c| c.path.clone()).collect();
                    let action = match self.image.as_mut() {
                        Some(v) => v.ui(ui, &mut self.toasts, &siblings),
                        None => image_view::Action::Back,
                    };
                    match action {
                        image_view::Action::None => {}
                        image_view::Action::Back => {
                            self.image = None;
                            self.page = Page::Clips;
                        }
                        image_view::Action::LibraryChanged => self.library.refresh(true),
                        image_view::Action::Deleted => {
                            let cur = self.image.as_ref().map(|v| v.path.clone());
                            let i = cur.and_then(|c| siblings.iter().position(|p| *p == c));
                            let next = i.and_then(|i| siblings.get(i + 1).or_else(|| i.checked_sub(1).and_then(|j| siblings.get(j))));
                            self.library.refresh(true);
                            match next.cloned() {
                                Some(p) => self.open_clip(p),
                                None => {
                                    self.image = None;
                                    self.page = Page::Clips;
                                }
                            }
                        }
                        image_view::Action::Open(p) => self.open_clip(p),
                    }
                }
                Page::Player => {
                    let upload_cfg = self.upload_config();
                    let action = match self.player.as_mut() {
                        Some(p) => p.ui(ui, &mut self.toasts, &upload_cfg),
                        None => player_view::Action::Back,
                    };
                    match action {
                        player_view::Action::None => {}
                        player_view::Action::Back => self.close_player(),
                        player_view::Action::LibraryChanged => self.library.refresh(true),
                        player_view::Action::Deleted => {
                            self.close_player();
                            self.library.refresh(true);
                        }
                    }
                }
            });
        self.toasts.show(&ctx);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn compressed_names() {
        assert!(super::is_compressed_name("Clipr_2026-12-01_21-04-12_10MB"));
        assert!(super::is_compressed_name("Clipr_2026-12-01_21-04-12_10Mo"));
        assert!(super::is_compressed_name("VALORANT_2026-12-01_21-04-12_50MB_2"));
        assert!(!super::is_compressed_name("Clipr_2026-12-01_21-04-12"));
        assert!(!super::is_compressed_name("MB_MB"));
    }
}
