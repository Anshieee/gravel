//! T3 Code design tokens, measured off the real app's frames.
//!
//! Every value here was read from a pixel in a capture of T3 Code running
//! at 1100x780 (see /tmp/t3ref/shots and /tmp/t3ref/pop on the build box),
//! not guessed from memory. Light "T3 Code" palette only for now; the dark
//! set and the other theme families come after the first screen is matched.

use egui::{Color32, CornerRadius, Stroke};

pub struct Palette {
    pub page: Color32,
    pub sidebar: Color32,
    pub card: Color32,
    pub bubble: Color32,
    pub hairline: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub radius_card: u8,
    pub radius_control: u8,
}

pub const LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xfc, 0xfc, 0xfc),
    sidebar: Color32::from_rgb(0xf9, 0xf9, 0xf9),
    card: Color32::from_rgb(0xfe, 0xfe, 0xfe),
    bubble: Color32::from_rgb(0xed, 0xeb, 0xeb),
    hairline: Color32::from_rgb(0xe7, 0xe4, 0xe4),
    text: Color32::from_rgb(0x0a, 0x0a, 0x0a),
    text_muted: Color32::from_rgb(0x7a, 0x75, 0x74),
    accent: Color32::from_rgb(0xd8, 0x4e, 0x1b),
    accent_text: Color32::from_rgb(0xff, 0xff, 0xff),
    radius_card: 12,
    radius_control: 8,
};

/// Geometry measured off the same frames.
pub const SIDEBAR_WIDTH: f32 = 256.0;
pub const COMPOSER_WIDTH: f32 = 733.0;
pub const COMPOSER_HEIGHT: f32 = 109.0;
pub const HEADER_HEIGHT: f32 = 50.0;
pub const TRANSCRIPT_LEFT: f32 = 313.0;

pub fn hairline(p: &Palette) -> Stroke {
    Stroke::new(1.0, p.hairline)
}

/// Install the palette and the metrics that go with it. Safe to call every
/// frame; egui's style is cheap to overwrite and this keeps the theme in one
/// place while the screen is being matched.
pub fn apply(ctx: &egui::Context, p: &Palette) {
    let mut style = (*ctx.style()).clone();
    let v = &mut style.visuals;
    v.dark_mode = false;
    v.override_text_color = Some(p.text);
    v.panel_fill = p.page;
    v.window_fill = p.card;
    v.extreme_bg_color = p.card;
    v.faint_bg_color = p.sidebar;
    v.window_stroke = hairline(p);
    v.window_corner_radius = CornerRadius::same(p.radius_card);
    v.selection.bg_fill = p.accent.gamma_multiply(0.18);
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.hyperlink_color = p.accent;
    v.widgets.noninteractive.bg_fill = p.page;
    v.widgets.noninteractive.bg_stroke = hairline(p);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.inactive.bg_fill = p.card;
    v.widgets.inactive.weak_bg_fill = p.card;
    v.widgets.inactive.bg_stroke = hairline(p);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.hovered.bg_fill = Color32::from_rgb(0xf2, 0xf1, 0xf1);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0xf2, 0xf1, 0xf1);
    v.widgets.hovered.bg_stroke = hairline(p);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.hovered.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.active.bg_fill = Color32::from_rgb(0xec, 0xea, 0xea);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0xec, 0xea, 0xea);
    v.widgets.active.bg_stroke = hairline(p);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.active.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.open.bg_fill = p.card;
    v.widgets.open.bg_stroke = hairline(p);
    v.widgets.open.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.open.corner_radius = CornerRadius::same(p.radius_control);

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.interact_size = egui::vec2(32.0, 28.0);
    style.spacing.window_margin = egui::Margin::same(0);

    ctx.set_style(style);
}
