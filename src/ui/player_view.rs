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
    /// Ouvrir un autre clip (N / P : suivant / précédent dans la galerie).
    Open(PathBuf),
}

/// Clip voisin de `cur` dans `siblings` (ordre de la galerie).
fn neighbor(siblings: &[PathBuf], cur: &std::path::Path, next: bool) -> Option<PathBuf> {
    let i = siblings.iter().position(|p| p == cur)?;
    let j = if next { i + 1 } else { i.checked_sub(1)? };
    siblings.get(j).cloned()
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
    /// Volume rendu par « Sound » / `M` après une coupure du son.
    unmuted: f32,
    trim: Option<(f64, f64)>,
    /// Zones coupées au milieu (multi-trim / cut middle).
    cuts: Vec<(f64, f64)>,
    audio_mode: crate::trim::AudioMode,
    drag: Option<Drag>,
    last_seek: f64,
    last_interaction: Instant,
    exporting: Option<Receiver<anyhow::Result<(PathBuf, f64)>>>,
    /// Export de tous les chapitres en clips séparés.
    chapters_exporting: Option<Receiver<anyhow::Result<Vec<PathBuf>>>>,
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
    timeline_rx: Option<Receiver<std::sync::Arc<crate::sys::thumb::TimelineData>>>,
    /// Gardé pour son `Drop` (annulation), jamais lu.
    _timeline_cancel: CancelOnDrop,
    filmstrip: Vec<egui::TextureHandle>,
    peaks: Vec<f32>,
    has_game_track: bool,
    has_mic_track: bool,
    /// Chapitres du fichier (repères de session) : (début en s, titre).
    chapters: Vec<(f64, String)>,
    /// Position où reprendre (clip long rouvert), appliquée une fois la durée connue.
    resume_at: Option<f64>,
    /// Lecture en boucle (R) : le clip entier, ou la découpe s'il y en a une.
    looping: bool,
    /// Instant du dernier redémarrage de la boucle (attend que le seek soit pris en compte).
    looped_at: Option<Instant>,
    /// Boucle native du moteur actuellement demandée.
    engine_loop: bool,
    /// Aperçu des images au survol de la timeline (décodé au premier survol).
    hover_preview: Option<super::scrub::HoverScrub>,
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

/// Annule l'analyse de timeline en cours quand le lecteur est fermé ou remplacé.
struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Chapitre précédent (`next` faux) ou suivant depuis `pos`. « Précédent »
/// saute au début du chapitre courant si on y est depuis plus d'une seconde.
fn chapter_jump(chapters: &[(f64, String)], pos: f64, next: bool) -> Option<f64> {
    if next {
        chapters.iter().map(|c| c.0).find(|&t| t > pos + 0.05)
    } else {
        chapters.iter().map(|c| c.0).rev().find(|&t| t < pos - 1.0)
    }
}

/// Bornes du chapitre sous `pos` : de son début au chapitre suivant (ou à la fin).
fn chapter_span(chapters: &[(f64, String)], pos: f64, duration: f64) -> Option<(f64, f64)> {
    let i = chapters.iter().rposition(|c| c.0 <= pos + 0.05)?;
    let end = chapters.get(i + 1).map_or(duration, |c| c.0.min(duration));
    (end - chapters[i].0 > 0.1).then_some((chapters[i].0, end))
}

/// Image du clip au-dessus de la timeline, à l'aplomb du pointeur, avec l'instant.
fn timeline_preview(ui: &egui::Ui, tex: egui::TextureId, x: f32, top: f32, time: &str) {
    let (w, h) = super::scrub::TIMELINE_SIZE;
    let size = egui::vec2(w as f32 * 0.8, h as f32 * 0.8);
    let bounds = ui.clip_rect();
    let cx = x.clamp(bounds.left() + size.x / 2.0 + 4.0, (bounds.right() - size.x / 2.0 - 4.0).max(bounds.left() + size.x / 2.0));
    let frame = egui::Rect::from_min_size(egui::pos2(cx - size.x / 2.0, top - size.y - 30.0), egui::vec2(size.x, size.y + 22.0));
    let img = egui::Rect::from_min_size(frame.min, size);
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("timeline-preview")));
    p.rect_filled(frame.expand(2.0), CornerRadius::same(7), Color32::from_rgb(8, 8, 10));
    p.image(tex, img, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
    p.rect_stroke(frame.expand(2.0), CornerRadius::same(7), Stroke::new(1.0, BORDER), StrokeKind::Outside);
    p.text(
        egui::pos2(frame.center().x, img.bottom() + 11.0),
        egui::Align2::CENTER_CENTER,
        time,
        egui::FontId::monospace(12.5),
        Color32::WHITE,
    );
}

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
        let resume_at = crate::resume::load(&path);
        // Reprise : en pause jusqu'au saut, sans entendre le début du clip.
        if let (Some(_), Some(p)) = (resume_at, &player) {
            p.pause();
        }
        let chapters = crate::mux::demux::chapters(&path);
        let (tx, rx) = std::sync::mpsc::channel();
        let tl_path = path.clone();
        // Annulé à la fermeture du lecteur (changement rapide de clip).
        let timeline_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = timeline_cancel.clone();
        let _ = std::thread::Builder::new().name("clipr-timeline".into()).spawn(move || {
            let Ok(_com) = crate::sys::com::ComGuard::init_mta() else { return };
            let Ok(_mf) = crate::sys::com::MfGuard::start() else { return };
            if let Ok(data) = crate::sys::thumb::timeline_cached(&tl_path, 12, 120, &cancel) {
                let _ = tx.send(data);
            }
        });
        Self {
            path,
            player,
            error,
            tex: None,
            volume,
            unmuted: if volume > 0.0 { volume } else { 0.8 },
            trim: None,
            cuts: Vec::new(),
            audio_mode: crate::trim::AudioMode::All,
            drag: None,
            last_seek: -1.0,
            last_interaction: Instant::now(),
            exporting: None,
            chapters_exporting: None,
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
            _timeline_cancel: CancelOnDrop(timeline_cancel),
            filmstrip: Vec::new(),
            peaks: Vec::new(),
            has_game_track: false,
            has_mic_track: false,
            chapters,
            resume_at,
            looping: false,
            looped_at: None,
            engine_loop: false,
            hover_preview: None,
        }
    }

    /// Lecteur fermé : retient la position des longs clips pour y reprendre
    /// à la prochaine ouverture (ou l'oublie en fin de lecture).
    /// Renvoie le clip et sa nouvelle position quand elle a été enregistrée.
    pub fn remember_position(&self) -> Option<(&std::path::Path, Option<f64>)> {
        // Reprise pas encore appliquée (fermé tout de suite) : rien n'a changé.
        if self.resume_at.is_some() {
            return None;
        }
        let p = self.player.as_ref()?;
        let duration = p.duration();
        if duration <= 0.0 {
            return None;
        }
        let at = crate::resume::worth_keeping(p.position(), duration);
        crate::resume::store(&self.path, at);
        Some((&self.path, at))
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

    /// Capture l'image exacte à `pos` en pleine résolution (PNG ou JPG, comme
    /// les captures d'écran) et la copie.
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
                let ext = crate::paths::app_dir()
                    .map(|d| crate::config::Config::load(&d).screenshot_format.ext())
                    .unwrap_or("png");
                let mut dst = dir.join(format!("{stem}_{tag}.{ext}"));
                let mut i = 2;
                while dst.exists() {
                    dst = dir.join(format!("{stem}_{tag}_{i}.{ext}"));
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

    fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.unmuted = self.volume;
        }
        if let Some(p) = &self.player {
            p.set_volume(self.volume as f64);
        }
    }

    /// Coupe le son, ou rend le volume d'avant la coupure.
    fn toggle_mute(&mut self) {
        self.set_volume(if self.volume == 0.0 { self.unmuted } else { 0.0 });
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

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        toasts: &mut Toasts,
        upload_cfg: &crate::sys::upload::UploadConfig,
        siblings: &[PathBuf],
    ) -> Action {
        let mut action = Action::None;
        let duration = self.player.as_ref().map_or(0.0, |p| p.duration());
        // Reprise : la durée n'est connue qu'une fois le fichier ouvert.
        if duration > 0.0 {
            if let (Some(t), Some(p)) = (self.resume_at.take(), &self.player) {
                if t < duration - 5.0 {
                    p.seek(t);
                    toasts.ok(format!("Resumed at {} — Home to restart", style::fmt_duration(t)));
                }
                p.play();
            }
        }
        let pos = self.player.as_ref().map_or(0.0, |p| p.position());
        let playing = self.player.as_ref().is_some_and(|p| !p.is_paused());
        // Boucle du clip entier : celle du moteur, sans coupure ni seek.
        let native_loop = self.looping && self.trim.is_none();
        if let (true, Some(p)) = (native_loop != self.engine_loop, &self.player) {
            p.set_loop(native_loop);
            self.engine_loop = native_loop;
        }
        // Boucle de la découpe : retour au début de la sélection une fois sa fin atteinte.
        if let (true, Some(p)) = (self.looping && duration > 0.0, &self.player) {
            let (a, b) = self.trim.unwrap_or((0.0, duration));
            let at_end = p.is_ended() || (playing && self.trim.is_some() && pos >= b);
            // Réarmée quand le seek a abouti (ou au bout d'1 s s'il a échoué).
            if let Some(t) = self.looped_at {
                if (!at_end && pos < b - 0.05) || t.elapsed() > std::time::Duration::from_secs(1) {
                    self.looped_at = None;
                }
            } else if at_end {
                p.seek(a);
                p.play();
                self.last_seek = -1.0;
                self.looped_at = Some(Instant::now());
            }
        }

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
            if title.on_hover_text("Click to rename (F2)").clicked() {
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
                    .iter()
                    .enumerate()
                    .map(|(i, rgba)| {
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [data.frame_w as usize, data.frame_h as usize],
                            rgba,
                        );
                        ui.ctx().load_texture(format!("filmstrip-{i}"), img, egui::TextureOptions::LINEAR)
                    })
                    .collect();
                self.peaks = data.peaks.clone();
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
            // Résolution de relecture : celle de l'écran, plafonnée.
            let (px_w, px_h) = readback_size((disp.x * ppp) as u32, (disp.y * ppp) as u32, (vw, vh), playing);
            // Fenêtre réduite : le son continue, mais aucune image n'est relue
            // ni envoyée au GPU (rien n'est affiché).
            let minimized = ui.ctx().input(|i| i.viewport().minimized).unwrap_or(false);
            match if minimized { Ok(None) } else { p.frame(px_w, px_h) } {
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
                    let speed_display = if (self.speed - 1.0).abs() < 0.01 {
                        "1×".to_string()
                    } else {
                        let s = format!("{:.2}", self.speed);
                        format!("{}×", s.trim_end_matches('0').trim_end_matches('.'))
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
                        .on_hover_text("Save current frame at full resolution (PNG or JPG, as set for screenshots) & copy to clipboard")
                        .clicked()
                    {
                        self.save_current_frame(pos);
                    }
                    ui.toggle_value(&mut self.looping, "Loop").on_hover_text("R — repeat the clip, or the trim when one is set");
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
                        if ui
                            .button(RichText::new(mute_lbl).small().color(if self.volume == 0.0 { MUTED } else { TEXT }))
                            .on_hover_text("M mute · ↑ / ↓ volume")
                            .clicked()
                        {
                            self.toggle_mute();
                        }
                        ui.add_space(10.0);
                        if !self.chapters.is_empty() {
                            let mut jump = None;
                            let mut export_all: Option<bool> = None;
                            let has_bookmarks = self.chapters.iter().any(|c| c.1.starts_with("Bookmark "));
                            let exporting_all = self.chapters_exporting.is_some();
                            ui.menu_button(format!("◆ Chapters ({})", self.chapters.len()), |ui| {
                                let current = self.chapters.iter().rposition(|c| c.0 <= pos + 0.05);
                                for (i, (t, name)) in self.chapters.iter().enumerate() {
                                    let label = format!("{}   {name}", style::fmt_duration(*t));
                                    if ui.selectable_label(current == Some(i), label).clicked() {
                                        jump = Some(*t);
                                        ui.close();
                                    }
                                }
                                ui.separator();
                                let lbl = if exporting_all { "Exporting chapters…" } else { "Export each chapter as a clip" };
                                if ui
                                    .add_enabled(!exporting_all, egui::Button::new(lbl))
                                    .on_hover_text("Lossless, one file per chapter (from its start to the next chapter)")
                                    .clicked()
                                {
                                    export_all = Some(false);
                                    ui.close();
                                }
                                if has_bookmarks
                                    && ui
                                        .add_enabled(!exporting_all, egui::Button::new("Export bookmarks only"))
                                        .on_hover_text("Clips saved during the session already have their own files")
                                        .clicked()
                                {
                                    export_all = Some(true);
                                    ui.close();
                                }
                            })
                            .response
                            .on_hover_text("Jump to a chapter (PgUp / PgDn)");
                            if let Some(t) = jump {
                                self.last_seek = -1.0;
                                self.seek(t);
                            }
                            if let Some(bookmarks_only) = export_all {
                                let (src, chapters) = (self.path.clone(), self.chapters.clone());
                                let (tx, rx) = std::sync::mpsc::channel();
                                std::thread::spawn(move || {
                                    let _ = tx.send(crate::trim::export_chapters(&src, &chapters, duration, bookmarks_only));
                                });
                                self.chapters_exporting = Some(rx);
                            }
                        }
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
                            self.update_trim(pos.min((b - 0.1).max(0.0)).max(0.0), b);
                        }
                        if ui.button("Set end  ]").on_hover_text("Key O").clicked() {
                            self.update_trim(a, pos.max(a + 0.1).min(duration));
                        }
                        if ui.button("✂ Cut middle").on_hover_text("Insert a cut around the playhead (Key X)").clicked() {
                            self.add_middle_cut(pos, duration);
                        }
                        if let Some(span) = chapter_span(&self.chapters, pos, duration) {
                            if ui.button("◆ This chapter").on_hover_text("Trim to the chapter under the playhead (Key C)").clicked() {
                                self.trim = Some(span);
                                self.cuts.clear();
                            }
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
        if let Some(rx) = &self.chapters_exporting {
            // Export long (session) : le résultat arrive même sans interaction.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
            if let Ok(r) = rx.try_recv() {
                self.chapters_exporting = None;
                match r {
                    Ok(files) => {
                        toasts.ok(format!("{} chapter clips saved next to this video", files.len()));
                        action = Action::LibraryChanged;
                    }
                    Err(e) => {
                        toasts.err(format!("Chapter export failed: {e:#}"));
                        action = Action::LibraryChanged;
                    }
                }
            }
        }
        if let Some(rx) = &self.exporting {
            // Export long (session) : le résultat arrive même sans interaction.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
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
            if ui.input(|inp| inp.key_pressed(Key::F2)) {
                self.rename = Some(self.title());
            }
            let (prev_ch, next_ch, this_ch) = ui.input(|inp| {
                (
                    inp.key_pressed(Key::PageUp),
                    inp.key_pressed(Key::PageDown),
                    inp.key_pressed(Key::C) && !inp.modifiers.command,
                )
            });
            if let Some(span) = this_ch.then(|| chapter_span(&self.chapters, pos, duration)).flatten() {
                self.trim = Some(span);
                self.cuts.clear();
            }
            if let Some(t) = (prev_ch || next_ch).then(|| chapter_jump(&self.chapters, pos, next_ch)).flatten() {
                self.last_seek = -1.0;
                self.seek(t);
            }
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
                // Maj : pas fin d'une seconde (placer I / O précisément).
                let step = if ui.input(|inp| inp.modifiers.shift) { 1.0 } else { 5.0 };
                let t = (pos + if right { step } else { -step }).clamp(0.0, duration);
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
                if i {
                    self.update_trim(pos.min((b - 0.1).max(0.0)).max(0.0), b);
                } else {
                    self.update_trim(a, pos.max(a + 0.1).min(duration.max(a)));
                }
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
            // Clip suivant / précédent, sauf découpe en cours (non exportée).
            // Son : M coupe / rétablit, ↑ / ↓ par pas de 10 %.
            let (mute, vol_up, vol_down, home, end) = ui.input(|inp| {
                (
                    inp.key_pressed(Key::M),
                    inp.key_pressed(Key::ArrowUp),
                    inp.key_pressed(Key::ArrowDown),
                    inp.key_pressed(Key::Home),
                    inp.key_pressed(Key::End),
                )
            });
            if mute {
                self.toggle_mute();
            }
            if ui.input(|inp| inp.key_pressed(Key::R) && !inp.modifiers.command) {
                self.looping = !self.looping;
            }
            if vol_up || vol_down {
                let step = if vol_up { 0.1 } else { -0.1 };
                self.set_volume(((self.volume + step) * 10.0).round() / 10.0);
            }
            // Début / Fin : premier ou dernier instant (de la découpe, s'il y en a une).
            if home || end {
                let (a, b) = self.trim.unwrap_or((0.0, duration));
                self.last_seek = -1.0;
                self.seek(if home { a } else { (b - 0.05).max(a) });
            }
            let (next_clip, prev_clip) = ui.input(|inp| (inp.key_pressed(Key::N), inp.key_pressed(Key::P)));
            if (next_clip || prev_clip) && self.trim.is_none() {
                if let Some(p) = neighbor(siblings, &self.path, next_clip) {
                    action = Action::Open(p);
                }
            }
        }

        // --- Fenêtres modales
        if let Some(a) = self.rename_modal(ui.ctx(), toasts) {
            action = a;
        }
        if let Some(a) = self.delete_modal(ui.ctx(), toasts) {
            action = a;
        }

        // Rafraîchissement : ~120 rendus/s en lecture, à chaque rendu juste après une action ;
        // 4 i/s quelques secondes de plus (démarrage différé du moteur) ou tant
        // que la timeline est attendue ; ensuite rien : lecteur en pause, la
        // fenêtre ne se redessine plus que sur événement.
        // Fenêtre réduite : 2 passages par seconde suffisent (fin de lecture,
        // timeline), au lieu de tourner à pleine cadence sans rien afficher.
        let idle = self.last_interaction.elapsed().as_millis();
        if ui.ctx().input(|i| i.viewport().minimized).unwrap_or(false) {
            if playing || self.timeline_rx.is_some() {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
            }
        } else if self.drag.is_some() || idle < 300 {
            ui.ctx().request_repaint();
        } else if playing || idle < 1500 {
            // Lecture : ~120 rendus/s au plus, assez pour une vidéo 60 i/s (relue
            // au rendu suivant sa copie), sans redessiner toute la fenêtre à
            // chaque rafraîchissement d'un écran 144/240 Hz.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(8));
        } else if idle < 10_000 || self.timeline_rx.is_some() {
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

        // 4b) Chapter markers (clips saved during a session)
        let hover_x = resp.hover_pos().map(|h| h.x);
        for (t, name) in self.chapters.iter().filter(|c| c.0 > 0.0) {
            let x = x_of(*t);
            let tip = [egui::pos2(x - 5.0, rect.top()), egui::pos2(x + 5.0, rect.top()), egui::pos2(x, rect.top() + 7.0)];
            p.add(egui::Shape::convex_polygon(tip.to_vec(), ACCENT, Stroke::NONE));
            p.line_segment([egui::pos2(x, track.top()), egui::pos2(x, track.bottom())], Stroke::new(1.0, ACCENT));
            if hover_x.is_some_and(|h| (h - x).abs() < 6.0) {
                resp.clone().on_hover_text_at_pointer(format!("{name} · {} (PgUp / PgDn)", style::fmt_duration(*t)));
            }
        }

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
                        self.update_trim(t.min((b - 0.1).max(0.0)).max(0.0), b);
                    }
                }
                Some(Drag::Out) => {
                    if let Some((a, _)) = self.trim {
                        self.update_trim(a, t.max(a + 0.1).min(duration.max(a)));
                    }
                }
                Some(Drag::CutIn(i)) => {
                    if let (Some((a, _)), Some(c)) = (self.trim, self.cuts.get_mut(i)) {
                        let hi = (c.1 - 0.1).max(a);
                        c.0 = t.clamp(a, hi);
                    }
                }
                Some(Drag::CutOut(i)) => {
                    if let (Some((_, b)), Some(c)) = (self.trim, self.cuts.get_mut(i)) {
                        let lo = (c.0 + 0.1).min(b);
                        c.1 = t.clamp(lo, b);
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
                let frac = ((h.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0);
                let path = &self.path;
                let preview = self.hover_preview.get_or_insert_with(|| super::scrub::HoverScrub::for_timeline(path.clone(), ui.ctx()));
                preview.poll(ui.ctx());
                match preview.frame(path, frac) {
                    Some(tex) => timeline_preview(ui, tex, h.x, rect.top(), &fmt_time_precise(t_of(h.x))),
                    None => {
                        resp.on_hover_text_at_pointer(fmt_time_precise(t_of(h.x)));
                    }
                }
            }
        }
    }

    /// Met à jour les bornes de découpe et recale/supprime les coupes centrales
    /// qui ne tiennent plus à l'intérieur (empêche tout panic `f64::clamp`).
    fn update_trim(&mut self, a: f64, b: f64) {
        let a = a.max(0.0);
        let b = b.max(a);
        self.trim = Some((a, b));
        for c in &mut self.cuts {
            c.0 = c.0.clamp(a, b);
            c.1 = c.1.clamp(c.0, b);
        }
        self.cuts.retain(|&(c0, c1)| c1 - c0 >= 0.1);
    }

    fn rename_modal(&mut self, ctx: &egui::Context, toasts: &mut Toasts) -> Option<Action> {
        let name = self.rename.as_mut()?;
        let ok = super::rename_dialog(ctx, "Rename clip", name)?;
        let new = self.rename.take().unwrap_or_default();
        if !ok {
            return None;
        }
        if self.path.file_stem().is_some_and(|s| s.to_string_lossy() == new.trim()) {
            return None;
        }
        let pos = self.player.as_ref().map_or(0.0, |p| p.position());
        // Le lecteur garde le fichier ouvert : le fermer avant de renommer.
        self.player = None;
        let r = crate::paths::rename_media(&self.path, &new);
        if let Ok(dst) = &r {
            self.path = dst.clone();
        }
        *self = Self { trim: self.trim, ..Self::open(self.path.clone(), self.volume) };
        if let Some(p) = &self.player {
            p.seek(pos);
            p.pause();
        }
        match r {
            Ok(_) => {
                toasts.ok("Clip renamed");
                Some(Action::LibraryChanged)
            }
            Err(e) => {
                toasts.err(e);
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

/// Taille de relecture GPU → CPU d'une image du lecteur : celle de l'affichage,
/// sans dépasser la vidéo, réduite uniformément sous 1280×720 en lecture
/// (−55 % de copie par image par rapport à 1080p) et sous 1920×1080 en pause,
/// où l'image redevient nette pour l'inspection image par image.
fn readback_size(disp_w: u32, disp_h: u32, (vw, vh): (u32, u32), playing: bool) -> (u32, u32) {
    let (w, h) = (disp_w.min(vw).max(2), disp_h.min(vh).max(2));
    let (cw, ch) = if playing { (1280.0, 720.0) } else { (1920.0, 1080.0) };
    let k = (cw / w as f64).min(ch / h as f64).min(1.0);
    ((w as f64 * k) as u32, (h as f64 * k) as u32)
}

#[cfg(test)]
mod tests {
    #[test]
    fn neighbor_clips_follow_gallery_order() {
        use std::path::PathBuf;
        let l: Vec<PathBuf> = ["a", "b", "c"].iter().map(PathBuf::from).collect();
        assert_eq!(super::neighbor(&l, std::path::Path::new("b"), true), Some(PathBuf::from("c")));
        assert_eq!(super::neighbor(&l, std::path::Path::new("b"), false), Some(PathBuf::from("a")));
        assert_eq!(super::neighbor(&l, std::path::Path::new("a"), false), None);
        assert_eq!(super::neighbor(&l, std::path::Path::new("c"), true), None);
        assert_eq!(super::neighbor(&l, std::path::Path::new("z"), true), None);
    }

    #[test]
    fn chapter_jumps() {
        let ch: Vec<(f64, String)> = [0.0, 10.0, 25.0].iter().map(|&t| (t, String::new())).collect();
        assert_eq!(super::chapter_jump(&ch, 3.0, true), Some(10.0));
        assert_eq!(super::chapter_jump(&ch, 10.0, true), Some(25.0));
        assert_eq!(super::chapter_jump(&ch, 30.0, true), None);
        assert_eq!(super::chapter_jump(&ch, 12.0, false), Some(10.0));
        assert_eq!(super::chapter_jump(&ch, 10.5, false), Some(0.0));
        assert_eq!(super::chapter_jump(&ch, 0.5, false), None);
        assert_eq!(super::chapter_span(&ch, 12.0, 40.0), Some((10.0, 25.0)));
        assert_eq!(super::chapter_span(&ch, 30.0, 40.0), Some((25.0, 40.0)));
        assert_eq!(super::chapter_span(&[], 3.0, 40.0), None);
    }

    use super::readback_size;

    #[test]
    fn readback_capped_while_playing_sharp_when_paused() {
        // Fenêtre 4K sur un clip 1440p : 720p en lecture, 1080p en pause, ratio gardé.
        assert_eq!(readback_size(3840, 2160, (2560, 1440), true), (1280, 720));
        assert_eq!(readback_size(3840, 2160, (2560, 1440), false), (1920, 1080));
        // Petite vue : jamais agrandie au-delà de l'affichage ni de la vidéo.
        assert_eq!(readback_size(640, 360, (1920, 1080), true), (640, 360));
        assert_eq!(readback_size(3000, 3000, (800, 600), false), (800, 600));
        // Vidéo ultra-large : réduction uniforme.
        assert_eq!(readback_size(3440, 1440, (3440, 1440), true), (1280, 535));
    }
}
