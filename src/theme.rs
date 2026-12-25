// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Colours and text styles shared by the dashboard and the notes.

#![forbid(unsafe_code)]

use eframe::egui::{self, Color32, FontFamily, FontId, Stroke, TextStyle};

/// The plain background (Settings → Background → Plain, or no shader).
pub const BG: Color32 = Color32::from_rgb(10, 11, 17);
/// Windows and menus: solid, so they stay readable over anything.
pub const PANEL: Color32 = Color32::from_rgb(20, 22, 32);
// The surfaces below are see-through (premultiplied alpha): the sky shows through the cards.
/// A card: dark glass.
pub const GLASS: Color32 = Color32::from_rgba_premultiplied(6, 8, 16, 140);
/// The thin light rim of a card.
pub const GLASS_EDGE: Color32 = Color32::from_rgba_premultiplied(30, 34, 48, 40);
/// The rim of the card under the pointer.
pub const GLASS_EDGE_HOT: Color32 = Color32::from_rgba_premultiplied(52, 70, 110, 96);
/// A panel inside a card (a form, a box).
pub const CARD: Color32 = Color32::from_rgba_premultiplied(18, 20, 28, 22);
/// What a card looks like as one solid colour (for shapes that are cut out of it).
pub const CARD_SOLID: Color32 = Color32::from_rgb(14, 17, 28);
pub const CARD_HOVER: Color32 = Color32::from_rgba_premultiplied(54, 62, 86, 80);
/// Calendar day cells and small pills.
pub const DAY: Color32 = Color32::from_rgba_premultiplied(30, 34, 48, 44);
pub const TEXT: Color32 = Color32::from_rgb(228, 230, 237);
pub const MUTED: Color32 = Color32::from_rgb(130, 136, 152);
// light enough to read on see-through cards over the bright part of the sky
pub const FAINT: Color32 = Color32::from_rgb(108, 114, 132);
pub const ACCENT: Color32 = Color32::from_rgb(122, 170, 255);
/// Card titles: starlight blue-white.
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(196, 214, 255);
pub const ENTRY: Color32 = Color32::from_rgb(120, 200, 160);
pub const FOLLOW: Color32 = Color32::from_rgb(240, 180, 90);
pub const OVERDUE: Color32 = Color32::from_rgb(240, 100, 100);
pub const USER_BUBBLE: Color32 = Color32::from_rgba_premultiplied(34, 54, 96, 200);
pub const BOT_BUBBLE: Color32 = Color32::from_rgba_premultiplied(34, 38, 52, 120);
/// Things behind a password (locked cards, the private pages): a mild warm-gold wash.
pub const LOCKED_TINT: Color32 = Color32::from_rgba_premultiplied(46, 36, 10, 70);
/// The rim of such a card.
pub const LOCKED_EDGE: Color32 = Color32::from_rgba_premultiplied(120, 96, 40, 110);
/// Title text of such a card.
pub const LOCKED_TEXT: Color32 = Color32::from_rgb(240, 214, 150);

/// Sticky note colours: (paper, darker header).
pub const NOTE_COLORS: [(Color32, Color32); 6] = [
    (
        Color32::from_rgb(253, 236, 130),
        Color32::from_rgb(240, 214, 80),
    ),
    (
        Color32::from_rgb(160, 230, 170),
        Color32::from_rgb(120, 205, 135),
    ),
    (
        Color32::from_rgb(160, 205, 250),
        Color32::from_rgb(115, 175, 240),
    ),
    (
        Color32::from_rgb(250, 175, 200),
        Color32::from_rgb(235, 135, 170),
    ),
    (
        Color32::from_rgb(210, 185, 250),
        Color32::from_rgb(180, 145, 240),
    ),
    (
        Color32::from_rgb(250, 200, 150),
        Color32::from_rgb(240, 165, 100),
    ),
];
pub const NOTE_INK: Color32 = Color32::from_rgb(40, 36, 30);
/// Border of a sticky note that is in the group (Ctrl+click).
pub const NOTE_GROUP: Color32 = Color32::from_rgb(70, 130, 255);

pub fn apply_dashboard(ctx: &egui::Context) {
    ctx.set_visuals(dark_visuals());
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (
                TextStyle::Small,
                FontId::new(13.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(16.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(16.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Heading,
                FontId::new(24.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(15.0, FontFamily::Monospace),
            ),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}

pub fn dark_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = PANEL;
    v.window_stroke = Stroke::new(1.0, GLASS_EDGE_HOT);
    v.window_corner_radius = 12.into();
    v.menu_corner_radius = 10.into();
    // text fields: a darker well in the glass
    v.extreme_bg_color = Color32::from_rgba_premultiplied(0, 0, 4, 110);
    v.faint_bg_color = CARD;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = Color32::from_rgb(50, 90, 160);
    v.hyperlink_color = ACCENT;
    // buttons: light glass that brightens under the pointer
    let glass = |a: u8| Color32::from_rgba_premultiplied(a, a, (a as f32 * 1.25) as u8, a);
    let w = &mut v.widgets;
    for (st, fill, edge) in [
        (&mut w.inactive, 26, 20),
        (&mut w.hovered, 50, 70),
        (&mut w.active, 70, 110),
        (&mut w.open, 40, 60),
    ] {
        st.weak_bg_fill = glass(fill);
        st.bg_fill = glass(fill + 14);
        st.bg_stroke = Stroke::new(1.0, glass(edge));
        st.corner_radius = 8.into();
        st.expansion = 0.0;
    }
    w.noninteractive.bg_stroke = Stroke::new(1.0, GLASS_EDGE);
    w.noninteractive.corner_radius = 8.into();
    v
}

/// A status line under a form: red for an error, grey otherwise.
pub fn message(ui: &mut egui::Ui, msg: Option<&(String, bool)>) {
    if let Some((m, err)) = msg {
        ui.label(egui::RichText::new(m).color(if *err { OVERDUE } else { MUTED }));
    }
}
