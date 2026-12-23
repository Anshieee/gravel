//! T3 Code design tokens, measured off the real app's frames.
//!
//! Every value here was read from a pixel in a capture of T3 Code running
//! at 1100x780 (see /tmp/t3ref/shots and /tmp/t3ref/pop on the build box),
//! not guessed from memory. Light "T3 Code" palette only for now; the dark
//! set and the other theme families come after the first screen is matched.

use egui::{Color32, CornerRadius, Stroke};
use std::sync::atomic::{AtomicU32, Ordering};

pub struct Palette {
    pub page: Color32,
    pub sidebar: Color32,
    pub card: Color32,
    pub bubble: Color32,
    /// Surface behind the composer model chip, T3 draws the mark, name and
    /// availability tag as one control rather than a label with a box.
    pub chip: Color32,
    pub hairline: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    /// Non-text dark fills (the composer send affordance). T3 paints that
    /// control from its own token, not from `--foreground`, so it keeps the
    /// pre-token-fix value until that control is measured on its own.
    pub fill_dark: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    /// Control hover fill, so a hovered button reads in either mode.
    pub hover: Color32,
    /// Control pressed fill.
    pub active: Color32,
    /// The accent button's hover fill.
    pub accent_hover: Color32,
    /// The selected sidebar row's fill (T3's `--sidebar-row-active`).
    pub row_active: Color32,
    /// The 1px ring around that row (T3's `--sidebar-border`).
    pub row_active_ring: Color32,
    /// The workspace tab strip's selected pill, and the same pill hovered.
    pub tab_active: Color32,
    pub tab_active_hover: Color32,
    pub radius_card: u8,
    pub radius_control: u8,
}

pub const LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xfc, 0xfc, 0xfc),
    sidebar: Color32::from_rgb(0xf9, 0xf9, 0xf9),
    card: Color32::from_rgb(0xfe, 0xfe, 0xfe),
    bubble: Color32::from_rgb(0xed, 0xeb, 0xeb),
    chip: Color32::from_rgb(0xf1, 0xef, 0xef),
    hairline: Color32::from_rgb(0xe7, 0xe4, 0xe4),
    text: Color32::from_rgb(0x18, 0x18, 0x1b),
    text_muted: Color32::from_rgb(0x71, 0x71, 0x7a),
    fill_dark: Color32::from_rgb(0x0a, 0x0a, 0x0a),
    accent: Color32::from_rgb(0xd8, 0x4e, 0x1b),
    accent_text: Color32::from_rgb(0xff, 0xff, 0xff),
    hover: Color32::from_rgb(0xf2, 0xf1, 0xf1),
    active: Color32::from_rgb(0xec, 0xea, 0xea),
    accent_hover: Color32::from_rgb(0xc2, 0x45, 0x16),
    row_active: Color32::from_rgb(0xff, 0xff, 0xff),
    row_active_ring: Color32::from_rgb(0xee, 0xec, 0xec),
    tab_active: Color32::from_rgb(232, 231, 230),
    tab_active_hover: Color32::from_gray(213),
    radius_card: 12,
    radius_control: 8,
};

/// T3's dark mode: the `t3-chat` theme's `variants.dark` block from
/// `packages/shared/src/themePalettes.ts`, converted from OKLCH to sRGB
/// (canvas, sidebar, surfaceRaised, messageSurface, surface, border, text,
/// textMuted, accent, accentForeground, toolbarControlHover, toolbarControl,
/// messageActionHover). Same roles the light palette was measured from, so the
/// two modes are the same design with one substitution.
pub const DARK: Palette = Palette {
    page: Color32::from_rgb(0x1f, 0x1a, 0x24),
    sidebar: Color32::from_rgb(0x17, 0x10, 0x18),
    card: Color32::from_rgb(0x2c, 0x26, 0x31),
    bubble: Color32::from_rgb(0x2b, 0x24, 0x31),
    chip: Color32::from_rgb(0x29, 0x23, 0x2d),
    hairline: Color32::from_rgb(0x27, 0x24, 0x2c),
    text: Color32::from_rgb(0xf9, 0xf8, 0xfb),
    text_muted: Color32::from_rgb(0xe7, 0xd0, 0xdd),
    fill_dark: Color32::from_rgb(0xf9, 0xf8, 0xfb),
    accent: Color32::from_rgb(0xa3, 0x00, 0x4c),
    accent_text: Color32::from_rgb(0xfb, 0xd0, 0xe8),
    hover: Color32::from_rgb(0x46, 0x37, 0x53),
    active: Color32::from_rgb(0x36, 0x2d, 0x3d),
    accent_hover: Color32::from_rgb(0xa2, 0x00, 0x4c),
    row_active: Color32::from_rgb(0x26, 0x19, 0x22),
    row_active_ring: Color32::from_rgb(0x32, 0x20, 0x28),
    tab_active: Color32::from_rgb(0x2c, 0x26, 0x31),
    tab_active_hover: Color32::from_rgb(0x36, 0x2d, 0x3d),
    radius_card: 12,
    radius_control: 8,
};

/// The four other families, each with its light and dark variant, converted
/// from `packages/shared/src/themePalettes.ts` the same way the `t3-chat` pair
/// was: same roles, same source, OKLCH to sRGB.
pub const GROVE_LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xf3, 0xf7, 0xf4),
    sidebar: Color32::from_rgb(0xe2, 0xed, 0xe7),
    card: Color32::from_rgb(0xec, 0xef, 0xed),
    bubble: Color32::from_rgb(0xcc, 0xe1, 0xd7),
    chip: Color32::from_rgb(0xf3, 0xf7, 0xf4),
    hairline: Color32::from_rgb(0xcb, 0xd5, 0xd1),
    text: Color32::from_rgb(0x24, 0x15, 0x23),
    text_muted: Color32::from_rgb(0x74, 0x6c, 0x73),
    fill_dark: Color32::from_rgb(0x24, 0x15, 0x23),
    accent: Color32::from_rgb(0x1b, 0x7d, 0x50),
    accent_text: Color32::from_rgb(0xff, 0xfa, 0xff),
    hover: Color32::from_rgb(0xd5, 0xe6, 0xdd),
    active: Color32::from_rgb(0xe2, 0xed, 0xe7),
    accent_hover: Color32::from_rgb(0x7e, 0x58, 0x0e),
    row_active: Color32::from_rgb(0xba, 0xd7, 0xc9),
    row_active_ring: Color32::from_rgb(0xcb, 0xd3, 0xd0),
    tab_active: Color32::from_rgb(0xec, 0xef, 0xed),
    tab_active_hover: Color32::from_rgb(0xd5, 0xe6, 0xdd),
    radius_card: 12,
    radius_control: 8,
};

pub const GROVE_DARK: Palette = Palette {
    page: Color32::from_rgb(0x1b, 0x28, 0x21),
    sidebar: Color32::from_rgb(0x21, 0x36, 0x2b),
    card: Color32::from_rgb(0x36, 0x41, 0x3c),
    bubble: Color32::from_rgb(0x37, 0x66, 0x4d),
    chip: Color32::from_rgb(0x1b, 0x28, 0x21),
    hairline: Color32::from_rgb(0x41, 0x5f, 0x4f),
    text: Color32::from_rgb(0xff, 0xfa, 0xff),
    text_muted: Color32::from_rgb(0x91, 0x95, 0x95),
    fill_dark: Color32::from_rgb(0xff, 0xfa, 0xff),
    accent: Color32::from_rgb(0x69, 0xd6, 0x9a),
    accent_text: Color32::from_rgb(0x24, 0x15, 0x23),
    hover: Color32::from_rgb(0x32, 0x5c, 0x46),
    active: Color32::from_rgb(0x2a, 0x4b, 0x39),
    accent_hover: Color32::from_rgb(0xe6, 0xbc, 0x63),
    row_active: Color32::from_rgb(0x2f, 0x56, 0x41),
    row_active_ring: Color32::from_rgb(0x6f, 0x7a, 0x75),
    tab_active: Color32::from_rgb(0x36, 0x41, 0x3c),
    tab_active_hover: Color32::from_rgb(0x32, 0x5c, 0x46),
    radius_card: 12,
    radius_control: 8,
};

pub const OCEAN_LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xf5, 0xf7, 0xf8),
    sidebar: Color32::from_rgb(0xe4, 0xec, 0xf2),
    card: Color32::from_rgb(0xed, 0xef, 0xf1),
    bubble: Color32::from_rgb(0xd0, 0xdf, 0xeb),
    chip: Color32::from_rgb(0xf5, 0xf7, 0xf8),
    hairline: Color32::from_rgb(0xcd, 0xd4, 0xdc),
    text: Color32::from_rgb(0x24, 0x15, 0x23),
    text_muted: Color32::from_rgb(0x74, 0x6c, 0x75),
    fill_dark: Color32::from_rgb(0x24, 0x15, 0x23),
    accent: Color32::from_rgb(0x26, 0x72, 0xaf),
    accent_text: Color32::from_rgb(0xff, 0xfa, 0xff),
    hover: Color32::from_rgb(0xd8, 0xe4, 0xee),
    active: Color32::from_rgb(0xe4, 0xec, 0xf2),
    accent_hover: Color32::from_rgb(0x09, 0x62, 0x67),
    row_active: Color32::from_rgb(0xbe, 0xd4, 0xe5),
    row_active_ring: Color32::from_rgb(0xcd, 0xd2, 0xd9),
    tab_active: Color32::from_rgb(0xed, 0xef, 0xf1),
    tab_active_hover: Color32::from_rgb(0xd8, 0xe4, 0xee),
    radius_card: 12,
    radius_control: 8,
};

pub const OCEAN_DARK: Palette = Palette {
    page: Color32::from_rgb(0x17, 0x21, 0x2b),
    sidebar: Color32::from_rgb(0x1e, 0x2d, 0x3b),
    card: Color32::from_rgb(0x33, 0x3b, 0x45),
    bubble: Color32::from_rgb(0x37, 0x58, 0x71),
    chip: Color32::from_rgb(0x17, 0x21, 0x2b),
    hairline: Color32::from_rgb(0x40, 0x55, 0x67),
    text: Color32::from_rgb(0xff, 0xfa, 0xff),
    text_muted: Color32::from_rgb(0x8d, 0x8f, 0x97),
    fill_dark: Color32::from_rgb(0xff, 0xfa, 0xff),
    accent: Color32::from_rgb(0x70, 0xb9, 0xee),
    accent_text: Color32::from_rgb(0x24, 0x15, 0x23),
    hover: Color32::from_rgb(0x32, 0x4e, 0x66),
    active: Color32::from_rgb(0x29, 0x3f, 0x52),
    accent_hover: Color32::from_rgb(0x6f, 0xd6, 0xdb),
    row_active: Color32::from_rgb(0x2f, 0x49, 0x5f),
    row_active_ring: Color32::from_rgb(0x6d, 0x75, 0x7f),
    tab_active: Color32::from_rgb(0x33, 0x3b, 0x45),
    tab_active_hover: Color32::from_rgb(0x32, 0x4e, 0x66),
    radius_card: 12,
    radius_control: 8,
};

pub const EMBER_LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xf9, 0xf7, 0xf5),
    sidebar: Color32::from_rgb(0xf3, 0xea, 0xe5),
    card: Color32::from_rgb(0xf1, 0xef, 0xee),
    bubble: Color32::from_rgb(0xeb, 0xda, 0xd1),
    chip: Color32::from_rgb(0xf9, 0xf7, 0xf5),
    hairline: Color32::from_rgb(0xdd, 0xd2, 0xce),
    text: Color32::from_rgb(0x24, 0x15, 0x23),
    text_muted: Color32::from_rgb(0x76, 0x6c, 0x74),
    fill_dark: Color32::from_rgb(0x24, 0x15, 0x23),
    accent: Color32::from_rgb(0xae, 0x55, 0x2a),
    accent_text: Color32::from_rgb(0xff, 0xfa, 0xff),
    hover: Color32::from_rgb(0xee, 0xe0, 0xd9),
    active: Color32::from_rgb(0xf3, 0xea, 0xe5),
    accent_hover: Color32::from_rgb(0x9d, 0x2f, 0x2f),
    row_active: Color32::from_rgb(0xe5, 0xcc, 0xc0),
    row_active_ring: Color32::from_rgb(0xda, 0xd0, 0xce),
    tab_active: Color32::from_rgb(0xf1, 0xef, 0xee),
    tab_active_hover: Color32::from_rgb(0xee, 0xe0, 0xd9),
    radius_card: 12,
    radius_control: 8,
};

pub const EMBER_DARK: Palette = Palette {
    page: Color32::from_rgb(0x29, 0x1e, 0x1a),
    sidebar: Color32::from_rgb(0x39, 0x28, 0x1f),
    card: Color32::from_rgb(0x43, 0x38, 0x35),
    bubble: Color32::from_rgb(0x70, 0x4b, 0x34),
    chip: Color32::from_rgb(0x29, 0x1e, 0x1a),
    hairline: Color32::from_rgb(0x66, 0x4c, 0x3f),
    text: Color32::from_rgb(0xff, 0xfa, 0xff),
    text_muted: Color32::from_rgb(0x96, 0x8e, 0x8f),
    fill_dark: Color32::from_rgb(0xff, 0xfa, 0xff),
    accent: Color32::from_rgb(0xf0, 0x9a, 0x64),
    accent_text: Color32::from_rgb(0x24, 0x15, 0x23),
    hover: Color32::from_rgb(0x64, 0x43, 0x30),
    active: Color32::from_rgb(0x51, 0x37, 0x28),
    accent_hover: Color32::from_rgb(0xf8, 0x98, 0x8a),
    row_active: Color32::from_rgb(0x5d, 0x3f, 0x2d),
    row_active_ring: Color32::from_rgb(0x7e, 0x71, 0x6e),
    tab_active: Color32::from_rgb(0x43, 0x38, 0x35),
    tab_active_hover: Color32::from_rgb(0x64, 0x43, 0x30),
    radius_card: 12,
    radius_control: 8,
};

pub const IRIS_LIGHT: Palette = Palette {
    page: Color32::from_rgb(0xf8, 0xf7, 0xf9),
    sidebar: Color32::from_rgb(0xed, 0xea, 0xf4),
    card: Color32::from_rgb(0xf0, 0xef, 0xf2),
    bubble: Color32::from_rgb(0xe0, 0xd9, 0xee),
    chip: Color32::from_rgb(0xf8, 0xf7, 0xf9),
    hairline: Color32::from_rgb(0xd6, 0xd1, 0xde),
    text: Color32::from_rgb(0x24, 0x15, 0x23),
    text_muted: Color32::from_rgb(0x76, 0x6c, 0x76),
    fill_dark: Color32::from_rgb(0x24, 0x15, 0x23),
    accent: Color32::from_rgb(0x72, 0x53, 0xb9),
    accent_text: Color32::from_rgb(0xff, 0xfa, 0xff),
    hover: Color32::from_rgb(0xe5, 0xe0, 0xf0),
    active: Color32::from_rgb(0xed, 0xea, 0xf4),
    accent_hover: Color32::from_rgb(0x94, 0x27, 0x77),
    row_active: Color32::from_rgb(0xd4, 0xcc, 0xe8),
    row_active_ring: Color32::from_rgb(0xd5, 0xd0, 0xdb),
    tab_active: Color32::from_rgb(0xf0, 0xef, 0xf2),
    tab_active_hover: Color32::from_rgb(0xe5, 0xe0, 0xf0),
    radius_card: 12,
    radius_control: 8,
};

pub const IRIS_DARK: Palette = Palette {
    page: Color32::from_rgb(0x1d, 0x19, 0x29),
    sidebar: Color32::from_rgb(0x27, 0x21, 0x39),
    card: Color32::from_rgb(0x38, 0x34, 0x43),
    bubble: Color32::from_rgb(0x4b, 0x3d, 0x72),
    chip: Color32::from_rgb(0x1d, 0x19, 0x29),
    hairline: Color32::from_rgb(0x4d, 0x43, 0x66),
    text: Color32::from_rgb(0xff, 0xfa, 0xff),
    text_muted: Color32::from_rgb(0x8e, 0x8a, 0x95),
    fill_dark: Color32::from_rgb(0xff, 0xfa, 0xff),
    accent: Color32::from_rgb(0x9d, 0x7d, 0xf2),
    accent_text: Color32::from_rgb(0x24, 0x15, 0x23),
    hover: Color32::from_rgb(0x43, 0x37, 0x65),
    active: Color32::from_rgb(0x36, 0x2d, 0x51),
    accent_hover: Color32::from_rgb(0xf2, 0xa5, 0xdd),
    row_active: Color32::from_rgb(0x3f, 0x34, 0x5e),
    row_active_ring: Color32::from_rgb(0x73, 0x6d, 0x7e),
    tab_active: Color32::from_rgb(0x38, 0x34, 0x43),
    tab_active_hover: Color32::from_rgb(0x43, 0x37, 0x65),
    radius_card: 12,
    radius_control: 8,
};

/// Which palette `palette()` hands out. One flag, set from the Appearance row
/// before anything draws.
static DARK_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_dark_mode(dark: bool) {
    DARK_MODE.store(dark, Ordering::Relaxed);
}

pub fn dark_mode() -> bool {
    DARK_MODE.load(Ordering::Relaxed)
}

/// The selected family, as an index into [`THEME_FAMILIES`].
static THEME_FAMILY: AtomicU32 = AtomicU32::new(0);

pub const THEME_FAMILIES: [&str; 5] = ["t3-chat", "grove", "ocean", "ember", "iris"];

/// The label T3 gives each family, for the picker.
pub const THEME_FAMILY_LABELS: [&str; 5] = ["T3 Chat", "Grove", "Ocean", "Ember", "Iris"];

pub fn set_theme_family(name: &str) {
    let index = THEME_FAMILIES
        .iter()
        .position(|family| *family == name)
        .unwrap_or(0);
    THEME_FAMILY.store(index as u32, Ordering::Relaxed);
}

pub fn theme_family_name() -> &'static str {
    THEME_FAMILIES[(THEME_FAMILY.load(Ordering::Relaxed) as usize).min(THEME_FAMILIES.len() - 1)]
}

/// Default light Markdown table ink. T3's user Markdown applies
/// text-message-foreground (TimelineUserMessageRow.tsx:1448), which inherits
/// light foreground / zinc-900 (index.css:1230,1246). The th and td rules
/// (:2471-2501) add no text color. Zinc-900 oklch(21% .006 285.885) in sRGB.
pub const MARKDOWN_TABLE_INK: Color32 = Color32::from_rgb(24, 24, 27);

/// Geometry measured off the same frames.
/// The type scale, named once.
///
/// Every size the desktop draws text at is one of these eight, measured off
/// T3's frames. Naming them is what makes a type-size setting possible at all:
/// a control over 154 scattered literals would change nothing on screen, while
/// a control over this table moves every label at once.
pub mod type_scale {
    /// The base sizes, measured off T3's frames. The functions below apply the
    /// user's type-size preference on top; call those, not these.
    pub const MICRO_BASE: f32 = 10.0;
    pub const CAPTION_BASE: f32 = 11.0;
    pub const LABEL_BASE: f32 = 11.5;
    pub const SMALL_BASE: f32 = 12.0;
    pub const META_BASE: f32 = 12.5;
    pub const BODY_BASE: f32 = 13.0;
    pub const LEAD_BASE: f32 = 14.0;
    pub const TITLE_BASE: f32 = 15.0;

    /// The smallest mark in the app: badge counts, timestamps in tight rows.
    pub fn micro() -> f32 {
        super::scaled(MICRO_BASE)
    }
    /// Secondary text inside dense rows.
    pub fn caption() -> f32 {
        super::scaled(CAPTION_BASE)
    }
    /// Labels and chips that sit beside a control.
    pub fn label() -> f32 {
        super::scaled(LABEL_BASE)
    }
    /// The default supporting size: hints, helper copy, table cells.
    pub fn small() -> f32 {
        super::scaled(SMALL_BASE)
    }
    /// Row titles and list text.
    pub fn meta() -> f32 {
        super::scaled(META_BASE)
    }
    /// Body text: composer input, transcript paragraphs.
    pub fn body() -> f32 {
        super::scaled(BODY_BASE)
    }
    /// Emphasis inside body text, section rows.
    pub fn lead() -> f32 {
        super::scaled(LEAD_BASE)
    }
    /// Page and section headings.
    pub fn title() -> f32 {
        super::scaled(TITLE_BASE)
    }
}

/// The user's type-size preference, in percent of the base scale, held as
/// thousandths so the atomic stays an integer. 100 is T3's own sizes.
static TYPE_SCALE_PERMILLE: AtomicU32 = AtomicU32::new(1000);

/// Set the type-size preference. Clamped to the range the Appearance row
/// offers, so a hand-edited settings file cannot make the app unreadable.
pub fn set_type_scale_percent(percent: u32) {
    TYPE_SCALE_PERMILLE.store(percent.clamp(85, 125) * 10, Ordering::Relaxed);
}

/// The preference as a percentage, for the settings row to display.
pub fn type_scale_percent() -> u32 {
    TYPE_SCALE_PERMILLE.load(Ordering::Relaxed) / 10
}

/// Every text size in the app goes through here, so one setting moves all of
/// them together.
pub fn scaled(size: f32) -> f32 {
    size * TYPE_SCALE_PERMILLE.load(Ordering::Relaxed) as f32 / 1000.0
}

pub const SIDEBAR_WIDTH: f32 = 256.0;
pub const COMPOSER_WIDTH: f32 = 733.0;
/// T3's content lane cap: `--chat-content-max-width: 46rem` at the fixture's
/// 16 px root font size (apps/web/src/index.css:143, applied by
/// `.chat-content-lane` at :1051-1057).
pub const CONTENT_LANE_MAX: f32 = 736.0;
pub const COMPOSER_HEIGHT: f32 = 109.0;
/// ChatView.tsx:4010-4023 sizes the desktop header with this token.
/// index.css:131,171: 52px by default; native titlebar height is floored at 40px.
pub const HEADER_HEIGHT: f32 = 52.0;
pub const TRANSCRIPT_LEFT: f32 = 313.0;
/// Inset from the scroll viewport's left edge to the transcript column.
/// Measured: T3's assistant body ink starts at x=314 and the column's text
/// origin is 313, which is 49 px past the 264 px viewport edge the central
/// panel gives us (8 px panel margin + 256 px sidebar).
pub const TRANSCRIPT_INSET: f32 = 49.0;

/// T3's `glassOpacity` setting, 0..100 with 80 the default. Only the floating
/// surfaces read it.
static GLASS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x42A0_0000);

pub fn set_glass_opacity(value: f32) {
    GLASS.store(
        value.clamp(0.0, 100.0).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

pub fn glass_opacity() -> f32 {
    f32::from_bits(GLASS.load(std::sync::atomic::Ordering::Relaxed))
}

/// T3's `contrast` setting: 0..100 with 50 neutral, "adjust the contrast of
/// colors and borders across the interface". Kept as an atomic so the palette
/// can be built from it anywhere without threading a config through every
/// drawing call; 0x3F000000 is 0.5f32.
static CONTRAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F00_0000);

pub fn set_contrast(value: f32) {
    CONTRAST.store(
        value.clamp(0.0, 1.0).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

pub fn contrast() -> f32 {
    f32::from_bits(CONTRAST.load(std::sync::atomic::Ordering::Relaxed))
}

fn mix(from: Color32, to: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Color32::from_rgb(
        blend(from.r(), to.r()),
        blend(from.g(), to.g()),
        blend(from.b(), to.b()),
    )
}

/// The light palette with the user's contrast applied. Above neutral the ink
/// and the hairlines deepen; below it they fade. Surfaces and the accent stay
/// put, so contrast changes the edges of things rather than the colour of the
/// app.
pub fn palette() -> Palette {
    let dark = dark_mode();
    let mut p = match (THEME_FAMILY.load(Ordering::Relaxed), dark) {
        (1, false) => GROVE_LIGHT,
        (1, true) => GROVE_DARK,
        (2, false) => OCEAN_LIGHT,
        (2, true) => OCEAN_DARK,
        (3, false) => EMBER_LIGHT,
        (3, true) => EMBER_DARK,
        (4, false) => IRIS_LIGHT,
        (4, true) => IRIS_DARK,
        (_, true) => DARK,
        (_, false) => LIGHT,
    };
    // The contrast row still works in either mode: "more" pushes the ink away
    // from the surface and the hairlines toward it, "less" does the reverse,
    // with the far ends taken from whichever palette is in play.
    let amount = (contrast() - 0.5) * 2.0;
    if amount > 0.0 {
        let ink = if dark {
            Color32::from_rgb(0xff, 0xff, 0xff)
        } else {
            Color32::from_rgb(0, 0, 0)
        };
        p.text = mix(p.text, ink, amount);
        let muted = if dark {
            Color32::from_rgb(0xff, 0xff, 0xff)
        } else {
            Color32::from_rgb(0x3a, 0x3a, 0x42)
        };
        p.text_muted = mix(p.text_muted, muted, amount);
        let line = if dark {
            Color32::from_rgb(0x55, 0x4c, 0x60)
        } else {
            Color32::from_rgb(0xa8, 0xa2, 0xa2)
        };
        p.hairline = mix(p.hairline, line, amount);
    } else if amount < 0.0 {
        let fade = -amount;
        let muted = if dark {
            Color32::from_rgb(0x9c, 0x8e, 0x9a)
        } else {
            Color32::from_rgb(0x9a, 0x9a, 0xa4)
        };
        p.text_muted = mix(p.text_muted, muted, fade);
        let line = if dark {
            Color32::from_rgb(0x1d, 0x1a, 0x22)
        } else {
            Color32::from_rgb(0xf3, 0xf1, 0xf1)
        };
        p.hairline = mix(p.hairline, line, fade);
    }
    p
}

pub fn hairline(p: &Palette) -> Stroke {
    Stroke::new(1.0, p.hairline)
}

/// T3's focus ring on a control: `focus-visible:ring-[3px] ring-inset` in
/// `ring-ring/24`. `--ring` resolves to the theme's accent
/// (`themePalette.ts`: `focus: themeRgbToThemeColor(accentRgb)`), so the ring is
/// the accent at 24%.
pub fn focus_ring(p: &Palette) -> Stroke {
    Stroke::new(3.0, p.accent.gamma_multiply(0.24))
}

/// Install the palette and the metrics that go with it. Safe to call every
/// frame; egui's style is cheap to overwrite and this keeps the theme in one
/// place while the screen is being matched.
pub fn apply(ctx: &egui::Context, p: &Palette) {
    let mut style = (*ctx.style()).clone();
    let v = &mut style.visuals;
    v.dark_mode = false;
    v.override_text_color = Some(p.text);
    v.weak_text_color = Some(p.text_muted);
    v.panel_fill = p.page;
    // T3's `glassOpacity`, 40..100, default 80: how solid the floating surfaces
    // are. Applied to the window fill only - the page and the sidebar are opaque
    // in T3 too - so a dialog over the transcript lets it show through.
    let glass = (glass_opacity() / 100.0).clamp(0.4, 1.0);
    v.window_fill = p.card.gamma_multiply(glass);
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
    v.widgets.hovered.bg_fill = p.hover;
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_stroke = hairline(p);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.hovered.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.active.bg_fill = p.active;
    v.widgets.active.weak_bg_fill = p.active;
    v.widgets.active.bg_stroke = hairline(p);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.active.corner_radius = CornerRadius::same(p.radius_control);
    v.widgets.open.bg_fill = p.card;
    // egui paints an open widget's frame from `weak_bg_fill` and its label from
    // `fg_stroke`. Left at the framework default the fill stayed a dark slab
    // under dark text, so every open combo trigger and menu button read as a
    // black box with no label. T3's trigger keeps `bg-background` while its
    // popup is open and moves only its ring, so the fill stays the page here.
    v.widgets.open.weak_bg_fill = p.page;
    v.widgets.open.expansion = 0.0;
    v.widgets.open.bg_stroke = hairline(p);
    v.widgets.open.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.open.corner_radius = CornerRadius::same(p.radius_control);

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.interact_size = egui::vec2(32.0, 28.0);
    style.spacing.window_margin = egui::Margin::same(0);

    ctx.set_style(style);
}


/// Bold face name registered by [`install_fonts`].
pub fn bold(size: f32) -> egui::FontId {
    egui::FontId::new(scaled(size), egui::FontFamily::Name("Inter-Bold".into()))
}

pub(crate) const TABLE_SEMIBOLD: &str = "Inter-Table-600";

pub(crate) fn table_font_bytes(font: &egui::FontId) -> &'static [u8] {
    use egui::FontFamily;
    match &font.family {
        FontFamily::Monospace => include_bytes!("../assets/fonts/DejaVuSansMono.ttf"),
        FontFamily::Name(which) if which.as_ref() == TABLE_SEMIBOLD =>
            include_bytes!("../assets/fonts/Inter-Table-600.ttf"),
        FontFamily::Name(which) if which.as_ref() == "Inter-Bold" =>
            include_bytes!("../assets/fonts/Inter-Bold.ttf"),
        _ => include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    }
}

pub fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(scaled(size), egui::FontFamily::Name("Inter-Medium".into()))
}

/// T3 Code ships Inter (variable, SIL OFL 1.1) as its sans face and resolves
/// its monospace from a system stack, which on the reference box is DejaVu
/// Sans Mono. Bundle static Inter weights and DejaVu Sans Mono so rendering
/// does not depend on what the machine has installed.
pub fn install_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    let mut fonts = FontDefinitions::default();
    let faces: [(&str, &[u8]); 6] = [
        (TABLE_SEMIBOLD, include_bytes!("../assets/fonts/Inter-Table-600.ttf")),
        ("Inter-Regular", include_bytes!("../assets/fonts/Inter-Regular.ttf")),
        ("Inter-Medium", include_bytes!("../assets/fonts/Inter-Medium.ttf")),
        ("Inter-Bold", include_bytes!("../assets/fonts/Inter-Bold.ttf")),
        ("Inter-Italic", include_bytes!("../assets/fonts/Inter-Italic.ttf")),
        ("DejaVuSansMono", include_bytes!("../assets/fonts/DejaVuSansMono.ttf")),
    ];
    for (name, bytes) in faces {
        fonts
            .font_data
            .insert(name.to_owned(), std::sync::Arc::new(FontData::from_static(bytes)));
    }
    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    prop.insert(0, "Inter-Regular".to_owned());
    // T3 resolves its mono face at runtime rather than hardcoding one: it
    // measures the CSS stack in the renderer and returns the first candidate
    // whose advance width matches the whole stack. This is that candidate
    // order (appearanceFonts in its bundle), with the bundled DejaVu Sans
    // Mono standing in for the generic `monospace` fallback.
    let mono_candidates: &[(&str, &[&str])] = &[
        ("Menlo", &["/System/Library/Fonts/Menlo.ttc", "/Library/Fonts/Menlo.ttc"]),
        ("Consolas", &["C:\\Windows\\Fonts\\consola.ttf"]),
        (
            "CascadiaMono",
            &[
                "C:\\Windows\\Fonts\\CascadiaMono.ttf",
                "/usr/share/fonts/truetype/cascadia/CascadiaMono.ttf",
            ],
        ),
        (
            "UbuntuMono",
            &[
                "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
                "/usr/share/fonts/truetype/ubuntu-mono/UbuntuMono-R.ttf",
            ],
        ),
        (
            "LiberationMono",
            &[
                "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
                "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
                "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
            ],
        ),
        ("NotoSansMono", &["/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf"]),
        (
            "RobotoMono",
            &[
                "/usr/share/fonts/truetype/roboto/unhinted/RobotoMono-Regular.ttf",
                "/usr/share/fonts/truetype/roboto/RobotoMono-Regular.ttf",
            ],
        ),
        ("Monaco", &["/Library/Fonts/Monaco.ttf"]),
        (
            "CourierNew",
            &[
                "/usr/share/fonts/truetype/msttcorefonts/Courier_New.ttf",
                "/Library/Fonts/Courier New.ttf",
                "C:\\Windows\\Fonts\\cour.ttf",
            ],
        ),
    ];
    let mut mono_stack: Vec<String> = Vec::new();
    for (name, paths) in mono_candidates {
        if let Some(bytes) = paths.iter().find_map(|p| std::fs::read(p).ok()) {
            fonts.font_data.insert(
                (*name).to_owned(),
                std::sync::Arc::new(FontData::from_owned(bytes)),
            );
            mono_stack.push((*name).to_owned());
        }
    }
    mono_stack.push("DejaVuSansMono".to_owned());
    let mono = fonts.families.entry(FontFamily::Monospace).or_default();
    for (i, n) in mono_stack.into_iter().enumerate() {
        mono.insert(i, n);
    }
    fonts
        .families
        .insert(FontFamily::Name("Inter-Bold".into()), vec!["Inter-Bold".into(), "Inter-Regular".into()]);
    fonts
        .families
        .insert(FontFamily::Name("Inter-Medium".into()), vec!["Inter-Medium".into(), "Inter-Regular".into()]);
    fonts.families.insert(FontFamily::Name(TABLE_SEMIBOLD.into()), vec![
        TABLE_SEMIBOLD.into(), "Inter-Bold".into(), "Inter-Regular".into(),
    ]);
    ctx.set_fonts(fonts);
}
