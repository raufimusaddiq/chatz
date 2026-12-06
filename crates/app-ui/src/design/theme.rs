//! T-37: design tokens — one source of truth for the app's look.
//!
//! Built on rune-kit's token set (`Kit`, derived from the neutral `rune::tok`
//! themes) and extended with only what ChatMux owns: the preference law, the
//! semantic roles the kit lacks (bubbles, badge, brand colours), the missing
//! spacing steps and the contrast audit. Radius, type, elevation and motion
//! are the kit's (`Kit::radius`, `Kit::ty`, `Kit::elevation`, `Kit::motion`)
//! and are never duplicated here. See docs/design/theme-tokens.md.

use chat_core::{Platform, ThemePreference};
use rune::{Color, oklch, tok};
use rune_kit::{Kit, PaletteFocus, PaletteSeed};

/// Resolves a stored preference against the OS theme: an explicit choice
/// wins; `System` equals the OS theme, which Rune keeps live. Mirrors
/// `theme_dark` in `spec/LAWS.bend`.
///
/// LAW: theme_preference_precedence
/// LAW: theme_preference_dark_precedence
/// LAW: theme_preference_system_follows_os
pub fn theme_dark(preference: ThemePreference, system_dark: bool) -> bool {
    match preference {
        ThemePreference::System => system_dark,
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
    }
}

/// The app's kit: rune-kit's derivation seeded with Rune's neutral theme,
/// plus the OS accent (`cx.accent()`, live on macOS) as accent and focus ring
/// — the kit's own neutral choice (tokens/neutral.rs:60), at full strength so
/// the ring clears 3:1 on both appearances.
pub fn kit(dark: bool, accent: Color) -> Kit {
    let base = tok::theme(dark);
    Kit::from_palette_focus(
        PaletteSeed {
            bg: base.bg,
            fg: base.text,
            accent,
        },
        PaletteFocus::Custom(accent),
    )
}

/// ChatMux's semantic roles on top of a kit. Each value is a kit token or a
/// documented extension of one (docs/design/theme-tokens.md).
#[derive(Clone, Copy, Debug)]
pub struct Roles {
    pub bg: Color,
    pub surface1: Color,
    pub surface2: Color,
    pub surface3: Color,
    pub border: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub accent_fill: Color,
    pub accent_link: Color,
    pub success: Color,
    pub warn: Color,
    pub warn_bg: Color,
    pub danger: Color,
    pub danger_bg: Color,
    pub bubble_in: Color,
    pub bubble_out: Color,
    pub badge: Color,
    pub focus_ring: Color,
}

impl Roles {
    /// Maps the kit onto the roles; the three additions (bubbles, badge,
    /// status inks) are the only values the kit does not already carry.
    pub fn of(kit: &Kit) -> Roles {
        let c = &kit.c;
        // The kit's status inks miss 4.5:1 on light; re-pick the lightness.
        let status = |hue: f32| oklch(if kit.dark { 0.75 } else { 0.42 }, 0.14, hue);
        let warn = status(80.0);
        let danger = status(25.0);
        let surface1 = c.layer_01;
        // Callout washes: dark tints the status ink over surface 1; light
        // tints from white toward a vivid hue (mixing toward the dark ink
        // desaturates to grey), so a warning card reads as amber and an error
        // as red (T-34's callouts).
        let wash = |hue: f32| Color::WHITE.mix(oklch(0.95, 0.13, hue), 0.35);
        let warn_bg = if kit.dark {
            surface1.mix(warn, 0.08)
        } else {
            wash(80.0)
        };
        let danger_bg = if kit.dark {
            surface1.mix(danger, 0.08)
        } else {
            wash(25.0)
        };
        let fill = accent_fill(c.bg_accent);
        // The bright accent as link and ring only where it clears 3:1 on bg;
        // the fill carries it otherwise (a yellow OS accent fails on light).
        let accent_link = if contrast(c.bg_accent, c.page) >= 3.0 {
            c.bg_accent
        } else {
            fill
        };
        Roles {
            bg: c.page,
            surface1,
            surface2: c.layer_02,
            surface3: c.layer_03,
            border: c.border_base,
            text_primary: c.text_base,
            text_secondary: c.text_muted.mix(c.text_base, 0.45),
            // The kit's muted clears 4.5:1 over the seed bg but not over the
            // derived surfaces; a third of the way to base closes the gap.
            text_muted: c.text_muted.mix(c.text_base, 0.3),
            accent: c.bg_accent,
            accent_text: Color::WHITE,
            accent_fill: fill,
            accent_link,
            success: status(150.0),
            warn,
            warn_bg,
            danger,
            danger_bg,
            bubble_in: c.layer_02,
            bubble_out: fill,
            badge: fill,
            focus_ring: accent_link,
        }
    }
}

/// The readable ink on `accent`: whichever of black/white wins (WCAG 2.1;
/// 0.179 is the luminance where their ratios cross).
pub fn on_accent(accent: Color) -> Color {
    if accent.luminance() > 0.179 {
        Color::BLACK
    } else {
        Color::WHITE
    }
}

/// The colour as drawn: the hex round-trip is 8-bit, so the pixel is this
/// colour, not the float one.
fn quantized(c: Color) -> Color {
    rune::color::hex(&c.hex()).unwrap_or(c)
}

/// The deeper shade of `accent` that carries white ink: the chat-app accent
/// fill (send, badge, own bubbles). Mixes toward black in linear light until
/// the quantized colour clears 4.6:1 white (a margin over the floor, so
/// rounding and other OS accents keep it) — luminance scales linearly in `t`,
/// so the first guess is one division; 8-bit quantisation can round back over
/// the cap, hence the small step-down loop. Works for any OS accent.
pub fn accent_fill(accent: Color) -> Color {
    let mut t = (1.0 - 0.1783 / accent.luminance()).max(0.0);
    let mut fill = quantized(accent.mix(Color::BLACK, t));
    for _ in 0..16 {
        if contrast(Color::WHITE, fill) >= 4.6 {
            return fill;
        }
        t = (t + 0.005).min(1.0);
        fill = quantized(accent.mix(Color::BLACK, t));
    }
    fill
}

/// WCAG 2.1 contrast ratio — the same formula as rune-kit's private
/// `contrast` (rune-kit/src/tokens/palette.rs:16).
pub fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (a.luminance(), b.luminance());
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The text/background pairs the gallery shows. Every ratio must clear 4.5:1.
pub fn text_pairs(r: &Roles) -> [(&'static str, Color, Color); 17] {
    [
        ("primary/bg", r.text_primary, r.bg),
        ("primary/surface1", r.text_primary, r.surface1),
        ("primary/surface2", r.text_primary, r.surface2),
        ("primary/surface3", r.text_primary, r.surface3),
        ("secondary/bg", r.text_secondary, r.bg),
        ("secondary/surface1", r.text_secondary, r.surface1),
        ("muted/bg", r.text_muted, r.bg),
        ("muted/surface1", r.text_muted, r.surface1),
        ("muted/surface3", r.text_muted, r.surface3),
        ("badge ink/accent fill", r.accent_text, r.accent_fill),
        ("bubble-in ink", r.text_primary, r.bubble_in),
        ("bubble-out ink", r.accent_text, r.bubble_out),
        ("success/bg", r.success, r.bg),
        ("warn/bg", r.warn, r.bg),
        ("danger/bg", r.danger, r.bg),
        ("warn/callout", r.warn, r.warn_bg),
        ("danger/callout", r.danger, r.danger_bg),
    ]
}

/// The 3:1 pairs: the bright accent as ring/link on surfaces, and each brand
/// chip's ink over the chip.
pub fn ring_and_brand_pairs(r: &Roles) -> [(&'static str, Color, Color); 8] {
    let chip = |p: Platform| (brand(p), on_accent(brand(p)));
    let (tg, tg_ink) = chip(Platform::Telegram);
    let (wa, wa_ink) = chip(Platform::WhatsApp);
    let (sl, sl_ink) = chip(Platform::Slack);
    let (ig, ig_ink) = chip(Platform::Instagram);
    let (fb, fb_ink) = chip(Platform::Messenger);
    [
        ("focus ring/bg", r.focus_ring, r.bg),
        ("accent link/bg", r.accent_link, r.bg),
        ("accent link/surface2", r.accent_link, r.surface2),
        ("telegram ink/chip", tg_ink, tg),
        ("whatsapp ink/chip", wa_ink, wa),
        ("slack ink/chip", sl_ink, sl),
        ("instagram ink/chip", ig_ink, ig),
        ("messenger ink/chip", fb_ink, fb),
    ]
}

/// Platform brand colours: logos, exempt from the contrast floor like a
/// photograph (WCAG 1.4.11); their inks use [`on_accent`].
pub fn brand(platform: Platform) -> Color {
    let hex = match platform {
        Platform::Telegram => "#2AABEE",
        Platform::WhatsApp => "#25D366",
        Platform::Slack => "#4A154B",
        Platform::Instagram => "#E4405F",
        Platform::Messenger => "#1877F2",
    };
    rune::color::hex(hex).unwrap_or(Color::WHITE)
}

/// 4-pt spacing scale. S1-S3 and S6 are `rune::tok::space`'s values; S4, S5
/// and S8 extend it (docs/design/theme-tokens.md).
pub mod spacing {
    pub const S1: f32 = 4.0;
    pub const S2: f32 = 8.0;
    pub const S3: f32 = 12.0;
    pub const S4: f32 = 16.0;
    pub const S5: f32 = 20.0;
    pub const S6: f32 = 24.0;
    pub const S8: f32 = 32.0;
}

/// Chat bubble corner radius: one step past the kit's `radius.xl` (10), the
/// size the Rune chat demo uses (demo/light/chat.png).
pub const BUBBLE_RADIUS: f32 = 16.0;