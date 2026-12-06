//! T-43: the icon set. Lucide line icons (ISC, `assets/icons/LICENSE`) for UI
//! glyphs and the official Telegram/WhatsApp/Slack/Instagram/Messenger marks
//! for platforms, all drawn through Rune's own icon pipeline: `rune::icon`
//! tints a monochrome (`currentColor`) body with the element colour, while a
//! body that names its own colours — the brand files — rasterizes in those
//! colours via resvg (rune-text `icon/color.rs`). No emoji glyphs, no
//! hand-rolled SVG. Rationale, sources and screenshots: `docs/design/icons.md`.

use rune::{Color, El, Icon as RuneIcon, icon};

/// One icon: variant, its Lucide/brand name, its caption, the viewBox side and
/// the asset file under `assets/icons/`. Lucide bodies are
/// `stroke="currentColor"` and take the element colour; the brand files keep
/// their own palette. `view` is the root SVG's width attribute where it has
/// one (the nested-viewport side `rasterize` wraps the body in), else the
/// viewBox side.
macro_rules! icon_set {
    ($(
        $variant:ident => $name:literal , $label:literal , $view:expr , $file:literal ;
    )*) => {
        /// Every icon the app draws; screens and the gallery iterate this.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Icon {
            $( $variant, )*
        }

        impl Icon {
            /// Every icon, in gallery order.
            pub const ALL: &[Icon] = &[ $( Icon::$variant, )* ];

            /// The Rune icon behind `self`: name, viewBox side and the bundled
            /// SVG body, unmodified (`include_str!`).
            pub const fn glyph(self) -> &'static RuneIcon {
                match self { $( Icon::$variant => &$variant, )* }
            }

            /// The screen caption for `self`.
            pub const fn label(self) -> &'static str {
                match self { $( Icon::$variant => $label, )* }
            }

            /// `self` square at `size` points, tinted `color`: monochrome
            /// bodies take the colour; brand marks keep their palette and the
            /// colour only sets their alpha.
            pub fn element(self, size: f32, color: Color) -> El {
                icon(self.glyph(), size).color(color)
            }
        }

        $(
            #[allow(non_upper_case_globals)]
            static $variant: RuneIcon = RuneIcon {
                name: $name,
                view: $view,
                body: include_str!(concat!("../../assets/icons/", $file)),
            };
        )*
    };
}

icon_set! {
    Search => "search", "Search", 24.0, "search.svg";
    Clear => "x", "Clear", 24.0, "x.svg";
    Paperclip => "paperclip", "Paperclip", 24.0, "paperclip.svg";
    Smiley => "smile", "Smiley", 24.0, "smile.svg";
    Send => "send", "Send", 24.0, "send.svg";
    Reply => "reply", "Reply", 24.0, "reply.svg";
    Copy => "copy", "Copy", 24.0, "copy.svg";
    More => "ellipsis", "More", 24.0, "ellipsis.svg";
    Mute => "bell-off", "Mute", 24.0, "bell-off.svg";
    Unmute => "bell", "Unmute", 24.0, "bell.svg";
    Pin => "pin", "Pin", 24.0, "pin.svg";
    Archive => "archive", "Archive", 24.0, "archive.svg";
    Settings => "settings", "Settings", 24.0, "settings.svg";
    Logs => "folder", "Logs", 24.0, "folder.svg";
    Retry => "rotate-cw", "Retry", 24.0, "rotate-cw.svg";
    Check => "check", "Check", 24.0, "check.svg";
    DoubleCheck => "check-check", "Double check", 24.0, "check-check.svg";
    Clock => "clock", "Clock", 24.0, "clock.svg";
    Error => "circle-alert", "Error", 24.0, "circle-alert.svg";
    Image => "image", "Image", 24.0, "image.svg";
    File => "file", "File", 24.0, "file.svg";
    Video => "video", "Video", 24.0, "video.svg";
    Mic => "mic", "Mic", 24.0, "mic.svg";
    Play => "play", "Play", 24.0, "play.svg";
    Pause => "pause", "Pause", 24.0, "pause.svg";
    Close => "x", "Close", 24.0, "x.svg";
    Minimize => "minus", "Minimize", 24.0, "minus.svg";
    Maximize => "square", "Maximize", 24.0, "square.svg";
    ChevronDown => "chevron-down", "Chevron down", 24.0, "chevron-down.svg";
    ChevronUp => "chevron-up", "Chevron up", 24.0, "chevron-up.svg";
    ChevronLeft => "chevron-left", "Chevron left", 24.0, "chevron-left.svg";
    ChevronRight => "chevron-right", "Chevron right", 24.0, "chevron-right.svg";
    Telegram => "telegram", "Telegram", 128.0, "telegram.svg";
    WhatsApp => "whatsapp", "WhatsApp", 175.216, "whatsapp.svg";
    Slack => "slack", "Slack", 127.0, "slack.svg";
    Instagram => "instagram", "Instagram", 1000.0, "instagram.svg";
    Messenger => "messenger", "Messenger", 800.0, "messenger.svg";
}