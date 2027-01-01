//! Overlook's built-in themes. Light uses the Soft stone palette.
//!
//! `Palette` holds the semantic tokens the custom mail views paint with. The same values are
//! projected onto the component library's theme so inputs, menus, buttons, and scrollbars
//! match. Switching is instant and touches only colors: entities, focus, drafts, selection,
//! and sync state are untouched.

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::{App, Global, Hsla, Rgba, WindowAppearance};
use overlook_core::{AppearancePreference, ResolvedTheme, SystemAppearance};
use std::rc::Rc;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // Every brand token is defined even where the shell does not use it yet.
pub struct Palette {
    pub resolved: ResolvedTheme,
    pub background: Hsla,
    pub surface: Hsla,
    pub sidebar: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub divider: Hsla,
    pub control_border: Hsla,
    pub hover: Hsla,
    pub accent: Hsla,
    pub action: Hsla,
    pub on_action: Hsla,
    pub selection: Hsla,
    pub selection_text: Hsla,
    pub focus: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub brand_accent: Hsla,
    pub avatar: Hsla,
    pub avatar_ink: Hsla,
    pub chip: Hsla,
    pub label_slate: Hsla,
    pub label_plum: Hsla,
    pub label_amber: Hsla,
}

impl Global for Palette {}

/// The default paper and ink of the light message body.
pub const EMAIL_PAPER: u32 = 0xFFFFFF;
pub const EMAIL_INK: u32 = 0x20242B;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EmailBodyAppearance {
    pub dark: bool,
    pub paper: u32,
    pub ink: u32,
}

impl EmailBodyAppearance {
    pub fn dark_paper(self) -> Option<u32> {
        self.dark.then_some(self.paper)
    }

    pub fn prepare_document(self, source: &str, fonts: &overlook_core::FontPrefs) -> overlook_core::BrowserDocument {
        let typography = overlook_core::browser::BrowserTypography::from_prefs(fonts);
        overlook_core::browser::prepare_document_with_options(source, self.paper, self.ink, &typography)
    }
}

fn c(hex: u32) -> Hsla {
    Rgba::from(gpui_kit::rgb(hex)).into()
}

impl Palette {
    pub fn light() -> Self {
        Self {
            resolved: ResolvedTheme::Light,
            background: c(0xCDD1C9),
            surface: c(0xE1E2DC),
            sidebar: c(0xC4CBC1),
            foreground: c(0x29332E),
            muted: c(0x4B564D),
            divider: c(0xA7B0A5),
            control_border: c(0x657267),
            hover: c(0xD5DAD1),
            accent: c(0x3F6654),
            action: c(0x3F6654),
            on_action: c(0xFFFFFF),
            selection: c(0xBDCDBF),
            selection_text: c(0x29332E),
            focus: c(0x92581D),
            success: c(0x386449),
            warning: c(0x805015),
            error: c(0xA13E37),
            brand_accent: c(0x92581D),
            avatar: c(0xBDCDBF),
            avatar_ink: c(0x29332E),
            chip: c(0xD5DAD1),
            label_slate: c(0x3F6654),
            label_plum: c(0x7C6BB6),
            label_amber: c(0xC98A3A),
        }
    }

    pub fn dark() -> Self {
        Self {
            resolved: ResolvedTheme::Dark,
            background: c(0x101A21),
            surface: c(0x17242C),
            sidebar: c(0x121F27),
            foreground: c(0xF0EBDD),
            muted: c(0xA8B7BA),
            divider: c(0x30424B),
            control_border: c(0x71878D),
            hover: c(0x23353F),
            accent: c(0xA9CDD9),
            action: c(0xA9CDD9),
            on_action: c(0x10232D),
            selection: c(0x28404C),
            selection_text: c(0xDCECEF),
            focus: c(0xFFBA6B),
            success: c(0xA8CEB1),
            warning: c(0xF1BE78),
            error: c(0xFFB0A6),
            brand_accent: c(0xFF9D32),
            avatar: c(0x34483F),
            avatar_ink: c(0xC2D5C3),
            chip: c(0x22323B),
            label_slate: c(0xA9CDD9),
            label_plum: c(0xC5AAFF),
            label_amber: c(0xDBB980),
        }
    }

    pub fn for_theme(theme: ResolvedTheme) -> Self {
        let colors = match theme {
            ResolvedTheme::Light => return Self::light(),
            ResolvedTheme::Dark => return Self::dark(),
            ResolvedTheme::SystemLight | ResolvedTheme::SystemDark => {
                let desktop = DESKTOP.read().ok().and_then(|d| d.as_ref().map(|s| s.palette)).filter(|p| p.resolved == theme);
                return desktop.unwrap_or_else(|| Self { resolved: theme, ..if theme.is_dark() { Self::dark() } else { Self::light() } });
            }
            // Background, surface, sidebar, text, muted, divider, control border,
            // hover, action, selection, selected text, and focus ring.
            ResolvedTheme::Gray => [0xE5E7EB, 0xF3F4F6, 0xD1D5DB, 0x1F2937, 0x4B5563, 0xB8BEC7, 0x6B7280, 0xDDE1E7, 0x374151, 0xCDD5DF, 0x1F2937, 0x805015],
            ResolvedTheme::Blue => [0xEDF4FC, 0xF8FBFF, 0xDCE9F8, 0x172D4D, 0x4E6480, 0xC7D6E8, 0x657F9F, 0xE2EDFA, 0x245A96, 0xD3E4F8, 0x193F70, 0x805015],
            ResolvedTheme::White => [0xFFFFFF, 0xFFFFFF, 0xFAFAFA, 0x20242B, 0x59616D, 0xE0E3E7, 0x767D87, 0xF0F2F5, 0x374151, 0xE5E9EF, 0x20242B, 0x805015],
            ResolvedTheme::Alexander => [0xE3E9EE, 0xFFFFFF, 0xE0E7ED, 0x182B46, 0x48596C, 0xC3CFD9, 0x63748A, 0xEAF0F4, 0x1F57A5, 0xE0EAF0, 0x17314D, 0x1F57A5],
            ResolvedTheme::Pink => [0xFCF0F5, 0xFFFAFC, 0xF5DFE9, 0x402536, 0x765364, 0xE8C9D8, 0xA06A84, 0xF6E4ED, 0x963D68, 0xF0D4E2, 0x692C4B, 0x805015],
        };
        let [background, surface, sidebar, foreground, muted, divider, control_border, hover, action, selection, selection_text, focus] = colors.map(c);
        let mut palette = Self {
            resolved: theme,
            background, surface, sidebar, foreground, muted, divider, control_border,
            hover, accent: action, action, selection, selection_text, focus,
            avatar: selection, avatar_ink: selection_text, chip: hover, label_slate: action,
            brand_accent: c(0xFF9D32),
            ..Self::light()
        };
        if theme == ResolvedTheme::Alexander {
            // Washed-out blue marks selected folders and messages; avatars stay gray.
            palette.avatar = c(0xDDE0E4);
            palette.chip = palette.hover;
            palette.brand_accent = c(0xFF9F0A);
            palette.label_amber = c(0xFF9F0A);
        }
        palette
    }

    /// Navigation has its own contrast context, independent of white mail surfaces.
    /// Alexander shares its custom blue across navigation and matching pane gutters.
    pub fn navigation_palette(&self) -> Self {
        let mut p = *self;
        if self.resolved == ResolvedTheme::Alexander {
            p.sidebar = c(0x1F343F);
            p.foreground = c(0xF3F5F7);
            p.muted = c(0xBFCAD7);
            p.hover = c(0x3A4758);
            p.divider = c(0x405064);
            p.accent = self.selection_text;
            p.success = c(0xA8CEB1);
            p.warning = c(0xF1BE78);
            p.error = c(0xFFB0A6);
        }
        p
    }

    pub fn message_accent(&self) -> Hsla {
        if self.resolved == ResolvedTheme::Alexander { c(0xFF9F0A) } else { self.accent }
    }

    /// Keep the message center white in every light colorway, including the stone Light.
    pub fn message_surface(&self) -> Hsla {
        if self.is_dark() { self.surface } else { c(0xFFFFFF) }
    }

    /// Light lifts the message list to a pale green above its stone frame; other
    /// themes paint the list with their surface.
    pub fn list_surface(&self) -> Hsla {
        if self.resolved == ResolvedTheme::Light { c(0xF3F7F1) } else { self.surface }
    }

    /// Unread rows stand one step apart from the list they belong to: darker in the light
    /// colorways, and in the dark ones lifted toward the selection, since a darker row
    /// there reads as a hole in the list.
    pub fn list_unread(&self) -> Hsla {
        if self.resolved == ResolvedTheme::Light {
            c(0xE3EBE0)
        } else if self.is_dark() {
            mix(self.surface, self.selection, 0.35)
        } else {
            self.background
        }
    }

    /// The fill and ink of someone's avatar. Each person keeps one of four quiet tints
    /// (slate, amber, plum, pine), chosen from their address so they look the same in every
    /// list and message; Alexander keeps its avatars gray.
    pub fn avatar_tint(&self, email: &str) -> (Hsla, Hsla) {
        const LIGHT: [(u32, u32); 4] = [(0xD6E1E6, 0x2C4D5E), (0xF1E2CF, 0x6E4515), (0xE9DCE7, 0x5B3A55), (0xD9E5DC, 0x2F5243)];
        const DARK: [(u32, u32); 4] = [(0x24404D, 0xCFE3EC), (0x3F3020, 0xF6D7AE), (0x3B2B39, 0xEAD3E6), (0x233A30, 0xCFE6D8)];
        if self.resolved == ResolvedTheme::Alexander || email.is_empty() {
            return (self.avatar, self.avatar_ink);
        }
        // FNV-1a: stable across runs and platforms, unlike the standard hasher.
        let hash = email.trim().to_lowercase().bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
        let (fill, ink) = if self.is_dark() { DARK } else { LIGHT }[(hash % 4) as usize];
        (c(fill), c(ink))
    }

    /// The badge colours of a file type: programs and scripts red, archives and macro
    /// documents amber, so a hazard shows before anyone clicks; then PDFs, images,
    /// spreadsheets and documents each in their own pastel.
    pub fn file_badge(&self, filename: &str) -> (Hsla, Hsla) {
        use overlook_core::attachment_policy::{risk, Risk};
        match (risk(filename), overlook_core::file_badge(filename).as_str()) {
            (Risk::Dangerous, _) => (self.error.opacity(if self.is_dark() { 0.25 } else { 0.12 }), self.error),
            (Risk::Caution, _) => (self.warning.opacity(if self.is_dark() { 0.25 } else { 0.15 }), self.warning),
            (_, "PDF") => (self.pastel(0xFBE9E7), self.pastel(0xA13E37)),
            // SVG is a caution badge above (scripts can ride in it), so it never gets here.
            (_, "FIG" | "PNG" | "JPG" | "JPEG" | "GIF" | "WEBP" | "HEIC") => (self.pastel(0xEEE8FA), self.pastel(0x6E55B7)),
            (_, "XLSX" | "XLS" | "CSV" | "ODS") => (self.pastel(0xDDEFE2), self.pastel(0x2F6B45)),
            (_, "DOC" | "DOCX" | "ODT" | "RTF") => (self.pastel(0xDCE8F5), self.pastel(0x1F57A5)),
            _ => (self.chip, self.muted),
        }
    }

    /// A pastel badge tone, darkened in the dark colorways so it does not glow.
    fn pastel(&self, hex: u32) -> Hsla {
        let mut h = c(hex);
        if self.is_dark() {
            h.l = (h.l * 0.35).min(0.3);
            h.s *= 0.6;
        }
        h
    }

    /// The window's frame behind the title bar and the module rail. Light colorways use
    /// their surface; dark ones step down to the frame, so the toolbar and the panes float
    /// above it as they do on Alexander's teal.
    pub fn chrome(&self) -> Hsla {
        if self.is_dark() { self.background } else { self.surface }
    }

    pub(crate) fn email_body_appearance(&self, follow_dark_theme: bool) -> EmailBodyAppearance {
        if follow_dark_theme && self.is_dark() {
            EmailBodyAppearance { dark: true, paper: color_rgb(self.message_surface()), ink: color_rgb(self.foreground) }
        } else {
            EmailBodyAppearance { dark: false, paper: EMAIL_PAPER, ink: EMAIL_INK }
        }
    }

    pub fn is_dark(&self) -> bool {
        self.resolved.is_dark()
    }

    /// Color for a user label dot by its token name. A label without a colour (every IMAP
    /// folder, and Gmail labels left at Gmail's default) gets no dot, only its folder icon.
    pub fn label_color(&self, token: Option<&str>) -> Option<Hsla> {
        Some(match token? {
            "plum" => self.label_plum,
            "amber" => self.label_amber,
            _ => self.label_slate,
        })
    }
}

pub trait ActivePalette {
    fn palette(&self) -> &Palette;
}

impl ActivePalette for App {
    fn palette(&self) -> &Palette {
        self.global::<Palette>()
    }
}

/// Project the same palette onto native controls and rich-text rendering.
fn component_colors(theme: ResolvedTheme) -> serde_json::Value {
    let base = if theme.is_dark() { DARK_JSON } else { LIGHT_JSON };
    let mut colors: serde_json::Value = serde_json::from_str(base).expect("valid color tokens");
    let p = Palette::for_theme(theme);
    if !theme.is_dark() {
        light_component_colors(&mut colors, &p);
    } else if theme != ResolvedTheme::Dark {
        // The dark tokens are written in the built-in Dark palette already.
        dark_component_colors(&mut colors, &p);
    }
    if theme == ResolvedTheme::Light {
        colors["input.border"] = serde_json::Value::String(color_hex(p.control_border));
    }
    // Selected text: a translucent action tint shows on every field background, where the
    // list highlight (`p.selection`) nearly matches the Light theme's inputs.
    colors["selection.background"] = serde_json::Value::String(format!("{}55", color_hex(p.action)));
    // A switch that is off is grey; only an on switch takes the action color.
    colors["switch.background"] = serde_json::Value::String(color_hex(p.muted));
    colors
}

fn shade(color: Hsla, alpha: f32) -> Hsla {
    Rgba::from(color).blend(gpui_kit::rgb(0).alpha(alpha)).into()
}

fn lift(color: Hsla, alpha: f32) -> Hsla {
    Rgba::from(color).blend(gpui_kit::rgb(0xFFFFFF).alpha(alpha)).into()
}

/// Rewrites the dark tokens (written in [`Palette::dark`]) into a dark desktop palette.
fn dark_component_colors(colors: &mut serde_json::Value, p: &Palette) {
    for value in colors.as_object_mut().expect("color object").values_mut() {
        let replacement = match value.as_str().unwrap_or_default() {
            "#101A21" => p.background,
            "#17242C" => p.surface,
            "#121F27" => p.sidebar,
            "#F0EBDD" => p.foreground,
            "#A8B7BA" => p.muted,
            "#30424B" | "#3E535D" => p.divider,
            "#3B4F59" | "#55707C" => p.control_border,
            "#FFBA6B" => p.focus,
            "#A9CDD9" => p.action,
            "#B8D7E1" => lift(p.action, 0.12),
            "#98BFCC" => shade(p.action, 0.12),
            "#10232D" => p.on_action,
            "#23353F" => p.hover,
            "#2A3F4A" => lift(p.hover, 0.04),
            "#1E2E37" => shade(p.hover, 0.1),
            "#28404C" => p.selection,
            "#DCECEF" => p.selection_text,
            "#FFB0A6" => p.error,
            "#FFC0B8" => lift(p.error, 0.12),
            "#F09E94" => shade(p.error, 0.08),
            "#A8CEB1" => p.success,
            "#F1BE78" => p.warning,
            _ => continue, // Overlays and transparent scrollbar tracks.
        };
        *value = serde_json::Value::String(color_hex(replacement));
    }
}

/// Rewrites the light tokens into any light palette.
fn light_component_colors(colors: &mut serde_json::Value, p: &Palette) {
    for value in colors.as_object_mut().expect("color object").values_mut() {
        let replacement = match value.as_str().unwrap_or_default() {
            "#F4F3EE" => p.background,
            "#FFFEFB" => p.surface,
            "#F0F1EC" => p.sidebar,
            "#192B35" => p.foreground,
            "#5E6D73" => p.muted,
            "#DCE2DF" | "#C9D2CF" => p.divider,
            "#986020" => p.focus,
            "#365F73" => p.action,
            "#2E5366" => shade(p.action, 0.12),
            "#264757" => shade(p.action, 0.24),
            "#E8EDE9" => p.hover,
            "#DFE6E1" => shade(p.hover, 0.03),
            "#D4DDD7" => shade(p.hover, 0.06),
            "#E3EDEA" | "#C9DCD6" => p.selection,
            "#284D5D" => p.selection_text,
            "#B9C4C0" => p.divider,
            "#9DABA7" => p.control_border,
            _ => continue, // Preserve status colors, white action text, and overlays.
        };
        *value = serde_json::Value::String(color_hex(replacement));
    }
    let nav = p.navigation_palette();
    for (key, value) in [
        ("sidebar.background", nav.sidebar), ("sidebar.foreground", nav.foreground),
        ("sidebar.border", nav.divider),
    ] {
        colors[key] = serde_json::Value::String(color_hex(value));
    }
    let on_action = serde_json::Value::String(color_hex(p.on_action));
    for key in [
        "primary.foreground",
        "button.primary.foreground",
        "sidebar.primary.foreground",
        "info.foreground",
    ] {
        colors[key] = on_action.clone();
    }
}

fn color_rgb(color: Hsla) -> u32 {
    let rgba = Rgba::from(color);
    ((rgba.r * 255.).round() as u32) << 16
        | ((rgba.g * 255.).round() as u32) << 8
        | (rgba.b * 255.).round() as u32
}

fn color_hex(color: Hsla) -> String {
    format!("#{:06X}", color_rgb(color))
}

#[derive(Clone, Debug, Default)]
pub struct ActiveFonts(pub overlook_core::FontPrefs);

impl Global for ActiveFonts {}

pub fn current_fonts(cx: &App) -> overlook_core::FontPrefs {
    cx.try_global::<ActiveFonts>().map(|f| f.0.clone()).unwrap_or_default()
}

fn component_theme(theme: ResolvedTheme, fonts: &overlook_core::FontPrefs) -> ThemeConfig {
    let mode = if theme.is_dark() { "dark" } else { "light" };
    let mut cfg = serde_json::json!({
        "name": format!("Overlook {theme:?}"),
        "mode": mode,
        "font.family": fonts.effective_ui_family(),
        "font.size": fonts.clamped_ui_size(),
        "mono_font.size": fonts.clamped_mono_size(),
        "radius": 6,
        "radius.lg": 10,
        "shadow": true,
        "colors": component_colors(theme),
    });
    if let Some(mono) = fonts.effective_mono_family() {
        cfg["mono_font.family"] = serde_json::Value::String(mono.to_owned());
    }
    serde_json::from_value(cfg).expect("theme json is valid")
}

const LIGHT_JSON: &str = r##"{
  "background": "#F4F3EE", "foreground": "#192B35", "border": "#DCE2DF", "input.border": "#C9D2CF", "ring": "#986020", "caret": "#192B35",
  "primary.background": "#365F73", "primary.foreground": "#FFFFFF", "primary.hover.background": "#2E5366", "primary.active.background": "#264757",
  "secondary.background": "#E8EDE9", "secondary.foreground": "#192B35", "secondary.hover.background": "#DFE6E1", "secondary.active.background": "#D4DDD7",
  "accent.background": "#E3EDEA", "accent.foreground": "#284D5D",
  "muted.background": "#E8EDE9", "muted.foreground": "#5E6D73",
  "popover.background": "#FFFEFB", "popover.foreground": "#192B35",
  "list.background": "#FFFEFB", "list.hover.background": "#E8EDE9", "list.active.background": "#E3EDEA", "list.active.border": "#365F73", "list.even.background": "#FFFEFB", "list.head.background": "#F0F1EC",
  "sidebar.background": "#F0F1EC", "sidebar.foreground": "#192B35", "sidebar.border": "#DCE2DF", "sidebar.accent.background": "#E3EDEA", "sidebar.accent.foreground": "#284D5D", "sidebar.primary.background": "#365F73", "sidebar.primary.foreground": "#FFFFFF",
  "button.background": "#FFFEFB", "button.foreground": "#192B35", "button.hover.background": "#E8EDE9", "button.active.background": "#DFE6E1",
  "button.primary.background": "#365F73", "button.primary.foreground": "#FFFFFF", "button.primary.hover.background": "#2E5366", "button.primary.active.background": "#264757",
  "button.secondary.background": "#E8EDE9", "button.secondary.foreground": "#192B35", "button.secondary.hover.background": "#DFE6E1", "button.secondary.active.background": "#D4DDD7",
  "button.danger.background": "#A13E37", "button.danger.foreground": "#FFFFFF", "button.danger.hover.background": "#8F342E", "button.danger.active.background": "#7B2C27",
  "danger.background": "#A13E37", "danger.foreground": "#FFFFFF", "danger.hover.background": "#8F342E", "danger.active.background": "#7B2C27",
  "success.background": "#386449", "success.foreground": "#FFFFFF", "warning.background": "#805015", "warning.foreground": "#FFFFFF", "info.background": "#365F73", "info.foreground": "#FFFFFF",
  "link": "#365F73", "link.hover": "#2E5366", "link.active": "#264757",
  "selection.background": "#C9DCD6",
  "scrollbar.background": "#00000000", "scrollbar.thumb.background": "#B9C4C0", "scrollbar.thumb.hover.background": "#9DABA7",
  "title_bar.background": "#FFFEFB", "title_bar.border": "#DCE2DF", "status_bar.background": "#F4F3EE", "status_bar.border": "#DCE2DF",
  "tab_bar.background": "#FFFEFB", "tab.background": "#FFFEFB", "tab.foreground": "#5E6D73", "tab.active.background": "#FFFEFB", "tab.active.foreground": "#365F73",
  "switch.background": "#365F73", "switch.thumb.background": "#FFFFFF", "skeleton.background": "#E8EDE9", "overlay": "#101C2466", "window.border": "#DCE2DF",
  "drag.border": "#365F73", "drop_target.background": "#E3EDEA", "progress.bar.background": "#365F73", "slider.background": "#DCE2DF", "slider.thumb.background": "#365F73",
  "accordion.background": "#FFFEFB", "group_box.background": "#FFFEFB", "group_box.foreground": "#192B35",
  "table.background": "#FFFEFB", "table.hover.background": "#E8EDE9", "table.active.background": "#E3EDEA", "table.active.border": "#365F73", "table.even.background": "#FFFEFB", "table.head.background": "#F0F1EC", "table.head.foreground": "#5E6D73", "table.row.border": "#DCE2DF"
}"##;

const DARK_JSON: &str = r##"{
  "background": "#101A21", "foreground": "#F0EBDD", "border": "#30424B", "input.border": "#3B4F59", "ring": "#FFBA6B", "caret": "#F0EBDD",
  "primary.background": "#A9CDD9", "primary.foreground": "#10232D", "primary.hover.background": "#B8D7E1", "primary.active.background": "#98BFCC",
  "secondary.background": "#23353F", "secondary.foreground": "#F0EBDD", "secondary.hover.background": "#2A3F4A", "secondary.active.background": "#1E2E37",
  "accent.background": "#28404C", "accent.foreground": "#DCECEF",
  "muted.background": "#23353F", "muted.foreground": "#A8B7BA",
  "popover.background": "#17242C", "popover.foreground": "#F0EBDD",
  "list.background": "#17242C", "list.hover.background": "#23353F", "list.active.background": "#28404C", "list.active.border": "#A9CDD9", "list.even.background": "#17242C", "list.head.background": "#121F27",
  "sidebar.background": "#121F27", "sidebar.foreground": "#F0EBDD", "sidebar.border": "#30424B", "sidebar.accent.background": "#28404C", "sidebar.accent.foreground": "#DCECEF", "sidebar.primary.background": "#A9CDD9", "sidebar.primary.foreground": "#10232D",
  "button.background": "#17242C", "button.foreground": "#F0EBDD", "button.hover.background": "#23353F", "button.active.background": "#2A3F4A",
  "button.primary.background": "#A9CDD9", "button.primary.foreground": "#10232D", "button.primary.hover.background": "#B8D7E1", "button.primary.active.background": "#98BFCC",
  "button.secondary.background": "#23353F", "button.secondary.foreground": "#F0EBDD", "button.secondary.hover.background": "#2A3F4A", "button.secondary.active.background": "#1E2E37",
  "button.danger.background": "#FFB0A6", "button.danger.foreground": "#10232D", "button.danger.hover.background": "#FFC0B8", "button.danger.active.background": "#F09E94",
  "danger.background": "#FFB0A6", "danger.foreground": "#10232D", "danger.hover.background": "#FFC0B8", "danger.active.background": "#F09E94",
  "success.background": "#A8CEB1", "success.foreground": "#10232D", "warning.background": "#F1BE78", "warning.foreground": "#10232D", "info.background": "#A9CDD9", "info.foreground": "#10232D",
  "link": "#A9CDD9", "link.hover": "#B8D7E1", "link.active": "#98BFCC",
  "selection.background": "#355566",
  "scrollbar.background": "#00000000", "scrollbar.thumb.background": "#3E535D", "scrollbar.thumb.hover.background": "#55707C",
  "title_bar.background": "#17242C", "title_bar.border": "#30424B", "status_bar.background": "#101A21", "status_bar.border": "#30424B",
  "tab_bar.background": "#17242C", "tab.background": "#17242C", "tab.foreground": "#A8B7BA", "tab.active.background": "#17242C", "tab.active.foreground": "#A9CDD9",
  "switch.background": "#A9CDD9", "switch.thumb.background": "#10232D", "skeleton.background": "#23353F", "overlay": "#00000099", "window.border": "#30424B",
  "drag.border": "#A9CDD9", "drop_target.background": "#28404C", "progress.bar.background": "#A9CDD9", "slider.background": "#30424B", "slider.thumb.background": "#A9CDD9",
  "accordion.background": "#17242C", "group_box.background": "#17242C", "group_box.foreground": "#F0EBDD",
  "table.background": "#17242C", "table.hover.background": "#23353F", "table.active.background": "#28404C", "table.active.border": "#A9CDD9", "table.even.background": "#17242C", "table.head.background": "#121F27", "table.head.foreground": "#A8B7BA", "table.row.border": "#30424B"
}"##;

/// Installs the selected colorway and applies its light/dark rendering mode.
pub fn apply(theme: ResolvedTheme, cx: &mut App) {
    let fonts = current_fonts(cx);
    let light = Rc::new(component_theme(if theme.is_dark() { ResolvedTheme::Light } else { theme }, &fonts));
    let dark = Rc::new(component_theme(if theme.is_dark() { theme } else { ResolvedTheme::Dark }, &fonts));
    Theme::update(cx, |t| {
        t.light_theme = light;
        t.dark_theme = dark;
    });
    let mode = if theme.is_dark() { ThemeMode::Dark } else { ThemeMode::Light };
    Theme::change(mode, None, cx);
    cx.set_global(Palette::for_theme(theme));
    cx.refresh_windows();
}

/// Applies font and text size preferences across every window and component theme.
pub fn apply_fonts(fonts: &overlook_core::FontPrefs, cx: &mut App) {
    cx.set_global(ActiveFonts(fonts.clone()));
    if let Some(resolved) = cx.try_global::<Palette>().map(|p| p.resolved) {
        apply(resolved, cx);
    }
}

pub fn system_appearance(appearance: WindowAppearance) -> SystemAppearance {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => SystemAppearance::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => SystemAppearance::Light,
    }
}

/// Resolves and applies the stored preference against the current system appearance.
/// Follow system uses the desktop theme's colors when they can be read (custom Overlook
/// `colors.toml`, Omarchy `colors.toml`, or Noctalia `colors.json`), and the desktop's
/// light/dark appearance otherwise. The colors are re-read on every call (at launch, on an
/// appearance change, when the file changes, or on `overlook --reload-theme`); a changed
/// desktop theme is applied, an unchanged one is not.
pub fn apply_preference(pref: AppearancePreference, system: SystemAppearance, cx: &mut App) -> ResolvedTheme {
    let desktop_changed = refresh_desktop_colors(system);
    let resolved = match (pref, desktop_theme()) {
        (AppearancePreference::FollowSystem, Some(desktop)) => desktop,
        _ => pref.resolve(system),
    };
    let current = cx.try_global::<Palette>().map(|p| p.resolved);
    let desktop_in_use = matches!(resolved, ResolvedTheme::SystemLight | ResolvedTheme::SystemDark);
    if current != Some(resolved) || (desktop_in_use && desktop_changed) {
        apply(resolved, cx);
    }
    resolved
}

// ------------------------------------------------------------- desktop theme

struct DesktopState {
    path: std::path::PathBuf,
    source: String,
    system: SystemAppearance,
    name: Option<String>,
    palette: Palette,
}

/// The active desktop theme's palette, source metadata, and display name.
static DESKTOP: std::sync::RwLock<Option<DesktopState>> = std::sync::RwLock::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThemeSourceKind {
    OverlookToml,
    OmarchyToml,
    NoctaliaJson,
}

/// Omarchy's current theme: `~/.local/state/omarchy/current/theme` (older releases kept it
/// under `~/.config/omarchy/current/theme`).
fn omarchy_theme_dirs() -> Vec<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let state = std::env::var_os("XDG_STATE_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".local/state")));
    let config = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".config")));
    [state, config].into_iter().flatten().map(|base| base.join("omarchy/current/theme")).collect()
}

/// Candidate desktop theme files in priority order:
/// 1. Overlook's own `colors.toml` (target for Matugen, Noctalia templates, or manual themes).
/// 2. Omarchy's active `colors.toml`.
/// 3. Noctalia's `colors.json` in config, cache, or state directories.
fn desktop_theme_candidates() -> Vec<(ThemeSourceKind, std::path::PathBuf)> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".config")));
    let cache = std::env::var_os("XDG_CACHE_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".cache")));
    let state = std::env::var_os("XDG_STATE_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".local/state")));

    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("OVERLOOK_CONFIG_DIR").filter(|v| !v.is_empty()).map(std::path::PathBuf::from) {
        out.push((ThemeSourceKind::OverlookToml, dir.join("colors.toml")));
    } else if let Some(base) = &config {
        out.push((ThemeSourceKind::OverlookToml, base.join("overlook/colors.toml")));
    }
    for dir in omarchy_theme_dirs() {
        out.push((ThemeSourceKind::OmarchyToml, dir.join("colors.toml")));
    }
    for base in [config, cache, state].into_iter().flatten() {
        out.push((ThemeSourceKind::NoctaliaJson, base.join("noctalia/colors.json")));
    }
    out
}

/// Cheap metadata snapshot of candidate desktop theme files for live-reload checks.
pub(crate) fn desktop_theme_stamp() -> Vec<Option<(u64, Option<std::time::SystemTime>)>> {
    desktop_theme_candidates()
        .into_iter()
        .map(|(_, path)| {
            std::fs::metadata(&path)
                .ok()
                .map(|m| (m.len(), m.modified().ok()))
        })
        .collect()
}

/// Marks the hook as Overlook's, so it is only ever rewritten by Overlook.
const HOOK_MARKER: &str = "# Installed by Overlook";

/// Installs `~/.config/omarchy/hooks/theme-set.d/overlook`, which Omarchy runs after every
/// theme switch, so a running Overlook following the system picks the new colors up at once.
/// Only on Omarchy (the hooks folder exists). The hook prefers `overlook` on PATH and falls
/// back to this executable; an existing hook is rewritten only when it is Overlook's and its
/// fallback no longer exists, so a development build and the installed one never take turns.
pub fn install_omarchy_hook() {
    let Some(config) = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))) else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    install_hook_in(&config, &exe);
}

fn install_hook_in(config: &std::path::Path, exe: &std::path::Path) {
    let hooks = config.join("omarchy/hooks");
    if !hooks.is_dir() {
        return;
    }
    let path = hooks.join("theme-set.d/overlook");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let fallback_alive = existing.lines().find_map(|l| l.strip_prefix("fallback=")).is_some_and(|f| std::path::Path::new(f.trim_matches('\'')).is_file());
        if !existing.starts_with(&format!("#!/bin/bash\n{HOOK_MARKER}")) || fallback_alive {
            return;
        }
    }
    let script = format!(
        "#!/bin/bash\n{HOOK_MARKER}: a running Overlook re-reads the Omarchy theme colors.\n\
fallback='{}'\n\
if command -v overlook >/dev/null; then\n  overlook --reload-theme\nelif [[ -x $fallback ]]; then\n  \"$fallback\" --reload-theme\nfi\nexit 0\n",
        exe.display()
    );
    let written = std::fs::create_dir_all(path.parent().expect("hook folder")).and_then(|_| std::fs::write(&path, script));
    match written {
        Ok(()) => tracing::info!("installed the Omarchy theme hook at {}", path.display()),
        Err(e) => tracing::warn!("could not install the Omarchy theme hook: {e}"),
    }
}

/// Re-reads the desktop colors; true when they changed since the last read.
fn refresh_desktop_colors(system: SystemAppearance) -> bool {
    let found = desktop_theme_candidates()
        .into_iter()
        .find_map(|(kind, path)| std::fs::read_to_string(&path).ok().map(|source| (kind, path, source)));
    let Ok(mut slot) = DESKTOP.write() else { return false };
    let Some((kind, path, source)) = found else {
        let had = slot.is_some();
        *slot = None;
        return had;
    };
    if slot
        .as_ref()
        .is_some_and(|s| s.path == path && s.source == source && s.system == system)
    {
        return false;
    }
    let parsed = match kind {
        ThemeSourceKind::OverlookToml => parse_toml_theme(&source)
            .map(|(palette, name)| (palette, name.or_else(|| Some("Custom".to_owned())))),
        ThemeSourceKind::OmarchyToml => parse_toml_theme(&source)
            .map(|(palette, name)| (palette, omarchy_theme_name(&path).or(name))),
        ThemeSourceKind::NoctaliaJson => parse_noctalia_theme(&source, system)
            .map(|(palette, name)| (palette, name.or_else(|| Some("Noctalia".to_owned())))),
    };
    *slot = parsed.map(|(palette, name)| DesktopState { path, source, system, name, palette });
    true
}

/// The desktop theme to use for Follow system, when its colors were readable.
pub fn desktop_theme() -> Option<ResolvedTheme> {
    DESKTOP.read().ok().and_then(|d| d.as_ref().map(|s| s.palette.resolved))
}

/// The active desktop theme's display name for menus (cached when colors are refreshed).
pub fn desktop_theme_name() -> Option<String> {
    DESKTOP.read().ok().and_then(|d| d.as_ref().and_then(|s| s.name.clone()))
}

fn omarchy_theme_name(colors_path: &std::path::Path) -> Option<String> {
    let name = std::fs::read_to_string(colors_path.parent()?.with_file_name("theme.name")).ok()?;
    let words: Vec<String> = name.trim().split(['-', '_', ' ']).filter(|w| !w.is_empty()).map(overlook_core::text::capitalize).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

fn parse_hex(value: &str) -> Option<Hsla> {
    let hex = value.trim().trim_start_matches('#');
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = match hex.len() {
        6 | 8 => u32::from_str_radix(hex.get(..6)?, 16).ok()?,
        3 | 4 => {
            let mut bytes = hex.bytes();
            let expand = |b: u8| (b as char).to_digit(16).map(|d| (d << 4) | d);
            let r = expand(bytes.next()?)?;
            let g = expand(bytes.next()?)?;
            let b = expand(bytes.next()?)?;
            (r << 16) | (g << 8) | b
        }
        _ => return None,
    };
    Some(c(rgb))
}

pub(crate) fn relative_luminance(color: Hsla) -> f32 {
    let rgba = Rgba::from(color);
    let channel = |v: f32| if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
}

fn contrast(a: Hsla, b: Hsla) -> f32 {
    let (a, b) = (relative_luminance(a), relative_luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(crate) fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (Rgba::from(a), Rgba::from(b));
    Rgba { r: a.r + (b.r - a.r) * t, g: a.g + (b.g - a.g) * t, b: a.b + (b.b - a.b) * t, a: 1. }.into()
}

/// `color`, moved toward `toward` just far enough to reach `ratio` against `background`.
fn readable(color: Hsla, background: Hsla, toward: Hsla, ratio: f32) -> Hsla {
    (0..=20).map(|step| mix(color, toward, step as f32 / 20.)).find(|c| contrast(*c, background) >= ratio).unwrap_or(toward)
}

struct DesktopColorInput {
    mode: Option<bool>,
    surface: Hsla,
    foreground: Hsla,
    accent: Hsla,
    on_accent: Option<Hsla>,
    frame: Option<Hsla>,
    raised: Option<Hsla>,
    selection: Option<Hsla>,
    bright_foreground: Option<Hsla>,
    muted_foreground: Option<Hsla>,
    divider: Option<Hsla>,
    success: Option<Hsla>,
    warning: Option<Hsla>,
    error: Option<Hsla>,
    brand_accent: Option<Hsla>,
    label_plum: Option<Hsla>,
    label_amber: Option<Hsla>,
}

fn build_desktop_palette(input: DesktopColorInput) -> Palette {
    let surface = input.surface;
    let foreground = input.foreground;
    let accent = input.accent;
    let dark = input.mode.unwrap_or_else(|| relative_luminance(surface) < relative_luminance(foreground));
    let base = if dark { Palette::dark() } else { Palette::light() };
    let (white, black) = (c(0xFFFFFF), c(0x000000));
    let ink = if dark { white } else { black };
    let frame = input.frame.unwrap_or_else(|| shade(surface, 0.12));
    let raised = input.raised.unwrap_or_else(|| mix(surface, foreground, 0.06));
    let selection = input.selection.filter(|s| contrast(*s, surface) > 1.1).unwrap_or_else(|| mix(surface, accent, 0.25));
    let selection_text = readable(input.bright_foreground.unwrap_or(foreground), selection, ink, 4.5);
    let on_action = input
        .on_accent
        .filter(|on| contrast(*on, accent) >= 4.5)
        .unwrap_or_else(|| {
            let (surface_c, white_c) = (contrast(accent, surface), contrast(accent, white));
            if surface_c >= white_c && surface_c >= 4.5 {
                surface
            } else if white_c >= 4.5 {
                white
            } else {
                [surface, white, foreground, black]
                    .into_iter()
                    .max_by(|a, b| contrast(accent, *a).total_cmp(&contrast(accent, *b)))
                    .unwrap_or(ink)
            }
        });
    let tone = |color: Option<Hsla>, fallback: Hsla| readable(color.unwrap_or(fallback), surface, ink, 4.5);
    let foreground = readable(foreground, surface, ink, 4.5);
    let muted_source = input.muted_foreground.unwrap_or_else(|| mix(foreground, surface, 0.4));
    let muted = readable(muted_source, surface, foreground, 4.5);
    let accent_text = readable(accent, surface, ink, 4.5);
    Palette {
        resolved: if dark { ResolvedTheme::SystemDark } else { ResolvedTheme::SystemLight },
        background: frame,
        surface,
        sidebar: frame,
        foreground,
        muted,
        divider: input.divider.unwrap_or_else(|| mix(surface, foreground, 0.18)),
        control_border: readable(muted_source, surface, foreground, 3.0),
        hover: raised,
        accent: accent_text,
        action: accent,
        on_action,
        selection,
        selection_text,
        focus: accent,
        success: tone(input.success, base.success),
        warning: tone(input.warning, base.warning),
        error: tone(input.error, base.error),
        brand_accent: input.brand_accent.unwrap_or(base.brand_accent),
        avatar: selection,
        avatar_ink: selection_text,
        chip: raised,
        label_slate: accent_text,
        label_plum: tone(input.label_plum, base.label_plum),
        label_amber: tone(input.label_amber, base.label_amber),
    }
}

/// A palette from Omarchy's or a custom `colors.toml` (`key = "#rrggbb"` lines).
/// Accepts both Omarchy and Material/Matugen/Noctalia key names.
fn parse_toml_theme(source: &str) -> Option<(Palette, Option<String>)> {
    let mut values = std::collections::HashMap::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else { continue };
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(value);
        values.insert(key.trim().to_owned(), unquoted.to_owned());
    }
    let get = |keys: &[&str]| keys.iter().find_map(|k| values.get(*k).and_then(|v| parse_hex(v)));
    let surface = get(&["background", "surface"])?;
    let foreground = get(&["foreground", "on_surface", "on_background"])?;
    let accent = get(&["accent", "primary", "blue"])?;
    let mode = match values.get("mode").map(String::as_str) {
        Some("dark") => Some(true),
        Some("light") => Some(false),
        _ => None,
    };
    let name = values
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let palette = build_desktop_palette(DesktopColorInput {
        mode,
        surface,
        foreground,
        accent,
        on_accent: get(&["on_accent", "on_primary"]),
        frame: get(&["dark_background", "surface_container_lowest", "surface_dim"]),
        raised: get(&["lighter_background", "surface_variant", "surface_container", "surface_container_high"]),
        selection: get(&["selection", "primary_container", "selection_background"]),
        bright_foreground: get(&["bright_foreground", "on_primary_container"]),
        muted_foreground: get(&["dark_foreground", "on_surface_variant"]),
        divider: get(&["muted", "outline_variant", "outline"]),
        success: get(&["green", "success"]),
        warning: get(&["yellow", "warning", "secondary"]),
        error: get(&["red", "error"]),
        brand_accent: get(&["orange", "tertiary", "yellow"]),
        label_plum: get(&["magenta", "tertiary"]),
        label_amber: get(&["yellow", "secondary"]),
    });
    Some((palette, name))
}

#[cfg(test)]
fn desktop_palette(source: &str) -> Option<Palette> {
    parse_toml_theme(source).map(|(palette, _)| palette)
}

/// Parses either flat Noctalia v4 `colors.json` (`mSurface`, `mOnSurface`, `mPrimary`, ...)
/// or nested Noctalia v5 palette JSON (`{ "dark": { ... }, "light": { ... } }`).
fn parse_noctalia_theme(source: &str, system: SystemAppearance) -> Option<(Palette, Option<String>)> {
    let root: serde_json::Value = serde_json::from_str(source).ok()?;
    let root_obj = root.as_object()?;
    let name = root_obj
        .get("name")
        .or_else(|| root_obj.get("base"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let dark_obj = root_obj.get("dark").and_then(|v| v.as_object());
    let light_obj = root_obj.get("light").and_then(|v| v.as_object());
    let (obj, mode) = match (dark_obj, light_obj) {
        (Some(d), Some(l)) => {
            if system == SystemAppearance::Light {
                (l, Some(false))
            } else {
                (d, Some(true))
            }
        }
        (Some(d), None) => (d, Some(true)),
        (None, Some(l)) => (l, Some(false)),
        (None, None) => {
            let mode = match root_obj.get("mode").and_then(|v| v.as_str()) {
                Some("dark") => Some(true),
                Some("light") => Some(false),
                _ => None,
            };
            (root_obj, mode)
        }
    };
    let pick = |keys: &[&str]| keys.iter().find_map(|k| obj.get(*k).and_then(|v| v.as_str()).and_then(parse_hex));
    let pick_terminal = |key: &str| {
        obj.get("terminal")
            .and_then(|t| t.get("normal"))
            .and_then(|n| n.get(key))
            .and_then(|v| v.as_str())
            .and_then(parse_hex)
    };
    let surface = pick(&["mSurface", "surface", "background"])?;
    let foreground = pick(&["mOnSurface", "on_surface", "on_background", "foreground"])?;
    let accent = pick(&["mPrimary", "primary", "accent"])?;
    let palette = build_desktop_palette(DesktopColorInput {
        mode,
        surface,
        foreground,
        accent,
        on_accent: pick(&["mOnPrimary", "on_primary"]),
        frame: pick(&["mSurfaceContainerLowest", "surface_container_lowest", "mSurfaceDim", "surface_dim"]),
        raised: pick(&["mSurfaceVariant", "surface_variant", "mSurfaceContainer", "surface_container"]),
        selection: pick(&["mPrimaryContainer", "primary_container"]),
        bright_foreground: pick(&["mOnPrimaryContainer", "on_primary_container", "mOnSurface", "on_surface"]),
        muted_foreground: pick(&["mOnSurfaceVariant", "on_surface_variant"]),
        divider: pick(&["mOutlineVariant", "outline_variant", "mOutline", "outline"]),
        success: pick_terminal("green").or_else(|| pick(&["green", "success"])),
        warning: pick_terminal("yellow").or_else(|| pick(&["yellow", "warning", "mSecondary", "secondary"])),
        error: pick(&["mError", "error"]).or_else(|| pick_terminal("red")),
        brand_accent: pick(&["mTertiary", "tertiary", "mSecondary", "secondary"]),
        label_plum: pick_terminal("magenta").or_else(|| pick(&["mTertiary", "tertiary"])),
        label_amber: pick_terminal("yellow").or_else(|| pick(&["mSecondary", "secondary"])),
    });
    Some((palette, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_bodies_follow_the_theme_unless_light_paper_is_chosen() {
        let light = Palette::for_theme(ResolvedTheme::Light);
        let dark = Palette::for_theme(ResolvedTheme::Dark);
        let on_light = light.email_body_appearance(true);
        assert_eq!((on_light.dark, on_light.paper, on_light.ink), (false, EMAIL_PAPER, EMAIL_INK));
        let on_dark = dark.email_body_appearance(true);
        assert!(on_dark.dark);
        assert_eq!(on_dark.paper, color_rgb(dark.message_surface()));
        assert_eq!(on_dark.ink, color_rgb(dark.foreground));
        assert_ne!(on_light, on_dark);
        assert_eq!(on_dark.dark_paper(), Some(on_dark.paper));
        assert_eq!(dark.email_body_appearance(false), on_light);
    }

    fn luminance(color: Hsla) -> f32 {
        let c = Rgba::from(color);
        let linear = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    }

    #[test]
    fn all_themes_have_readable_text_and_matching_component_tokens() {
        for pref in AppearancePreference::ALL {
            let theme = pref.resolve(SystemAppearance::Light);
            let p = Palette::for_theme(theme);
            assert_eq!(p.resolved, theme);
            for (fg, bg) in [
                (p.foreground, p.background), (p.foreground, p.surface),
                (p.foreground, p.sidebar), (p.muted, p.surface),
                (p.foreground, p.message_surface()), (p.muted, p.message_surface()),
                (p.foreground, p.list_surface()), (p.muted, p.list_surface()),
                (p.foreground, p.list_unread()), (p.accent, p.list_unread()),
                (p.muted, p.sidebar), (p.selection_text, p.selection),
                (p.on_action, p.action), (p.avatar_ink, p.avatar),
            ] {
                let (a, b) = (luminance(fg), luminance(bg));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= 4.5, "{theme:?}: contrast {ratio}");
            }
            let colors = component_colors(theme);
            for (key, color) in [
                ("background", p.background), ("foreground", p.foreground),
                ("popover.background", p.surface), ("sidebar.background", p.navigation_palette().sidebar),
                ("primary.background", p.action), ("accent.background", p.selection),
                ("accent.foreground", p.selection_text), ("ring", p.focus),
            ] {
                assert_eq!(colors[key].as_str(), Some(color_hex(color).as_str()), "{theme:?}: {key}");
            }
            let _ = component_theme(theme, &overlook_core::FontPrefs::default());
        }
    }

    const TOKYO_NIGHT: &str = r##"mode = "dark"
accent = "#7aa2f7"
selection = "#292e42"
muted = "#414868"
background = "#1a1b26"
dark_background = "#13141c"
lighter_background = "#24283b"
foreground = "#a9b1d6"
dark_foreground = "#565f89"
bright_foreground = "#c0caf5"
red = "#f7768e"
yellow = "#e0af68"
green = "#9ece6a"
magenta = "#ad8ee6"
"##;

    #[test]
    fn desktop_colors_become_a_readable_palette() {
        let p = desktop_palette(TOKYO_NIGHT).expect("palette");
        assert_eq!(p.resolved, ResolvedTheme::SystemDark);
        assert_eq!(color_hex(p.surface), "#1A1B26");
        assert_eq!(color_hex(p.action), "#7AA2F7");
        for (fg, bg) in [
            (p.foreground, p.surface), (p.muted, p.surface), (p.accent, p.surface),
            (p.selection_text, p.selection), (p.error, p.surface), (p.success, p.surface),
        ] {
            assert!(contrast(fg, bg) >= 4.5, "contrast {}", contrast(fg, bg));
        }
        // A light theme with only the required keys still works, by luminance.
        let light = desktop_palette("background = \"#fafafa\"\nforeground = \"#333333\"\naccent = \"#0055aa\"").expect("light palette");
        assert_eq!(light.resolved, ResolvedTheme::SystemLight);
        assert!(desktop_palette("background = \"#000000\"").is_none(), "foreground and accent are required");
    }

    #[test]
    fn desktop_dark_theme_rewrites_every_built_in_dark_color() {
        let p = desktop_palette(TOKYO_NIGHT).unwrap();
        *DESKTOP.write().unwrap() = Some(DesktopState {
            path: std::path::PathBuf::from("colors.toml"),
            source: TOKYO_NIGHT.to_owned(),
            system: SystemAppearance::Dark,
            name: Some("Tokyo Night".to_owned()),
            palette: p,
        });
        let colors = component_colors(ResolvedTheme::SystemDark);
        assert_eq!(colors["background"].as_str(), Some("#13141C"));
        assert_eq!(colors["popover.background"].as_str(), Some("#1A1B26"));
        assert_eq!(colors["switch.background"].as_str(), Some(color_hex(p.muted).as_str()), "an off switch is grey");
        let dark: serde_json::Value = serde_json::from_str(DARK_JSON).unwrap();
        let built_in: std::collections::HashSet<&str> = dark.as_object().unwrap().values().filter_map(|v| v.as_str()).filter(|v| v.len() == 7).collect();
        for (key, value) in colors.as_object().unwrap() {
            let value = value.as_str().unwrap();
            assert!(!built_in.contains(value) || dark[key].as_str() != Some(value), "{key} kept the built-in {value}");
        }
        let _ = component_theme(ResolvedTheme::SystemDark, &overlook_core::FontPrefs::default());
    }

    #[test]
    fn noctalia_json_and_material_toml_produce_readable_palettes() {
        let assert_readable = |p: &Palette| {
            for (fg, bg) in [
                (p.foreground, p.surface),
                (p.muted, p.surface),
                (p.accent, p.surface),
                (p.selection_text, p.selection),
                (p.on_action, p.action),
                (p.error, p.surface),
                (p.success, p.surface),
            ] {
                assert!(contrast(fg, bg) >= 4.5, "contrast {} for {:?}", contrast(fg, bg), p.resolved);
            }
        };

        let flat_v4 = r##"{
            "mPrimary": "#89b4fa",
            "mOnPrimary": "#11111b",
            "mSurface": "#1e1e2e",
            "mOnSurface": "#cdd6f4",
            "mSurfaceVariant": "#313244",
            "mOnSurfaceVariant": "#a6adc8",
            "mOutline": "#45475a",
            "mError": "#f38ba8"
        }"##;
        let (p_v4, _) = parse_noctalia_theme(flat_v4, SystemAppearance::Dark).expect("v4 palette");
        assert_eq!(p_v4.resolved, ResolvedTheme::SystemDark);
        assert_eq!(color_hex(p_v4.surface), "#1E1E2E");
        assert_eq!(color_hex(p_v4.action), "#89B4FA");
        assert_readable(&p_v4);

        let nested_v5 = r##"{
            "version": 2,
            "base": "Gruvbox",
            "dark": {
                "primary": "#a9b665",
                "on_primary": "#282828",
                "secondary": "#d8a657",
                "tertiary": "#7db2ba",
                "error": "#ea6962",
                "surface": "#282828",
                "on_surface": "#d4be98",
                "surface_variant": "#32302f",
                "on_surface_variant": "#a89984",
                "outline": "#504945"
            },
            "light": {
                "primary": "#607b3c",
                "on_primary": "#fbf1c7",
                "secondary": "#b47109",
                "tertiary": "#367d87",
                "error": "#9d0006",
                "surface": "#fbf1c7",
                "on_surface": "#3c3836",
                "surface_variant": "#ebdbb2",
                "on_surface_variant": "#665c54",
                "outline": "#bdae93"
            }
        }"##;
        let (p_dark, name) = parse_noctalia_theme(nested_v5, SystemAppearance::Dark).expect("v5 dark");
        assert_eq!(name.as_deref(), Some("Gruvbox"));
        assert_eq!(p_dark.resolved, ResolvedTheme::SystemDark);
        assert_readable(&p_dark);

        let (p_light, _) = parse_noctalia_theme(nested_v5, SystemAppearance::Light).expect("v5 light");
        assert_eq!(p_light.resolved, ResolvedTheme::SystemLight);
        assert_readable(&p_light);

        let material_toml = r##"
# Generated from wallpaper
name = 'Wallpaper'
surface = '#141218ff'
on_surface = '#e6e0e9'
primary = '#d0bcff'
on_primary = '#381e72'
surface_variant = '#211f26'
on_surface_variant = '#cac4d0'
outline_variant = '#49454f'
"##;
        let (p_toml, toml_name) = parse_toml_theme(material_toml).expect("material toml");
        assert_eq!(toml_name.as_deref(), Some("Wallpaper"));
        assert_eq!(p_toml.resolved, ResolvedTheme::SystemDark);
        assert_eq!(color_hex(p_toml.surface), "#141218");
        assert_readable(&p_toml);
    }

    #[test]
    fn component_theme_projects_font_preferences() {
        let fonts = overlook_core::FontPrefs {
            ui_family: Some("Georgia".into()),
            ui_size: 17,
            mono_family: Some("JetBrains Mono".into()),
            mono_size: 15,
            ..Default::default()
        };
        let cfg = component_theme(ResolvedTheme::Light, &fonts);
        assert_eq!(cfg.font_family.as_deref(), Some("Georgia"));
        assert_eq!(cfg.font_size, Some(17.));
        assert_eq!(cfg.mono_font_family.as_deref(), Some("JetBrains Mono"));
        assert_eq!(cfg.mono_font_size, Some(15.));
    }

    #[test]
    fn built_in_dark_turns_switches_grey_when_off() {
        assert_eq!(component_colors(ResolvedTheme::Dark)["switch.background"].as_str(), Some(color_hex(Palette::dark().muted).as_str()));
    }

    #[test]
    fn omarchy_hook_is_installed_once_and_runs_the_fallback() {
        let dir = std::env::temp_dir().join(format!("overlook-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        install_hook_in(&dir, std::path::Path::new("/bin/true"));
        assert!(!dir.join("omarchy").exists(), "nothing is written without Omarchy");
        std::fs::create_dir_all(dir.join("omarchy/hooks")).unwrap();
        // A fallback that echoes its argument stands in for the binary.
        let fake = dir.join("fake-overlook");
        std::fs::write(&fake, "#!/bin/bash\necho \"called $1\"\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        install_hook_in(&dir, &fake);
        let hook = dir.join("omarchy/hooks/theme-set.d/overlook");
        // Never find an installed Overlook: older versions treat --reload-theme as an
        // ordinary launch, which would open the real profile and leave this test waiting.
        let out = std::process::Command::new("/bin/bash").arg(&hook).env("PATH", &dir).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "called --reload-theme");
        // A second build does not take the hook over while the first one's binary exists.
        install_hook_in(&dir, std::path::Path::new("/somewhere/else/overlook"));
        assert!(std::fs::read_to_string(&hook).unwrap().contains(&fake.display().to_string()));
        // A user's own hook of that name is never replaced.
        std::fs::write(&hook, "#!/bin/bash\necho mine\n").unwrap();
        install_hook_in(&dir, &fake);
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/bash\necho mine\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn email_body_follows_dark_themes_only_when_enabled() {
        let fonts = overlook_core::FontPrefs::default();
        for source in ["<p>Fictional message</p>", "<body bgcolor='#203040' text='#fafafa'><p>Authored colors</p></body>"] {
            let expected = overlook_core::browser::prepare_document_with_colors(source, EMAIL_PAPER, EMAIL_INK);
            for pref in AppearancePreference::ALL {
                for system in [SystemAppearance::Light, SystemAppearance::Dark] {
                    let palette = Palette::for_theme(pref.resolve(system));
                    let light = palette.email_body_appearance(false);
                    assert!(!light.dark);
                    assert_eq!(light.prepare_document(source, &fonts), expected, "{pref:?}, {system:?}");
                    let following = palette.email_body_appearance(true);
                    assert_eq!(following.dark, palette.is_dark());
                    if following.dark {
                        assert_eq!(following.paper, color_rgb(palette.message_surface()));
                        assert_eq!(following.ink, color_rgb(palette.foreground));
                    } else {
                        assert_eq!(following, light);
                    }
                }
            }
        }
    }

    #[test]
    fn message_center_is_white_except_in_dark_mode() {
        for pref in AppearancePreference::ALL {
            for system in [SystemAppearance::Light, SystemAppearance::Dark, SystemAppearance::Unknown] {
                let p = Palette::for_theme(pref.resolve(system));
                let expected = if p.is_dark() { p.surface } else { c(0xFFFFFF) };
                assert_eq!(p.message_surface(), expected, "{pref:?}, {system:?}");
            }
        }
    }

    #[test]
    fn alexander_has_soft_blue_navigation_washed_out_selection_and_amber_edge() {
        let p = Palette::for_theme(ResolvedTheme::Alexander);
        assert_eq!(p.surface, c(0xFFFFFF));
        assert_eq!(p.action, c(0x1F57A5));
        assert_eq!(p.chip, p.hover);
        assert_eq!(p.selection, c(0xE0EAF0));
        assert_eq!(p.avatar, c(0xDDE0E4));
        assert_eq!(p.brand_accent, c(0xFF9F0A));
        assert_eq!(p.message_accent(), c(0xFF9F0A));
        assert_eq!(p.label_amber, c(0xFF9F0A));
        assert_eq!(p.focus, p.action, "Keep keyboard focus legible on white surfaces");
        let nav = p.navigation_palette();
        assert_eq!(nav.sidebar, c(0x1F343F));
        for (fg, bg) in [
            (nav.foreground, nav.sidebar), (nav.muted, nav.sidebar),
            (nav.foreground, nav.hover), (nav.accent, nav.selection),
            (nav.muted, nav.hover), (nav.success, nav.sidebar),
            (nav.warning, nav.sidebar), (nav.error, nav.sidebar),
        ] {
            let (a, b) = (luminance(fg), luminance(bg));
            let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
            assert!(ratio >= 4.5, "Alexander navigation: {} on {} has contrast {ratio}", color_hex(fg), color_hex(bg));
        }
        for (fg, bg) in [(p.foreground, p.chip), (p.foreground, p.brand_accent), (p.focus, p.surface)] {
            let (a, b) = (luminance(fg), luminance(bg));
            assert!((a.max(b) + 0.05) / (a.min(b) + 0.05) >= 3.0);
        }
    }

    #[test]
    fn dark_frames_the_window_and_lifts_unread_rows() {
        let dark = Palette::for_theme(ResolvedTheme::Dark);
        assert_eq!(dark.chrome(), dark.background, "the title bar and rail sit on the frame");
        assert!(luminance(dark.list_unread()) > luminance(dark.list_surface()), "unread rows lift above the list");
        assert!(luminance(dark.list_unread()) < luminance(dark.selection), "and stay below the selection");
        for theme in [ResolvedTheme::Light, ResolvedTheme::Alexander, ResolvedTheme::White] {
            let p = Palette::for_theme(theme);
            assert_eq!(p.chrome(), p.surface, "{theme:?}");
            assert!(luminance(p.list_unread()) <= luminance(p.list_surface()), "{theme:?}: unread rows sit darker");
        }
    }

    #[test]
    fn avatar_tints_are_stable_readable_and_gray_on_alexander() {
        for theme in [ResolvedTheme::Light, ResolvedTheme::Dark, ResolvedTheme::Blue, ResolvedTheme::Pink] {
            let p = Palette::for_theme(theme);
            // The same person gets the same tint whatever the case of their address.
            assert_eq!(p.avatar_tint("Maya@Northstar.example"), p.avatar_tint("maya@northstar.example"));
            let mut fills = std::collections::HashSet::new();
            for email in ["maya@northstar.example", "alex@studio.example", "daniel@studio.example", "sophie@example.com", "read@discovery.example", "orders@supply.example"] {
                let (fill, ink) = p.avatar_tint(email);
                let (a, b) = (luminance(fill), luminance(ink));
                assert!((a.max(b) + 0.05) / (a.min(b) + 0.05) >= 4.5, "{theme:?}: {email}");
                fills.insert(color_hex(fill));
            }
            assert!(fills.len() > 1, "{theme:?}: people get different tints");
        }
        let alexander = Palette::for_theme(ResolvedTheme::Alexander);
        assert_eq!(alexander.avatar_tint("maya@northstar.example"), (alexander.avatar, alexander.avatar_ink));
    }

    #[test]
    fn file_badges_warn_before_they_decorate() {
        let p = Palette::for_theme(ResolvedTheme::Light);
        assert_eq!(p.file_badge("setup.exe").1, p.error);
        assert_eq!(p.file_badge("archive.zip").1, p.warning);
        assert_ne!(p.file_badge("Brief.pdf"), p.file_badge("Payouts.xlsx"));
        assert_eq!(p.file_badge("notes.txt"), (p.chip, p.muted));
    }

    #[test]
    fn colorways_are_distinct() {
        let themes = [ResolvedTheme::Gray, ResolvedTheme::Blue, ResolvedTheme::White, ResolvedTheme::Alexander, ResolvedTheme::Pink];
        for (i, theme) in themes.iter().enumerate() {
            for other in &themes[i + 1..] {
                assert_ne!(component_colors(*theme), component_colors(*other));
            }
        }
    }
}
