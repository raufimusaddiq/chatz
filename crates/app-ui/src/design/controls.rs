//! T-40: the ChatMux controls kit — one consistent set of buttons, fields,
//! switches, checkboxes, segmented controls, badges and shortcut chips.
//!
//! Every control is rune-kit's, drawn from semantic [`Kit`] tokens; this module
//! adds only ChatMux's names (`Kind`, `Size`), the badge's compact count and
//! the password field's reveal composition. Nothing here is hand-rolled that
//! Rune already ships. The gallery is `examples/proto_controls.rs`.

use rune::{Icon, TextEdit};
pub use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Checkbox, ControlSize, Field, IconButton,
    IconButtonVariant, Keybind, Kit, SegmentedControl, Spinner, State, Switch, TextField,
    TextInput,
};

/// The token kit every control reads: palette, type scale, radii, motion.
///
/// ponytail: rune-kit's neutral kit, built from `rune::tok::theme` — the same
/// tokens the app's screens use today. When T-37's theme lands, point this at
/// it (or at its extension of the kit); callers do not change.
pub fn kit(dark: bool) -> Kit {
    Kit::neutral(dark)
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

/// The loading state: a flat, non-interactive button. For busy work that is
/// not a button, pair [`rune_kit::Spinner`] with the label.
pub fn loading_button(label: impl Into<String>, size: Size) -> Button {
    Button::new(label).variant(ButtonVariant::Loading).control_size(control_size(size))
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