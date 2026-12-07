//! Thème sombre monochrome (style WinRust Plus) et petits formateurs partagés.

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Stroke, Vec2};

pub const BG: Color32 = Color32::from_rgb(11, 11, 13);
pub const SIDEBAR: Color32 = Color32::from_rgb(8, 8, 10);
pub const PANEL: Color32 = Color32::from_rgb(17, 17, 20);
pub const CARD: Color32 = Color32::from_rgb(22, 22, 26);
pub const CARD_HOVER: Color32 = Color32::from_rgb(31, 31, 37);
pub const BORDER: Color32 = Color32::from_rgb(38, 38, 45);
pub const BORDER_HOVER: Color32 = Color32::from_rgb(64, 64, 74);
pub const ACCENT: Color32 = Color32::from_rgb(245, 245, 248);
pub const TEXT: Color32 = Color32::from_rgb(240, 240, 244);
pub const MUTED: Color32 = Color32::from_rgb(138, 138, 148);
pub const OK: Color32 = Color32::from_rgb(74, 222, 128);
pub const REC: Color32 = Color32::from_rgb(239, 68, 68);
pub const WARN: Color32 = Color32::from_rgb(234, 179, 8);

/// Polices de Windows (rien d'embarqué dans l'exe) : Segoe UI pour le texte,
/// Segoe UI Symbol pour les symboles géométriques. Projetées en mémoire
/// plutôt que copiées : 3,3 Mo de moins en mémoire privée, et les pages
/// sont partagées avec les autres programmes qui affichent ces polices.
fn load_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join("Fonts");
    let mut add = |name: &str, file: &str, first: bool| {
        if let Some(bytes) = crate::sys::map_file_static(&dir.join(file)) {
            fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_static(bytes)));
            for (fam, front) in [(egui::FontFamily::Proportional, first), (egui::FontFamily::Monospace, false)] {
                let list = fonts.families.entry(fam).or_default();
                if front {
                    list.insert(0, name.into());
                } else {
                    list.push(name.into());
                }
            }
        }
    };
    add("segoe", "segoeui.ttf", true);
    add("segoe_symbol", "seguisym.ttf", false);
    ctx.set_fonts(fonts);
}

pub fn apply(ctx: &egui::Context) {
    load_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.extreme_bg_color = Color32::from_rgb(14, 14, 17);
    v.faint_bg_color = CARD;
    v.selection.bg_fill = Color32::from_rgb(30, 30, 36);
    v.selection.stroke = Stroke::new(1.2, ACCENT);
    v.hyperlink_color = ACCENT;
    v.override_text_color = Some(TEXT);

    let r = CornerRadius::same(8);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.inactive.corner_radius = r;
    v.widgets.inactive.weak_bg_fill = CARD;
    v.widgets.inactive.bg_fill = CARD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.weak_bg_fill = CARD_HOVER;
    v.widgets.hovered.bg_fill = CARD_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.corner_radius = r;
    v.widgets.active.weak_bg_fill = Color32::from_rgb(42, 42, 50);
    v.widgets.active.bg_fill = Color32::from_rgb(42, 42, 50);
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.active.expansion = 0.0;

    v.widgets.open.corner_radius = r;
    v.widgets.open.weak_bg_fill = CARD_HOVER;
    v.widgets.open.bg_fill = CARD_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    v.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);

    v.window_corner_radius = CornerRadius::same(12);
    v.popup_shadow = egui::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(150) };
    v.window_shadow = egui::Shadow { offset: [0, 10], blur: 28, spread: 0, color: Color32::from_black_alpha(180) };
    ctx.set_visuals(v);

    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        use egui::{FontFamily, FontId, TextStyle};
        s.text_styles.insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Button, FontId::new(13.5, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional));
    });
}

/// Bouton principal blanc pur sur texte noir (style WinRust Plus).
pub fn primary(text: impl Into<egui::WidgetText>) -> egui::Button<'static> {
    egui::Button::new(text.into().color(Color32::from_rgb(10, 10, 12)).strong())
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, Color32::WHITE))
        .corner_radius(CornerRadius::same(8))
}

/// Bouton destructif sombre à contour rouge discret.
pub fn danger(text: impl Into<egui::WidgetText>) -> egui::Button<'static> {
    egui::Button::new(text.into().color(Color32::from_rgb(252, 165, 165)))
        .fill(Color32::from_rgb(42, 18, 20))
        .stroke(Stroke::new(1.0, Color32::from_rgb(120, 42, 46)))
        .corner_radius(CornerRadius::same(8))
}

/// Icône vectorielle monochrome : logo Clipr (carré arrondi blanc + point REC).
pub fn paint_logo(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, CornerRadius::same(6), Color32::WHITE);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.28;
    painter.circle_stroke(c, r, Stroke::new(1.8, Color32::from_rgb(10, 10, 12)));
    painter.circle_filled(c, r * 0.52, Color32::from_rgb(10, 10, 12));
}

/// Icône vectorielle monochrome : grille / pellicule de clips.
pub fn paint_clips_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let r = Rect::from_center_size(center, Vec2::new(15.0, 12.0));
    painter.rect_stroke(r, CornerRadius::same(2), Stroke::new(1.4, color), egui::StrokeKind::Inside);
    // Petit triangle lecture au centre.
    let pts = vec![
        center + Vec2::new(-2.0, -3.0),
        center + Vec2::new(3.2, 0.0),
        center + Vec2::new(-2.0, 3.0),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Icône vectorielle monochrome : curseurs / paramètres (style rust-control).
pub fn paint_settings_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let st = Stroke::new(1.4, color);
    for (dy, kx) in [(-4.2f32, -2.5f32), (0.0, 3.0), (4.2, -1.0)] {
        let y = center.y + dy;
        painter.line_segment([Pos2::new(center.x - 7.0, y), Pos2::new(center.x + 7.0, y)], st);
        painter.circle_filled(Pos2::new(center.x + kx, y), 2.2, color);
    }
}

/// Icône vectorielle monochrome : microphone (barré si `muted`).
pub fn paint_mic_icon(painter: &egui::Painter, center: Pos2, color: Color32, muted: bool) {
    let st = Stroke::new(1.4, color);
    let capsule = Rect::from_center_size(center + Vec2::new(0.0, -2.0), Vec2::new(5.6, 8.5));
    painter.rect_stroke(capsule, CornerRadius::same(3), st, egui::StrokeKind::Inside);
    // Arc inférieur + pied.
    let y_mid = center.y + 1.0;
    let y_bot = center.y + 4.5;
    painter.line_segment([Pos2::new(center.x - 4.8, y_mid), Pos2::new(center.x - 4.8, y_bot - 1.5)], st);
    painter.line_segment([Pos2::new(center.x + 4.8, y_mid), Pos2::new(center.x + 4.8, y_bot - 1.5)], st);
    painter.line_segment([Pos2::new(center.x - 4.8, y_bot - 1.5), Pos2::new(center.x + 4.8, y_bot - 1.5)], st);
    painter.line_segment([Pos2::new(center.x, y_bot - 1.5), Pos2::new(center.x, center.y + 6.5)], st);
    painter.line_segment([Pos2::new(center.x - 2.8, center.y + 6.5), Pos2::new(center.x + 2.8, center.y + 6.5)], st);
    if muted {
        painter.line_segment(
            [center + Vec2::new(-6.0, -5.5), center + Vec2::new(6.0, 6.0)],
            Stroke::new(1.6, color),
        );
    }
}

pub fn fmt_duration(s: f64) -> String {
    let s = s.max(0.0);
    let total = s as u64;
    if total >= 3600 {
        format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
    } else {
        format!("{}:{:02}", total / 60, total % 60)
    }
}

/// Avec dixièmes (lecteur, découpe).
pub fn fmt_time_precise(s: f64) -> String {
    let s = s.max(0.0);
    format!("{}:{:04.1}", (s / 60.0) as u64, s % 60.0)
}

pub fn fmt_size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// "Today", "Yesterday", or "Dec 3, 2026".
/// Date locale (année, mois, jour).
pub type Day = Option<(u16, u16, u16)>;

/// Date locale (année, mois, jour) d'un instant.
pub fn local_day(t: std::time::SystemTime) -> Day {
    crate::sys::shell::local_time(t).map(|(y, m, d, _, _)| (y, m, d))
}

/// (aujourd'hui, hier) en dates locales, à calculer une fois par affichage.
pub fn today_and_yesterday() -> (Day, Day) {
    let now = std::time::SystemTime::now();
    (local_day(now), local_day(now - std::time::Duration::from_secs(86_400)))
}

/// Libellé d'un groupe de jour : « Today », « Yesterday » ou « Dec 6, 2026 ».
pub fn day_label(day: Day, (today, yesterday): (Day, Day)) -> String {
    let Some((y, m, d)) = day else { return "—".into() };
    if today == day {
        "Today".into()
    } else if yesterday == day {
        "Yesterday".into()
    } else {
        format!("{} {d}, {y}", MONTHS[(m.clamp(1, 12) - 1) as usize])
    }
}

pub fn fmt_hour(t: std::time::SystemTime) -> String {
    crate::sys::shell::local_time(t).map_or_else(String::new, |(_, _, _, h, mi)| format!("{h:02}:{mi:02}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats() {
        assert_eq!(super::fmt_duration(65.4), "1:05");
        assert_eq!(super::fmt_duration(3725.0), "1:02:05");
        assert_eq!(super::fmt_size(45_300_000), "45.3 MB");
        assert_eq!(super::fmt_time_precise(61.25), "1:01.2");
        let tday = (Some((2026, 12, 6)), Some((2026, 12, 5)));
        assert_eq!(super::day_label(Some((2026, 12, 6)), tday), "Today");
        assert_eq!(super::day_label(Some((2026, 12, 5)), tday), "Yesterday");
        assert_eq!(super::day_label(Some((2026, 1, 9)), tday), "Jan 9, 2026");
        assert_eq!(super::day_label(None, tday), "—");
    }
}
