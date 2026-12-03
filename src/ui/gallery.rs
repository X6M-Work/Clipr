//! Bibliothèque de clips (disposition Medal.tv + thème monochrome WinRust Plus) :
//! barre supérieure de recherche, onglets média, filtres par jeu, cartes 16:9
//! avec badges superposés et sélection multiple.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Sense, Stroke, StrokeKind};

use super::library::{self, THUMB_H, THUMB_W};
use super::style::{self, fmt_day, fmt_duration, fmt_hour, fmt_size, ACCENT, BORDER, BORDER_HOVER, CARD, CARD_HOVER, MUTED, PANEL, TEXT};
use super::{ClipApp, MediaFilter};

impl ClipApp {
    /// Multi-selection action bar.
    fn selection_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER_HOVER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 9))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let n = self.selected.len();
                    ui.label(RichText::new(format!("{n} selected")).strong().color(Color32::WHITE));
                    ui.label(RichText::new("Ctrl+click add · Ctrl+A all · Esc cancel").small().color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            self.selected.clear();
                        }
                        if ui.add(style::danger("Trash")).clicked() {
                            let paths: Vec<&std::path::Path> = self.selected.iter().map(PathBuf::as_path).collect();
                            match crate::sys::shell::recycle_many(&paths) {
                                Ok(()) => {
                                    let noun = if n == 1 { "file" } else { "files" };
                                    self.toasts.ok(format!("{n} {noun} moved to Recycle Bin"));
                                    self.selected.clear();
                                    self.library.refresh(true);
                                }
                                Err(e) => self.toasts.err(format!("{e:#}")),
                            }
                        }
                        if ui
                            .add(style::primary("Copy"))
                            .on_hover_text("Paste directly into Discord, File Explorer… (Ctrl+V)")
                            .clicked()
                        {
                            let paths: Vec<&std::path::Path> = self.selected.iter().map(PathBuf::as_path).collect();
                            match crate::sys::shell::copy_files_to_clipboard(&paths) {
                                Ok(()) => {
                                    let noun = if n == 1 { "file" } else { "files" };
                                    self.toasts.ok(format!("{n} {noun} copied — Ctrl+V to paste"));
                                }
                                Err(e) => self.toasts.err(format!("{e:#}")),
                            }
                        }
                    });
                });
            });
    }

    pub(super) fn clips_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let heading = match self.filter {
                MediaFilter::All => "Library",
                MediaFilter::Videos => "Video Clips",
                MediaFilter::Screenshots => "Screenshots",
                MediaFilter::Favorites => "Favorites",
            };
            ui.label(RichText::new(heading).size(22.0).strong().color(Color32::WHITE));
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Open folder").clicked() {
                    let _ = std::fs::create_dir_all(&self.library.dir);
                    crate::sys::shell_open(&self.library.dir);
                }
                let density = if self.compact_grid { "Grid: compact" } else { "Grid: wide" };
                if ui.button(density).on_hover_text("Switch thumbnail size").clicked() {
                    self.compact_grid = !self.compact_grid;
                }
                if !self.search.is_empty() && ui.button("×").on_hover_text("Clear search").clicked() {
                    self.search.clear();
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search clips or games…")
                        .desired_width(270.0),
                );
            });
        });

        ui.add_space(10.0);

        let n_all = self.library.clips.len();
        let n_vid = self.library.clips.iter().filter(|c| !c.is_image).count();
        let n_img = n_all - n_vid;
        let n_fav = self.library.clips.iter().filter(|c| c.favorite).count();

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (f, label, count) in [
                (MediaFilter::All, "All", n_all),
                (MediaFilter::Videos, "Videos", n_vid),
                (MediaFilter::Screenshots, "Screenshots", n_img),
                (MediaFilter::Favorites, "Favorites", n_fav),
            ] {
                if media_tab(ui, label, count, self.filter == f) {
                    self.filter = f;
                }
            }
        });
        let sep = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [egui::pos2(sep.left(), sep.top()), egui::pos2(sep.right(), sep.top())],
            Stroke::new(1.0, BORDER),
        );

        let mut games: Vec<(String, usize)> = Vec::new();
        for c in &self.library.clips {
            let g = game_of(&c.name);
            match games.iter_mut().find(|(n, _)| n == g) {
                Some((_, k)) => *k += 1,
                None => games.push((g.to_string(), 1)),
            }
        }
        if games.len() > 1 {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                if filter_pill(ui, self.game.is_none(), "All games") {
                    self.game = None;
                }
                for (g, k) in &games {
                    let on = self.game.as_deref() == Some(g.as_str());
                    if filter_pill(ui, on, &format!("{}  {k}", g.replace('_', " "))) {
                        self.game = if on { None } else { Some(g.clone()) };
                    }
                }
            });
        } else {
            self.game = None;
        }

        if !self.selected.is_empty() {
            let present: std::collections::HashSet<&PathBuf> = self.library.clips.iter().map(|c| &c.path).collect();
            self.selected.retain(|p| present.contains(p));
        }
        if !self.selected.is_empty() {
            self.selection_bar(ui);
        }
        if let Some(job) = &self.compressing {
            ui.add_space(8.0);
            let frac = f32::from_bits(job.progress.load(Ordering::Relaxed)).clamp(0.0, 1.0);
            let stopping = job.cancel.load(Ordering::Relaxed);
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let status = if stopping {
                            format!("Cancelling {}…", job.label)
                        } else {
                            let target_lbl = if job.target_mb >= 1000 && job.target_mb % 1000 == 0 {
                                format!("{} GB", job.target_mb / 1000)
                            } else {
                                format!("{} MB", job.target_mb)
                            };
                            format!("Compressing {} → {target_lbl}…  {:.0}%", job.label, frac * 100.0)
                        };
                        ui.label(RichText::new(status).strong().color(Color32::WHITE));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add_enabled(!stopping, egui::Button::new("Cancel")).clicked() {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), Sense::hover());
                    ui.painter().rect_filled(bar, CornerRadius::same(2), CARD);
                    let fill = egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height()));
                    ui.painter().rect_filled(fill, CornerRadius::same(2), ACCENT);
                });
        }
        if let Some(job) = &self.uploading {
            ui.add_space(8.0);
            let frac = f32::from_bits(job.progress.load(Ordering::Relaxed)).clamp(0.0, 1.0);
            let stopping = job.cancel.load(Ordering::Relaxed);
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let status = if stopping {
                            format!("Cancelling upload of {}…", job.label)
                        } else {
                            format!("Uploading {} to {}…  {:.0}%", job.label, job.provider_name, frac * 100.0)
                        };
                        ui.label(RichText::new(status).strong().color(Color32::WHITE));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add_enabled(!stopping, egui::Button::new("Cancel")).clicked() {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), Sense::hover());
                    ui.painter().rect_filled(bar, CornerRadius::same(2), CARD);
                    let fill = egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height()));
                    ui.painter().rect_filled(fill, CornerRadius::same(2), ACCENT);
                });
        }
        ui.add_space(12.0);

        let needle = self.search.to_lowercase();
        let visible: Vec<usize> = (0..self.library.clips.len())
            .filter(|&i| needle.is_empty() || self.library.clips[i].name.to_lowercase().contains(&needle))
            .filter(|&i| self.game.as_deref().is_none_or(|g| game_of(&self.library.clips[i].name) == g))
            .filter(|&i| match self.filter {
                MediaFilter::All => true,
                MediaFilter::Videos => !self.library.clips[i].is_image,
                MediaFilter::Screenshots => self.library.clips[i].is_image,
                MediaFilter::Favorites => self.library.clips[i].favorite,
            })
            .collect();

        if visible.is_empty() {
            ui.add_space(70.0);
            ui.vertical_centered(|ui| {
                if self.library.clips.is_empty() {
                    ui.label(RichText::new("No clips yet").size(20.0).strong().color(Color32::WHITE));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "Launch a game and press {} to save the last {} seconds.",
                            self.settings.saved().hotkey,
                            self.settings.saved().buffer_seconds
                        ))
                        .color(MUTED),
                    );
                } else {
                    ui.label(RichText::new("Nothing in this view").size(16.0).strong().color(TEXT));
                    ui.add_space(4.0);
                    ui.label(RichText::new("Try a different filter or clear your search.").color(MUTED));
                }
            });
            return;
        }

        if !self.selected.is_empty() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.selected.clear();
        }
        if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A)) && !ui.ctx().egui_wants_keyboard_input() {
            self.selected = visible.iter().map(|&i| self.library.clips[i].path.clone()).collect();
        }
        let ctrl = ui.input(|i| i.modifiers.command);
        let mut open: Option<PathBuf> = None;
        let mut toggle: Option<PathBuf> = None;
        let mut action: Option<(PathBuf, CardAction)> = None;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let gap = 14.0;
            let min_w = if self.compact_grid { 215.0 } else { 275.0 };
            let cols = ((ui.available_width() + gap) / (min_w + gap)).floor().max(1.0) as usize;
            let card_w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;

            // Regroupement par jour (galerie Medal).
            let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
            for &i in &visible {
                let day = fmt_day(self.library.clips[i].modified);
                match groups.last_mut() {
                    Some((d, v)) if *d == day => v.push(i),
                    _ => groups.push((day, vec![i])),
                }
            }
            let mut shown: Vec<usize> = Vec::new();
            for (day, idx) in groups {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&day).strong().size(13.5).color(TEXT));
                    ui.label(RichText::new(format!("·  {}", idx.len())).size(12.5).color(MUTED));
                });
                ui.add_space(6.0);
                for chunk in idx.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &i in chunk {
                            let clip = &self.library.clips[i];
                            let selected = self.selected.contains(&clip.path);
                            let (clicked, act, vis) = clip_card(ui, clip, card_w, selected);
                            if vis {
                                shown.push(i);
                            }
                            if clicked && (ctrl || !self.selected.is_empty()) {
                                toggle = Some(clip.path.clone());
                            } else if clicked {
                                open = Some(clip.path.clone());
                            }
                            if let Some(a) = act {
                                action = Some((clip.path.clone(), a));
                            }
                        }
                    });
                    ui.add_space(gap);
                }
                ui.add_space(6.0);
            }
            if self.library.mark_visible(&shown) {
                ui.ctx().request_repaint();
            }
        });

        if let Some(p) = toggle {
            if !self.selected.remove(&p) {
                self.selected.insert(p);
            }
        }
        if let Some(p) = open {
            self.open_clip(p);
        }
        if let Some((path, a)) = action {
            match a {
                CardAction::Open => self.open_clip(path),
                CardAction::Copy => match crate::sys::shell::copy_file_to_clipboard(&path) {
                    Ok(()) => self.toasts.ok("Clip copied — paste with Ctrl+V"),
                    Err(e) => self.toasts.err(format!("{e:#}")),
                },
                CardAction::Compress(mb) => self.start_gallery_compress(path, mb),
                CardAction::Upload(provider) => self.start_gallery_upload(path, provider),
                CardAction::ClearLinks => {
                    crate::sys::upload::clear_cached_links(&path);
                    self.toasts.ok("Saved upload links cleared");
                }
                CardAction::Reveal => crate::sys::shell::reveal_in_explorer(&path),
                CardAction::ToggleFavorite => {
                    if let Some(c) = self.library.clips.iter_mut().find(|c| c.path == path) {
                        match crate::favorites::set_favorite(&path, !c.favorite) {
                            Ok(()) => c.favorite = !c.favorite,
                            Err(e) => self.toasts.err(format!("{e:#}")),
                        }
                    }
                }
                CardAction::Delete => match crate::sys::shell::recycle(&path) {
                    Ok(()) => {
                        self.toasts.ok("Clip moved to Recycle Bin");
                        self.library.refresh(true);
                    }
                    Err(e) => self.toasts.err(format!("{e:#}")),
                },
            }
        }
    }
}

fn media_tab(ui: &mut egui::Ui, label: &str, count: usize, selected: bool) -> bool {
    let text = format!("{label}  {count}");
    let galley = ui.painter().layout_no_wrap(
        text.clone(),
        egui::FontId::proportional(13.5),
        if selected { Color32::WHITE } else { MUTED },
    );
    let size = egui::vec2(galley.size().x + 22.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let color = if selected || resp.hovered() { Color32::WHITE } else { MUTED };
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(13.5), color);
    if selected {
        let line = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 6.0, rect.bottom() - 2.0),
            egui::pos2(rect.right() - 6.0, rect.bottom()),
        );
        ui.painter().rect_filled(line, CornerRadius::same(1), ACCENT);
    }
    resp.clicked()
}

fn filter_pill(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(12.5).color(if selected { Color32::WHITE } else { MUTED }))
        .fill(if selected { Color32::from_rgb(28, 28, 35) } else { CARD })
        .stroke(if selected { Stroke::new(1.3, ACCENT) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(CornerRadius::same(14));
    ui.add(btn).clicked()
}

/// « VALORANT_2026-12-01_21-04-12_extrait » → « VALORANT » (texte avant la date).
fn game_of(name: &str) -> &str {
    let b = name.as_bytes();
    (0..b.len())
        .find(|&i| {
            b[i] == b'_' && b.len() > i + 6 && b[i + 1..i + 5].iter().all(u8::is_ascii_digit) && b[i + 5] == b'-'
        })
        .map_or(name, |i| &name[..i])
}

enum CardAction {
    Open,
    ToggleFavorite,
    Copy,
    Compress(u32),
    Upload(crate::config::UploadProvider),
    ClearLinks,
    Reveal,
    Delete,
}

fn clip_card(ui: &mut egui::Ui, clip: &library::Clip, w: f32, selected: bool) -> (bool, Option<CardAction>, bool) {
    let thumb_h = w * THUMB_H as f32 / THUMB_W as f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, thumb_h + 60.0), Sense::click());
    let visible = ui.is_rect_visible(rect);
    if !visible {
        return (false, None, false);
    }
    let hovered = resp.hovered();
    let p = ui.painter_at(rect);
    let fill = if hovered { CARD_HOVER } else { PANEL };
    p.rect_filled(rect, CornerRadius::same(10), fill);

    let trect = egui::Rect::from_min_size(rect.min, egui::vec2(w, thumb_h));
    match &clip.thumb {
        Some(t) => egui::Image::new((t.id(), trect.size()))
            .corner_radius(CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 })
            .paint_at(ui, trect),
        None => {
            p.rect_filled(trect, CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 }, Color32::from_rgb(14, 14, 17));
            let msg = if clip.thumb_failed { "preview unavailable" } else { "…" };
            p.text(trect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(13.0), MUTED);
        }
    }

    // Pastille de jeu en haut à gauche (signature Medal.tv).
    let game_label = game_of(&clip.name).replace('_', " ");
    if !game_label.is_empty() && game_label.len() <= 24 {
        let galley = p.layout_no_wrap(game_label, egui::FontId::proportional(11.5), Color32::WHITE);
        let tl = trect.left_top() + egui::vec2(8.0, 8.0);
        let bg = egui::Rect::from_min_size(tl, galley.size() + egui::vec2(12.0, 5.0));
        p.rect_filled(bg, CornerRadius::same(6), Color32::from_black_alpha(195));
        p.rect_stroke(bg, CornerRadius::same(6), Stroke::new(1.0, Color32::from_white_alpha(28)), StrokeKind::Inside);
        p.galley(bg.min + egui::vec2(6.0, 2.5), galley, Color32::WHITE);
    }

    // Voile discret + bouton lecture monochrome centré + bouton rapide « 10 MB » au survol.
    let mut quick_compress_rect: Option<egui::Rect> = None;
    if hovered && !selected {
        p.rect_filled(trect, CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 }, Color32::from_black_alpha(65));
        let c = trect.center();
        p.circle_filled(c, 22.0, Color32::from_black_alpha(185));
        p.circle_stroke(c, 22.0, Stroke::new(1.2, Color32::from_white_alpha(170)));
        let icon = if clip.is_image { "↗" } else { "▶" };
        p.text(c + egui::vec2(if clip.is_image { 0.0 } else { 1.5 }, 0.0), egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(18.0), Color32::WHITE);

        if !clip.is_image {
            let pill_txt = "⚡ 20 MB";
            let galley = p.layout_no_wrap(pill_txt.into(), egui::FontId::proportional(11.5), Color32::from_rgb(10, 10, 12));
            let bl = trect.left_bottom() + egui::vec2(8.0, -8.0);
            let pill = egui::Rect::from_min_max(
                egui::pos2(bl.x, bl.y - galley.size().y - 6.0),
                egui::pos2(bl.x + galley.size().x + 12.0, bl.y),
            );
            let pill_hovered = resp.hover_pos().is_some_and(|hp| pill.contains(hp));
            let bg = if pill_hovered { Color32::WHITE } else { Color32::from_rgb(232, 232, 238) };
            p.rect_filled(pill, CornerRadius::same(6), bg);
            p.galley(pill.min + egui::vec2(6.0, 3.0), galley, Color32::from_rgb(10, 10, 12));
            quick_compress_rect = Some(pill);
        }
    }

    // Pastille durée, PNG ou GIF en bas à droite.
    let badge = if clip.is_image {
        let is_gif = clip.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        Some(if is_gif { "GIF".to_string() } else { "PNG".to_string() })
    } else {
        clip.duration.map(fmt_duration)
    };
    if let Some(txt) = badge {
        let galley = p.layout_no_wrap(txt, egui::FontId::monospace(11.5), Color32::WHITE);
        let br = trect.right_bottom() - egui::vec2(8.0, 8.0);
        let bg = egui::Rect::from_min_max(br - galley.size() - egui::vec2(10.0, 4.0), br);
        p.rect_filled(bg, CornerRadius::same(5), Color32::from_black_alpha(205));
        p.galley(bg.min + egui::vec2(5.0, 2.0), galley, Color32::WHITE);
    }

    // Favori ou case cochée en haut à droite.
    if selected {
        let c = trect.right_top() + egui::vec2(-16.0, 16.0);
        p.circle_filled(c, 11.0, Color32::WHITE);
        p.text(c, egui::Align2::CENTER_CENTER, "✓", egui::FontId::proportional(13.0), Color32::from_rgb(10, 10, 12));
    } else if clip.favorite {
        let c = trect.right_top() + egui::vec2(-16.0, 16.0);
        p.circle_filled(c, 12.0, Color32::from_black_alpha(195));
        p.circle_stroke(c, 12.0, Stroke::new(1.0, Color32::from_white_alpha(40)));
        p.text(c, egui::Align2::CENTER_CENTER, "★", egui::FontId::proportional(13.5), Color32::WHITE);
    }

    // Bordure nette (blanche si sélectionnée, grise éclaircie au survol, 1px au repos).
    let stroke = if selected {
        Stroke::new(2.0, ACCENT)
    } else if hovered {
        Stroke::new(1.2, BORDER_HOVER)
    } else {
        Stroke::new(1.0, BORDER)
    };
    p.rect_stroke(rect, CornerRadius::same(10), stroke, StrokeKind::Inside);

    // Pied de carte : titre + métadonnées.
    let name = p.layout(clip.name.clone(), egui::FontId::proportional(13.5), Color32::WHITE, w - 24.0);
    let name_pos = egui::pos2(rect.left() + 12.0, trect.bottom() + 10.0);
    p.with_clip_rect(egui::Rect::from_min_size(name_pos, egui::vec2(w - 24.0, 18.0)))
        .galley(name_pos, name, Color32::WHITE);
    p.text(
        egui::pos2(rect.left() + 12.0, trect.bottom() + 36.0),
        egui::Align2::LEFT_TOP,
        format!("{}  ·  {}", fmt_hour(clip.modified), fmt_size(clip.size)),
        egui::FontId::proportional(12.0),
        MUTED,
    );

    let mut act = None;
    let mut clicked = resp.clicked();
    if clicked {
        if let (Some(pill), Some(ptr)) = (quick_compress_rect, resp.interact_pointer_pos()) {
            if pill.contains(ptr) {
                act = Some(CardAction::Compress(20));
                clicked = false;
            }
        }
    }
    resp.context_menu(|ui| {
        if ui.button("▶  Open").clicked() {
            act = Some(CardAction::Open);
        }
        if ui.button("Copy (Ctrl+V in Discord…)").clicked() {
            act = Some(CardAction::Copy);
        }
        ui.menu_button("Share link (upload)", |ui| {
            use crate::config::UploadProvider;
            let providers: &[(UploadProvider, &str)] = if clip.is_image {
                &[
                    (UploadProvider::Litterbox, "temporary link"),
                    (UploadProvider::Catbox, "permanent link"),
                    (UploadProvider::Discord, "webhook"),
                    (UploadProvider::Custom, "custom endpoint"),
                ]
            } else {
                &[
                    (UploadProvider::Litterbox, "temporary link"),
                    (UploadProvider::Catbox, "permanent link"),
                    (UploadProvider::Discord, "webhook"),
                    (UploadProvider::Youtube, "video upload"),
                    (UploadProvider::Custom, "custom endpoint"),
                ]
            };
            for &(p, hint) in providers {
                let has_link = crate::sys::upload::cached_link(&clip.path, p).is_some();
                let label = if has_link {
                    format!("{}  ·  copy saved link ✓", p.short_name())
                } else {
                    format!("{}  ·  {hint}", p.short_name())
                };
                if ui.button(label).clicked() {
                    act = Some(CardAction::Upload(p));
                    ui.close();
                }
            }
            if crate::sys::upload::has_any_cached_link(&clip.path) {
                ui.separator();
                if ui.button("Clear saved links (re-upload)").clicked() {
                    act = Some(CardAction::ClearLinks);
                    ui.close();
                }
            }
        });
        if !clip.is_image {
            ui.menu_button("Compress & copy", |ui| {
                for (mb, hint) in [(20u32, "Discord free"), (1000, "Discord Nitro")] {
                    let size_lbl = if mb >= 1000 && mb % 1000 == 0 {
                        format!("{} GB", mb / 1000)
                    } else {
                        format!("{mb} MB")
                    };
                    if ui.button(format!("{size_lbl}  ·  {hint}")).clicked() {
                        act = Some(CardAction::Compress(mb));
                        ui.close();
                    }
                }
            });
        }
        if ui.button("Show in Explorer").clicked() {
            act = Some(CardAction::Reveal);
        }
        let fav = if clip.favorite { "☆  Remove from favorites" } else { "★  Add to favorites" };
        if ui.button(fav).clicked() {
            act = Some(CardAction::ToggleFavorite);
        }
        ui.separator();
        if ui.button("Move to Recycle Bin").clicked() {
            act = Some(CardAction::Delete);
        }
    });
    let over_pill = quick_compress_rect.zip(resp.hover_pos()).is_some_and(|(r, p)| r.contains(p));
    resp.on_hover_text(if over_pill {
        "Compress under 20 MB for Discord & copy to clipboard".to_string()
    } else {
        clip.name.clone()
    });
    (clicked, act, true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn game_prefix() {
        assert_eq!(super::game_of("VALORANT_2026-12-01_21-04-12"), "VALORANT");
        assert_eq!(super::game_of("Counter-Strike_2_2026-12-01_21-04-12_extrait"), "Counter-Strike_2");
        assert_eq!(super::game_of("mon clip"), "mon clip");
    }
}
