//! T-40: the ChatMux controls kit — one consistent set of buttons, fields,
//! switches, checkboxes, segmented controls, badges and shortcut chips.
//!
//! Every control is rune-kit's, drawn from semantic [`Kit`] tokens; this module
//! adds only ChatMux's names (`Kind`, `Size`), the badge's compact count and
//! the password field's reveal composition. Nothing here is hand-rolled that
//! Rune already ships. The gallery is `examples/proto_controls.rs`.

use rune::{El, row, text, Color, Icon, TextEdit};
pub use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Checkbox, ControlSize, Field, IconButton,
    IconButtonVariant, Keybind, Kit, Loader, SegmentedControl, Spinner, State, Switch, TextField,
    TextInput,
};

/// The token kit every control reads: palette, type scale, radii, motion.
///
/// ponytail: rune-kit's neutral kit (built from `rune::tok::theme`, the same
/// tokens the app's screens use today) with the accent roles pointed at the OS
/// accent and Primary re-skinned to it. When T-37's theme lands, point this at
/// it (or at its extension of the kit); callers do not change.
pub fn kit(dark: bool) -> Kit {
    let mut k = Kit::neutral(dark);
    let accent = rune::system_accent().accent(dark);
    k.c.bg_accent = accent;
    k.c.text_accent = accent;
    k.c.icon_accent = accent;
    k.c.border_focus = accent;
    // Primary reads as the accent action: the accent stepped toward black
    // until white ink clears 4.5:1, and hover/pressed overlay it with a
    // white ramp big enough to see (each step >= ~6% luminance).
    k.c.bg_icon_button_contrast = accent_ink_safe(accent);
    k.c.submit_fg = Color::WHITE;
    k.c.submit_icon = Color::WHITE;
    k.c.submit_hover = Color::WHITE.alpha(0.16);
    k.c.contrast_hover = Color::WHITE.alpha(0.16);
    k.c.contrast_pressed = Color::WHITE.alpha(0.42);
    k
}

/// `accent` darkened until white on it clears 4.5:1.
fn accent_ink_safe(accent: Color) -> Color {
    let mut t = 0.0;
    let mut fill = accent;
    while contrast(fill, Color::WHITE) < 4.5 && t < 0.65 {
        t += 0.05;
        fill = accent.mix(Color::BLACK, t);
    }
    fill
}

fn contrast(a: Color, b: Color) -> f32 {
    let (hi, lo) = (a.luminance().max(b.luminance()), a.luminance().min(b.luminance()));
    (hi + 0.05) / (lo + 0.05)
}

/// A button's kind. `Primary` is the one strong action per view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Secondary,
    Primary,
    Ghost,
    Danger,
}

/// A control's size: `Sm` is the 20 pt control, `Md` the 24 pt one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Size {
    Sm,
    #[default]
    Md,
}

fn control_size(size: Size) -> ControlSize {
    match size {
        Size::Sm => ControlSize::Small,
        Size::Md => ControlSize::Regular,
    }
}

impl Kind {
    fn variant(self) -> ButtonVariant {
        match self {
            Kind::Primary => ButtonVariant::Submit,
            Kind::Secondary => ButtonVariant::Neutral,
            Kind::Ghost => ButtonVariant::Ghost,
            Kind::Danger => ButtonVariant::Danger,
        }
    }
}

/// A push button: `button(Kind::Primary, "Send", Size::Md).on_press(..).build(&kit(dark))`.
/// Handlers attach on the returned builder; a disabled button drops them.
pub fn button(kind: Kind, label: impl Into<String>, size: Size) -> Button {
    Button::new(label).variant(kind.variant()).control_size(control_size(size))
}

/// The loading state: the button's own variant colour with a spinner inside,
/// before the label — fixed-size, so the width does not jump mid-load — and
/// non-interactive: no focus, no press.
pub fn loading_button(k: &Kit, kind: Kind, label: impl Into<String>, size: Size) -> El {
    let kit = k.clone();
    let label_text = label.into();
    button(kind, label_text.clone(), size)
        .label_with(move |font, ink| {
            row()
                .gap(6.0)
                .center()
                .child(Loader::new().size(12.0).color(ink).build(&kit))
                .child(text(label_text).font(font).color(ink))
        })
        .build(k)
        .disabled(true)
}

/// An unread/count badge: `chat_core`'s compact label (1.2K, 99K+), accent fill.
pub fn badge(count: u32) -> Badge {
    Badge::new(chat_core::compact_badge_label(count)).variant(BadgeVariant::Accent)
}

/// A keyboard shortcut chip ("Ctrl K", "⌘ L").
pub fn keycap(keys: &[&str]) -> Keybind {
    Keybind::new(keys)
}

/// A labelled password field with a reveal toggle: the eye button flips the
/// field's `revealed` flag through `on_reveal`; the mask lives on the edit.
/// Returns the field builder; `.build(&kit(dark))` draws it.
pub fn password_field<S: 'static>(
    k: &Kit,
    label: impl Into<String>,
    edit: &TextEdit,
    on_reveal: impl Fn(&mut S) + 'static,
) -> TextField {
    let revealed = edit.is_revealed();
    let toggle = IconButton::new(if revealed { k.glyph.eye_off } else { k.glyph.eye })
        .control_size(ControlSize::Small)
        .help(if revealed { "Hide password" } else { "Show password" })
        .on_press(on_reveal)
        .build(k);
    TextField::new(label, edit)
        .placeholder("••••••••")
        .trailing(toggle)
}

/// An icon-only button. `.help("…")` is its tooltip and accessible name.
pub fn icon_button(icon: &'static Icon) -> IconButton {
    IconButton::new(icon)
}