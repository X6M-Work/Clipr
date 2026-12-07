//! Visionneuse des captures d'écran : image ajustée à la fenêtre (zoom à la
//! molette, déplacement à la souris, double-clic 1:1), recadrage (C),
//! navigation entre captures (← / →), copie, favori, Explorateur, Corbeille.

use std::path::PathBuf;

use eframe::egui::{self, Align, Color32, CornerRadius, Key, Layout, RichText, Sense, Stroke, StrokeKind};

use super::style::{self, ACCENT, BORDER, MUTED, TEXT};
use super::Toasts;

pub enum Action {
    None,
    Back,
    LibraryChanged,
    Deleted,
    /// Afficher une autre capture (navigation).
    Open(PathBuf),
}

pub struct ImageView {
    pub path: PathBuf,
    tex: Option<egui::TextureHandle>,
    size: (u32, u32),
    error: Option<String>,
    favorite: bool,
    /// Nom saisi dans la fenêtre « Rename » (F2 ou clic sur le titre).
    rename: Option<String>,
    /// Zoom par rapport à l'image ajustée (1 = ajustée) et décalage du centre
    /// de l'image par rapport au centre de la vue, en points.
    zoom: f32,
    pan: egui::Vec2,
    /// Taille du fichier (la texture peut être réduite au-delà de 4K).
    orig: (u32, u32),
    /// Mode recadrage : zone choisie, en coordonnées normalisées de l'image
    /// (x0, y0, x1, y1), `None` tant que rien n'est tracé.
    crop: Option<Option<(f32, f32, f32, f32)>>,
    /// GIF animé : images décodées par un thread, et moment d'afficher la suivante.
    anim: Option<crate::sys::gifplay::GifAnim>,
    next_frame: std::time::Instant,
    /// GIF figé sur l'image en cours (Espace).
    paused: bool,
}

/// Texture de l'image : agrandie (zoom), pixels nets plutôt que flous.
fn tex_options() -> egui::TextureOptions {
    egui::TextureOptions { magnification: egui::TextureFilter::Nearest, ..egui::TextureOptions::LINEAR }
}

/// Résolution maximale chargée (au-delà, réduite : mémoire bornée).
const MAX_W: u32 = 3840;
const MAX_H: u32 = 2160;
const _: () = assert!(MAX_W as usize <= super::MAX_TEXTURE_SIDE && MAX_H as usize <= super::MAX_TEXTURE_SIDE);

impl ImageView {
    pub fn open(path: PathBuf, ctx: &egui::Context) -> Self {
        let favorite = crate::favorites::is_favorite(&path);
        match crate::sys::thumb::decode_image(&path, MAX_W, MAX_H) {
            Ok((w, h, rgba)) => {
                let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                let tex = ctx.load_texture(format!("image:{}", path.display()), img, tex_options());
                let orig = crate::sys::thumb::image_size(&path).unwrap_or((w, h));
                let anim = path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("gif"))
                    .then(|| crate::sys::gifplay::GifAnim::start(&path, (MAX_W, MAX_H)))
                    .flatten()
                    .filter(|a| a.size == (w, h));
                Self {
                    path,
                    tex: Some(tex),
                    size: (w, h),
                    error: None,
                    favorite,
                    rename: None,
                    zoom: 1.0,
                    pan: egui::Vec2::ZERO,
                    orig,
                    crop: None,
                    anim,
                    next_frame: std::time::Instant::now(),
                    paused: false,
                }
            }
            Err(e) => Self {
                path,
                tex: None,
                size: (0, 0),
                error: Some(format!("{e:#}")),
                favorite,
                rename: None,
                zoom: 1.0,
                pan: egui::Vec2::ZERO,
                orig: (0, 0),
                crop: None,
                anim: None,
                next_frame: std::time::Instant::now(),
                paused: false,
            },
        }
    }

    /// GIF animé : affiche l'image suivante à son heure, puis planifie le rendu d'après.
    fn animate(&mut self, ctx: &egui::Context) {
        let (Some(anim), Some(tex)) = (&self.anim, &mut self.tex) else { return };
        if self.paused {
            return;
        }
        // Fenêtre réduite : rien à montrer, l'animation reprend au retour.
        if ctx.input(|i| i.viewport().minimized).unwrap_or(false) {
            return;
        }
        let now = std::time::Instant::now();
        if now >= self.next_frame {
            match anim.try_next() {
                Some(f) => {
                    let (w, h) = anim.size;
                    tex.set(egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &f.rgba), tex_options());
                    self.next_frame = now + f.delay;
                }
                // Pas encore prête (décodage) : on repasse bientôt.
                None => self.next_frame = now + std::time::Duration::from_millis(10),
            }
        }
        ctx.request_repaint_after(self.next_frame.saturating_duration_since(now));
    }

    /// Espace : fige le GIF sur l'image affichée, ou reprend là où il était.
    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.next_frame = std::time::Instant::now();
    }

    fn title(&self) -> String {
        self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// `siblings` : captures de la galerie, dans l'ordre affiché.
    pub fn ui(&mut self, ui: &mut egui::Ui, toasts: &mut Toasts, siblings: &[PathBuf]) -> Action {
        let mut action = Action::None;
        self.animate(ui.ctx());
        let pos = siblings.iter().position(|p| *p == self.path);
        let prev = pos.and_then(|i| i.checked_sub(1)).and_then(|i| siblings.get(i)).cloned();
        let next = pos.and_then(|i| siblings.get(i + 1)).cloned();

        ui.horizontal(|ui| {
            if ui.button("←  Library").clicked() {
                action = Action::Back;
            }
            ui.add_space(8.0);
            let title = ui.add(
                egui::Label::new(RichText::new(self.title()).size(19.0).strong().color(Color32::WHITE)).sense(Sense::click()),
            );
            if title.on_hover_text("Click to rename (F2)").clicked() {
                self.rename = Some(self.title());
            }
            if let (Some(i), n) = (pos, siblings.len()) {
                ui.label(RichText::new(format!("{} / {n}", i + 1)).monospace().color(MUTED));
            }
            if self.anim.is_some() {
                let text = if self.paused { "Play" } else { "Pause" };
                if ui.small_button(text).on_hover_text("Space — pause / resume the GIF").clicked() {
                    self.toggle_pause();
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(sel) = self.crop {
                    let ok = sel.is_some_and(|s| self.crop_size(s).0 >= 8 && self.crop_size(s).1 >= 8);
                    if ui.add_enabled(ok, style::primary("Save crop")).on_hover_text("Enter — saved next to the screenshot and copied").clicked() {
                        if let Some(a) = self.save_crop(toasts) {
                            action = a;
                        }
                    }
                    if ui.button("Cancel").on_hover_text("Esc").clicked() {
                        self.crop = None;
                    }
                    ui.label(RichText::new("Drag over the screenshot to choose the area").color(MUTED));
                    return;
                }
                if ui.add(style::danger("Trash")).on_hover_text("Del").clicked() {
                    action = self.delete(toasts);
                }
                if ui.button("Folder").clicked() {
                    crate::sys::shell::reveal_in_explorer(&self.path);
                }
                if ui.button("↗  Open").on_hover_text("Open with Windows viewer").clicked() {
                    crate::sys::shell::open_default(&self.path);
                }
                let star = if self.favorite { "★  Favorite" } else { "☆  Favorite" };
                let fav_btn = egui::Button::new(RichText::new(star).color(if self.favorite { Color32::WHITE } else { TEXT }))
                    .stroke(if self.favorite { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) });
                if ui.add(fav_btn).on_hover_text("F").clicked() && self.toggle_favorite(toasts) {
                    action = Action::LibraryChanged;
                }
                if ui.add(style::primary("Copy")).on_hover_text("Ctrl+C, then Ctrl+V in Discord…").clicked() {
                    self.copy(toasts);
                }
                if self.tex.is_some() && ui.button("Crop").on_hover_text("C — save part of the screenshot").clicked() {
                    self.start_crop();
                }
            });
        });
        ui.add_space(10.0);

        let avail = ui.available_size();
        let (rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        ui.painter().rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(5, 5, 6));
        ui.painter().rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, BORDER), StrokeKind::Inside);
        match (&self.tex, &self.error) {
            (Some(t), _) => {
                let img = egui::vec2(self.size.0 as f32, self.size.1 as f32);
                let fit = fit_scale(rect.size(), img);
                // Zoom maximal : 4× la taille réelle (pixels nets pour lire un détail).
                let max_zoom = (4.0 / fit).max(1.0);
                let cursor = resp.hover_pos().map(|p| p - rect.center());
                let mut target = None;
                if resp.double_clicked() && self.crop.is_none() {
                    // Ajustée ↔ taille réelle (2× si l'image est déjà plus petite que la vue).
                    target = Some(if self.zoom > 1.01 { 1.0 } else { (1.0 / fit).max(2.0).min(max_zoom) });
                } else if cursor.is_some() {
                    let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll != 0.0 {
                        target = Some((self.zoom * (scroll * 0.004).exp()).clamp(1.0, max_zoom));
                    }
                }
                // Clavier : + / − zoom au centre, 0 ajustée, 1 taille réelle.
                if self.crop.is_none() && self.rename.is_none() && !ui.ctx().egui_wants_keyboard_input() {
                    let key = ui.input(|i| {
                        let k = |key| i.key_pressed(key);
                        if k(Key::Plus) || k(Key::Equals) {
                            Some(self.zoom * 1.25)
                        } else if k(Key::Minus) {
                            Some(self.zoom / 1.25)
                        } else if k(Key::Num0) {
                            Some(1.0)
                        } else if k(Key::Num1) {
                            Some(1.0 / fit)
                        } else {
                            None
                        }
                    });
                    if let Some(z) = key {
                        let z = z.clamp(1.0, max_zoom);
                        self.pan *= z / self.zoom;
                        self.zoom = z;
                    }
                }
                if let Some(z) = target {
                    // Le point sous le curseur reste sous le curseur.
                    let c = cursor.unwrap_or(egui::Vec2::ZERO);
                    self.pan = c - (c - self.pan) * (z / self.zoom);
                    self.zoom = z;
                }
                if resp.dragged() && self.zoom > 1.0 && self.crop.is_none() {
                    self.pan += resp.drag_delta();
                }
                self.pan = clamp_pan(self.pan, rect.size(), img * fit * self.zoom);
                let r = egui::Rect::from_center_size(rect.center() + self.pan, img * fit * self.zoom);
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                let painter = ui.painter().with_clip_rect(rect.shrink(1.0));
                painter.image(t.id(), r, uv, Color32::WHITE);
                if let Some(sel) = &mut self.crop {
                    // Glisser trace la zone (le déplacement de l'image est coupé).
                    let norm = |p: egui::Pos2| ((p - r.min) / r.size()).clamp(egui::Vec2::ZERO, egui::Vec2::splat(1.0));
                    if resp.drag_started() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            let n = norm(p);
                            *sel = Some((n.x, n.y, n.x, n.y));
                        }
                    } else if resp.dragged() {
                        if let (Some(p), Some(s)) = (resp.interact_pointer_pos(), sel.as_mut()) {
                            let n = norm(p);
                            (s.2, s.3) = (n.x, n.y);
                        }
                    }
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                    if let Some((x0, y0, x1, y1)) = *sel {
                        let at = |x: f32, y: f32| r.min + egui::vec2(x, y) * r.size();
                        let area = egui::Rect::from_two_pos(at(x0, y0), at(x1, y1));
                        // Hors zone assombri (4 bandes), cadre blanc et taille en pixels.
                        let dim = Color32::from_black_alpha(150);
                        for band in [
                            egui::Rect::from_min_max(r.min, egui::pos2(r.max.x, area.min.y)),
                            egui::Rect::from_min_max(egui::pos2(r.min.x, area.max.y), r.max),
                            egui::Rect::from_min_max(egui::pos2(r.min.x, area.min.y), egui::pos2(area.min.x, area.max.y)),
                            egui::Rect::from_min_max(egui::pos2(area.max.x, area.min.y), egui::pos2(r.max.x, area.max.y)),
                        ] {
                            painter.rect_filled(band, CornerRadius::ZERO, dim);
                        }
                        painter.rect_stroke(area, CornerRadius::ZERO, Stroke::new(1.5, Color32::WHITE), StrokeKind::Outside);
                        let (_, _, w, h) = crate::sys::thumb::crop_pixels(self.orig, (x0, y0, x1, y1));
                        painter.text(
                            area.left_top() + egui::vec2(0.0, -6.0),
                            egui::Align2::LEFT_BOTTOM,
                            format!("{w} × {h}"),
                            egui::FontId::proportional(12.5),
                            Color32::WHITE,
                        );
                    } else {
                        painter.rect_filled(r, CornerRadius::ZERO, Color32::from_black_alpha(90));
                    }
                } else if self.zoom > 1.0 {
                    let pct = (fit * self.zoom * 100.0).round();
                    ui.painter().text(
                        rect.right_bottom() + egui::vec2(-12.0, -10.0),
                        egui::Align2::RIGHT_BOTTOM,
                        format!("{pct}%  ·  double-click to fit"),
                        egui::FontId::proportional(12.5),
                        MUTED,
                    );
                    if resp.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    } else if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                }
            }
            (None, Some(e)) => {
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, format!("Unreadable image: {e}"), egui::FontId::proportional(15.0), MUTED);
            }
            _ => {}
        }

        // Échap / Entrée qui ferment la fenêtre ne doivent pas aussi agir ici.
        let renaming = self.rename.is_some();
        if let Some(a) = self.rename_modal(ui.ctx(), toasts) {
            action = a;
        }
        if self.crop.is_some() && !renaming && !ui.ctx().egui_wants_keyboard_input() {
            // Recadrage : seules Entrée (enregistrer) et Échap (annuler) agissent.
            let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
            if esc {
                self.crop = None;
            } else if enter {
                if let Some(a) = self.save_crop(toasts) {
                    action = a;
                }
            }
            return action;
        }
        if !renaming && !ui.ctx().egui_wants_keyboard_input() {
            if ui.input(|i| i.key_pressed(Key::C) && !i.modifiers.command) && self.tex.is_some() {
                self.start_crop();
            }
            if ui.input(|i| i.key_pressed(Key::F2)) {
                self.rename = Some(self.title());
            }
            if self.anim.is_some() && ui.input(|i| i.key_pressed(Key::Space)) {
                self.toggle_pause();
            }
            let (left, right, esc, del, fav, copy) = ui.input(|i| {
                (
                    i.key_pressed(Key::ArrowLeft),
                    i.key_pressed(Key::ArrowRight),
                    i.key_pressed(Key::Escape),
                    i.key_pressed(Key::Delete),
                    i.key_pressed(Key::F),
                    i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                )
            });
            // Début / Fin : première ou dernière capture de la galerie.
            let (home, end) = ui.input(|i| (i.key_pressed(Key::Home), i.key_pressed(Key::End)));
            if let Some(p) = if home { siblings.first() } else if end { siblings.last() } else { None } {
                if *p != self.path {
                    action = Action::Open(p.clone());
                }
            }
            if left {
                if let Some(p) = prev {
                    action = Action::Open(p);
                }
            }
            if right {
                if let Some(p) = next {
                    action = Action::Open(p);
                }
            }
            if esc {
                action = Action::Back;
            }
            if del {
                action = self.delete(toasts);
            }
            if fav && self.toggle_favorite(toasts) {
                action = Action::LibraryChanged;
            }
            if copy {
                self.copy(toasts);
            }
        }
        action
    }

    fn rename_modal(&mut self, ctx: &egui::Context, toasts: &mut Toasts) -> Option<Action> {
        let name = self.rename.as_mut()?;
        let ok = super::rename_dialog(ctx, "Rename screenshot", name)?;
        let new = self.rename.take().unwrap_or_default();
        if !ok {
            return None;
        }
        match crate::paths::rename_media(&self.path, &new) {
            Ok(dst) if dst == self.path => None,
            Ok(dst) => {
                self.path = dst;
                toasts.ok("Screenshot renamed");
                Some(Action::LibraryChanged)
            }
            Err(e) => {
                toasts.err(e);
                None
            }
        }
    }

    /// Mode recadrage sur l'image entière ajustée (zoom remis à zéro).
    pub fn start_crop(&mut self) {
        if self.tex.is_none() {
            return;
        }
        self.crop = Some(None);
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
    }

    fn crop_size(&self, sel: (f32, f32, f32, f32)) -> (u32, u32) {
        let (_, _, w, h) = crate::sys::thumb::crop_pixels(self.orig, sel);
        (w, h)
    }

    /// Enregistre la zone choisie à côté de la capture (`<nom>_crop.png`) et
    /// la copie dans le presse-papiers.
    fn save_crop(&mut self, toasts: &mut Toasts) -> Option<Action> {
        let sel = self.crop.flatten()?;
        let px = crate::sys::thumb::crop_pixels(self.orig, sel);
        if px.2 < 8 || px.3 < 8 {
            return None;
        }
        // Toujours un PNG, même depuis un GIF.
        let dst = crate::trim::output_path_with_suffix(&self.path.with_extension("png"), "crop");
        match crate::sys::thumb::crop_image(&self.path, px, &dst) {
            Ok(()) => {
                self.crop = None;
                let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match crate::sys::shell::copy_file_to_clipboard(&dst) {
                    Ok(()) => toasts.ok(format!("{name} ({} × {}) saved and copied", px.2, px.3)),
                    Err(_) => toasts.ok(format!("{name} ({} × {}) saved", px.2, px.3)),
                }
                Some(Action::LibraryChanged)
            }
            Err(e) => {
                toasts.err(format!("Crop failed: {e:#}"));
                None
            }
        }
    }

    fn copy(&self, toasts: &mut Toasts) {
        match crate::sys::shell::copy_file_to_clipboard(&self.path) {
            Ok(()) => toasts.ok("Screenshot copied — paste with Ctrl+V"),
            Err(e) => toasts.err(format!("Copy failed: {e:#}")),
        }
    }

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

    /// Corbeille (récupérable, donc sans confirmation).
    fn delete(&self, toasts: &mut Toasts) -> Action {
        match crate::sys::shell::recycle(&self.path) {
            Ok(()) => {
                toasts.ok("Screenshot moved to Recycle Bin");
                Action::Deleted
            }
            Err(e) => {
                toasts.err(format!("{e:#}"));
                Action::None
            }
        }
    }
}

/// Échelle de l'image ajustée à la vue (jamais agrandie).
fn fit_scale(view: egui::Vec2, img: egui::Vec2) -> f32 {
    if img.x <= 0.0 || img.y <= 0.0 {
        return 1.0;
    }
    (view.x / img.x).min(view.y / img.y).min(1.0)
}

/// Décalage borné : une image plus grande que la vue la couvre toujours,
/// une image plus petite reste centrée sur cet axe.
fn clamp_pan(pan: egui::Vec2, view: egui::Vec2, shown: egui::Vec2) -> egui::Vec2 {
    let max = ((shown - view) / 2.0).max(egui::Vec2::ZERO);
    egui::vec2(pan.x.clamp(-max.x, max.x), pan.y.clamp(-max.y, max.y))
}

#[cfg(test)]
mod tests {
    use eframe::egui::vec2;

    #[test]
    fn crop_pixels_stay_inside() {
        use crate::sys::thumb::crop_pixels;
        assert_eq!(crop_pixels((1920, 1080), (0.25, 0.5, 0.75, 1.0)), (480, 540, 960, 540));
        assert_eq!(crop_pixels((1920, 1080), (0.75, 1.0, 0.25, 0.5)), (480, 540, 960, 540), "tracée à l'envers");
        assert_eq!(crop_pixels((1920, 1080), (-1.0, -1.0, 2.0, 2.0)), (0, 0, 1920, 1080));
        assert_eq!(crop_pixels((1920, 1080), (1.0, 1.0, 1.0, 1.0)), (1919, 1079, 1, 1));
        assert_eq!(crop_pixels((100, 100), (0.5, 0.5, 0.5, 0.5)), (50, 50, 1, 1));
    }

    #[test]
    fn zoom_bounds() {
        assert_eq!(super::fit_scale(vec2(1000.0, 500.0), vec2(4000.0, 1000.0)), 0.25);
        assert_eq!(super::fit_scale(vec2(1000.0, 500.0), vec2(100.0, 100.0)), 1.0, "jamais agrandie");
        assert_eq!(super::fit_scale(vec2(1000.0, 500.0), vec2(0.0, 0.0)), 1.0);
        // 2000x1000 affichée dans 1000x500 : déplaçable de ±500 / ±250.
        let p = super::clamp_pan(vec2(900.0, -900.0), vec2(1000.0, 500.0), vec2(2000.0, 1000.0));
        assert_eq!(p, vec2(500.0, -250.0));
        // Plus étroite que la vue : centrée horizontalement.
        let p = super::clamp_pan(vec2(40.0, 40.0), vec2(1000.0, 500.0), vec2(800.0, 1000.0));
        assert_eq!(p, vec2(0.0, 40.0));
    }
}
