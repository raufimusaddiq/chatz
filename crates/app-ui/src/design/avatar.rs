//! The avatar component (T-45): a circular profile photo, an initials fallback
//! on a stable colour, a platform lettermark badge and an online-dot slot.
//!
//! Visual reference: Rune's own demo (`demo/kit/shell-dark.png`,
//! `demo/opencode/home.png`) — lettermark chips in saturated colours with white
//! letters, status dots, soft inset cards. The image path is Rune's
//! `ImageCache` -> `Pixels` -> `El::pixels`, clipped to the corner radius into
//! a circle; the fallback is `chat_core::avatar_face`, so a missing or failed
//! photo never draws a broken image.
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

    /// Group / channel variants: the fallback glyph and the accessible label.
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
        let mut disc = el()
            .key("avatar")
            .size(diameter, diameter)
            .radius(diameter / 2.0)
            .description(self.label())
            .border(0.5, theme.separator.alpha(0.7));
        // While the pixels are still empty (decode in flight) the initials stay
        // visible; once decoded the image paints over them.
        let decoded = self.image.is_some_and(|pixels| pixels.size().0 > 0);
        match self.image {
            Some(pixels) if face == AvatarFace::Image && decoded => {
                disc = disc.pixels(pixels);
            }
            _ => {
                disc = disc
                    .fill(initials_color(self.name, self.dark))
                    .child(
                        text(letters(self.name, self.kind))
                            .font(TextStyle::new(initials_font(diameter), 650.0))
                            .color(Color::WHITE),
                    );
            }
        }
        if let Some(color) = self.online {
            let dot = (diameter * 0.28).max(6.0);
            // The platform badge owns the bottom-right corner, so the online
            // dot sits on the bottom-left rim instead.
            disc = disc.child(
                el()
                    .key("online")
                    .size(dot, dot)
                    .radius(dot / 2.0)
                    .fill(color)
                    .border(1.0, theme.bg)
                    .pin(Some(dot * 0.1), None, None, Some(dot * 0.1)),
            );
        }
        if diameter >= 32.0 {
            disc = disc.child(self.badge(diameter));
        }
        disc
    }

    /// The platform lettermark at the bottom-right corner. T-43's icon set is
    /// not merged yet, so this is a lettermark chip in the brand colour. Tiny
    /// sizes (24 pt rows) skip it: the chip would cover the whole face.
    fn badge(self, diameter: f32) -> El {
        let height = (diameter * 0.42).max(10.0);
        row()
            .key("platform-badge")
            .h(height)
            .px(3.0)
            .center()
            .radius(4.0)
            .fill(platform_accent(self.platform))
            .description(platform_label(self.platform))
            .child(
                text(platform_short(self.platform))
                    .font(TextStyle::new(height * 0.6, 600.0))
                    .color(Color::WHITE),
            )
            .pin(None, None, Some(0.0), Some(0.0))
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
    (diameter * 0.36).clamp(7.0, 20.0)
}

/// The fallback glyph: a channel shows its `#`, people and groups their
/// initials (first letter of up to two words).
fn letters(name: &str, kind: PeerKind) -> String {
    if matches!(kind, PeerKind::Channel) {
        return String::from("#");
    }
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

fn platform_short(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "TG",
        Platform::WhatsApp => "WA",
        Platform::Slack => "SL",
        Platform::Instagram => "IG",
        // Messenger's parent brand is Facebook; "MS" read as Microsoft.
        Platform::Messenger => "FB",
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

/// Brand-ish badge colours, dark enough for white text (contrast >= 4.5:1).
fn platform_accent(platform: Platform) -> Color {
    match platform {
        Platform::Telegram => rune::oklch(0.55, 0.13, 245.0),
        Platform::WhatsApp => rune::oklch(0.52, 0.14, 150.0),
        Platform::Slack => rune::oklch(0.50, 0.13, 320.0),
        Platform::Instagram => rune::oklch(0.55, 0.19, 5.0),
        Platform::Messenger => rune::oklch(0.53, 0.17, 275.0),
    }
}