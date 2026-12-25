//! Bibliothèque de clips (disposition Medal.tv + thème monochrome WinRust Plus) :
//! barre supérieure de recherche, onglets média, filtres par jeu, cartes 16:9
//! avec badges superposés et sélection multiple.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Sense, Stroke, StrokeKind};

use super::library::{self, THUMB_H, THUMB_W};
use super::style::{self, day_label, fmt_duration, fmt_hour, fmt_size, ACCENT, BORDER, BORDER_HOVER, CARD, CARD_HOVER, MUTED, PANEL, TEXT};
use super::{ClipApp, MediaFilter, SortBy};

impl ClipApp {
    /// Copie des fichiers dans le presse-papiers (à coller dans Discord, l'Explorateur…).
    fn copy_files(&mut self, paths: &[&std::path::Path]) {
        match crate::sys::shell::copy_files_to_clipboard(paths) {
            Ok(()) => {
                let n = paths.len();
                let noun = if n == 1 { "file" } else { "files" };
                self.toasts.ok(format!("{n} {noun} copied — Ctrl+V to paste"));
            }
            Err(e) => self.toasts.err(format!("{e:#}")),
        }
    }

    /// Multi-selection action bar.
    fn selection_bar(&mut self, ui: &mut egui::Ui) {
        // Raccourcis de la sélection (hors saisie dans la recherche).
        let (key_trash, key_fav, key_rename, key_copy) = if ui.ctx().egui_wants_keyboard_input() || self.rename.is_some() {
            (false, false, false, false)
        } else {
            // Consommées : la carte active (sans sélection) ne les reçoit pas aussi.
            ui.input_mut(|i| {
                let none = egui::Modifiers::NONE;
                let copy = i.events.iter().any(|e| matches!(e, egui::Event::Copy));
                i.events.retain(|e| !matches!(e, egui::Event::Copy));
                (i.consume_key(none, egui::Key::Delete), i.consume_key(none, egui::Key::F), i.consume_key(none, egui::Key::F2), copy)
            })
        };
        if key_rename && self.selected.len() == 1 {
            if let Some(p) = self.selected.iter().next() {
                self.start_rename(p.clone());
            }
        }
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER_HOVER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 9))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let n = self.selected.len();
                    let bytes: u64 = self.library.clips.iter().filter(|c| self.selected.contains(&c.path)).map(|c| c.size).sum();
                    ui.label(RichText::new(format!("{n} selected")).strong().color(Color32::WHITE));
                    ui.label(RichText::new(fmt_size(bytes)).color(MUTED));
                    let hint = if n == 1 {
                        "Ctrl+click add · Shift+click range · Ctrl+A all · Ctrl+C copy · F favorite · F2 rename · Del trash · Esc cancel"
                    } else {
                        "Ctrl+click add · Shift+click range · Ctrl+A all · Ctrl+C copy · F favorite · Del trash · Esc cancel"
                    };
                    ui.label(RichText::new(hint).small().color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            self.selected.clear();
                        }
                        if ui.add(style::danger("Trash")).clicked() || key_trash {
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
                            .on_hover_text("Paste directly into Discord, File Explorer… (Ctrl+C, then Ctrl+V)")
                            .clicked()
                            || key_copy
                        {
                            let selected = self.selected.clone();
                            let paths: Vec<&std::path::Path> = selected.iter().map(PathBuf::as_path).collect();
                            self.copy_files(&paths);
                        }
                        // Tous favoris : retirer l'étoile ; sinon l'ajouter à tous.
                        let all_fav = self.library.clips.iter().filter(|c| self.selected.contains(&c.path)).all(|c| c.favorite);
                        let label = if all_fav { "☆ Unfavorite" } else { "★ Favorite" };
                        if ui.button(label).on_hover_text("Favorites are never removed by automatic cleanup").clicked() || key_fav {
                            let (mut done, mut failed) = (0usize, None);
                            for c in self.library.clips.iter_mut().filter(|c| self.selected.contains(&c.path) && c.favorite == all_fav) {
                                match crate::favorites::set_favorite(&c.path, !all_fav) {
                                    Ok(()) => {
                                        c.favorite = !all_fav;
                                        done += 1;
                                    }
                                    Err(e) => failed = Some(e),
                                }
                            }
                            match failed {
                                Some(e) => self.toasts.err(format!("{e:#}")),
                                None if all_fav => self.toasts.ok(format!("{done} removed from favorites")),
                                None => self.toasts.ok(format!("{done} added to favorites")),
                            }
                        }
                        // Fusion : vidéos seulement, de la plus ancienne à la plus récente.
                        let videos: Vec<&library::Clip> =
                            self.library.clips.iter().filter(|c| self.selected.contains(&c.path) && !c.is_image).collect();
                        if n >= 2 && videos.len() == n {
                            let busy = self.merging.is_some();
                            let btn = ui
                                .add_enabled(!busy, egui::Button::new(if busy { "Merging…" } else { "Merge" }))
                                .on_hover_text("Joins the selected clips into one video, oldest first, without re-encoding (same resolution and codec required). Each clip becomes a chapter.");
                            if btn.clicked() {
                                let mut srcs: Vec<(std::time::SystemTime, PathBuf)> =
                                    videos.iter().map(|c| (c.modified, c.path.clone())).collect();
                                srcs.sort();
                                let srcs: Vec<PathBuf> = srcs.into_iter().map(|(_, p)| p).collect();
                                let (tx, rx) = std::sync::mpsc::channel();
                                let ctx = ui.ctx().clone();
                                let spawn = std::thread::Builder::new().name("clipr-merge".into()).spawn(move || {
                                    let dst = crate::trim::output_path_with_suffix(&srcs[0], "merged");
                                    let r = crate::trim::merge(&srcs, &dst).map(|_| dst).map_err(|e| format!("{e:#}"));
                                    let _ = tx.send(r);
                                    ctx.request_repaint();
                                });
                                match spawn {
                                    Ok(_) => {
                                        self.merging = Some(rx);
                                        self.toasts.ok(format!("Merging {n} clips…"));
                                    }
                                    Err(e) => self.toasts.err(format!("Merge failed: {e}")),
                                }
                            }
                        }
                    });
                });
            });
    }

    /// Bannière : `config.toml` illisible (édition à la main), réglages par défaut en cours.
    fn config_error_banner(&mut self, ui: &mut egui::Ui) {
        if self.config_error.1.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(5)) {
            self.config_error.0 = crate::config::Config::check(&self.app_dir);
            self.config_error.1 = Some(std::time::Instant::now());
        }
        let Some(err) = self.config_error.0.clone() else { return };
        if self.config_error.2.as_ref() == Some(&err) {
            return;
        }
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 9))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("config.toml has an error: Clipr is using default settings").color(Color32::WHITE).strong());
                        ui.label(RichText::new(&err).small().color(MUTED));
                        ui.label(
                            RichText::new("Fix the file, or save Settings to replace it (the broken file is kept as config.invalid.toml).")
                                .small()
                                .color(MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Dismiss").clicked() {
                            self.config_error.2 = Some(err.clone());
                        }
                        if ui.button("Open config.toml").clicked() {
                            crate::sys::shell_open(&crate::config::Config::path(&self.app_dir));
                        }
                    });
                });
            });
        ui.add_space(8.0);
    }

    /// Bannière : fichiers enregistrés dans `Videos\Clipr` pendant que le
    /// dossier des clips était indisponible, avec de quoi les y ramener.
    fn fallback_banner(&mut self, ui: &mut egui::Ui) {
        if self.fallback_saves.1.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(5)) {
            self.fallback_saves = (crate::paths::fallback_saves(&self.app_dir), Some(std::time::Instant::now()));
        }
        let n = self.fallback_saves.0.len();
        if n == 0 {
            return;
        }
        let dir = self.settings.saved().output_dir.clone();
        let per_game = self.settings.saved().folder_per_game;
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, Color32::from_rgb(240, 170, 70)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 9))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let noun = if n == 1 { "file was" } else { "files were" };
                    ui.label(
                        RichText::new(format!("{n} {noun} saved to Videos\\Clipr while your clips folder was unavailable."))
                            .color(Color32::WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Dismiss").clicked() {
                            crate::paths::clear_fallback_saves(&self.app_dir);
                            self.fallback_saves.0.clear();
                        }
                        if ui.button("Open folder").clicked() {
                            crate::sys::shell::reveal_in_explorer(&self.fallback_saves.0[0]);
                        }
                        let can_move = dir.is_dir();
                        let btn = ui.add_enabled(can_move, style::primary("Move to clips folder"));
                        if btn.clicked() {
                            let mut failed = None;
                            let mut moved = 0;
                            for f in &self.fallback_saves.0 {
                                // Déjà dans le dossier des clips (dossier changé depuis).
                                // Un dossier par jeu : le sous-dossier du jeu (tiré du nom).
                                let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                                let prefix = crate::paths::stamp_prefix(name).unwrap_or("Clipr");
                                let target = crate::paths::game_dir(&dir, prefix, per_game);
                                if f.parent() == Some(target.as_path()) {
                                    moved += 1;
                                    continue;
                                }
                                match std::fs::create_dir_all(&target).and_then(|()| crate::paths::move_into(f, &target)) {
                                    Ok(_) => moved += 1,
                                    Err(e) => failed = Some(format!("{}: {e}", f.display())),
                                }
                            }
                            match failed {
                                Some(e) => self.toasts.err(format!("Move failed — {e}")),
                                None => {
                                    crate::paths::clear_fallback_saves(&self.app_dir);
                                    self.toasts.ok(format!("{moved} moved to your clips folder"));
                                }
                            }
                            self.fallback_saves.1 = None;
                            self.library.refresh(true);
                        }
                        if !can_move {
                            btn.on_disabled_hover_text("Your clips folder is still unavailable");
                        }
                    });
                });
            });
        ui.add_space(8.0);
    }

    pub(super) fn clips_page(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.merging {
            match rx.try_recv() {
                Ok(Ok(dst)) => {
                    self.merging = None;
                    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.toasts.ok(format!("Merged into {name}"));
                    // Les clips lus pour la fusion sont libérés : rendre la mémoire à Windows.
                    crate::sys::trim_working_set();
                    self.selected.clear();
                    self.library.refresh(true);
                    // Le clip fusionné, encadré et montré dès qu'il est listé.
                    self.focus = Some(dst);
                    self.focus_ring = true;
                    self.focus_scroll = true;
                }
                Ok(Err(e)) => {
                    self.merging = None;
                    self.toasts.err(format!("Merge failed: {e}"));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.merging = None;
                    self.toasts.err("Merge failed");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.config_error_banner(ui);
        self.fallback_banner(ui);
        ui.horizontal(|ui| {
            let heading = match self.filter {
                MediaFilter::All => "Library",
                MediaFilter::Videos => "Video Clips",
                MediaFilter::Screenshots => "Screenshots",
                MediaFilter::Favorites => "Favorites",
                MediaFilter::Sessions => "Full Sessions",
            };
            ui.label(RichText::new(heading).size(22.0).strong().color(Color32::WHITE));
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Filtre de jeu actif et sous-dossier de ce jeu présent : l'ouvrir.
                let game_dir = self
                    .game
                    .as_deref()
                    .filter(|g| *g != NO_GAME)
                    .map(|g| crate::paths::game_dir(&self.library.dir, g, true))
                    .filter(|d| *d != self.library.dir && d.is_dir());
                let (label, hint) = match &game_dir {
                    Some(_) => ("Open game folder", "Opens this game's subfolder"),
                    None => ("Open folder", "Opens the clips folder"),
                };
                if ui.button(label).on_hover_text(hint).clicked() {
                    let dir = game_dir.unwrap_or_else(|| self.library.dir.clone());
                    let _ = std::fs::create_dir_all(&dir);
                    crate::sys::shell_open(&dir);
                }
                let sort_lbl = match self.sort {
                    SortBy::Newest => "Sort: newest",
                    SortBy::Oldest => "Sort: oldest",
                    SortBy::Largest => "Sort: largest",
                    SortBy::Name => "Sort: name",
                };
                ui.menu_button(sort_lbl, |ui| {
                    for (s, l) in [
                        (SortBy::Newest, "Newest first"),
                        (SortBy::Oldest, "Oldest first"),
                        (SortBy::Largest, "Largest first"),
                        (SortBy::Name, "Name (A–Z)"),
                    ] {
                        if ui.selectable_label(self.sort == s, l).clicked() {
                            self.sort = s;
                            self.save_view_prefs();
                            ui.close();
                        }
                    }
                });
                let density = if self.compact_grid { "Grid: compact" } else { "Grid: wide" };
                if ui.button(density).on_hover_text("Switch thumbnail size").clicked() {
                    self.compact_grid = !self.compact_grid;
                    self.save_view_prefs();
                }
                if !self.search.is_empty() && ui.button("×").on_hover_text("Clear search").clicked() {
                    self.search.clear();
                }
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .id(egui::Id::unique("gallery-search"))
                        .hint_text("Search clips or games…")
                        .desired_width(270.0),
                );
                // Entrée qui valide la recherche ne doit pas ouvrir la carte active.
                if search.has_focus() || search.lost_focus() {
                    self.focus_ring = false;
                }
            });
        });

        ui.add_space(10.0);

        let n_all = self.library.clips.len();
        let n_vid = self.library.clips.iter().filter(|c| !c.is_image).count();
        let n_img = n_all - n_vid;
        let n_fav = self.library.clips.iter().filter(|c| c.favorite).count();
        let n_ses = self.library.clips.iter().filter(|c| is_session_name(&c.name)).count();

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (f, label, count) in [
                (MediaFilter::All, "All", n_all),
                (MediaFilter::Videos, "Videos", n_vid),
                (MediaFilter::Screenshots, "Screenshots", n_img),
                (MediaFilter::Favorites, "Favorites", n_fav),
                (MediaFilter::Sessions, "Sessions", n_ses),
            ] {
                if f == MediaFilter::Sessions && count == 0 && self.filter != f {
                    continue;
                }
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

        // Clips sans jeu (renommés) regroupés sous « Other », en dernier.
        let mut games: Vec<(String, usize)> = Vec::new();
        for c in &self.library.clips {
            let g = c.game.as_deref().unwrap_or(NO_GAME);
            match games.iter_mut().find(|(n, _)| n == g) {
                Some((_, k)) => *k += 1,
                None => games.push((g.to_string(), 1)),
            }
        }
        if let Some(i) = games.iter().position(|(g, _)| g == NO_GAME) {
            let other = games.remove(i);
            games.push(other);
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
                    let label = if g == NO_GAME { "Other".to_string() } else { g.replace('_', " ") };
                    if filter_pill(ui, on, &format!("{label}  {k}")) {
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

        let needle = super::library::search_text(self.search.trim(), None);
        let mut visible: Vec<usize> = (0..self.library.clips.len())
            .filter(|&i| needle.is_empty() || self.library.clips[i].name_lower.contains(&needle))
            .filter(|&i| self.game.as_deref().is_none_or(|g| self.library.clips[i].game.as_deref().unwrap_or(NO_GAME) == g))
            .filter(|&i| match self.filter {
                MediaFilter::All => true,
                MediaFilter::Videos => !self.library.clips[i].is_image,
                MediaFilter::Screenshots => self.library.clips[i].is_image,
                MediaFilter::Favorites => self.library.clips[i].favorite,
                MediaFilter::Sessions => is_session_name(&self.library.clips[i].name),
            })
            .collect();
        sort_visible(&mut visible, self.sort, |i| self.library.clips[i].size, |i| self.library.clips[i].name.as_str());
        // Ordre pour N / P dans le lecteur, recopié seulement s'il a changé.
        let clips = &self.library.clips;
        let videos = || visible.iter().filter(|&&i| !clips[i].is_image).map(|&i| &clips[i].path);
        if !videos().eq(self.gallery_order.iter()) {
            self.gallery_order = videos().cloned().collect();
        }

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

        if self.rename.is_none() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.selected.clear();
            self.focus_ring = false;
        }
        // Flèches : carte active ; Entrée l'ouvre, Espace la (dé)sélectionne.
        let keys_free = !ui.ctx().egui_wants_keyboard_input() && self.rename.is_none();
        let (step, enter, space, jump) = if keys_free {
            ui.input(|i| {
                let k = |key| i.key_pressed(key);
                let dx = k(egui::Key::ArrowRight) as i32 - k(egui::Key::ArrowLeft) as i32;
                let dy = k(egui::Key::ArrowDown) as i32 - k(egui::Key::ArrowUp) as i32;
                // Début / Fin : premier ou dernier clip de la vue.
                let jump = if k(egui::Key::Home) {
                    visible.first()
                } else if k(egui::Key::End) {
                    visible.last()
                } else {
                    None
                };
                ((dx != 0 || dy != 0).then_some((dx, dy)), k(egui::Key::Enter), k(egui::Key::Space), jump.copied())
            })
        } else {
            (None, false, false, None)
        };
        let focus_idx = self.focus.as_ref().and_then(|f| visible.iter().copied().find(|&i| self.library.clips[i].path == *f));
        let mut card_key: Option<(PathBuf, CardAction)> = None;
        if self.focus_ring {
            if let Some(i) = focus_idx {
                let p = self.library.clips[i].path.clone();
                if enter {
                    self.open_clip(p);
                    return;
                }
                // Sans sélection, Suppr / F / F2 visent la carte active
                // (avec une sélection, la barre de sélection les a déjà pris).
                let (del, fav, ren, copy) = if keys_free {
                    ui.input_mut(|i| {
                        let none = egui::Modifiers::NONE;
                        let copy = i.events.iter().any(|e| matches!(e, egui::Event::Copy));
                        (i.consume_key(none, egui::Key::Delete), i.consume_key(none, egui::Key::F), i.consume_key(none, egui::Key::F2), copy)
                    })
                } else {
                    (false, false, false, false)
                };
                if copy {
                    self.copy_files(&[p.as_path()]);
                }
                if del {
                    // Le cadre passe au clip suivant (ou précédent, en fin de liste).
                    let pos = visible.iter().position(|&v| v == i).unwrap_or(0);
                    let next = visible.get(pos + 1).or_else(|| pos.checked_sub(1).and_then(|q| visible.get(q)));
                    self.focus = next.map(|&n| self.library.clips[n].path.clone());
                    card_key = Some((p.clone(), CardAction::Delete));
                } else if fav {
                    card_key = Some((p.clone(), CardAction::ToggleFavorite));
                } else if ren {
                    card_key = Some((p.clone(), CardAction::Rename));
                }
                if space && !self.selected.remove(&p) {
                    self.selected.insert(p.clone());
                    self.select_anchor = Some(p);
                }
            }
        }
        let mut scroll_to_focus = false;
        if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A)) && !ui.ctx().egui_wants_keyboard_input() {
            self.selected = visible.iter().map(|&i| self.library.clips[i].path.clone()).collect();
        }
        let (ctrl, shift) = ui.input(|i| (i.modifiers.command, i.modifiers.shift));
        let mut open: Option<PathBuf> = None;
        let mut toggle: Option<PathBuf> = None;
        let mut action: Option<(PathBuf, CardAction)> = card_key;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let gap = 14.0;
            let min_w = if self.compact_grid { 215.0 } else { 275.0 };
            let cols = ((ui.available_width() + gap) / (min_w + gap)).floor().max(1.0) as usize;
            let card_w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;

            // Regroupement par jour (galerie Medal) : dates locales calculées au
            // scan, libellé seulement par groupe.
            // Tri par taille : un seul groupe, avec la place totale occupée.
            let days = style::today_and_yesterday();
            let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
            if self.sort == SortBy::Largest {
                let total: u64 = visible.iter().map(|&i| self.library.clips[i].size).sum();
                groups.push((format!("Largest first  ·  {}", fmt_size(total)), visible.clone()));
            } else if self.sort == SortBy::Name {
                groups.push(("By name".to_string(), visible.clone()));
            } else {
                let mut last = None;
                for &i in &visible {
                    let day = self.library.clips[i].day;
                    match groups.last_mut() {
                        Some((_, v)) if last == Some(day) => v.push(i),
                        _ => groups.push((day_label(day, days), vec![i])),
                    }
                    last = Some(day);
                }
            }
            if let Some(i) = jump {
                self.focus = Some(self.library.clips[i].path.clone());
                self.focus_ring = true;
                scroll_to_focus = true;
            }
            if let Some((dx, dy)) = step {
                let rows: Vec<&[usize]> = groups.iter().flat_map(|(_, idx)| idx.chunks(cols)).collect();
                // Première flèche : cadre sur la carte active (ou la première).
                let next = if self.focus_ring { move_focus(&rows, focus_idx, dx, dy) } else { focus_idx.or(move_focus(&rows, None, 0, 0)) };
                if let Some(i) = next {
                    self.focus = Some(self.library.clips[i].path.clone());
                    self.focus_ring = true;
                    scroll_to_focus = true;
                }
            }
            let focused = self.focus.clone().filter(|_| self.focus_ring);
            let mut shown: Vec<usize> = Vec::new();
            let mut scrub_hover: Option<std::path::PathBuf> = None;
            for (day, idx) in &groups {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(day.as_str()).strong().size(13.5).color(TEXT));
                    ui.label(RichText::new(format!("·  {}", idx.len())).size(12.5).color(MUTED));
                });
                ui.add_space(6.0);
                let card_h = card_w * THUMB_H as f32 / THUMB_W as f32 + 60.0;
                for chunk in idx.chunks(cols) {
                    // Rangée hors de la zone visible : simple espace réservé, sans
                    // créer ni tester ses cartes (longues galeries).
                    let row = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), card_h));
                    if (scroll_to_focus || self.focus_scroll) && chunk.iter().any(|&i| Some(&self.library.clips[i].path) == focused.as_ref()) {
                        ui.scroll_to_rect(row, None);
                        self.focus_scroll = false;
                    }
                    if !ui.is_rect_visible(row) {
                        ui.add_space(skipped_row_height(ui, card_h, gap));
                        continue;
                    }
                    let max_age = self.settings.saved().max_age_days;
                    let now = std::time::SystemTime::now();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &i in chunk {
                            let clip = &self.library.clips[i];
                            let selected = self.selected.contains(&clip.path);
                            let expiry = (!clip.favorite && clip.path.file_name().and_then(|n| n.to_str()).is_some_and(crate::retention::is_clipr_clip))
                                .then(|| expires_in_days(clip.modified, now, max_age))
                                .flatten();
                            let ring = focused.as_ref() == Some(&clip.path);
                            let (clicked, act, vis, over) =
                                clip_card(ui, clip, card_w, selected, ring, expiry, self.scrub.as_ref());
                            if vis {
                                shown.push(i);
                            }
                            if over {
                                scrub_hover = Some(clip.path.clone());
                            }
                            if clicked {
                                // Les flèches repartent de la carte cliquée.
                                self.focus = Some(clip.path.clone());
                                self.focus_scroll = false;
                            }
                            if clicked && (ctrl || shift || !self.selected.is_empty()) {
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
            super::scrub::update(&mut self.scrub, scrub_hover.as_deref(), ui.ctx());
        });

        if let Some(p) = toggle {
            let anchor = self.select_anchor.as_ref().filter(|a| self.selected.contains(*a));
            let paths: Vec<&std::path::Path> = visible.iter().map(|&i| self.library.clips[i].path.as_path()).collect();
            match anchor.and_then(|a| select_range(&paths, a, &p)).filter(|_| shift) {
                Some(range) => self.selected.extend(range),
                None if !self.selected.remove(&p) => {
                    self.selected.insert(p.clone());
                    self.select_anchor = Some(p);
                }
                None => {}
            }
        }
        if let Some(p) = open {
            self.open_clip(p);
        }
        if let Some((path, a)) = action {
            match a {
                CardAction::Open => self.open_clip(path),
                CardAction::OpenFromStart => {
                    crate::resume::store(&path, None);
                    if let Some(c) = self.library.clips.iter_mut().find(|c| c.path == path) {
                        c.resume = None;
                    }
                    self.open_clip(path);
                }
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
                CardAction::OpenWith => crate::sys::shell::open_with_dialog(&path),
                CardAction::Rename => self.start_rename(path),
                CardAction::Crop => {
                    self.open_clip(path);
                    if let Some(v) = &mut self.image {
                        v.start_crop();
                    }
                }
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
                        self.toasts.ok(if is_image_path(&path) { "Screenshot moved to Recycle Bin" } else { "Clip moved to Recycle Bin" });
                        self.library.refresh(true);
                    }
                    Err(e) => self.toasts.err(format!("{e:#}")),
                },
            }
        }
        self.rename_modal(ui.ctx());
    }

    fn start_rename(&mut self, path: PathBuf) {
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        self.rename = Some((path, stem));
    }

    /// Fenêtre « Rename » ouverte depuis une carte (menu ou F2).
    fn rename_modal(&mut self, ctx: &egui::Context) {
        let Some((path, name)) = self.rename.as_mut() else { return };
        let heading = if is_image_path(path) { "Rename screenshot" } else { "Rename clip" };
        let Some(ok) = super::rename_dialog(ctx, heading, name) else { return };
        let Some((path, name)) = self.rename.take() else { return };
        if !ok {
            return;
        }
        match crate::paths::rename_media(&path, &name) {
            Ok(dst) if dst == path => {}
            Ok(dst) => {
                if self.selected.remove(&path) {
                    self.selected.insert(dst);
                }
                self.toasts.ok("Renamed");
                self.library.refresh(true);
            }
            Err(e) => self.toasts.err(e),
        }
    }
}

/// Format d'une image pour sa pastille (`.jpeg` s'affiche JPG).
fn image_badge(p: &std::path::Path) -> Option<String> {
    let ext = p.extension()?.to_str()?.to_ascii_uppercase();
    Some(if ext == "JPEG" { "JPG".into() } else { ext })
}

fn is_image_path(p: &std::path::Path) -> bool {
    crate::paths::is_image_path(p)
}

/// Ordonne les index visibles (la bibliothèque est déjà du plus récent au
/// plus ancien) ; à taille égale, le plus récent reste devant.
pub(super) fn sort_visible<'a>(visible: &mut [usize], sort: SortBy, size: impl Fn(usize) -> u64, name: impl Fn(usize) -> &'a str) {
    match sort {
        SortBy::Newest => {}
        SortBy::Oldest => visible.reverse(),
        SortBy::Largest => visible.sort_by_key(|&i| std::cmp::Reverse(size(i))),
        // Tri stable : à nom égal, le plus récent reste devant.
        SortBy::Name => visible.sort_by(|&a, &b| natural_cmp(name(a), name(b))),
    }
}

/// Carte suivante au clavier dans la grille (rangées par jour) : gauche/droite
/// suivent l'ordre affiché, haut/bas changent de rangée en gardant la colonne
/// (ou la dernière carte d'une rangée plus courte). Sans carte active : la première.
fn move_focus(rows: &[&[usize]], focus: Option<usize>, dx: i32, dy: i32) -> Option<usize> {
    let first = rows.first().and_then(|r| r.first().copied());
    let Some((r, c)) = focus.and_then(|f| rows.iter().enumerate().find_map(|(r, row)| row.iter().position(|&i| i == f).map(|c| (r, c)))) else {
        return first;
    };
    if dy != 0 {
        let r2 = (r as i64 + dy as i64).clamp(0, rows.len() as i64 - 1) as usize;
        return rows[r2].get(c.min(rows[r2].len() - 1)).copied();
    }
    let flat: Vec<usize> = rows.iter().flat_map(|r| r.iter().copied()).collect();
    let pos = flat.iter().position(|&i| Some(i) == focus)?;
    flat.get((pos as i64 + dx as i64).clamp(0, flat.len() as i64 - 1) as usize).copied()
}

/// Clips affichés de `a` à `b` inclus (dans un sens ou l'autre), pour un Maj+clic.
fn select_range(shown: &[&std::path::Path], a: &std::path::Path, b: &std::path::Path) -> Option<Vec<PathBuf>> {
    let i = shown.iter().position(|p| *p == a)?;
    let j = shown.iter().position(|p| *p == b)?;
    Some(shown[i.min(j)..=i.max(j)].iter().map(|p| p.to_path_buf()).collect())
}

/// Ordre « naturel » sans casse : les nombres comparés par valeur
/// (`clip 2` < `clip 10`, `2026-01-09` < `2026-01-10`).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut n = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        n.push(c);
                        it.next();
                    }
                    n
                };
                let (m, n) = (take(&mut x), take(&mut y));
                let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(n));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Fichier de session complète : `<jeu>_Session[_Recovered]_AAAA-MM-JJ_hh-mm-ss[_N]`
/// (sans extension), pas un extrait (`…_Clip_2`, `…_trim`).
fn is_session_name(name: &str) -> bool {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let stem = match stem.rsplit_once('_') {
        Some((head, n)) if !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    let Some(date) = stem.len().checked_sub(19).and_then(|i| stem.get(i..)) else { return false };
    let shape = date.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 | 13 | 16 => b == b'-',
        10 => b == b'_',
        _ => b.is_ascii_digit(),
    });
    let head = &stem[..stem.len() - 19];
    shape && (head.ends_with("_Session_") || head.ends_with("_Session_Recovered_"))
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

/// Filtre « Other » : clips sans jeu (renommés hors des dossiers de jeu).
const NO_GAME: &str = "";

enum CardAction {
    Open,
    /// Boîte « Ouvrir avec » de Windows (autre lecteur, éditeur d'images…).
    OpenWith,
    /// Long clip à moitié vu : oublie la reprise et lit depuis le début.
    OpenFromStart,
    ToggleFavorite,
    Copy,
    Compress(u32),
    Upload(crate::config::UploadProvider),
    ClearLinks,
    Reveal,
    Rename,
    /// Capture ouverte directement en mode recadrage.
    Crop,
    Delete,
}

/// Avance verticale d'une rangée de cartes (`ui.horizontal` + espacement
/// d'éléments + `add_space(gap)`), réservée telle quelle quand elle est sautée.
fn skipped_row_height(ui: &egui::Ui, card_h: f32, gap: f32) -> f32 {
    card_h + ui.spacing().item_spacing.y + gap
}

/// Jours restants avant le nettoyage par âge (`max_age_days`), seulement
/// dans les 3 derniers jours : `Some(0)` = part aujourd'hui.
fn expires_in_days(modified: std::time::SystemTime, now: std::time::SystemTime, max_age_days: u32) -> Option<u32> {
    if max_age_days == 0 {
        return None;
    }
    let age = now.duration_since(modified).map(|d| d.as_secs()).unwrap_or(0);
    let left = (u64::from(max_age_days) * 86_400).saturating_sub(age) / 86_400;
    (left < 3).then_some(left as u32)
}

/// Renvoie (cliquée, action du menu, visible, vidéo survolée pour l'aperçu).
fn clip_card(
    ui: &mut egui::Ui,
    clip: &library::Clip,
    w: f32,
    selected: bool,
    focused: bool,
    expiry: Option<u32>,
    scrub: Option<&super::scrub::HoverScrub>,
) -> (bool, Option<CardAction>, bool, bool) {
    // Hauteur à garder égale à celle des rangées sautées dans `clips_page`.
    let thumb_h = w * THUMB_H as f32 / THUMB_W as f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, thumb_h + 60.0), Sense::click());
    let visible = ui.is_rect_visible(rect);
    if !visible {
        return (false, None, false, false);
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

    // Aperçu au survol : l'image du clip sous le pointeur, et sa position.
    let scrubbing = scrub_frame(scrub, clip, &resp, trect);
    if let Some((t, frac)) = scrubbing {
        egui::Image::new((t, trect.size()))
            .corner_radius(CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 })
            .paint_at(ui, trect);
        let x = trect.left() + trect.width() * frac;
        p.line_segment([egui::pos2(x, trect.bottom() - 6.0), egui::pos2(x, trect.bottom())], Stroke::new(2.0, ACCENT));
    }

    // Pastille de jeu en haut à gauche (signature Medal.tv).
    let game_label = clip.game.as_deref().unwrap_or_default().replace('_', " ");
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
        // Aperçu en cours : l'image reste nette, sans voile ni bouton central.
        if scrubbing.is_none() {
            p.rect_filled(trect, CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 }, Color32::from_black_alpha(65));
            let c = trect.center();
            p.circle_filled(c, 22.0, Color32::from_black_alpha(185));
            p.circle_stroke(c, 22.0, Stroke::new(1.2, Color32::from_white_alpha(170)));
            let icon = if clip.is_image { "↗" } else { "▶" };
            p.text(c + egui::vec2(if clip.is_image { 0.0 } else { 1.5 }, 0.0), egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(18.0), Color32::WHITE);
        }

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

    // Pastille durée ou format (PNG, JPG, GIF) en bas à droite.
    let badge = if clip.is_image {
        image_badge(&clip.path)
    } else {
        clip.duration.map(|d| match clip.chapters {
            0 => fmt_duration(d),
            n => format!("◆ {n}  {}", fmt_duration(d)),
        })
    };
    if let Some(txt) = badge {
        let galley = p.layout_no_wrap(txt, egui::FontId::monospace(11.5), Color32::WHITE);
        let br = trect.right_bottom() - egui::vec2(8.0, 8.0);
        let bg = egui::Rect::from_min_max(br - galley.size() - egui::vec2(10.0, 4.0), br);
        p.rect_filled(bg, CornerRadius::same(5), Color32::from_black_alpha(205));
        p.galley(bg.min + egui::vec2(5.0, 2.0), galley, Color32::WHITE);
    }

    // Clip à moitié vu : barre de progression au bas de la miniature.
    if let (Some(at), Some(d)) = (clip.resume, clip.duration.filter(|d| *d > 0.0)) {
        let bar = egui::Rect::from_min_max(trect.left_bottom() - egui::vec2(0.0, 3.0), trect.right_bottom());
        p.rect_filled(bar, 0.0, Color32::from_white_alpha(40));
        let done = (at / d).clamp(0.0, 1.0) as f32;
        p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * done, bar.height())), 0.0, ACCENT);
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
    if focused {
        // Carte active au clavier : anneau à l'extérieur, distinct de la sélection.
        ui.painter().rect_stroke(rect.expand(3.0), CornerRadius::same(13), Stroke::new(2.0, Color32::WHITE), StrokeKind::Inside);
    }

    // Pied de carte : titre + métadonnées.
    let name = p.layout(clip.name.clone(), egui::FontId::proportional(13.5), Color32::WHITE, w - 24.0);
    let name_pos = egui::pos2(rect.left() + 12.0, trect.bottom() + 10.0);
    p.with_clip_rect(egui::Rect::from_min_size(name_pos, egui::vec2(w - 24.0, 18.0)))
        .galley(name_pos, name, Color32::WHITE);
    let meta = p.text(
        egui::pos2(rect.left() + 12.0, trect.bottom() + 36.0),
        egui::Align2::LEFT_TOP,
        format!("{}  ·  {}", fmt_hour(clip.modified), fmt_size(clip.size)),
        egui::FontId::proportional(12.0),
        MUTED,
    );
    // Nettoyage par âge imminent : prévenir (★ pour garder le clip).
    if let Some(n) = expiry {
        let txt = match n {
            0 => "·  deleted today".to_string(),
            1 => "·  deleted tomorrow".to_string(),
            n => format!("·  deleted in {n} days"),
        };
        p.text(
            meta.right_top() + egui::vec2(6.0, 0.0),
            egui::Align2::LEFT_TOP,
            txt,
            egui::FontId::proportional(12.0),
            Color32::from_rgb(240, 170, 70),
        );
    }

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
        if let Some(at) = clip.resume {
            if ui.button(format!("▶  Resume at {}", fmt_duration(at))).clicked() {
                act = Some(CardAction::Open);
            }
            if ui.button("↺  Play from start").clicked() {
                act = Some(CardAction::OpenFromStart);
            }
        } else if ui.button("▶  Open").clicked() {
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
        if clip.is_image && ui.button("Crop…").clicked() {
            act = Some(CardAction::Crop);
        }
        if ui.button("Open with…").on_hover_text("Choose another app (video editor, image editor…)").clicked() {
            act = Some(CardAction::OpenWith);
        }
        if ui.button("Show in Explorer").clicked() {
            act = Some(CardAction::Reveal);
        }
        if ui.button("Rename…").clicked() {
            act = Some(CardAction::Rename);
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
    let over_thumb = resp.hover_pos().is_some_and(|p| trect.contains(p));
    let over_pill = quick_compress_rect.zip(resp.hover_pos()).is_some_and(|(r, p)| r.contains(p));
    resp.on_hover_text(if over_pill {
        "Compress under 20 MB for Discord & copy to clipboard".to_string()
    } else {
        clip.name.clone()
    });
    (clicked, act, true, over_thumb && !clip.is_image)
}

/// Image d'aperçu à peindre sur la miniature, et position du pointeur (0..=1).
fn scrub_frame(
    scrub: Option<&super::scrub::HoverScrub>,
    clip: &library::Clip,
    resp: &egui::Response,
    trect: egui::Rect,
) -> Option<(egui::TextureId, f32)> {
    let pos = resp.hover_pos().filter(|p| trect.contains(*p))?;
    let frac = ((pos.x - trect.left()) / trect.width().max(1.0)).clamp(0.0, 1.0);
    scrub?.frame(&clip.path, frac).map(|t| (t, frac))
}

#[cfg(test)]
mod tests {
    #[test]
    fn expiry_warning_in_last_three_days() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100 * 86_400);
        let ago = |d: u64, h: u64| now - Duration::from_secs(d * 86_400 + h * 3600);
        assert_eq!(super::expires_in_days(ago(0, 0), now, 0), None, "pas de limite");
        assert_eq!(super::expires_in_days(ago(1, 0), now, 30), None, "loin de l'échéance");
        assert_eq!(super::expires_in_days(ago(28, 0), now, 30), Some(2));
        assert_eq!(super::expires_in_days(ago(28, 12), now, 30), Some(1));
        assert_eq!(super::expires_in_days(ago(29, 12), now, 30), Some(0));
        assert_eq!(super::expires_in_days(ago(40, 0), now, 30), Some(0), "en retard : aujourd'hui");
    }

    use super::{egui, skipped_row_height, Sense};

    #[test]
    fn skipped_row_matches_drawn_row() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let (card_h, gap) = (180.0, 14.0);
            let y0 = ui.cursor().min.y;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for _ in 0..3 {
                    ui.allocate_exact_size(egui::vec2(100.0, card_h), Sense::click());
                }
            });
            ui.add_space(gap);
            let drawn = ui.cursor().min.y - y0;
            assert_eq!(drawn, skipped_row_height(ui, card_h, gap));
        });
        out.textures_delta.clear();
    }

    #[test]
    fn arrow_keys_move_through_day_rows() {
        // Jour 1 : 0 1 2 / 3 ; jour 2 : 4 5 6.
        let rows: [&[usize]; 3] = [&[0, 1, 2], &[3], &[4, 5, 6]];
        assert_eq!(super::move_focus(&rows, None, 1, 0), Some(0));
        assert_eq!(super::move_focus(&rows, Some(2), 1, 0), Some(3), "droite en fin de rangée : suivante");
        assert_eq!(super::move_focus(&rows, Some(0), -1, 0), Some(0));
        assert_eq!(super::move_focus(&rows, Some(2), 0, 1), Some(3), "rangée plus courte : sa dernière carte");
        assert_eq!(super::move_focus(&rows, Some(3), 0, 1), Some(4));
        assert_eq!(super::move_focus(&rows, Some(6), 0, -2), Some(2));
        assert_eq!(super::move_focus(&rows, Some(6), 0, 1), Some(6));
        assert_eq!(super::move_focus(&[], None, 1, 0), None);
    }

    #[test]
    fn image_badges_name_the_real_format() {
        let b = |p: &str| super::image_badge(std::path::Path::new(p));
        assert_eq!(b("a.png").as_deref(), Some("PNG"));
        assert_eq!(b("a.jpg").as_deref(), Some("JPG"));
        assert_eq!(b("a.JPEG").as_deref(), Some("JPG"));
        assert_eq!(b("a.gif").as_deref(), Some("GIF"));
    }

    #[test]
    fn shift_click_selects_a_range() {
        use std::path::{Path, PathBuf};
        let shown = [Path::new("a"), Path::new("b"), Path::new("c"), Path::new("d")];
        let r = super::select_range(&shown, Path::new("c"), Path::new("a")).unwrap();
        assert_eq!(r, ["a", "b", "c"].map(PathBuf::from));
        assert_eq!(super::select_range(&shown, Path::new("b"), Path::new("b")).unwrap(), [PathBuf::from("b")]);
        assert!(super::select_range(&shown, Path::new("hidden"), Path::new("b")).is_none());
    }

    #[test]
    fn sort_orders() {
        let sizes = [10u64, 50, 10, 30];
        let names = ["clip 10", "Ace", "clip 2", "ace"];
        let mut v = vec![0, 1, 2, 3];
        super::sort_visible(&mut v, super::SortBy::Largest, |i| sizes[i], |i| names[i]);
        assert_eq!(v, [1, 3, 0, 2]);
        let mut v = vec![0, 1, 2, 3];
        super::sort_visible(&mut v, super::SortBy::Oldest, |i| sizes[i], |i| names[i]);
        assert_eq!(v, [3, 2, 1, 0]);
        let mut v = vec![0, 1, 2, 3];
        super::sort_visible(&mut v, super::SortBy::Name, |i| sizes[i], |i| names[i]);
        assert_eq!(v, [1, 3, 2, 0], "sans casse (stable), puis 2 avant 10");
        assert!(super::natural_cmp("VALORANT_2026-01-09", "VALORANT_2026-01-10").is_lt());
        assert!(super::natural_cmp("x007", "x7").is_eq());
    }

    #[test]
    fn session_names() {
        use super::is_session_name as s;
        assert!(s("Clipr_Session_2026-12-06_06-23-40.mp4"));
        assert!(s("VALORANT_Session_2026-12-06_06-23-40_2.mp4"));
        assert!(s("Clipr_Session_Recovered_2026-12-06_06-09-40.mp4"));
        assert!(!s("Clipr_2026-12-06_06-23-40.mp4"));
        assert!(!s("Clipr_Session_2026-12-06_06-23-40_Clip_1.mp4"));
        assert!(!s("Clipr_Session_2026-12-06_06-23-40_trim.mp4"));
        assert!(!s("Session.mp4"));
    }

    #[test]
    fn search_matches_game_and_ignores_separators() {
        let t = super::library::search_text("ace", Some("VALORANT"));
        assert!(t.contains(&super::library::search_text("valorant", None)));
        let t = super::library::search_text("Counter-Strike_2_2026-12-01_21-04-12", Some("Counter-Strike_2"));
        assert!(t.contains(&super::library::search_text("counter strike 2", None)));
        assert!(t.contains(&super::library::search_text("Counter-Strike_2", None)));
        assert!(t.contains(&super::library::search_text("2026-12-01", None)));
    }

    #[test]
    fn game_prefix() {
        use std::path::Path;
        let root = Path::new(r"C:\Clips");
        let g = |name: &str, path: &str| super::library::clip_game(name, Path::new(path), root);
        assert_eq!(g("VALORANT_2026-12-01_21-04-12", r"C:\Clips\x.mp4").as_deref(), Some("VALORANT"));
        assert_eq!(g("Counter-Strike_2_2026-12-01_21-04-12_extrait", r"C:\Clips\x.mp4").as_deref(), Some("Counter-Strike_2"));
        assert_eq!(g("VALORANT_Session_2026-12-01_21-04-12", r"C:\Clips\x.mp4").as_deref(), Some("VALORANT"));
        assert_eq!(g("VALORANT_Session_Recovered_2026-12-01_21-04-12", r"C:\Clips\x.mp4").as_deref(), Some("VALORANT"));
        assert_eq!(g("mon clip", r"C:\Clips\mon clip.mp4"), None, "renommé à la racine");
        assert_eq!(g("ace", r"C:\Clips\VALORANT\ace.mp4").as_deref(), Some("VALORANT"), "renommé dans un dossier de jeu");
    }
}
