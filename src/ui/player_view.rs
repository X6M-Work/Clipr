//! Vue lecteur : lecture du clip (moteur vidéo de Windows), barre de temps,
//! découpe sans réencodage, renommage, copie, suppression.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Align, Color32, CornerRadius, Key, Layout, RichText, Sense, Stroke, StrokeKind};

use super::style::{self, fmt_time_precise, ACCENT, BORDER, CARD, MUTED, PANEL, REC, TEXT};
use super::Toasts;
use crate::sys::player::Player;

pub enum Action {
    None,
    Back,
    /// Le fichier a changé sur disque (supprimé, renommé, extrait créé).
    LibraryChanged,
    Deleted,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Seek,
    In,
    Out,
    CutIn(usize),
    CutOut(usize),
}

pub struct PlayerView {
    pub path: PathBuf,
    player: Option<Player>,
    error: Option<String>,
    tex: Option<egui::TextureHandle>,
    volume: f32,
    trim: Option<(f64, f64)>,
    /// Zones coupées au milieu (multi-trim / cut middle).
    cuts: Vec<(f64, f64)>,
    audio_mode: crate::trim::AudioMode,
    drag: Option<Drag>,
    last_seek: f64,
    last_interaction: Instant,
    exporting: Option<Receiver<anyhow::Result<(PathBuf, f64)>>>,
    rename: Option<String>,
    confirm_delete: bool,
    /// Compression en cours : résultat + avancement (f32 en bits).
    compressing: Option<(Receiver<CompressResult>, Progress, Arc<AtomicBool>)>,
    /// Export GIF animé en cours : résultat + avancement + annulation.
    gif_exporting: Option<(Receiver<CompressResult>, Progress, Arc<AtomicBool>)>,
    /// Export édité (vitesse, balance jeu/micro, watermark) en cours.
    edit_exporting: Option<(Receiver<CompressResult>, Progress, Arc<AtomicBool>)>,
    /// Capture PNG d'une frame en cours.
    frame_saving: Option<Receiver<anyhow::Result<(PathBuf, u32, u32)>>>,
    /// Upload par lien en cours : résultat + avancement + annulation.
    uploading: Option<(Receiver<anyhow::Result<crate::sys::upload::UploadResult>>, Progress, Arc<AtomicBool>)>,
    /// Panneau d'édition avancée (vitesse, balance jeu/micro, filigrane).
    edit_open: bool,
    speed: f64,
    edit_game_vol: u32,
    edit_mic_vol: u32,
    watermark_text: String,
    watermark_corner: crate::sys::transcode::WatermarkCorner,
    watermark_opacity: f32,
    favorite: bool,
    /// Analyse timeline en arrière-plan (pellicule + forme d'onde + détection 2e piste audio).
    timeline_rx: Option<Receiver<crate::sys::thumb::TimelineData>>,
    filmstrip: Vec<egui::TextureHandle>,
    peaks: Vec<f32>,
    has_game_track: bool,
    has_mic_track: bool,
}

/// Avancement partagé avec le thread de travail (f32 stocké en bits).
type Progress = Arc<AtomicU32>;
/// Fichier compressé et sa taille.
type CompressResult = anyhow::Result<(PathBuf, u64)>;

/// Tailles proposées pour la compression (Mo) et leur usage typique.
const COMPRESS_TARGETS: [(u32, &str); 3] = [
    (20, "Discord free"),
    (100, "high quality"),
    (1000, "Discord Nitro"),
];

impl PlayerView {
    pub fn open(path: PathBuf, volume: f32) -> Self {
        let (player, error) = match Player::open(&path) {
            Ok(p) => {
                p.set_volume(volume as f64);
                (Some(p), None)
            }
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let favorite = crate::favorites::is_favorite(&path);
        let (tx, rx) = std::sync::mpsc::channel();
        let tl_path = path.clone();
        let _ = std::thread::Builder::new().name("clipr-timeline".into()).spawn(move || {
            let Ok(_com) = crate::sys::com::ComGuard::init_mta() else { return };
            let Ok(_mf) = crate::sys::com::MfGuard::start() else { return };
            if let Ok(data) = crate::sys::thumb::analyze_timeline(&tl_path, 12, 120) {
                let _ = tx.send(data);
            }
        });
        Self {
            path,
            player,
            error,
            tex: None,
            volume,
            trim: None,
            cuts: Vec::new(),
            audio_mode: crate::trim::AudioMode::All,
            drag: None,
            last_seek: -1.0,
            last_interaction: Instant::now(),
            exporting: None,
            rename: None,
            confirm_delete: false,
            compressing: None,
            gif_exporting: None,
            edit_exporting: None,
            frame_saving: None,
            uploading: None,
            edit_open: false,
            speed: 1.0,
            edit_game_vol: 100,
            edit_mic_vol: 100,
            watermark_text: String::new(),
            watermark_corner: crate::sys::transcode::WatermarkCorner::BottomRight,
            watermark_opacity: 0.85,
            favorite,
            timeline_rx: Some(rx),
            filmstrip: Vec::new(),
            peaks: Vec::new(),
            has_game_track: false,
            has_mic_track: false,
        }
    }

    /// Bascule le favori ; vrai si la marque a changé.
    fn toggle_favorite(&mut self, toasts: &mut Toasts) -> bool {
        match crate::favorites::set_favorite(&self.path, !self.favorite) {
            Ok(()) => {
                self.favorite = !self.favorite;
                toasts.ok(if self.favorite { "★ Added to favorites" } else { "Removed from favorites" });
                true
            }
            Err(e) => {
                toasts.err(format!("{e:#}"));
                false
            }
        }
    }

    fn copy_file(&self, toasts: &mut Toasts) {
        match crate::sys::shell::copy_file_to_clipboard(&self.path) {
            Ok(()) => toasts.ok("Clip copied — paste with Ctrl+V"),
            Err(e) => toasts.err(format!("Copy failed: {e:#}")),
        }
    }

    /// Lance la compression (clip entier ou extrait) dans un thread.
    fn start_compress(&mut self, target_mb: u32) {
        let src = self.path.clone();
        let (a, b) = self.trim.unwrap_or((0.0, 0.0));
        let progress = Arc::new(AtomicU32::new(0f32.to_bits()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-compress".into()).spawn(move || {
            let r = (|| {
                let _com = crate::sys::com::ComGuard::init_mta()?;
                let _mf = crate::sys::com::MfGuard::start()?;
                let dst = crate::sys::transcode::output_path(&src, target_mb);
                let st = crate::sys::transcode::compress(&src, &dst, a, b, target_mb as u64 * 1_000_000, &|f| {
                    p2.store(f.to_bits(), Ordering::Relaxed);
                    !c2.load(Ordering::Relaxed)
                })?;
                Ok((dst, st.bytes))
            })();
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.compressing = Some((rx, progress, cancel));
        }
    }

    /// Lance l'export GIF animé (extrait multi-trim ou clip entier) dans un thread.
    fn start_gif(&mut self, max_width: u32, fps: u32, duration: f64) {
        let src = self.path.clone();
        let segs = match self.trim {
            Some((a, b)) => crate::trim::kept_segments(a, b, &self.cuts),
            None => vec![(0.0, duration.max(0.1))],
        };
        let progress = Arc::new(AtomicU32::new(0f32.to_bits()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-gif".into()).spawn(move || {
            let r = (|| {
                let _com = crate::sys::com::ComGuard::init_mta()?;
                let _mf = crate::sys::com::MfGuard::start()?;
                let dst = crate::sys::gif::output_path(&src);
                let st = crate::sys::gif::export_gif(&src, &dst, &segs, max_width, fps, &|f| {
                    p2.store(f.to_bits(), Ordering::Relaxed);
                    !c2.load(Ordering::Relaxed)
                })?;
                Ok((dst, st.bytes))
            })();
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.gif_exporting = Some((rx, progress, cancel));
        }
    }

    /// Lance l'upload par lien dans un thread.
    fn start_upload(&mut self, cfg: crate::sys::upload::UploadConfig) {
        let src = self.path.clone();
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
            self.uploading = Some((rx, progress, cancel));
        }
    }

    /// Capture l'image exacte à `pos` en PNG pleine résolution et la copie.
    fn save_current_frame(&mut self, pos: f64) {
        if self.frame_saving.is_some() {
            return;
        }
        let src = self.path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-frame-png".into()).spawn(move || {
            let r = (|| {
                let _com = crate::sys::com::ComGuard::init_mta()?;
                let _mf = crate::sys::com::MfGuard::start()?;
                let sec = pos.max(0.0);
                let tag = format!("frame_{:02}-{:02}", (sec / 60.0) as u32, (sec % 60.0) as u32);
                let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
                let dir = src.parent().unwrap_or(std::path::Path::new("."));
                let mut dst = dir.join(format!("{stem}_{tag}.png"));
                let mut i = 2;
                while dst.exists() {
                    dst = dir.join(format!("{stem}_{tag}_{i}.png"));
                    i += 1;
                }
                let (w, h) = crate::sys::player::save_frame_png(&src, sec, &dst)?;
                Ok((dst, w, h))
            })();
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.frame_saving = Some(rx);
        }
    }

    /// Lance l'export édité (vitesse, balance Jeu/Micro, watermark, multi-trim).
    fn start_edit_export(&mut self, duration: f64) {
        if self.edit_exporting.is_some() {
            return;
        }
        let src = self.path.clone();
        let segments = match self.trim {
            Some((a, b)) => crate::trim::kept_segments(a, b, &self.cuts),
            None => vec![(0.0, duration.max(0.1))],
        };
        let watermark = (!self.watermark_text.trim().is_empty()).then(|| crate::sys::transcode::Watermark {
            text: self.watermark_text.trim().to_string(),
            corner: self.watermark_corner,
            opacity: self.watermark_opacity,
        });
        let edit = crate::sys::transcode::EditExport {
            segments,
            speed: self.speed,
            game_volume: self.edit_game_vol,
            mic_volume: self.edit_mic_vol,
            use_separate_mix: self.has_game_track,
            watermark,
        };
        let progress = Arc::new(AtomicU32::new(0f32.to_bits()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn = std::thread::Builder::new().name("clipr-edit-export".into()).spawn(move || {
            let r = (|| {
                let _com = crate::sys::com::ComGuard::init_mta()?;
                let _mf = crate::sys::com::MfGuard::start()?;
                let dst = crate::trim::output_path_with_suffix(&src, "edit");
                let st = crate::sys::transcode::export_edited(&src, &dst, &edit, &|f| {
                    p2.store(f.to_bits(), Ordering::Relaxed);
                    !c2.load(Ordering::Relaxed)
                })?;
                Ok((dst, st.bytes))
            })();
            let _ = tx.send(r);
        });
        if spawn.is_ok() {
            self.edit_exporting = Some((rx, progress, cancel));
        }
    }

    fn step_frame(&mut self, dir: f64, pos: f64, duration: f64) {
        if let Some(p) = &self.player {
            p.pause();
            let next = (pos + dir / 60.0).clamp(0.0, duration);
            p.seek(next);
            self.last_seek = next;
            self.last_interaction = Instant::now();
        }
    }

    /// Ajoute une coupe au milieu centrée sur `pos` dans la sélection `[a, b]`.
    fn add_middle_cut(&mut self, pos: f64, duration: f64) {
        let (a, b) = self.trim.unwrap_or((0.0, duration));
        self.trim = Some((a, b));
        let span = b - a;
        if span < 0.8 {
            return;
        }
        let half = (span * 0.12).clamp(0.4, 2.5);
        let center = pos.clamp(a + half + 0.1, (b - half - 0.1).max(a + half + 0.1));
        let ca = (center - half).max(a + 0.1);
        let cb = (center + half).min(b - 0.1);
        if cb > ca + 0.1 {
            self.cuts.push((ca, cb));
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    fn title(&self) -> String {
        self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    fn seek(&mut self, t: f64) {
        if let Some(p) = &self.player {
            // Évite de saturer le moteur de demandes pendant un glisser.
            if (t - self.last_seek).abs() > 0.03 {
                p.seek(t);
                self.last_seek = t;
            }
        }
        self.last_interaction = Instant::now();
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, toasts: &mut Toasts, upload_cfg: &crate::sys::upload::UploadConfig) -> Action {
        let mut action = Action::None;
        let duration = self.player.as_ref().map_or(0.0, |p| p.duration());
        let pos = self.player.as_ref().map_or(0.0, |p| p.position());
        let playing = self.player.as_ref().is_some_and(|p| !p.is_paused());

        // --- Top toolbar (Medal editor style)
        ui.horizontal(|ui| {
            if ui.button("←  Library").clicked() {
                action = Action::Back;
            }
            ui.add_space(8.0);
            let title = ui.add(
                egui::Label::new(RichText::new(self.title()).size(19.0).strong().color(Color32::WHITE))
                    .sense(Sense::click()),
            );
            if title.on_hover_text("Click to rename").clicked() {
                self.rename = Some(self.title());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(style::danger("Delete")).clicked() {
                    self.confirm_delete = true;
                }
                let star = if self.favorite { "★  Favorite" } else { "☆  Favorite" };
                let hint = if self.favorite { "Remove from favorites" } else { "Add to favorites (protected from auto-cleanup)" };
                let fav_btn = egui::Button::new(RichText::new(star).color(if self.favorite { Color32::WHITE } else { TEXT }))
                    .stroke(if self.favorite { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) });
                if ui.add(fav_btn).on_hover_text(format!("{hint} (F)")).clicked() && self.toggle_favorite(toasts) {
                    action = Action::LibraryChanged;
                }
                if ui.button("Folder").on_hover_text("Show in Explorer").clicked() {
                    crate::sys::shell::reveal_in_explorer(&self.path);
                }
                if ui.button("↗  Open").on_hover_text("Open with default player").clicked() {
                    crate::sys::shell::open_default(&self.path);
                }
                match &self.compressing {
                    Some((_, p, cancel)) => {
                        let pct = f32::from_bits(p.load(Ordering::Relaxed)) * 100.0;
                        let stopping = cancel.load(Ordering::Relaxed);
                        let label = if stopping { "Cancelling…".to_string() } else { format!("×  Compressing… {pct:.0}%") };
                        if ui.add_enabled(!stopping, egui::Button::new(label)).on_hover_text("Cancel compression").clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    None => {
                        let what = if self.trim.is_some() { "the selected trim" } else { "the clip" };
                        let mut chosen = None;
                        ui.menu_button("Compress", |ui| {
                            ui.label(RichText::new(format!("Re-encodes {what} under the target size, then copies it")).small().color(MUTED));
                            for (mb, usage) in COMPRESS_TARGETS {
                                let size_lbl = if mb >= 1000 && mb % 1000 == 0 {
                                    format!("{} GB", mb / 1000)
                                } else {
                                    format!("{mb} MB")
                                };
                                if ui.button(format!("{size_lbl}  ·  {usage}")).clicked() {
                                    chosen = Some(mb);
                                    ui.close();
                                }
                            }
                        });
                        if let Some(mb) = chosen {
                            self.start_compress(mb);
                        }
                    }
                }
                match &self.gif_exporting {
                    Some((_, p, cancel)) => {
                        let pct = f32::from_bits(p.load(Ordering::Relaxed)) * 100.0;
                        let stopping = cancel.load(Ordering::Relaxed);
                        let label = if stopping { "Cancelling…".to_string() } else { format!("×  GIF… {pct:.0}%") };
                        if ui.add_enabled(!stopping, egui::Button::new(label)).on_hover_text("Cancel GIF export").clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    None => {
                        let what = if self.trim.is_some() { "the selected trim" } else { "the clip" };
                        let mut chosen = None;
                        ui.menu_button("GIF", |ui| {
                            ui.label(RichText::new(format!("Exports {what} as an animated GIF, then copies it")).small().color(MUTED));
                            for preset in crate::sys::gif::GIF_PRESETS {
                                if ui.button(preset.label).clicked() {
                                    chosen = Some((preset.max_width, preset.fps));
                                    ui.close();
                                }
                            }
                        });
                        if let Some((w, fps)) = chosen {
                            self.start_gif(w, fps, duration);
                        }
                    }
                }
                match &self.uploading {
                    Some((_, p, cancel)) => {
                        let pct = f32::from_bits(p.load(Ordering::Relaxed)) * 100.0;
                        let stopping = cancel.load(Ordering::Relaxed);
                        let label = if stopping { "Cancelling…".to_string() } else { format!("×  Uploading… {pct:.0}%") };
                        if ui.add_enabled(!stopping, egui::Button::new(label)).on_hover_text("Cancel upload").clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    None => {
                        let mut chosen = None;
                        ui.menu_button("Share link", |ui| {
                            use crate::config::UploadProvider;
                            ui.label(
                                RichText::new("Uploads this clip & copies the link (configure credentials in Settings)")
                                    .small()
                                    .color(MUTED),
                            );
                            for (p, hint) in [
                                (UploadProvider::Litterbox, "temporary link"),
                                (UploadProvider::Catbox, "permanent link"),
                                (UploadProvider::Discord, "webhook"),
                                (UploadProvider::Youtube, "video upload"),
                                (UploadProvider::Custom, "custom endpoint"),
                            ] {
                                let has_link = crate::sys::upload::cached_link(&self.path, p).is_some();
                                let label = if has_link {
                                    format!("{}  ·  copy saved link ✓", p.short_name())
                                } else {
                                    format!("{}  ·  {hint}", p.short_name())
                                };
                                if ui.button(label).clicked() {
                                    chosen = Some(p);
                                    ui.close();
                                }
                            }
                            if crate::sys::upload::has_any_cached_link(&self.path) {
                                ui.separator();
                                if ui.button("Clear saved links (re-upload)").clicked() {
                                    crate::sys::upload::clear_cached_links(&self.path);
                                    toasts.ok("Saved upload links cleared");
                                    ui.close();
                                }
                            }
                        });
                        if let Some(p) = chosen {
                            if let Some(url) = crate::sys::upload::cached_link(&self.path, p) {
                                let _ = crate::sys::shell::copy_text_to_clipboard(&url);
                                toasts.ok(format!("{} link copied (already uploaded)", p.short_name()));
                            } else {
                                let mut cfg = upload_cfg.clone();
                                cfg.provider = p;
                                self.start_upload(cfg);
                            }
                        }
                    }
                }
                if self.has_game_track {
                    let busy = self.exporting.is_some();
                    if ui
                        .add_enabled(!busy, egui::Button::new("Remove mic"))
                        .on_hover_text("Export a lossless copy with game audio only (microphone removed)")
                        .clicked()
                    {
                        let src = self.path.clone();
                        let end = duration.max(0.1);
                        let (tx, rx) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let dst = crate::trim::output_path_with_suffix(&src, "nomic");
                            let r = crate::trim::trim_with_audio(&src, &dst, 0.0, end, crate::trim::AudioMode::GameOnly)
                                .map(|s| (dst, s.duration_s));
                            let _ = tx.send(r);
                        });
                        self.exporting = Some(rx);
                    }
                }
                if ui
                    .add(style::primary("Copy"))
                    .on_hover_text("Copy file (Ctrl+C): paste in Discord, email… (Ctrl+V)")
                    .clicked()
                {
                    self.copy_file(toasts);
                }
            });
        });
        ui.add_space(10.0);

        // Poll filmstrip & waveform analysis from background thread.
        if let Some(rx) = &self.timeline_rx {
            if let Ok(data) = rx.try_recv() {
                self.filmstrip = data
                    .frames
                    .into_iter()
                    .enumerate()
                    .map(|(i, rgba)| {
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [data.frame_w as usize, data.frame_h as usize],
                            &rgba,
                        );
                        ui.ctx().load_texture(format!("filmstrip-{i}"), img, egui::TextureOptions::LINEAR)
                    })
                    .collect();
                self.peaks = data.peaks;
                self.has_game_track = data.has_game_track;
                self.has_mic_track = data.has_mic_track;
                self.timeline_rx = None;
                ui.ctx().request_repaint();
            }
        }

        // --- Scène vidéo encadrée
        let mut controls_h = 150.0;
        if self.trim.is_some() {
            controls_h += if self.cuts.is_empty() { 46.0 } else { 76.0 };
        }
        if self.edit_open {
            controls_h += 106.0;
        }
        let video_rect = {
            let avail = ui.available_size();
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(avail.x, (avail.y - controls_h).max(140.0)), Sense::click());
            ui.painter().rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(5, 5, 6));
            ui.painter().rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, BORDER), StrokeKind::Inside);
            if resp.clicked() {
                if let Some(p) = &self.player {
                    p.toggle();
                    self.last_interaction = Instant::now();
                }
            }
            rect
        };
        if let Some(err) = &self.error {
            ui.painter().text(
                video_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("Playback failed:\n{err}"),
                egui::FontId::proportional(15.0),
                MUTED,
            );
        } else if let Some(p) = self.player.as_mut() {
            if p.failed() {
                self.error = Some("Windows video engine reported an error".into());
            }
            let ppp = ui.ctx().pixels_per_point();
            let (vw, vh) = p.video_size().unwrap_or((16, 9));
            let scale = (video_rect.width() / vw as f32).min(video_rect.height() / vh as f32);
            let disp = egui::vec2(vw as f32 * scale, vh as f32 * scale);
            // Résolution de relecture : celle de l'écran, plafonnée (1920×1080).
            let px_w = ((disp.x * ppp) as u32).min(vw).min(1920);
            let px_h = ((disp.y * ppp) as u32).min(vh).min(1080);
            match p.frame(px_w, px_h) {
                Ok(Some(f)) => {
                    // Opaque (alpha 255) : RGBA == Color32 prémultiplié, simple
                    // réinterprétation du tampon, sans copie.
                    let pixels: Vec<Color32> = bytemuck::try_cast_vec(f.rgba).unwrap_or_else(|(_, v)| {
                        v.iter().map(|p| { let b = p.to_le_bytes(); Color32::from_rgb(b[0], b[1], b[2]) }).collect()
                    });
                    let img = egui::ColorImage::new([f.width as usize, f.height as usize], pixels);
                    match &mut self.tex {
                        Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                        None => self.tex = Some(ui.ctx().load_texture("video", img, egui::TextureOptions::LINEAR)),
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::debug!("image vidéo : {e:#}"),
            }
            if let Some(t) = &self.tex {
                let r = egui::Rect::from_center_size(video_rect.center(), disp);
                egui::Image::new((t.id(), disp)).corner_radius(CornerRadius::same(10)).paint_at(ui, r);
                // Aperçu temps réel du filigrane texte sur la vidéo.
                let wm = self.watermark_text.trim();
                if !wm.is_empty() {
                    let alpha = (self.watermark_opacity.clamp(0.15, 1.0) * 215.0) as u8;
                    let galley = ui.painter().layout_no_wrap(
                        wm.to_string(),
                        egui::FontId::proportional(14.5),
                        Color32::from_rgba_unmultiplied(255, 255, 255, alpha.max(90)),
                    );
                    let pad = 14.0;
                    let box_sz = galley.size() + egui::vec2(18.0, 10.0);
                    let pos_wm = match self.watermark_corner {
                        crate::sys::transcode::WatermarkCorner::TopLeft => r.left_top() + egui::vec2(pad, pad),
                        crate::sys::transcode::WatermarkCorner::TopRight => {
                            egui::pos2(r.right() - pad - box_sz.x, r.top() + pad)
                        }
                        crate::sys::transcode::WatermarkCorner::BottomLeft => {
                            egui::pos2(r.left() + pad, r.bottom() - pad - box_sz.y)
                        }
                        crate::sys::transcode::WatermarkCorner::BottomRight => {
                            egui::pos2(r.right() - pad - box_sz.x, r.bottom() - pad - box_sz.y)
                        }
                    };
                    let wrect = egui::Rect::from_min_size(pos_wm, box_sz);
                    ui.painter().rect_filled(wrect, CornerRadius::same(7), Color32::from_rgba_unmultiplied(12, 12, 16, alpha));
                    ui.painter().galley(wrect.min + egui::vec2(9.0, 5.0), galley, Color32::WHITE);
                }
            }
            if !playing && self.tex.is_some() {
                // Bouton lecture monochrome centré quand en pause.
                let c = video_rect.center();
                ui.painter().circle_filled(c, 32.0, Color32::from_black_alpha(180));
                ui.painter().circle_stroke(c, 32.0, Stroke::new(1.5, Color32::from_white_alpha(180)));
                ui.painter().text(c + egui::vec2(2.0, 0.0), egui::Align2::CENTER_CENTER, "▶", egui::FontId::proportional(26.0), Color32::WHITE);
            }
        }
        ui.add_space(10.0);

        // --- Dock transport + timeline + découpe (style éditeur Medal)
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(RichText::new("<|").small().color(TEXT)).min_size(egui::vec2(28.0, 28.0)))
                        .on_hover_text("Previous frame (,)")
                        .clicked()
                    {
                        self.step_frame(-1.0, pos, duration);
                    }
                    let icon = if playing { "⏸" } else { "▶" };
                    if ui
                        .add(egui::Button::new(RichText::new(icon).size(16.0).color(Color32::WHITE)).min_size(egui::vec2(42.0, 30.0)))
                        .clicked()
                    {
                        if let Some(p) = &self.player {
                            p.toggle();
                        }
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("|>").small().color(TEXT)).min_size(egui::vec2(28.0, 28.0)))
                        .on_hover_text("Next frame (.)")
                        .clicked()
                    {
                        self.step_frame(1.0, pos, duration);
                    }
                    ui.label(
                        RichText::new(format!("{}  /  {}", fmt_time_precise(pos), fmt_time_precise(duration)))
                            .monospace()
                            .color(Color32::WHITE),
                    );
                    let speed_label = format!("{:.2}×", self.speed).trim_end_matches('0').trim_end_matches('.').to_string()
                        + if (self.speed - self.speed.round()).abs() < 0.01 { "×" } else { "" };
                    let speed_display = if (self.speed - 1.0).abs() < 0.01 {
                        "1×".to_string()
                    } else {
                        speed_label
                    };
                    egui::ComboBox::from_id_salt("playback_speed")
                        .selected_text(speed_display)
                        .width(62.0)
                        .show_ui(ui, |ui| {
                            for &r in &[0.25f64, 0.5, 0.75, 1.0, 1.5, 2.0] {
                                let lbl = if (r - 1.0).abs() < 0.01 { "1×".into() } else { format!("{r}×") };
                                if ui.selectable_value(&mut self.speed, r, lbl).changed() {
                                    if let Some(p) = &self.player {
                                        p.set_playback_rate(r);
                                    }
                                }
                            }
                        });
                    let saving_frame = self.frame_saving.is_some();
                    if ui
                        .add_enabled(!saving_frame, egui::Button::new(if saving_frame { "Saving…" } else { "Save frame" }))
                        .on_hover_text("Save current frame as a full-resolution PNG & copy to clipboard")
                        .clicked()
                    {
                        self.save_current_frame(pos);
                    }
                    if self.has_game_track || self.has_mic_track {
                        ui.add_space(8.0);
                        let label = if self.has_game_track { "Game + Mic tracks" } else { "2 audio tracks" };
                        let tip = if self.has_game_track {
                            "Separate Game & Mic tracks — remove your voice losslessly via Remove mic or Trim"
                        } else {
                            "Contains a separate microphone track"
                        };
                        egui::Frame::new()
                            .fill(CARD)
                            .stroke(Stroke::new(1.0, BORDER))
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(egui::Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.label(RichText::new(label).size(11.0).color(MUTED)).on_hover_text(tip);
                            });
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let vol = ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false));
                        if vol.changed() {
                            if let Some(p) = &self.player {
                                p.set_volume(self.volume as f64);
                            }
                        }
                        let mute_lbl = if self.volume == 0.0 { "Muted" } else { "Sound" };
                        if ui.button(RichText::new(mute_lbl).small().color(if self.volume == 0.0 { MUTED } else { TEXT })).clicked() {
                            self.volume = if self.volume == 0.0 { 0.8 } else { 0.0 };
                            if let Some(p) = &self.player {
                                p.set_volume(self.volume as f64);
                            }
                        }
                        ui.add_space(10.0);
                        let edit_btn = egui::Button::new(RichText::new("Edit").color(if self.edit_open { Color32::WHITE } else { TEXT }))
                            .stroke(if self.edit_open { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) });
                        if ui
                            .add(edit_btn)
                            .on_hover_text("Speed / Slow-mo, Game & Mic volume mix, and Text watermark")
                            .clicked()
                        {
                            self.edit_open = !self.edit_open;
                        }
                        let trimming = self.trim.is_some();
                        let trim_btn = egui::Button::new(RichText::new("✂  Trim").color(if trimming { Color32::WHITE } else { TEXT }))
                            .stroke(if trimming { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) });
                        if ui.add(trim_btn).on_hover_text("Shortcuts: I / O / X (cut middle)").clicked() {
                            if trimming {
                                self.trim = None;
                                self.cuts.clear();
                            } else {
                                self.trim = Some((0.0, duration));
                            }
                        }
                    });
                });

                ui.add_space(6.0);
                self.timeline(ui, duration, pos);

                if let Some((a, b)) = self.trim {
                    ui.add_space(6.0);
                    let segs = crate::trim::kept_segments(a, b, &self.cuts);
                    let kept_s: f64 = segs.iter().map(|&(s, e)| (e - s).max(0.0)).sum();
                    ui.horizontal(|ui| {
                        if ui.button("[  Set start").on_hover_text("Key I").clicked() {
                            self.trim = Some((pos.min(b - 0.1), b));
                        }
                        if ui.button("Set end  ]").on_hover_text("Key O").clicked() {
                            self.trim = Some((a, pos.max(a + 0.1)));
                        }
                        if ui.button("✂ Cut middle").on_hover_text("Insert a cut around the playhead (Key X)").clicked() {
                            self.add_middle_cut(pos, duration);
                        }
                        let summary = if self.cuts.is_empty() {
                            let start_eff = a.floor();
                            format!(
                                "Trim {} → {}  ({:.1} s)",
                                fmt_time_precise(start_eff),
                                fmt_time_precise(b),
                                (b - start_eff).max(0.0)
                            )
                        } else {
                            format!("{} segments kept  ({:.1} s)", segs.len(), kept_s)
                        };
                        ui.label(RichText::new(summary).monospace().small().color(MUTED)).on_hover_text(
                            "Lossless cut: each segment starts on the previous keyframe (1 per second).",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let busy = self.exporting.is_some();
                            let can_export = !busy && !segs.is_empty();
                            let exp_label = if busy {
                                "Exporting…"
                            } else if self.cuts.is_empty() {
                                "Export trim"
                            } else {
                                "Export cut"
                            };
                            if ui.add_enabled(can_export, style::primary(exp_label)).clicked() {
                                let (src, segs_out, mode) = (self.path.clone(), segs.clone(), self.audio_mode);
                                let (tx, rx) = std::sync::mpsc::channel();
                                std::thread::spawn(move || {
                                    let dst = crate::trim::output_path(&src);
                                    let r = crate::trim::trim_segments(&src, &dst, &segs_out, mode).map(|s| (dst, s.duration_s));
                                    let _ = tx.send(r);
                                });
                                self.exporting = Some(rx);
                            }
                            if ui.button("Cancel").clicked() {
                                self.trim = None;
                                self.cuts.clear();
                            }
                            ui.add_space(6.0);
                            let mode_label = |m: crate::trim::AudioMode| match m {
                                crate::trim::AudioMode::All => "All audio",
                                crate::trim::AudioMode::GameOnly => "Game only (no mic)",
                                crate::trim::AudioMode::MicOnly => "Mic only",
                                crate::trim::AudioMode::Mute => "No audio",
                            };
                            egui::ComboBox::from_id_salt("trim_audio_mode")
                                .selected_text(mode_label(self.audio_mode))
                                .width(142.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.audio_mode, crate::trim::AudioMode::All, "All audio");
                                    if self.has_game_track {
                                        ui.selectable_value(
                                            &mut self.audio_mode,
                                            crate::trim::AudioMode::GameOnly,
                                            "Game only (no mic)",
                                        );
                                    }
                                    if self.has_mic_track {
                                        ui.selectable_value(&mut self.audio_mode, crate::trim::AudioMode::MicOnly, "Mic only");
                                    }
                                    ui.selectable_value(&mut self.audio_mode, crate::trim::AudioMode::Mute, "No audio");
                                });
                        });
                    });
                    if !self.cuts.is_empty() {
                        ui.add_space(4.0);
                        let mut remove_idx = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Removed sections:").small().color(MUTED));
                            for (i, &(ca, cb)) in self.cuts.iter().enumerate() {
                                let chip = egui::Button::new(
                                    RichText::new(format!("{} → {}  ×", fmt_time_precise(ca), fmt_time_precise(cb)))
                                        .small()
                                        .monospace()
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(56, 20, 22))
                                .stroke(Stroke::new(1.0, REC.gamma_multiply(0.75)))
                                .corner_radius(CornerRadius::same(6));
                                if ui.add(chip).on_hover_text("Click to remove this cut (drag red handles on timeline to adjust)").clicked() {
                                    remove_idx = Some(i);
                                }
                            }
                            if ui.small_button("Clear cuts").clicked() {
                                self.cuts.clear();
                            }
                        });
                        if let Some(i) = remove_idx {
                            if i < self.cuts.len() {
                                self.cuts.remove(i);
                            }
                        }
                    }
                }

                if self.edit_open {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Speed:").small().color(MUTED));
                        for &r in &[0.25f64, 0.5, 0.75, 1.0, 1.5, 2.0] {
                            let sel = (self.speed - r).abs() < 0.01;
                            let lbl = if (r - 1.0).abs() < 0.01 { "1×".into() } else { format!("{r}×") };
                            let btn = egui::Button::new(RichText::new(lbl).small().color(if sel { Color32::WHITE } else { MUTED }))
                                .stroke(if sel { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) });
                            if ui.add(btn).clicked() {
                                self.speed = r;
                                if let Some(p) = &self.player {
                                    p.set_playback_rate(r);
                                }
                            }
                        }
                        ui.add_space(14.0);
                        ui.label(RichText::new(if self.has_game_track { "Game vol:" } else { "Audio vol:" }).small().color(MUTED));
                        ui.add(egui::Slider::new(&mut self.edit_game_vol, 0..=200).step_by(5.0).suffix("%"));
                        ui.add_space(8.0);
                        ui.add_enabled_ui(self.has_game_track, |ui| {
                            ui.label(RichText::new("Mic vol:").small().color(MUTED));
                            ui.add(egui::Slider::new(&mut self.edit_mic_vol, 0..=300).step_by(5.0).suffix("%"));
                        })
                        .response
                        .on_disabled_hover_text("Enable 'Separate Game & Mic tracks' in Settings → Audio to adjust Mic independently");
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Watermark:").small().color(MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.watermark_text)
                                .hint_text("Optional text / handle overlay…")
                                .desired_width(210.0),
                        );
                        egui::ComboBox::from_id_salt("wm_corner")
                            .selected_text(self.watermark_corner.label())
                            .width(105.0)
                            .show_ui(ui, |ui| {
                                for c in [
                                    crate::sys::transcode::WatermarkCorner::TopLeft,
                                    crate::sys::transcode::WatermarkCorner::TopRight,
                                    crate::sys::transcode::WatermarkCorner::BottomLeft,
                                    crate::sys::transcode::WatermarkCorner::BottomRight,
                                ] {
                                    ui.selectable_value(&mut self.watermark_corner, c, c.label());
                                }
                            });
                        ui.label(RichText::new("Opacity:").small().color(MUTED));
                        ui.add(egui::Slider::new(&mut self.watermark_opacity, 0.2..=1.0).show_value(false));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            match &self.edit_exporting {
                                Some((_, p, cancel)) => {
                                    let pct = f32::from_bits(p.load(Ordering::Relaxed)) * 100.0;
                                    let stopping = cancel.load(Ordering::Relaxed);
                                    let label = if stopping {
                                        "Cancelling…".to_string()
                                    } else {
                                        format!("×  Exporting… {pct:.0}%")
                                    };
                                    if ui.add_enabled(!stopping, egui::Button::new(label)).clicked() {
                                        cancel.store(true, Ordering::Relaxed);
                                    }
                                }
                                None => {
                                    if ui
                                        .add(style::primary("Export edited"))
                                        .on_hover_text("Re-encodes with speed, Game/Mic volume mix, watermark & trim, then copies")
                                        .clicked()
                                    {
                                        self.start_edit_export(duration);
                                    }
                                }
                            }
                        });
                    });
                }
            });
        if let Some((rx, _, cancel)) = &self.compressing {
            let cancelled = cancel.load(Ordering::Relaxed);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            if let Ok(r) = rx.try_recv() {
                self.compressing = None;
                match r {
                    Ok((dst, bytes)) => {
                        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        match crate::sys::shell::copy_file_to_clipboard(&dst) {
                            Ok(()) => toasts.ok(format!("{name} ({:.1} MB) copied — Ctrl+V in Discord", bytes as f64 / 1e6)),
                            Err(_) => toasts.ok(format!("{name} ({:.1} MB) saved", bytes as f64 / 1e6)),
                        }
                        action = Action::LibraryChanged;
                    }
                    Err(_) if cancelled => toasts.ok("Compression cancelled"),
                    Err(e) => toasts.err(format!("Compression failed: {e:#}")),
                }
            }
        }
        if let Some((rx, _, cancel)) = &self.gif_exporting {
            let cancelled = cancel.load(Ordering::Relaxed);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            if let Ok(r) = rx.try_recv() {
                self.gif_exporting = None;
                match r {
                    Ok((dst, bytes)) => {
                        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        match crate::sys::shell::copy_file_to_clipboard(&dst) {
                            Ok(()) => toasts.ok(format!("{name} ({:.1} MB) copied — Ctrl+V in Discord", bytes as f64 / 1e6)),
                            Err(_) => toasts.ok(format!("{name} ({:.1} MB) saved", bytes as f64 / 1e6)),
                        }
                        action = Action::LibraryChanged;
                    }
                    Err(_) if cancelled => toasts.ok("GIF export cancelled"),
                    Err(e) => toasts.err(format!("GIF export failed: {e:#}")),
                }
            }
        }
        if let Some((rx, _, cancel)) = &self.uploading {
            let cancelled = cancel.load(Ordering::Relaxed);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            if let Ok(r) = rx.try_recv() {
                self.uploading = None;
                match r {
                    Ok(res) => {
                        if let Some(url) = &res.url {
                            let _ = crate::sys::shell::copy_text_to_clipboard(url);
                        }
                        toasts.ok(res.summary);
                    }
                    Err(_) if cancelled => toasts.ok("Upload cancelled"),
                    Err(e) => toasts.err(format!("Upload failed: {e:#}")),
                }
            }
        }
        if let Some((rx, _, cancel)) = &self.edit_exporting {
            let cancelled = cancel.load(Ordering::Relaxed);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            if let Ok(r) = rx.try_recv() {
                self.edit_exporting = None;
                match r {
                    Ok((dst, bytes)) => {
                        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        match crate::sys::shell::copy_file_to_clipboard(&dst) {
                            Ok(()) => toasts.ok(format!("{name} ({:.1} MB) copied — Ctrl+V in Discord", bytes as f64 / 1e6)),
                            Err(_) => toasts.ok(format!("{name} ({:.1} MB) saved", bytes as f64 / 1e6)),
                        }
                        action = Action::LibraryChanged;
                    }
                    Err(_) if cancelled => toasts.ok("Edited export cancelled"),
                    Err(e) => toasts.err(format!("Edited export failed: {e:#}")),
                }
            }
        }
        if let Some(rx) = &self.frame_saving {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            if let Ok(r) = rx.try_recv() {
                self.frame_saving = None;
                match r {
                    Ok((dst, w, h)) => {
                        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        match crate::sys::shell::copy_file_to_clipboard(&dst) {
                            Ok(()) => toasts.ok(format!("{name} ({w}×{h}) copied")),
                            Err(_) => toasts.ok(format!("{name} ({w}×{h}) saved")),
                        }
                        action = Action::LibraryChanged;
                    }
                    Err(e) => toasts.err(format!("Save frame failed: {e:#}")),
                }
            }
        }
        if let Some(rx) = &self.exporting {
            if let Ok(r) = rx.try_recv() {
                self.exporting = None;
                match r {
                    Ok((dst, d)) => {
                        toasts.ok(format!(
                            "{:.1} s export saved: {}",
                            d,
                            dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                        ));
                        self.trim = None;
                        self.cuts.clear();
                        action = Action::LibraryChanged;
                    }
                    Err(e) => toasts.err(format!("Export failed: {e:#}")),
                }
            }
        }

        // --- Raccourcis clavier (hors saisie de texte)
        if self.rename.is_none() && !self.confirm_delete && !ui.ctx().egui_wants_keyboard_input() {
            let (space, left, right, comma, period, i, o, x, esc, del, fav, copy) = ui.input(|inp| {
                (
                    inp.key_pressed(Key::Space) || inp.key_pressed(Key::K),
                    inp.key_pressed(Key::ArrowLeft) || inp.key_pressed(Key::J),
                    inp.key_pressed(Key::ArrowRight) || inp.key_pressed(Key::L),
                    inp.key_pressed(Key::Comma),
                    inp.key_pressed(Key::Period),
                    inp.key_pressed(Key::I),
                    inp.key_pressed(Key::O),
                    inp.key_pressed(Key::X),
                    inp.key_pressed(Key::Escape),
                    inp.key_pressed(Key::Delete),
                    inp.key_pressed(Key::F),
                    // Ctrl+C arrive sous forme d'événement « copier », pas de touche.
                    inp.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                )
            });
            if fav && self.toggle_favorite(toasts) {
                action = Action::LibraryChanged;
            }
            if copy {
                self.copy_file(toasts);
            }
            if space {
                if let Some(p) = &self.player {
                    p.toggle();
                }
            }
            if left || right {
                let t = (pos + if right { 5.0 } else { -5.0 }).clamp(0.0, duration);
                self.last_seek = -1.0;
                self.seek(t);
            }
            if comma {
                self.step_frame(-1.0, pos, duration);
            }
            if period {
                self.step_frame(1.0, pos, duration);
            }
            if i || o {
                let (a, b) = self.trim.unwrap_or((0.0, duration));
                self.trim = Some(if i { (pos.min(b - 0.1), b) } else { (a, pos.max(a + 0.1)) });
            }
            if x {
                self.add_middle_cut(pos, duration);
            }
            if esc {
                if self.trim.is_some() {
                    self.trim = None;
                    self.cuts.clear();
                } else {
                    action = Action::Back;
                }
            }
            if del {
                self.confirm_delete = true;
            }
        }

        // --- Fenêtres modales
        if let Some(a) = self.rename_modal(ui.ctx(), toasts) {
            action = a;
        }
        if let Some(a) = self.delete_modal(ui.ctx(), toasts) {
            action = a;
        }

        // Rafraîchissement : 60 i/s en lecture ou juste après une action,
        // sinon 4 i/s (suivi de la fin de lecture) → interface quasi gratuite au repos.
        if playing || self.drag.is_some() || self.last_interaction.elapsed().as_millis() < 1500 {
            ui.ctx().request_repaint();
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }
        action
    }

    fn timeline(&mut self, ui: &mut egui::Ui, duration: f64, pos: f64) {
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 56.0), Sense::click_and_drag());
        let p = ui.painter_at(rect.expand(2.0));
        let track = egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.top() + 4.0),
            egui::pos2(rect.right(), rect.bottom() - 4.0),
        );
        let x_of = |t: f64| track.left() + (t / duration.max(0.001)).clamp(0.0, 1.0) as f32 * track.width();
        let t_of = |x: f32| ((x - track.left()) / track.width()).clamp(0.0, 1.0) as f64 * duration;

        // 1) Background + filmstrip tiles
        p.rect_filled(track, CornerRadius::same(6), CARD);
        if !self.filmstrip.is_empty() {
            let n = self.filmstrip.len() as f32;
            let tile_w = track.width() / n;
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            for (i, tex) in self.filmstrip.iter().enumerate() {
                let r = egui::Rect::from_min_max(
                    egui::pos2(track.left() + i as f32 * tile_w, track.top()),
                    egui::pos2(track.left() + (i as f32 + 1.0) * tile_w + 0.5, track.bottom()),
                );
                p.image(tex.id(), r, uv, Color32::WHITE);
            }
            // Subtle dark scrim so the monochrome waveform and playhead remain crisp.
            p.rect_filled(track, CornerRadius::same(6), Color32::from_black_alpha(135));
        }

        // 2) Played progress wash
        let px = x_of(pos);
        let played = egui::Rect::from_min_max(track.min, egui::pos2(px, track.max.y));
        p.rect_filled(played, CornerRadius::same(6), Color32::from_white_alpha(26));

        // 3) Monochrome audio waveform bars
        if !self.peaks.is_empty() {
            let n = self.peaks.len();
            let step = track.width() / n as f32;
            let bar_w = (step * 0.62).clamp(1.2, 4.0);
            let max_h = track.height() * 0.72;
            let base_y = track.bottom() - 3.0;
            for (i, &pk) in self.peaks.iter().enumerate() {
                let h = (pk * max_h).max(1.5);
                let cx = track.left() + (i as f32 + 0.5) * step;
                let bar = egui::Rect::from_min_max(
                    egui::pos2(cx - bar_w * 0.5, base_y - h),
                    egui::pos2(cx + bar_w * 0.5, base_y),
                );
                let col = if cx <= px {
                    Color32::from_rgba_unmultiplied(250, 250, 252, 220)
                } else {
                    Color32::from_rgba_unmultiplied(195, 195, 205, 145)
                };
                p.rect_filled(bar, CornerRadius::same(1), col);
            }
        }

        // 4) 1-second keyframe tick marks along bottom edge
        if duration > 0.0 && duration < 600.0 {
            for s in 1..duration as i64 {
                let x = x_of(s as f64);
                p.line_segment(
                    [egui::pos2(x, track.bottom() - 4.0), egui::pos2(x, track.bottom())],
                    Stroke::new(1.0, Color32::from_white_alpha(65)),
                );
            }
        }
        p.rect_stroke(track, CornerRadius::same(6), Stroke::new(1.0, BORDER), StrokeKind::Inside);

        // 5) Trim selection brackets + dimmed outside regions
        if let Some((a, b)) = self.trim {
            let xa = x_of(a);
            let xb = x_of(b);
            if xa > track.left() {
                p.rect_filled(
                    egui::Rect::from_min_max(track.min, egui::pos2(xa, track.max.y)),
                    CornerRadius::same(6),
                    Color32::from_black_alpha(150),
                );
            }
            if xb < track.right() {
                p.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(xb, track.top()), track.max),
                    CornerRadius::same(6),
                    Color32::from_black_alpha(150),
                );
            }
            let sel = egui::Rect::from_min_max(egui::pos2(xa, rect.top() + 2.0), egui::pos2(xb, rect.bottom() - 2.0));
            p.rect_stroke(sel, CornerRadius::same(5), Stroke::new(1.8, ACCENT), StrokeKind::Inside);
            for &(ca, cb) in &self.cuts {
                let xca = x_of(ca);
                let xcb = x_of(cb);
                let cut_r = egui::Rect::from_min_max(egui::pos2(xca, track.top()), egui::pos2(xcb, track.bottom()));
                p.rect_filled(cut_r, CornerRadius::same(2), Color32::from_rgba_unmultiplied(210, 48, 52, 130));
                p.rect_stroke(cut_r, CornerRadius::same(2), Stroke::new(1.2, REC), StrokeKind::Inside);
                for x in [xca, xcb] {
                    let h = egui::Rect::from_center_size(egui::pos2(x, track.center().y), egui::vec2(5.5, track.height() - 6.0));
                    p.rect_filled(h, CornerRadius::same(2), REC);
                }
            }
            for x in [sel.left(), sel.right()] {
                let h = egui::Rect::from_center_size(egui::pos2(x, sel.center().y), egui::vec2(7.0, sel.height()));
                p.rect_filled(h, CornerRadius::same(3), Color32::WHITE);
            }
        }

        // 6) Playhead
        p.line_segment([egui::pos2(px, rect.top()), egui::pos2(px, rect.bottom())], Stroke::new(2.0, Color32::WHITE));
        p.circle_filled(egui::pos2(px, track.top()), 4.5, Color32::WHITE);

        if let Some(ptr) = resp.interact_pointer_pos() {
            if resp.drag_started() || resp.clicked() || self.drag.is_none() && resp.is_pointer_button_down_on() {
                let mut picked = None;
                for (i, &(ca, cb)) in self.cuts.iter().enumerate() {
                    if (ptr.x - x_of(ca)).abs() < 8.0 {
                        picked = Some(Drag::CutIn(i));
                        break;
                    }
                    if (ptr.x - x_of(cb)).abs() < 8.0 {
                        picked = Some(Drag::CutOut(i));
                        break;
                    }
                }
                self.drag = Some(picked.unwrap_or_else(|| match self.trim {
                    Some((a, _)) if (ptr.x - x_of(a)).abs() < 10.0 => Drag::In,
                    Some((_, b)) if (ptr.x - x_of(b)).abs() < 10.0 => Drag::Out,
                    _ => Drag::Seek,
                }));
            }
            let t = t_of(ptr.x);
            match self.drag {
                Some(Drag::In) => {
                    if let Some((_, b)) = self.trim {
                        self.trim = Some((t.min(b - 0.1), b));
                    }
                }
                Some(Drag::Out) => {
                    if let Some((a, _)) = self.trim {
                        self.trim = Some((a, t.max(a + 0.1)));
                    }
                }
                Some(Drag::CutIn(i)) => {
                    if let (Some((a, _)), Some(c)) = (self.trim, self.cuts.get_mut(i)) {
                        c.0 = t.clamp(a, c.1 - 0.1);
                    }
                }
                Some(Drag::CutOut(i)) => {
                    if let (Some((_, b)), Some(c)) = (self.trim, self.cuts.get_mut(i)) {
                        c.1 = t.clamp(c.0 + 0.1, b);
                    }
                }
                _ => {}
            }
            self.seek(t);
        }
        if resp.drag_stopped() || resp.clicked() || !resp.is_pointer_button_down_on() && !resp.dragged() {
            self.drag = None;
        }
        if resp.hovered() {
            if let Some(h) = resp.hover_pos() {
                resp.on_hover_text_at_pointer(fmt_time_precise(t_of(h.x)));
            }
        }
    }

    fn rename_modal(&mut self, ctx: &egui::Context, toasts: &mut Toasts) -> Option<Action> {
        let name = self.rename.as_mut()?;
        let mut result = None;
        let mut close = false;
        egui::Modal::new(egui::Id::unique("rename")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Rename clip");
            ui.add_space(6.0);
            let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
            edit.request_focus();
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add(style::primary("Rename")).clicked() || enter {
                    result = Some(name.trim().to_string());
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    close = true;
                }
            });
        });
        if close {
            self.rename = None;
        }
        let new = result?;
        self.rename = None;
        let invalid = new.is_empty() || new.chars().any(|c| "\\/:*?\"<>|".contains(c));
        if invalid {
            toasts.err("Invalid name (forbidden characters: \\ / : * ? \" < > |)");
            return None;
        }
        let dst = self.path.with_file_name(format!("{new}.mp4"));
        if dst == self.path {
            return None;
        }
        if dst.exists() {
            toasts.err("A clip with that name already exists");
            return None;
        }
        let pos = self.player.as_ref().map_or(0.0, |p| p.position());
        self.player = None;
        let r = std::fs::rename(&self.path, &dst);
        if r.is_ok() {
            self.path = dst;
        }
        *self = Self { trim: self.trim, ..Self::open(self.path.clone(), self.volume) };
        if let Some(p) = &self.player {
            p.seek(pos);
            p.pause();
        }
        match r {
            Ok(()) => {
                toasts.ok("Clip renamed");
                Some(Action::LibraryChanged)
            }
            Err(e) => {
                toasts.err(format!("Rename failed: {e}"));
                None
            }
        }
    }

    fn delete_modal(&mut self, ctx: &egui::Context, toasts: &mut Toasts) -> Option<Action> {
        if !self.confirm_delete {
            return None;
        }
        let mut confirm = false;
        egui::Modal::new(egui::Id::unique("delete")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Delete this clip?");
            ui.label(RichText::new("It will be moved to the Recycle Bin (recoverable).").color(MUTED));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add(style::danger("Delete")).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    self.confirm_delete = false;
                }
            });
        });
        if !confirm {
            return None;
        }
        self.confirm_delete = false;
        self.player = None;
        match crate::sys::shell::recycle(&self.path) {
            Ok(()) => {
                toasts.ok("Clip moved to Recycle Bin");
                Some(Action::Deleted)
            }
            Err(e) => {
                toasts.err(format!("Delete failed: {e:#}"));
                *self = Self::open(self.path.clone(), self.volume);
                None
            }
        }
    }
}
