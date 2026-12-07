//! Interface graphique (`clipr --ui`) : disposition inspirée de Medal.tv avec
//! thème sombre monochrome (style WinRust Plus). Processus séparé de
//! l'enregistreur : sa mémoire est entièrement rendue à la fermeture.

mod gallery;
mod image_view;
mod library;
mod player_view;
mod scrub;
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

/// Plus grand côté d'une texture : atlas des polices compris (voir
/// `raw_input_hook`). Toutes les images affichées restent en dessous
/// (captures plafonnées à 3840 × 2160, lecture vidéo à 1920 × 1080).
pub const MAX_TEXTURE_SIDE: usize = 4096;

/// Délai minimal entre deux allègements du working set (`trim_working_set`).
const TRIM_EVERY: Duration = Duration::from_secs(30);

/// Sous ce seuil, l'espace libre du disque des clips est signalé en orange.
const LOW_DISK: u64 = 5_000_000_000;

pub fn run(app_dir: &Path, open: Option<PathBuf>) -> Result<()> {
    if let Some(file) = &open {
        // Déjà ouverte : lui transmettre le fichier plutôt que l'ignorer.
        if crate::paths::write_open_request(app_dir, file) {
            if ipc::ask_ui_open_latest() {
                crate::sys::shell::focus_ui();
                return Ok(());
            }
            let _ = crate::paths::take_open_request(app_dir);
        }
    }
    if crate::sys::shell::focus_ui() {
        return Ok(()); // déjà ouverte : ramenée au premier plan
    }
    launch(app_dir, open, None)
}

/// Mesure mémoire (`clipr --ui-probe <dossier> <s> [fichier]`) : la vraie
/// fenêtre, hors de l'écran, sans barre des tâches ni activation, avec la
/// configuration et les clips de `<dossier>`, fermée au bout de `<s>` s.
/// N'écoute pas les demandes de l'enregistreur (« Play latest clip »).
pub fn probe(app_dir: &Path, secs: u64, open: Option<PathBuf>) -> Result<()> {
    launch(app_dir, open, Some(Instant::now() + Duration::from_secs(secs)))
}

fn launch(app_dir: &Path, open: Option<PathBuf>, probe_until: Option<Instant>) -> Result<()> {
    // MTA pour Media Foundation ; le glisser-déposer de winit (qui exige
    // OleInitialize en STA sur ce thread) est donc désactivé.
    let _com = crate::sys::com::ComGuard::init_mta()?;
    let _mf = crate::sys::com::MfGuard::start()?;
    let title = if probe_until.is_some() { "Clipr memory probe" } else { crate::sys::shell::UI_TITLE };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([1240.0, 780.0])
        .with_min_inner_size([860.0, 540.0])
        .with_drag_and_drop(false)
        .with_icon(app_icon());
    if probe_until.is_some() {
        viewport = viewport.with_position([-30000.0, -30000.0]).with_taskbar(false).with_active(false);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    let dir = app_dir.to_path_buf();
    eframe::run_native(
        title,
        options,
        Box::new(move |cc| {
            style::apply(&cc.egui_ctx);
            let mut app = ClipApp::new(dir, cc.egui_ctx.clone());
            if probe_until.is_some() {
                app.inbox = None;
                app.probe_until = probe_until;
            }
            if let Some(p) = open {
                app.open_clip(p);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("interface : {e}"))
}

/// Fenêtre « Rename » partagée (galerie, lecteur, captures) : `Some(true)`
/// pour valider (bouton ou Entrée), `Some(false)` pour annuler (Échap),
/// `None` tant qu'elle reste ouverte.
pub(super) fn rename_dialog(ctx: &egui::Context, heading: &str, name: &mut String) -> Option<bool> {
    let mut out = None;
    egui::Modal::new(egui::Id::unique("rename-dialog")).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.heading(heading);
        ui.add_space(6.0);
        let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
        edit.request_focus();
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add(style::primary("Rename")).clicked() || enter {
                out = Some(true);
            } else if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                out = Some(false);
            }
        });
    });
    out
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
    /// Enregistrements de session complète (pas leurs extraits).
    Sessions,
}

/// Ordre de la galerie.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub(super) enum SortBy {
    Newest,
    Oldest,
    /// Plus gros d'abord (faire de la place).
    Largest,
    /// Par nom, A → Z (« clip 2 » avant « clip 10 »).
    Name,
}

/// Affichage de la galerie, conservé d'une ouverture de la fenêtre à l'autre.
const VIEW_PREFS: &str = "gallery.txt";

/// Volume du lecteur à la première ouverture.
const DEFAULT_VOLUME: f32 = 0.8;

/// Zoom de l'interface (Ctrl + / Ctrl − / Ctrl 0), en pourcentage borné.
const ZOOM_RANGE: (u32, u32) = (50, 300);

/// Préférences d'affichage retenues entre deux ouvertures de la fenêtre.
#[derive(PartialEq, Clone, Copy, Debug)]
struct ViewPrefs {
    compact: bool,
    sort: SortBy,
    volume: f32,
    zoom: f32,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self { compact: false, sort: SortBy::Newest, volume: DEFAULT_VOLUME, zoom: 1.0 }
    }
}

fn parse_view_prefs(text: &str) -> ViewPrefs {
    let mut out = ViewPrefs::default();
    let pct = |l: &str, key: &str| l.strip_prefix(key).and_then(|v| v.parse::<u32>().ok());
    for line in text.lines() {
        match line.trim() {
            "grid=compact" => out.compact = true,
            "sort=oldest" => out.sort = SortBy::Oldest,
            "sort=largest" => out.sort = SortBy::Largest,
            "sort=name" => out.sort = SortBy::Name,
            l => {
                if let Some(v) = pct(l, "volume=") {
                    out.volume = v.min(100) as f32 / 100.0;
                } else if let Some(v) = pct(l, "zoom=") {
                    out.zoom = v.clamp(ZOOM_RANGE.0, ZOOM_RANGE.1) as f32 / 100.0;
                }
            }
        }
    }
    out
}

fn view_prefs_text(p: &ViewPrefs) -> String {
    let sort = match p.sort {
        SortBy::Newest => "newest",
        SortBy::Oldest => "oldest",
        SortBy::Largest => "largest",
        SortBy::Name => "name",
    };
    let volume = (p.volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    let zoom = ((p.zoom * 100.0).round() as u32).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
    format!("grid={}\nsort={sort}\nvolume={volume}\nzoom={zoom}\n", if p.compact { "compact" } else { "wide" })
}

impl ClipApp {
    pub(super) fn save_view_prefs(&self) {
        let prefs = ViewPrefs { compact: self.compact_grid, sort: self.sort, volume: self.volume, zoom: self.ui_zoom };
        let _ = std::fs::write(self.app_dir.join(VIEW_PREFS), view_prefs_text(&prefs));
    }

    /// Zoom de l'interface changé (raccourcis d'egui) : retenu.
    fn remember_zoom(&mut self, ctx: &egui::Context) {
        let z = ctx.zoom_factor();
        if (z - self.ui_zoom).abs() > 0.001 {
            self.ui_zoom = z;
            self.save_view_prefs();
        }
    }

    /// Volume du lecteur qui se ferme, retenu pour les clips suivants et les
    /// prochaines ouvertures de la fenêtre.
    /// Lecteur qui se ferme : sa position (longs clips) et son volume sont retenus.
    fn release_player(&mut self, p: player_view::PlayerView) {
        if let Some((path, at)) = p.remember_position() {
            if let Some(c) = self.library.clips.iter_mut().find(|c| c.path == path) {
                c.resume = at;
            }
        }
        self.remember_volume(p.volume());
    }

    fn remember_volume(&mut self, volume: f32) {
        if volume != self.volume {
            self.volume = volume;
            self.save_view_prefs();
        }
    }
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
    sort: SortBy,
    /// Clips vidéo tels qu'affichés au dernier rendu de la galerie (filtres,
    /// recherche, tri) : ordre de N / P dans le lecteur.
    gallery_order: Vec<PathBuf>,
    /// Fichiers enregistrés dans le dossier de repli (bannière de la galerie)
    /// et date de la dernière lecture de leur liste.
    fallback_saves: (Vec<PathBuf>, Option<Instant>),
    /// Erreur de `config.toml` (valeurs par défaut utilisées), revérifiée
    /// toutes les quelques secondes ; masquée par « Dismiss » jusqu'à la suivante.
    config_error: (Option<String>, Option<Instant>, Option<String>),
    compact_grid: bool,
    volume: f32,
    recorder: (bool, bool), // (en cours, en pause)
    recording_session: bool,
    /// Début de la session en cours (lu dans le nom de son spool) et dernière recherche.
    session_since: Option<std::time::SystemTime>,
    session_scan: Option<Instant>,
    /// Le raccourci global a été refusé par Windows (pris par une autre appli).
    hotkey_failed: bool,
    /// Demandes « dernier clip » venues de l'icône de notification.
    inbox: Option<ipc::UiInbox>,
    /// Mode mesure (`--ui-probe`) : fermeture automatique à cet instant.
    probe_until: Option<Instant>,
    /// Sélection multiple (Ctrl+clic) : copier ou mettre à la Corbeille d'un coup.
    selected: std::collections::HashSet<PathBuf>,
    /// Dernier clip cliqué dans la sélection : départ d'un Maj+clic.
    select_anchor: Option<PathBuf>,
    /// Carte active au clavier (flèches) ; cadre affiché seulement après une flèche.
    focus: Option<PathBuf>,
    focus_ring: bool,
    /// Faire défiler jusqu'à la carte active dès qu'elle apparaît (clip fusionné).
    focus_scroll: bool,
    /// Renommage en cours depuis la galerie : clip et nom saisi.
    rename: Option<(PathBuf, String)>,
    /// Fenêtre d'aide des raccourcis clavier (F1).
    shortcuts: bool,
    /// Espace libre du disque des clips, relu au plus toutes les 10 s.
    disk_free: (Option<u64>, Option<Instant>),
    /// Fusion de clips en cours (thread) : fichier créé ou message d'erreur.
    merging: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    /// Jeu reconnu par l'enregistreur, relu au plus toutes les 2 s.
    current_game: (Option<String>, Option<Instant>),
    /// Compression rapide en arrière-plan lancée depuis la galerie.
    compressing: Option<GalleryCompress>,
    /// Upload par lien en arrière-plan lancé depuis la galerie.
    uploading: Option<GalleryUpload>,
    last_status: Instant,
    /// Fenêtre réduite depuis… ; les miniatures sont libérées après 30 s.
    minimized_since: Option<Instant>,
    /// Allègement du working set prévu (démarrage, fenêtre quittée, lecteur fermé).
    trim_due: Option<Instant>,
    last_trim: Option<Instant>,
    was_focused: bool,
    had_media: bool,
    /// Zoom de l'interface retenu (Ctrl + / Ctrl − / Ctrl 0).
    ui_zoom: f32,
    /// Aperçu au survol de la carte vidéo sous le pointeur.
    scrub: Option<scrub::HoverScrub>,
}

impl ClipApp {
    fn new(app_dir: PathBuf, ctx: egui::Context) -> Self {
        let cfg = Config::load(&app_dir);
        let prefs = parse_view_prefs(&std::fs::read_to_string(app_dir.join(VIEW_PREFS)).unwrap_or_default());
        let ViewPrefs { compact: compact_grid, sort, volume, zoom: ui_zoom } = prefs;
        ctx.set_zoom_factor(ui_zoom);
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
            sort,
            gallery_order: Vec::new(),
            fallback_saves: (Vec::new(), None),
            config_error: (None, None, None),
            compact_grid,
            volume,
            ui_zoom,
            scrub: None,
            recorder: (ipc::recorder_running(), ipc::recorder_paused()),
            recording_session: ipc::recorder_recording(),
            session_since: None,
            session_scan: None,
            hotkey_failed: ipc::recorder_hotkey_failed(),
            last_status: Instant::now(),
            minimized_since: None,
            // Une fois la galerie affichée et ses miniatures chargées.
            trim_due: Some(Instant::now() + Duration::from_secs(5)),
            last_trim: None,
            was_focused: true,
            had_media: false,
            inbox: ipc::UiInbox::new(),
            probe_until: None,
            selected: Default::default(),
            select_anchor: None,
            focus: None,
            focus_ring: false,
            focus_scroll: false,
            rename: None,
            shortcuts: false,
            disk_free: (None, None),
            merging: None,
            current_game: (None, None),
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
                // Déjà compressé à cette taille (et source inchangée) : réutilisé.
                if let Some(done) = crate::sys::transcode::reusable_output(&src, target_mb as u64 * 1_000_000, Some(target_mb)) {
                    p2.store(1f32.to_bits(), Ordering::Relaxed);
                    return Ok(done);
                }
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
        // Une seule vue média à la fois : le lecteur (décodeur, textures) ou
        // l'image (pleine résolution) précédents sont libérés avant d'ouvrir.
        self.close_player();
        self.image = None;
        self.scrub = None;
        if crate::paths::is_image_path(&path) {
            self.image = Some(image_view::ImageView::open(path, &self.ctx));
            self.page = Page::Image;
            return;
        }
        self.player = Some(player_view::PlayerView::open(path, self.volume));
        self.page = Page::Player;
    }

    fn close_player(&mut self) {
        if let Some(p) = self.player.take() {
            self.release_player(p);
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
            if let Some(p) = self.player.take() {
                self.release_player(p);
            }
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
                let mut cap = if max_gb == 0 { String::new() } else { format!(" / {max_gb} GB") };
                match self.settings.saved().max_age_days {
                    0 => {}
                    1 => cap.push_str(" · kept 1 day"),
                    d => cap.push_str(&format!(" · kept {d} days")),
                }
                let noun = if total == 1 { "item" } else { "items" };
                ui.label(RichText::new(format!("{total} {noun} · {used}{cap}")).size(11.5).color(MUTED));
            });
            if self.disk_free.1.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(10)) {
                self.disk_free = (crate::sys::free_disk_bytes(&self.library.dir), Some(Instant::now()));
            }
            if let Some(free) = self.disk_free.0 {
                let low = free < LOW_DISK;
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    let txt = RichText::new(format!("{} free on disk", fmt_size(free))).size(11.5);
                    let l = ui.label(if low { txt.color(WARN) } else { txt.color(MUTED) });
                    if low {
                        l.on_hover_text("Little space left: clips and full recordings may fail to save. Free some space or change the clips folder in Settings.");
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let l = ui.add(egui::Label::new(RichText::new("Keyboard shortcuts (F1)").size(11.5).color(MUTED)).sense(Sense::click()));
                if l.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.shortcuts = true;
                }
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
                    if self.current_game.1.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                        self.current_game = (crate::paths::read_current_game(&self.app_dir), Some(Instant::now()));
                    }
                    let game = self.current_game.0.clone().filter(|_| running && !paused);
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, dot);
                        ui.label(RichText::new(state_text).strong().size(13.5).color(Color32::WHITE));
                        if let Some(g) = &game {
                            ui.label(RichText::new(format!("· {g}")).size(12.0).color(MUTED))
                                .on_hover_text("Game detected by the recorder (see Always a game / Never a game in Settings)");
                        }
                        let elapsed = self
                            .session_since
                            .filter(|_| self.recording_session)
                            .and_then(|t| t.elapsed().ok());
                        if let Some(e) = elapsed {
                            let s = e.as_secs();
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60))
                                        .size(11.5)
                                        .monospace()
                                        .color(REC),
                                );
                            });
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                        } else if running && !paused {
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
                        // Clic droit : clip court (dernières secondes seulement).
                        let mut short = false;
                        save_btn.inner.context_menu(|ui| {
                            if ui.button(format!("Save last {} s", cfg.short_clip_seconds)).clicked() {
                                short = true;
                                ui.close();
                            }
                        });
                        if short && !ipc::send(ipc::Cmd::SaveShortClip) {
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
                        if self.recording_session {
                            ui.add_space(6.0);
                            let hk = &cfg.bookmark_hotkey;
                            let lbl = if hk.is_empty() { "◆  Bookmark this moment".to_string() } else { format!("◆  Bookmark  ·  {hk}") };
                            if ui
                                .add_sized([ui.available_width(), 30.0], egui::Button::new(lbl))
                                .on_hover_text("Adds a chapter to the full recording at this moment (no clip file)")
                                .clicked()
                                && !ipc::send(ipc::Cmd::Bookmark)
                            {
                                self.toasts.err("Recorder is not responding");
                            }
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

impl ClipApp {
    /// Rend à Windows les pages que la fenêtre n'utilise plus : l'essentiel de
    /// la mémoire privée vient du pilote OpenGL (initialisation, copies des
    /// textures) et n'est relu qu'en partie ensuite. Fait 5 s après
    /// l'ouverture, 2 s après avoir quitté la fenêtre ou fermé le lecteur ou
    /// la visionneuse, au plus toutes les 30 s ; les pages encore utiles
    /// reviennent aussitôt (faute de page douce, sans accès disque).
    fn trim_when_idle(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        let media = self.player.is_some() || self.image.is_some();
        if (self.was_focused && !focused) || (self.had_media && !media) {
            let soon = Instant::now() + Duration::from_secs(2);
            let earliest = self.last_trim.map_or(soon, |t| t + TRIM_EVERY);
            self.trim_due = Some(self.trim_due.unwrap_or(soon).min(soon).max(earliest));
        }
        self.was_focused = focused;
        self.had_media = media;
        if let Some(t) = self.trim_due {
            let now = Instant::now();
            if now >= t {
                crate::sys::trim_working_set();
                self.trim_due = None;
                self.last_trim = Some(now);
            } else {
                ctx.request_repaint_after(t - now);
            }
        }
    }
}

impl eframe::App for ClipApp {
    /// Atlas des polices d'egui : sa largeur est la taille de texture maximale
    /// du GPU (16 384 px, soit 2 Mo pour une bande de 32 px, et ~4 Mo de plus
    /// côté pilote OpenGL). Plafonnée à `MAX_TEXTURE_SIDE`, la même bande tient
    /// tous les glyphes de l'interface pour un quart de la mémoire.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        raw_input.max_texture_side = Some(raw_input.max_texture_side.map_or(MAX_TEXTURE_SIDE, |n| n.min(MAX_TEXTURE_SIDE)));
    }

    /// Fenêtre fermée pendant la lecture : le volume choisi est gardé.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(p) = self.player.take() {
            self.release_player(p);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Mode mesure : relevé de la mémoire dans le journal, puis fermeture.
        if let Some(t) = self.probe_until {
            if Instant::now() >= t {
                let atlas = ctx.fonts(|f| f.font_image_size());
                tracing::info!("mémoire de la fenêtre (atlas {atlas:?}) :
{}", crate::sys::memory_breakdown());
                self.probe_until = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        self.remember_zoom(&ctx);
        // Aide des raccourcis : F1 l'ouvre ou la ferme ; ouverte, elle garde
        // les touches (Échap ne ramène pas aussi à la bibliothèque).
        if !self.settings.capturing_key() && ctx.input(|i| i.key_pressed(egui::Key::F1)) {
            self.shortcuts = !self.shortcuts;
        }
        if self.shortcuts {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.shortcuts = false;
            }
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Copy | egui::Event::Text(_))));
        }
        // État de l'enregistreur (événements nommés, interrogés 1×/s).
        if self.last_status.elapsed() > Duration::from_secs(1) {
            self.recorder = (ipc::recorder_running(), ipc::recorder_paused());
            self.recording_session = self.recorder.0 && ipc::recorder_recording();
            if !self.recording_session {
                self.session_since = None;
            } else if self.session_since.is_none() && self.session_scan.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                self.session_scan = Some(Instant::now());
                self.session_since = crate::session::live_session_start(&self.settings.saved().output_dir);
            }
            self.hotkey_failed = self.recorder.0 && ipc::recorder_hotkey_failed();
            self.settings.sync_from_disk(&self.app_dir);
            self.last_status = Instant::now();
            if self.inbox.as_ref().is_some_and(|i| i.open_latest_requested()) {
                self.library.refresh(true);
                let asked = crate::paths::take_open_request(&self.app_dir).filter(|p| p.is_file());
                // Sinon « Play latest clip » : la vidéo la plus récente (pas une capture).
                let latest = || self.library.clips.iter().find(|c| !crate::paths::is_image_path(&c.path)).map(|c| c.path.clone());
                if let Some(p) = asked.or_else(latest) {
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
                && !now.name.contains("_merged")
                && !now.name.contains("_crop")
                && !is_compressed_name(&now.name)
            {
                let kind = if now.is_image { "New screenshot" } else { "New clip" };
                self.toasts.ok(format!("{kind}: {}", now.name));
            }
        }
        self.library.update_thumbs(&ctx);
        self.trim_when_idle(&ctx);
        // Réduite plus de 30 s : les miniatures (jusqu'à ~22 Mo de textures)
        // sont rendues ; la galerie les recharge du cache disque au retour.
        if ctx.input(|i| i.viewport().minimized).unwrap_or(false) {
            let since = *self.minimized_since.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_secs(30) {
                let n = self.library.release_thumbs() + crate::sys::thumb::release_timelines();
                if n > 0 {
                    tracing::info!(n, "fenêtre réduite : miniatures libérées");
                    crate::sys::trim_working_set();
                }
            }
        } else {
            self.minimized_since = None;
        }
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
                    // Clips vidéo dans l'ordre affiché par la galerie (N / P) ;
                    // à défaut (ouvert hors galerie), tous les clips triés.
                    let cur = self.player.as_ref().map(|p| p.path.clone());
                    let siblings: Vec<PathBuf> = if cur.as_ref().is_some_and(|c| self.gallery_order.contains(c)) {
                        self.gallery_order.clone()
                    } else {
                        let clips = &self.library.clips;
                        let mut order: Vec<usize> = (0..clips.len()).filter(|&i| !clips[i].is_image).collect();
                        gallery::sort_visible(&mut order, self.sort, |i| clips[i].size, |i| clips[i].name.as_str());
                        order.into_iter().map(|i| clips[i].path.clone()).collect()
                    };
                    let action = match self.player.as_mut() {
                        Some(p) => p.ui(ui, &mut self.toasts, &upload_cfg, &siblings),
                        None => player_view::Action::Back,
                    };
                    match action {
                        player_view::Action::None => {}
                        player_view::Action::Back => self.close_player(),
                        player_view::Action::LibraryChanged => self.library.refresh(true),
                        player_view::Action::Deleted => {
                            // Comme pour les captures : enchaîner sur le clip suivant
                            // (ou le précédent en fin de liste).
                            let i = cur.as_ref().and_then(|c| siblings.iter().position(|p| p == c));
                            let next = i.and_then(|i| siblings.get(i + 1).or_else(|| i.checked_sub(1).and_then(|j| siblings.get(j))));
                            let next = next.cloned();
                            if let Some(c) = &cur {
                                self.gallery_order.retain(|p| p != c);
                            }
                            self.close_player();
                            self.library.refresh(true);
                            if let Some(p) = next.filter(|p| p.exists()) {
                                self.open_clip(p);
                            }
                        }
                        player_view::Action::Open(p) => self.open_clip(p),
                    }
                }
            });
        if self.shortcuts && shortcuts_dialog(&ctx) {
            self.shortcuts = false;
        }
        self.toasts.show(&ctx);
    }
}

/// Raccourcis clavier par écran (aussi dans le README).
const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Library",
        &[
            ("← → ↑ ↓", "Move between clips"),
            ("Home / End", "First / last clip"),
            ("Enter", "Open"),
            ("Space", "Select"),
            ("Ctrl+click / Shift+click", "Add to selection / select a range"),
            ("Ctrl+A", "Select all shown"),
            ("Ctrl+C", "Copy the files (paste in Discord, Explorer…)"),
            ("F / F2 / Del", "Favorite / rename / Recycle Bin"),
            ("Esc", "Clear selection"),
            ("Ctrl + / Ctrl − / Ctrl 0", "Interface zoom (kept) · reset"),
        ],
    ),
    (
        "Player",
        &[
            ("Space / K", "Play / pause"),
            ("← → (J / L)", "−5 s / +5 s (Shift: ±1 s)"),
            (", / .", "Previous / next frame"),
            ("Home / End", "Start / end (of the trim)"),
            ("↑ / ↓ · M", "Volume ±10 % · mute"),
            ("R", "Loop the clip (or the trim)"),
            ("I / O · X", "Trim start / end · cut middle"),
            ("PgUp / PgDn · C", "Previous / next chapter · trim to chapter"),
            ("N / P", "Next / previous clip"),
            ("F / F2 / Ctrl+C / Del", "Favorite / rename / copy / Recycle Bin"),
            ("Esc", "Close trim / back to library"),
        ],
    ),
    (
        "Screenshot viewer",
        &[
            ("← → · Home / End", "Previous / next · first / last screenshot"),
            ("Wheel · drag · double-click", "Zoom · pan · fit / 100 %"),
            ("+ / − · 0 · 1", "Zoom in / out · fit · real size"),
            ("C", "Crop (Enter saves, Esc cancels)"),
            ("Space", "Pause / resume a GIF"),
            ("F / F2 / Ctrl+C / Del", "Favorite / rename / copy / Recycle Bin"),
            ("Esc", "Back to library"),
        ],
    ),
];

/// Fenêtre des raccourcis ; `true` quand elle est fermée.
fn shortcuts_dialog(ctx: &egui::Context) -> bool {
    let mut close = false;
    let screen = ctx.content_rect();
    let modal = egui::Modal::new(egui::Id::unique("shortcuts-dialog")).show(ctx, |ui| {
        // Deux colonnes (bibliothèque + visionneuse | lecteur) si la place le permet.
        let wide = screen.width() >= 900.0;
        ui.set_width(if wide { 820.0 } else { (screen.width() - 60.0).max(300.0) });
        ui.heading("Keyboard shortcuts");
        ui.add_space(4.0);
        let section = |ui: &mut egui::Ui, screen: &str, keys: &[(&str, &str)]| {
            ui.add_space(6.0);
            ui.label(RichText::new(screen).strong().color(TEXT));
            egui::Grid::new(("shortcuts", screen)).num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
                for (k, what) in keys {
                    ui.label(RichText::new(*k).monospace().size(12.0).color(Color32::WHITE));
                    ui.label(RichText::new(*what).size(12.5).color(MUTED));
                    ui.end_row();
                }
            });
        };
        egui::ScrollArea::vertical().max_height((screen.height() - 140.0).max(200.0)).show(ui, |ui| {
            if wide {
                ui.columns(2, |cols| {
                    for (screen, keys) in SHORTCUTS {
                        let col = if *screen == "Player" { 1 } else { 0 };
                        section(&mut cols[col], screen, keys);
                    }
                });
            } else {
                for (screen, keys) in SHORTCUTS {
                    section(ui, screen, keys);
                }
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("F1 or Esc to close").small().color(MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    close = true;
                }
            });
        });
    });
    close || modal.should_close()
}

#[cfg(test)]
mod tests {
    #[test]
    fn view_prefs_roundtrip() {
        use super::{parse_view_prefs, view_prefs_text, SortBy, ViewPrefs};
        for (compact, sort, volume, zoom) in [
            (true, SortBy::Largest, 0.0, 1.0),
            (false, SortBy::Oldest, 0.3, 1.5),
            (false, SortBy::Newest, 1.0, 0.5),
            (true, SortBy::Name, 0.8, 1.1),
        ] {
            let p = ViewPrefs { compact, sort, volume, zoom };
            let t = view_prefs_text(&p);
            assert_eq!(parse_view_prefs(&t), p, "{t}");
        }
        assert_eq!(parse_view_prefs("garbage"), ViewPrefs::default());
        assert_eq!(parse_view_prefs("volume=250").volume, 1.0, "borné à 100 %");
        assert_eq!(parse_view_prefs("zoom=900").zoom, 3.0, "zoom borné");
        assert_eq!(parse_view_prefs("zoom=10").zoom, 0.5);
    }

    #[test]
    fn compressed_names() {
        assert!(super::is_compressed_name("Clipr_2026-12-01_21-04-12_10MB"));
        assert!(super::is_compressed_name("Clipr_2026-12-01_21-04-12_10Mo"));
        assert!(super::is_compressed_name("VALORANT_2026-12-01_21-04-12_50MB_2"));
        assert!(!super::is_compressed_name("Clipr_2026-12-01_21-04-12"));
        assert!(!super::is_compressed_name("MB_MB"));
    }
}
