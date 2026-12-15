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
/// T-37's [`theme`](super::theme) kit seeded with the OS accent, then the
/// chat-app extensions this ticket owns: accent fills stepped for white ink
/// (badges, switch-on, submit), the submit sheen neutralized and a black
/// hover/press ramp. Callers do not change when the theme moves on.
pub fn kit(dark: bool) -> Kit {
    kit_with_accent(dark, rune::system_accent().accent(dark))
}

/// Same patched [`Kit`] seeded with an explicit accent hue.
pub fn kit_with_accent(dark: bool, accent: Color) -> Kit {
    let mut k = super::theme::kit(dark, accent);
    // Text, icons and the focus ring keep the raw accent hue; only the fills
    // take the stepped one.
    let accent = k.c.bg_accent;
    let fill = super::theme::accent_fill(accent);
    k.c.bg_accent = fill;
    k.c.text_accent = accent;
    k.c.icon_accent = accent;
    k.c.border_focus = accent;
    k.c.bg_icon_button_contrast = fill;
    k.c.bg_contrast = fill;
    k.c.text_contrast = Color::WHITE;
    k.c.submit_fg = Color::WHITE;
    k.c.submit_icon = Color::WHITE;
    // The 20% white sheen would wash the white label under it: neutralize.
    k.c.submit_highlight = Color::TRANSPARENT;
    // Hover and pressed darken instead: a black ramp, each step >= ~6%
    // luminance, so white ink only gains contrast.
    k.c.submit_hover = Color::BLACK.alpha(0.22);
    k.c.contrast_hover = Color::BLACK.alpha(0.22);
    k.c.contrast_pressed = Color::BLACK.alpha(0.5);
    // The kit derives the switch/radio knob from `fg` (palette.rs): in Light
    // that is dark ink, so the knob painted as a dark metallic pill under
    // its sheen. The thumb is the control's handle — crisp white in both
    // appearances (item 16).
    k.c.knob = Color::WHITE;
    k.c.knob_on = Color::WHITE;
    k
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

/// A push button: `button(&kit, Kind::Primary, "Send", Size::Md).on_press(..)
/// .build(&kit)`. A resting button carries no hidden spinner slot, so its
/// label sits at the button's padding edge (item 16: the reserved 12 pt
/// [`Loader`] slot plus its gaps pushed the label ~24 pt in).
/// [`loading_button`] draws the spinner when a button swaps into loading.
/// Handlers attach on the returned builder; a disabled button drops them.
pub fn button(k: &Kit, kind: Kind, label: impl Into<String>, size: Size) -> Button {
    action_button(k, kind, label, size, false)
}

/// The loading state: the button's own variant colour, built disabled (no
/// hover, press or click) with its spinner in place of the label slot.
pub fn loading_button(k: &Kit, kind: Kind, label: impl Into<String>, size: Size) -> El {
    action_button(k, kind, label, size, true).build(k)
}

fn action_button(k: &Kit, kind: Kind, label: impl Into<String>, size: Size, loading: bool) -> Button {
    let kit = k.clone();
    let label_text = label.into();
    Button::new(label_text.clone())
        .variant(kind.variant())
        .control_size(control_size(size))
        .disabled(loading)
        .label_with(move |font, ink| {
            let label = text(label_text).font(font).color(ink);
            if !loading {
                return label;
            }
            let slot = || Loader::new().size(12.0).color(ink).build(&kit);
            row()
                .gap(6.0)
                .center()
                .child(slot())
                .child(label)
                // A matching invisible trailing spacer: the spinner and the
                // label stay centred while the button is loading.
                .child(slot().opacity(0.0))
        })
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