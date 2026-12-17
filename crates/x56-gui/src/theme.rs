//! Instrumented Avionics Chassis design system for `x56-gui`.
//!
//! Defines the cool graphite chassis ramp, 1px instrument hairlines, three neutral
//! text roles, a dynamic mode-LED accent (derived from the active X56 profile color
//! with WCAG >= 4.5:1 contrast), crisp bezel radii, font setup, and shared widgets.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, RichText, Stroke, StrokeKind,
    Ui, Vec2,
};

// ============================================================================
// SURFACES (AVIONICS CHASSIS RAMP)
// ============================================================================

/// Deepest surface: sidebar, sunken plot/schematic canvases, inset wells (`#0c0d0e`).
pub const COLOR_SURFACE_LOWEST: Color32 = Color32::from_rgb(0x0c, 0x0d, 0x0e);
/// Base application surface: CentralPanel, header bar, bottom dock (`#121315`).
pub const COLOR_SURFACE: Color32 = Color32::from_rgb(0x12, 0x13, 0x15);
/// Primary card, modal, and menu surface (`#17181b`).
pub const COLOR_SURFACE_LOW: Color32 = Color32::from_rgb(0x17, 0x18, 0x1b);
/// Nested containers and recessed panels (`#1d1f23`).
pub const COLOR_SURFACE_CONTAINER: Color32 = Color32::from_rgb(0x1d, 0x1f, 0x23);
/// Raised resting controls: active nav row, inputs, secondary buttons (`#24272c`).
pub const COLOR_SURFACE_HIGH: Color32 = Color32::from_rgb(0x24, 0x27, 0x2c);
/// Hover state for raised controls and slider tracks (`#2d3138`).
pub const COLOR_SURFACE_HIGHEST: Color32 = Color32::from_rgb(0x2d, 0x31, 0x38);
/// Pressed state for raised controls (`#363b44`).
pub const COLOR_SURFACE_BRIGHT: Color32 = Color32::from_rgb(0x36, 0x3b, 0x44);

// ============================================================================
// BORDERS, HAIRLINES & GRID
// ============================================================================

/// Subtle divider (~5.5% cool-white opacity).
pub const COLOR_BORDER_SUBTLE: Color32 = Color32::from_rgba_unmultiplied_const(220, 224, 232, 14);
/// Standard structural hairline (~8.5% cool-white opacity).
pub const COLOR_BORDER_HAIRLINE: Color32 = Color32::from_rgba_unmultiplied_const(220, 224, 232, 22);
/// Emphasized hover/focus hairline (~16% cool-white opacity).
pub const COLOR_BORDER_STRONG: Color32 = Color32::from_rgba_unmultiplied_const(220, 224, 232, 42);
/// Top inset highlight for raised surfaces (~8% white).
pub const COLOR_TOP_HIGHLIGHT: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 20);
/// Quiet neutral plot/schematic grid line (~5.5% cool-white opacity).
pub const COLOR_GRID_HUD: Color32 = Color32::from_rgba_unmultiplied_const(220, 224, 232, 14);

// ============================================================================
// NEUTRAL TEXT ROLES (3 ROLES ONLY)
// ============================================================================

/// Primary text (`#eceef2`).
pub const COLOR_TEXT_PRIMARY: Color32 = Color32::from_rgb(0xec, 0xee, 0xf2);
/// Secondary text and captions (`#a2a6b0`).
pub const COLOR_TEXT_SECONDARY: Color32 = Color32::from_rgb(0xa2, 0xa6, 0xb0);
/// Muted metadata and icon rest role (`#888e99`, >= 4.5:1 on `#1d1f23`).
pub const COLOR_TEXT_MUTED: Color32 = Color32::from_rgb(0x88, 0x8e, 0x99);

// ============================================================================
// DYNAMIC MODE-LED ACCENT & PRIMARY CTA
// ============================================================================

const NEUTRAL_ACCENT_SOLID: Color32 = Color32::from_rgb(0xb8, 0xc2, 0xcc);
const NEUTRAL_ACCENT_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(184, 194, 204, 26);
const NEUTRAL_ACCENT_BORDER: Color32 = Color32::from_rgba_unmultiplied_const(184, 194, 204, 115);
const COLOR_ON_ACCENT_DARK: Color32 = Color32::from_rgb(0x0c, 0x0d, 0x0e);
const COLOR_ON_ACCENT_LIGHT: Color32 = Color32::from_rgb(0xf4, 0xf5, 0xf7);

/// Dynamic accent palette derived from the active X56 mode's hardware LED color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentPalette {
    pub solid: Color32,
    pub soft: Color32,
    pub border: Color32,
    pub on_solid: Color32,
}

fn srgb_channel_to_linear(c: u8) -> f64 {
    let s = (c as f64) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes WCAG 2.1 relative luminance for an sRGB color.
pub fn relative_luminance(c: Color32) -> f64 {
    0.2126 * srgb_channel_to_linear(c.r())
        + 0.7152 * srgb_channel_to_linear(c.g())
        + 0.0722 * srgb_channel_to_linear(c.b())
}

/// Computes WCAG 2.1 contrast ratio between two opaque colors.
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_toward_white(c: x56_proto::RgbColor, t: f64) -> Color32 {
    let mix = |v: u8| -> u8 {
        ((v as f64) + (255.0 - (v as f64)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(mix(c.r), mix(c.g), mix(c.b))
}

/// Derives a contrast-safe UI accent palette from an optional X56 mode LED color.
///
/// Falls back to neutral instrument silver (`#B8C2CC`) when LEDs are unset or off (`max < 24`).
/// Otherwise preserves hue while lightening toward white until contrast >= 4.8:1 against
/// `COLOR_SURFACE_CONTAINER` (`#1d1f23`).
pub fn derive_accent_from_led(led: Option<x56_proto::RgbColor>) -> AccentPalette {
    let Some(c) = led else {
        return AccentPalette {
            solid: NEUTRAL_ACCENT_SOLID,
            soft: NEUTRAL_ACCENT_SOFT,
            border: NEUTRAL_ACCENT_BORDER,
            on_solid: COLOR_ON_ACCENT_DARK,
        };
    };

    if c.r.max(c.g).max(c.b) < 24 {
        return AccentPalette {
            solid: NEUTRAL_ACCENT_SOLID,
            soft: NEUTRAL_ACCENT_SOFT,
            border: NEUTRAL_ACCENT_BORDER,
            on_solid: COLOR_ON_ACCENT_DARK,
        };
    }

    let raw = Color32::from_rgb(c.r, c.g, c.b);
    let target_ratio = 4.8;
    let solid = if contrast_ratio(raw, COLOR_SURFACE_CONTAINER) >= target_ratio {
        raw
    } else {
        let mut lo = 0.0_f64;
        let mut hi = 1.0_f64;
        for _ in 0..16 {
            let mid = 0.5 * (lo + hi);
            if contrast_ratio(blend_toward_white(c, mid), COLOR_SURFACE_CONTAINER) >= target_ratio {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        blend_toward_white(c, hi)
    };

    let on_solid = if contrast_ratio(COLOR_ON_ACCENT_DARK, solid)
        >= contrast_ratio(COLOR_ON_ACCENT_LIGHT, solid)
    {
        COLOR_ON_ACCENT_DARK
    } else {
        COLOR_ON_ACCENT_LIGHT
    };

    AccentPalette {
        solid,
        soft: Color32::from_rgba_unmultiplied(solid.r(), solid.g(), solid.b(), 30),
        border: Color32::from_rgba_unmultiplied(solid.r(), solid.g(), solid.b(), 140),
        on_solid,
    }
}

fn accent_storage_id() -> egui::Id {
    egui::Id::unique("x56_active_accent")
}

/// Updates the active UI accent in `ctx` and synchronizes egui theme selection highlights.
pub fn set_active_accent(ctx: &egui::Context, led: Option<x56_proto::RgbColor>) -> AccentPalette {
    let palette = derive_accent_from_led(led);
    let prev = ctx.data(|d| d.get_temp::<AccentPalette>(accent_storage_id()));
    if prev != Some(palette) {
        ctx.data_mut(|d| d.insert_temp(accent_storage_id(), palette));
        ctx.style_mut_of(egui::Theme::Dark, |style| {
            style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, palette.border);
            style.visuals.selection.bg_fill = palette.soft;
            style.visuals.selection.stroke = Stroke::new(1.0, palette.border);
            style.visuals.hyperlink_color = palette.solid;
        });
    }
    palette
}

/// Returns the active contrast-safe mode-LED accent palette for the current `Ui`.
pub fn accent(ui: &Ui) -> AccentPalette {
    ui.ctx()
        .data(|d| d.get_temp::<AccentPalette>(accent_storage_id()))
        .unwrap_or_else(|| derive_accent_from_led(None))
}

/// Neutral mix helper for deriving dark-chassis primary CTA fills from `AccentPalette`.
fn mix_color32(base: Color32, tint: Color32, weight: f32) -> Color32 {
    let w = weight.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 {
        ((a as f32) * (1.0 - w) + (b as f32) * w)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        mix(base.r(), tint.r()),
        mix(base.g(), tint.g()),
        mix(base.b(), tint.b()),
    )
}

// ============================================================================
// TONED SEMANTIC COLORS
// ============================================================================

/// Positive / synced / online state (`#4cc38a`).
pub const COLOR_POSITIVE: Color32 = Color32::from_rgb(0x4c, 0xc3, 0x8a);
/// Warning / modified / simulation state (`#e5a93c`).
pub const COLOR_WARNING: Color32 = Color32::from_rgb(0xe5, 0xa9, 0x3c);
/// Negative / error / disconnected state (`#e5484d`).
pub const COLOR_NEGATIVE: Color32 = Color32::from_rgb(0xe5, 0x48, 0x4d);

// ============================================================================
// PHYSICAL SPRINGS (FOR 8PX SWATCH DOTS ONLY)
// ============================================================================

pub const COLOR_SPRING_RED: Color32 = Color32::from_rgb(0xe0, 0x5a, 0x52);
pub const COLOR_SPRING_GREEN: Color32 = Color32::from_rgb(0x4c, 0xc3, 0x8a);
pub const COLOR_SPRING_YELLOW: Color32 = Color32::from_rgb(0xe5, 0xa9, 0x3c);
pub const COLOR_SPRING_BLUE: Color32 = Color32::from_rgb(0x4f, 0x8f, 0xf7);

// ============================================================================
// TYPOGRAPHY, SPACING & RADIUS TOKENS
// ============================================================================

pub const FONT_META: f32 = 12.0;
pub const FONT_SMALL: f32 = 13.0;
pub const FONT_BODY: f32 = 14.0;
pub const FONT_HEADING: f32 = 16.0;
pub const FONT_FIGURE: f32 = 22.0;

pub const SPACE_XS: f32 = 4.0;
pub const SPACE_SM: f32 = 8.0;
pub const SPACE_MD: f32 = 12.0;
pub const SPACE_LG: f32 = 16.0;
pub const SPACE_XL: f32 = 20.0;
pub const SPACE_2XL: f32 = 24.0;

pub const RADIUS_KEYCAP: u8 = 3;
pub const RADIUS_CONTROL: u8 = 4;
pub const RADIUS_CARD: u8 = 6;

// ============================================================================
// PHYSICAL SPRING MODEL
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhysicalSpring {
    Red52mm,
    #[default]
    Green47mm,
    Yellow42mm,
    Blue36mm,
}

impl PhysicalSpring {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Red52mm => "red",
            Self::Green47mm => "green",
            Self::Yellow42mm => "yellow",
            Self::Blue36mm => "blue",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "red" | "rojo" | "52mm" => Some(Self::Red52mm),
            "green" | "verde" | "47mm" => Some(Self::Green47mm),
            "yellow" | "amarillo" | "42mm" => Some(Self::Yellow42mm),
            "blue" | "azul" | "36mm" => Some(Self::Blue36mm),
            _ => None,
        }
    }

    pub fn localized_label(&self) -> String {
        match self {
            Self::Red52mm => x56_core::t!("curves-spring-red-label"),
            Self::Green47mm => x56_core::t!("curves-spring-green-label"),
            Self::Yellow42mm => x56_core::t!("curves-spring-yellow-label"),
            Self::Blue36mm => x56_core::t!("curves-spring-blue-label"),
        }
    }

    pub fn localized_desc(&self) -> String {
        match self {
            Self::Red52mm => x56_core::t!("curves-spring-red-desc"),
            Self::Green47mm => x56_core::t!("curves-spring-green-desc"),
            Self::Yellow42mm => x56_core::t!("curves-spring-yellow-desc"),
            Self::Blue36mm => x56_core::t!("curves-spring-blue-desc"),
        }
    }

    pub fn color(&self) -> Color32 {
        match self {
            Self::Red52mm => COLOR_SPRING_RED,
            Self::Green47mm => COLOR_SPRING_GREEN,
            Self::Yellow42mm => COLOR_SPRING_YELLOW,
            Self::Blue36mm => COLOR_SPRING_BLUE,
        }
    }
}

// ============================================================================
// GLOBAL THEME CONFIGURATION & FONT LOADING
// ============================================================================

fn load_first_existing_font(paths: &[&str]) -> Option<Vec<u8>> {
    paths.iter().find_map(|path| std::fs::read(path).ok())
}

/// Applies the Graphite + Instrument Cyan theme and system fonts to the egui context.
pub fn configure_theme(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    fonts.font_data.insert(
        "lucide".to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(lucide_icons::LUCIDE_FONT_BYTES)),
    );

    let prop_name = load_first_existing_font(&[
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/TTF/FiraSans-Regular.ttf",
        "/usr/share/fonts/cantarell/Cantarell-VF.otf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ])
    .map(|bytes| {
        fonts.font_data.insert(
            "ui_sans".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        "ui_sans".to_owned()
    });

    let mono_name = load_first_existing_font(&[
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
    ])
    .map(|bytes| {
        fonts.font_data.insert(
            "ui_mono".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        "ui_mono".to_owned()
    });

    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    if let Some(ref sans) = prop_name {
        if !prop.contains(sans) {
            prop.insert(0, sans.clone());
        }
    }
    if !prop.contains(&"lucide".to_owned()) {
        prop.push("lucide".to_owned());
    }
    if !prop.contains(&"Hack".to_owned()) {
        prop.push("Hack".to_owned());
    }

    let mono = fonts.families.entry(FontFamily::Monospace).or_default();
    if let Some(ref m) = mono_name {
        if !mono.contains(m) {
            mono.insert(0, m.clone());
        }
    }
    if !mono.contains(&"lucide".to_owned()) {
        mono.push("lucide".to_owned());
    }

    fonts
        .families
        .insert(FontFamily::Name("lucide".into()), vec!["lucide".to_owned()]);

    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Dark);
    let default_accent = derive_accent_from_led(None);
    ctx.data_mut(|d| d.insert_temp(accent_storage_id(), default_accent));
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.text_styles.insert(
            egui::TextStyle::Small,
            FontId::new(FONT_META, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Body,
            FontId::new(FONT_BODY, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            FontId::new(FONT_SMALL, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Heading,
            FontId::new(FONT_HEADING, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            FontId::new(FONT_META, FontFamily::Monospace),
        );

        style.spacing.item_spacing = Vec2::new(SPACE_SM, SPACE_SM);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.spacing.interact_size = Vec2::new(32.0, 28.0);

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = COLOR_SURFACE;
        visuals.window_fill = COLOR_SURFACE_LOW;
        visuals.extreme_bg_color = COLOR_SURFACE_LOWEST;
        visuals.faint_bg_color = COLOR_SURFACE_CONTAINER;
        visuals.window_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
        visuals.window_corner_radius = CornerRadius::same(RADIUS_CARD);
        visuals.menu_corner_radius = CornerRadius::same(RADIUS_CONTROL);
        visuals.slider_trailing_fill = true;

        visuals.widgets.noninteractive.bg_fill = COLOR_SURFACE_CONTAINER;
        visuals.widgets.noninteractive.weak_bg_fill = COLOR_SURFACE_CONTAINER;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        visuals.widgets.inactive.bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.inactive.weak_bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        visuals.widgets.hovered.bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.hovered.weak_bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        visuals.widgets.active.bg_fill = COLOR_SURFACE_BRIGHT;
        visuals.widgets.active.weak_bg_fill = COLOR_SURFACE_BRIGHT;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, default_accent.border);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        visuals.widgets.open.bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.open.weak_bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.open.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        visuals.selection.bg_fill = default_accent.soft;
        visuals.selection.stroke = Stroke::new(1.0, default_accent.border);
        visuals.hyperlink_color = default_accent.solid;

        style.visuals = visuals;
    });
}

// ============================================================================
// FRAMES & SURFACES
// ============================================================================

/// Primary card frame (`#19191b`, 1px hairline, `r=12`, `16px` padding).
pub fn card_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE_LOW)
        .stroke(Stroke::new(1.0, COLOR_BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(SPACE_LG as i8))
}

/// Nested sub-card frame (`#1e1e21`, 1px hairline, `r=8`, `12px` padding).
pub fn subcard_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE_CONTAINER)
        .stroke(Stroke::new(1.0, COLOR_BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL))
        .inner_margin(Margin::same(SPACE_MD as i8))
}

/// Recessed plot/schematic canvas frame (`#0c0d0e`, 1px hairline, `r=4`, `12px` padding).
pub fn canvas_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE_LOWEST)
        .stroke(Stroke::new(1.0, COLOR_BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL))
        .inner_margin(Margin::same(SPACE_MD as i8))
}

/// Flat recessed inset well (`#0c0d0e`, 1px hairline, `r=4`, `10px` padding).
pub fn inset_well_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE_LOWEST)
        .stroke(Stroke::new(1.0, COLOR_BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL))
        .inner_margin(Margin::same(10))
}

/// Left sidebar navigation frame (`#0f0f10`, `r=0`, `12x16` padding).
pub fn sidebar_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE_LOWEST)
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(SPACE_MD as i8, SPACE_LG as i8))
}

/// Top header bar frame (`#141415`, `r=0`, `16x8` padding).
pub fn header_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE)
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(SPACE_LG as i8, SPACE_SM as i8))
}

/// Bottom action dock frame (`#141415`, `r=0`, `16x8` padding).
pub fn dock_frame() -> Frame {
    Frame::new()
        .fill(COLOR_SURFACE)
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(SPACE_LG as i8, SPACE_SM as i8))
}

// ============================================================================
// ERGONOMIC SHARED WIDGETS
// ============================================================================

/// Primary dark-avionics CTA button tinted by the active mode-LED accent (`r=4`, `min_h=32`).
pub fn primary_button(ui: &mut Ui, text: &str) -> egui::Response {
    primary_button_enabled(ui, true, text)
}

/// Enabled-aware variant of [`primary_button`] without nesting a `scope`/`add_enabled_ui`.
pub fn primary_button_enabled(ui: &mut Ui, enabled: bool, text: &str) -> egui::Response {
    let act = accent(ui);
    let rest_fill = mix_color32(COLOR_SURFACE_CONTAINER, act.solid, 0.24);
    let hover_fill = mix_color32(COLOR_SURFACE_CONTAINER, act.solid, 0.34);
    let active_fill = mix_color32(COLOR_SURFACE_CONTAINER, act.solid, 0.18);

    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.weak_bg_fill = rest_fill;
        visuals.widgets.inactive.bg_fill = rest_fill;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, act.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.hovered.weak_bg_fill = hover_fill;
        visuals.widgets.hovered.bg_fill = hover_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, act.solid);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
        visuals.widgets.active.weak_bg_fill = active_fill;
        visuals.widgets.active.bg_fill = active_fill;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, act.solid);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, COLOR_TEXT_PRIMARY);
    }
    let rich = RichText::new(text)
        .color(COLOR_TEXT_PRIMARY)
        .size(FONT_SMALL);
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 32.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;

    if enabled && ui.is_rect_visible(resp.rect) {
        let r = resp.rect;
        ui.painter().hline(
            (r.min.x + RADIUS_CONTROL as f32)..=(r.max.x - RADIUS_CONTROL as f32),
            r.min.y + 1.0,
            Stroke::new(1.0, COLOR_TOP_HIGHLIGHT),
        );
    }
    resp
}

/// Secondary raised surface button (`#232325`, 1px hairline, `#ededed` text, `r=8`, `min_h=32`).
pub fn secondary_button(ui: &mut Ui, text: &str) -> egui::Response {
    secondary_button_enabled(ui, true, text)
}

/// Enabled-aware variant of [`secondary_button`] without nesting a `scope`/`add_enabled_ui`.
pub fn secondary_button_enabled(ui: &mut Ui, enabled: bool, text: &str) -> egui::Response {
    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.weak_bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.inactive.bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
        visuals.widgets.hovered.weak_bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.hovered.bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
        visuals.widgets.active.weak_bg_fill = COLOR_SURFACE_BRIGHT;
        visuals.widgets.active.bg_fill = COLOR_SURFACE_BRIGHT;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
    }
    let rich = RichText::new(text)
        .color(COLOR_TEXT_PRIMARY)
        .size(FONT_SMALL);
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 32.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;

    if enabled && ui.is_rect_visible(resp.rect) {
        let r = resp.rect;
        ui.painter().hline(
            (r.min.x + RADIUS_CONTROL as f32)..=(r.max.x - RADIUS_CONTROL as f32),
            r.min.y + 1.0,
            Stroke::new(1.0, COLOR_TOP_HIGHLIGHT),
        );
    }
    resp
}

/// Quiet transparent ghost button (`#a1a1a6` text, `#232325` hover fill, `r=8`, `min_h=32`).
pub fn ghost_button(ui: &mut Ui, text: &str) -> egui::Response {
    ghost_button_enabled(ui, true, text)
}

/// Enabled-aware variant of [`ghost_button`] without nesting a `scope`/`add_enabled_ui`.
pub fn ghost_button_enabled(ui: &mut Ui, enabled: bool, text: &str) -> egui::Response {
    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        visuals.widgets.inactive.bg_fill = Color32::TRANSPARENT;
        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
        visuals.widgets.hovered.weak_bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.hovered.bg_fill = COLOR_SURFACE_HIGH;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_BORDER_SUBTLE);
        visuals.widgets.active.weak_bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.active.bg_fill = COLOR_SURFACE_HIGHEST;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
    }
    let rich = RichText::new(text)
        .color(COLOR_TEXT_SECONDARY)
        .size(FONT_SMALL);
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 32.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;
    resp
}

/// Destructive action button (`#e5484d` semantic red text and subtle tint, `r=8`, `min_h=32`).
pub fn danger_button(ui: &mut Ui, text: &str) -> egui::Response {
    let rest_bg = Color32::from_rgba_unmultiplied_const(229, 72, 77, 24);
    let hover_bg = Color32::from_rgba_unmultiplied_const(229, 72, 77, 46);
    let active_bg = Color32::from_rgba_unmultiplied_const(229, 72, 77, 68);
    let border = Color32::from_rgba_unmultiplied_const(229, 72, 77, 92);

    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.weak_bg_fill = rest_bg;
        visuals.widgets.inactive.bg_fill = rest_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
        visuals.widgets.hovered.weak_bg_fill = hover_bg;
        visuals.widgets.hovered.bg_fill = hover_bg;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_NEGATIVE);
        visuals.widgets.active.weak_bg_fill = active_bg;
        visuals.widgets.active.bg_fill = active_bg;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, COLOR_NEGATIVE);
    }
    let rich = RichText::new(text).color(COLOR_NEGATIVE).size(FONT_SMALL);
    let resp = ui.add(
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 32.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;
    resp
}

/// Segmented selector button (`r=4`, `min_h=30`, uses the active mode-LED accent when selected).
pub fn segmented_button(ui: &mut Ui, text: &str, selected: bool) -> egui::Response {
    let act = accent(ui);
    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        if selected {
            visuals.widgets.inactive.weak_bg_fill = act.soft;
            visuals.widgets.inactive.bg_fill = act.soft;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, act.border);
            visuals.widgets.hovered.weak_bg_fill = act.soft;
            visuals.widgets.hovered.bg_fill = act.soft;
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, act.solid);
        } else {
            visuals.widgets.inactive.weak_bg_fill = COLOR_SURFACE_CONTAINER;
            visuals.widgets.inactive.bg_fill = COLOR_SURFACE_CONTAINER;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
            visuals.widgets.hovered.weak_bg_fill = COLOR_SURFACE_HIGH;
            visuals.widgets.hovered.bg_fill = COLOR_SURFACE_HIGH;
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
        }
    }
    let text_col = if selected {
        COLOR_TEXT_PRIMARY
    } else {
        COLOR_TEXT_SECONDARY
    };
    let rich = RichText::new(text).color(text_col).size(FONT_SMALL);
    let resp = ui.add(
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 30.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;
    resp
}

/// Recessed keycap well (`#0f0f10`, 1px hairline, `r=4`, `12px` mono `#ededed`).
pub fn keycap(ui: &mut Ui, text: &str) {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        FontId::monospace(FONT_META),
        COLOR_TEXT_PRIMARY,
    );
    let pad_x = 6.0;
    let pad_y = 3.0;
    let total_size = Vec2::new(galley.size().x + pad_x * 2.0, galley.size().y + pad_y * 2.0);
    let (rect, _) = ui.allocate_exact_size(total_size, egui::Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(
            rect,
            CornerRadius::same(RADIUS_KEYCAP),
            COLOR_SURFACE_LOWEST,
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(RADIUS_KEYCAP),
            Stroke::new(1.0, COLOR_BORDER_HAIRLINE),
            egui::StrokeKind::Inside,
        );
        let pos = egui::Pos2::new(rect.min.x + pad_x, rect.center().y - galley.size().y * 0.5);
        painter.galley(pos, galley, COLOR_TEXT_PRIMARY);
    }
}

/// Tactile selector detent for M1 / M2 / S1 mode switches (`r=4`, `min_h=28`).
pub fn mode_detent(ui: &mut Ui, label: &str, selected: bool) -> egui::Response {
    let act = accent(ui);
    let prev_widgets = ui.visuals().widgets.clone();
    {
        let visuals = ui.visuals_mut();
        if selected {
            visuals.widgets.inactive.weak_bg_fill = act.soft;
            visuals.widgets.inactive.bg_fill = act.soft;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, act.border);
            visuals.widgets.hovered.weak_bg_fill = act.soft;
            visuals.widgets.hovered.bg_fill = act.soft;
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, act.solid);
        } else {
            visuals.widgets.inactive.weak_bg_fill = COLOR_SURFACE_HIGH;
            visuals.widgets.inactive.bg_fill = COLOR_SURFACE_HIGH;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, COLOR_BORDER_HAIRLINE);
            visuals.widgets.hovered.weak_bg_fill = COLOR_SURFACE_HIGHEST;
            visuals.widgets.hovered.bg_fill = COLOR_SURFACE_HIGHEST;
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_BORDER_STRONG);
        }
    }
    let text_col = if selected {
        act.solid
    } else {
        COLOR_TEXT_SECONDARY
    };
    let rich = RichText::new(label)
        .color(text_col)
        .size(FONT_META)
        .monospace();
    let resp = ui.add(
        egui::Button::new(rich)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(CornerRadius::same(RADIUS_CONTROL))
            .min_size(Vec2::new(0.0, 28.0)),
    );
    ui.visuals_mut().widgets = prev_widgets;

    if selected && ui.is_rect_visible(resp.rect) {
        let r = resp.rect;
        ui.painter().hline(
            (r.min.x + RADIUS_CONTROL as f32)..=(r.max.x - RADIUS_CONTROL as f32),
            r.min.y + 1.0,
            Stroke::new(1.0, COLOR_TOP_HIGHLIGHT),
        );
    }
    resp
}

/// Crisp square LED hardware swatch (`r=2`) with a 1px hairline border.
pub fn led_swatch(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(2), color);
        p.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0, COLOR_BORDER_STRONG),
            StrokeKind::Inside,
        );
    }
}

/// Flat circular status dot with no glow or shadow.
pub fn status_dot(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().circle_filled(rect.center(), size * 0.5, color);
    }
}

/// Quiet inline monospace key-value metadata without any surrounding pill border.
pub fn meta_kv(ui: &mut Ui, label: &str, value: &str, value_color: Color32) {
    let label_galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::monospace(FONT_META),
        COLOR_TEXT_MUTED,
    );
    let value_galley =
        ui.painter()
            .layout_no_wrap(value.to_owned(), FontId::monospace(FONT_META), value_color);

    let gap = SPACE_XS;
    let total_size = Vec2::new(
        label_galley.size().x + gap + value_galley.size().x,
        label_galley.size().y.max(value_galley.size().y),
    );

    let (rect, _) = ui.allocate_exact_size(total_size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let label_pos = egui::Pos2::new(rect.min.x, rect.center().y - label_galley.size().y * 0.5);
        let value_pos = egui::Pos2::new(
            label_pos.x + label_galley.size().x + gap,
            rect.center().y - value_galley.size().y * 0.5,
        );
        painter.galley(label_pos, label_galley, COLOR_TEXT_MUTED);
        painter.galley(value_pos, value_galley, value_color);
    }
}

/// Clean proportional section heading in sentence case without decorative icons.
pub fn section_heading(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .color(COLOR_TEXT_PRIMARY)
            .size(FONT_HEADING),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use x56_proto::RgbColor;

    #[test]
    fn mode_led_accents_meet_wcag_contrast_on_surface_and_text() {
        let test_colors = [
            Some(RgbColor::new(0x78, 0x00, 0xB6)), // Elite M1 violet
            Some(RgbColor::new(0x00, 0x32, 0xBB)), // Elite M2 blue
            Some(RgbColor::new(0xF3, 0x00, 0x00)), // Elite S1 red
            Some(RgbColor::new(0x00, 0xFF, 0x44)), // HUD green
            Some(RgbColor::new(0xFF, 0xFF, 0xFF)), // Pure white
            Some(RgbColor::new(0x00, 0x00, 0x00)), // LEDs off fallback
            None,                                  // Unset fallback
        ];

        for led in test_colors {
            let p = derive_accent_from_led(led);
            let bg_ratio = contrast_ratio(p.solid, COLOR_SURFACE_CONTAINER);
            assert!(
                bg_ratio >= 4.5,
                "LED {led:?} solid {:?} contrast {bg_ratio:.2} < 4.5 against surface",
                p.solid
            );
            let on_ratio = contrast_ratio(p.on_solid, p.solid);
            assert!(
                on_ratio >= 4.5,
                "LED {led:?} on_solid {:?} contrast {on_ratio:.2} < 4.5 against solid {:?}",
                p.on_solid,
                p.solid
            );
        }
    }
}
