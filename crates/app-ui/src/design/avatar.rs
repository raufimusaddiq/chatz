//! The avatar component (T-45): a circular profile photo, an initials fallback
//! on a stable colour, a platform logo badge and an online-dot slot.
//!
//! Visual reference: Rune's own demo (`demo/kit/shell-dark.png`,
//! `demo/opencode/home.png`) — colored chips with a white mark and status dots,
//! soft inset cards. The image path is Rune's `ImageCache` -> `Pixels` ->
//! `El::pixels`, clipped to the corner radius into a circle; the badge is
//! T-43's brand mark on a surface disc; the fallback is `chat_core::avatar_face`,
//! so a missing or failed photo never draws a broken image.
//!
//! Isolation: this file is design-track new code; wiring it into the real room
//! list, header and bubbles is the later integration ticket.

use chat_core::{AvatarFace, PeerKind, Platform, avatar_face};
use rune::tok;
use rune::{Color, El, TextStyle, Pixels, el, row, text};

/// Sizes the gallery and the integration ticket use (ticket T-45).
pub const SIZES: [f32; 4] = [24.0, 32.0, 40.0, 56.0];

/// One avatar slot: who it is, where from, how big, and what to draw.
#[derive(Debug, Clone, Copy)]
pub struct Avatar<'a> {
    name: &'a str,
    platform: Platform,
    kind: PeerKind,
    size: f32,
    image: Option<&'a Pixels>,
    failed: bool,
    online: Option<Color>,
    dark: bool,
}

impl<'a> Avatar<'a> {
    pub fn new(name: &'a str) -> Self {
        Self {
            name,
            platform: Platform::Telegram,
            kind: PeerKind::User,
            size: 36.0,
            image: None,
            failed: false,
            online: None,
            dark: true,
        }
    }

    pub fn platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }

    /// Group / channel variants: the accessible label (T-43 ships no group
    /// glyph yet, so every kind falls back to initials).
    pub fn kind(mut self, kind: PeerKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size.max(12.0);
        self
    }

    /// A decoded photo from a `rune::ImageCache` handle.
    pub fn image(mut self, image: &'a Pixels) -> Self {
        self.image = Some(image);
        self
    }

    /// The last fetch failed: fall back to initials instead of retrying.
    pub fn mark_failed(mut self) -> Self {
        self.failed = true;
        self
    }

    /// The online-dot slot: a small dot pinned to the bottom-right rim.
    pub fn online(mut self, color: Color) -> Self {
        self.online = Some(color);
        self
    }

    /// Dark or light theme; picks the ring and the stable colour ramp.
    pub fn dark(mut self, dark: bool) -> Self {
        self.dark = dark;
        self
    }

    pub fn build(self) -> El {
        let diameter = self.size;
        let theme = tok::theme(self.dark);
        let face = avatar_face(self.image.is_some(), self.failed);
        // `center` keeps the initials inside the circle at every size. The
        // surface ring is a photo affordance only; initials discs stay flat.
        let mut disc = row()
            .key("avatar")
            .size(diameter, diameter)
            .radius(diameter / 2.0)
            .center()
            .description(self.label());
        // While the pixels are still empty (decode in flight) the initials stay
        // visible; once decoded the image paints over them.
        let decoded = self.image.is_some_and(|pixels| pixels.size().0 > 0);
        match self.image {
            Some(pixels) if face == AvatarFace::Image && decoded => {
                disc = disc
                    .pixels(pixels)
                    .border(0.5, theme.separator.alpha(0.7));
            }
            _ => {
                disc = disc
                    .fill(initials_color(self.name, self.dark))
                    .child(
                        text(letters(self.name))
                            .font(TextStyle::new(initials_font(diameter), 500.0))
                            .color(Color::WHITE),
                    );
            }
        }
        if diameter >= 32.0 {
            disc = disc.child(self.badge(diameter, theme));
        }
        if let Some(color) = self.online {
            let dot = (diameter * 0.28).max(6.0);
            disc = disc.child(
                el()
                    .key("online")
                    .size(dot, dot)
                    .radius(dot / 2.0)
                    .fill(color)
                    .border(1.0, theme.bg)
                    .pin(None, None, Some(dot * 0.1), Some(dot * 0.1)),
            );
        }
        disc
    }

    /// The platform logo at the top-right corner (T-43's icon set), on a small
    /// surface-coloured disc so it reads on any photo. Tiny sizes (24 pt rows)
    /// skip it: the chip would cover the whole face.
    fn badge(self, diameter: f32, theme: tok::Theme) -> El {
        let chip = (diameter * 0.42).max(11.0);
        row()
            .key("platform-badge")
            .size(chip, chip)
            .radius(chip / 2.0)
            .center()
            .fill(theme.bg)
            .description(platform_label(self.platform))
            .child(platform_icon(self.platform).element(chip * 0.62, Color::WHITE))
            .pin(None, Some(0.0), Some(0.0), None)
    }

    fn label(self) -> String {
        let kind = match self.kind {
            PeerKind::User => "User",
            PeerKind::Group => "Group",
            PeerKind::Channel => "Channel",
        };
        format!("{kind} avatar: {}", self.name)
    }
}

/// Initials on a stable colour derived from the name, the same FNV ramp the
/// room list uses today (`lib.rs::name_color`).
fn initials_color(name: &str, dark: bool) -> Color {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    tok::accent((hash % 6) as usize, dark)
}

fn initials_font(diameter: f32) -> f32 {
    (diameter * 0.4).clamp(8.0, 22.0)
}

/// The fallback glyph: the first letter of up to two words, for people, groups
/// and channels alike (T-43 ships no group glyph yet).
fn letters(name: &str) -> String {
    let mut out = String::new();
    for word in name.trim_start_matches('#').split_whitespace() {
        if let Some(ch) = word.chars().next() {
            out.extend(ch.to_uppercase());
            if out.chars().count() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        String::from("?")
    } else {
        out
    }
}

/// T-43's brand mark for a platform.
fn platform_icon(platform: Platform) -> super::icons::Icon {
    match platform {
        Platform::Telegram => super::icons::Icon::Telegram,
        Platform::WhatsApp => super::icons::Icon::WhatsApp,
        Platform::Slack => super::icons::Icon::Slack,
        Platform::Instagram => super::icons::Icon::Instagram,
        Platform::Messenger => super::icons::Icon::Messenger,
    }
}

fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Telegram",
        Platform::WhatsApp => "WhatsApp",
        Platform::Slack => "Slack",
        Platform::Instagram => "Instagram",
        Platform::Messenger => "Messenger",
    }
}