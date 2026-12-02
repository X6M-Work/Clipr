//! Visionneuse des captures d'écran : image ajustée à la fenêtre, navigation
//! entre captures (← / →), copie, favori, Explorateur, Corbeille.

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
}

/// Résolution maximale chargée (au-delà, réduite : mémoire bornée).
const MAX_W: u32 = 3840;
const MAX_H: u32 = 2160;

impl ImageView {
    pub fn open(path: PathBuf, ctx: &egui::Context) -> Self {
        let favorite = crate::favorites::is_favorite(&path);
        match crate::sys::thumb::decode_image(&path, MAX_W, MAX_H) {
            Ok((w, h, rgba)) => {
                let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                let tex = ctx.load_texture(format!("image:{}", path.display()), img, egui::TextureOptions::LINEAR);
                Self { path, tex: Some(tex), size: (w, h), error: None, favorite }
            }
            Err(e) => Self { path, tex: None, size: (0, 0), error: Some(format!("{e:#}")), favorite },
        }
    }

    fn title(&self) -> String {
        self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// `siblings` : captures de la galerie, dans l'ordre affiché.
    pub fn ui(&mut self, ui: &mut egui::Ui, toasts: &mut Toasts, siblings: &[PathBuf]) -> Action {
        let mut action = Action::None;
        let pos = siblings.iter().position(|p| *p == self.path);
        let prev = pos.and_then(|i| i.checked_sub(1)).and_then(|i| siblings.get(i)).cloned();
        let next = pos.and_then(|i| siblings.get(i + 1)).cloned();

        ui.horizontal(|ui| {
            if ui.button("←  Library").clicked() {
                action = Action::Back;
            }
            ui.add_space(8.0);
            ui.label(RichText::new(self.title()).size(19.0).strong().color(Color32::WHITE));
            if let (Some(i), n) = (pos, siblings.len()) {
                ui.label(RichText::new(format!("{} / {n}", i + 1)).monospace().color(MUTED));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
            });
        });
        ui.add_space(10.0);

        let avail = ui.available_size();
        let (rect, _) = ui.allocate_exact_size(avail, Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(5, 5, 6));
        ui.painter().rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, BORDER), StrokeKind::Inside);
        match (&self.tex, &self.error) {
            (Some(t), _) => {
                let (w, h) = (self.size.0 as f32, self.size.1 as f32);
                let scale = (rect.width() / w).min(rect.height() / h).min(1.0);
                let r = egui::Rect::from_center_size(rect.center(), egui::vec2(w * scale, h * scale));
                egui::Image::new((t.id(), r.size())).paint_at(ui, r);
            }
            (None, Some(e)) => {
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, format!("Unreadable image: {e}"), egui::FontId::proportional(15.0), MUTED);
            }
            _ => {}
        }

        if !ui.ctx().egui_wants_keyboard_input() {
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
