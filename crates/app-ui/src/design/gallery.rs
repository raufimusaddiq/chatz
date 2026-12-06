//! T-37 gallery: the token set rendered in a rune-kit shell — an appearance
//! switcher, palette swatches, the type scale and a sample chat row with
//! bubbles — headless for the gate's screenshots, windowed for trying it
//! live. Follows demo/kit/shell-*.png (shell, sidebar, framed pane) and
//! demo/settings-*.png (segmented Auto/Light/Dark, grouped cards).

use std::path::PathBuf;

use chat_core::{Platform, Settings, ThemePreference};
use rune::{AppSpec, Color, Cx, El, ScrollSpec, TextStyle, col, row, text};
use rune_kit::shell::{PaneState, RowStatus, Sidebar, SidebarRow, SplitView, Toolbar};
use rune_kit::{Kit, SegmentedControl};

use super::theme::{self, Roles, spacing};

/// The segmented control's order, matched by [`preference`].
fn preference(index: usize) -> ThemePreference {
    match index {
        1 => ThemePreference::Light,
        2 => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

fn preference_index(preference: ThemePreference) -> usize {
    match preference {
        ThemePreference::System => 0,
        ThemePreference::Light => 1,
        ThemePreference::Dark => 2,
    }
}

fn platform_name(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Telegram",
        Platform::WhatsApp => "WhatsApp",
        Platform::Slack => "Slack",
        Platform::Instagram => "Instagram",
        Platform::Messenger => "Messenger",
    }
}

/// The gallery's state: the persisted settings plus what the shell shows.
pub struct Gallery {
    settings_path: PathBuf,
    settings: Settings,
    selected: Platform,
    sidebar: PaneState,
}

impl std::fmt::Debug for Gallery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gallery")
            .field("theme", &self.settings.theme)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl Gallery {
    fn init() -> Gallery {
        let settings_path = app_data_dir().join("settings.json");
        Gallery {
            settings: Settings::load(&settings_path),
            selected: Platform::Telegram,
            sidebar: PaneState::new(240.0).range(160.0, 480.0),
            settings_path,
        }
    }
}

/// The windowed gallery: `cargo run -p app-ui --example proto_theme`.
pub fn spec() -> AppSpec<Gallery> {
    AppSpec::new("ChatMux", (1440.0, 900.0), Gallery::init, view)
}

/// `%APPDATA%\ChatMux`, matching `app_ui::app_data_dir` (private to lib.rs).
fn app_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
        .join("ChatMux")
}

pub fn view(s: &Gallery, cx: &mut Cx<Gallery>) -> El {
    let dark = theme::theme_dark(s.settings.theme, cx.system_dark());
    // System follows the OS accent (rune platform/accent.rs, live on macOS);
    // an explicit theme pins the default one.
    let accent = if s.settings.theme == ThemePreference::System {
        cx.accent()
    } else {
        rune::SystemAccent::DEFAULT.accent(dark)
    };
    let kit = theme::kit(dark, accent);
    let main = col()
        .key("gallery-main")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .padding(spacing::S4)
        .gap(spacing::S4)
        .child(appearance_card(s, &kit))
        .child(
            row()
                .w_full()
                .gap(spacing::S4)
                .child(swatch_column(&kit))
                .child(type_column(&kit)),
        )
        .child(chat_card(&kit));
    SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut Gallery| &mut s.sidebar, platform_sidebar(s, &kit))
        .toolbar(Toolbar::new().title("Design tokens"))
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .reduced_motion(cx.is_reduced_motion())
        .build(&kit)
}

/// One grouped card: a rounded, softly bordered panel under a muted label.
fn card(kit: &Kit, key: &str, label: &str, body: El) -> El {
    col()
        .key(key)
        .w_full()
        .padding(spacing::S4)
        .gap(spacing::S3)
        .radius(kit.radius.lg)
        .fill(kit.c.layer_01)
        .border(1.0, kit.c.border_weak)
        .child(text(label).font(kit.ty.small).color(kit.c.text_muted))
        .child(body)
}

/// The appearance switcher: the law in action. An explicit choice wins;
/// System follows the OS live (`cx.system_dark()`).
fn appearance_card(s: &Gallery, kit: &Kit) -> El {
    card(
        kit,
        "gallery-appearance",
        "Appearance",
        row()
            .w_full()
            .justify_between()
            .center_y()
            .child(text("Theme").font(kit.ty.ui).color(kit.c.text_base))
            .child(
                SegmentedControl::new(&["System", "Light", "Dark"], Some(preference_index(s.settings.theme)))
                    .on_pick(|s: &mut Gallery, index, _| {
                        s.settings.theme = preference(index);
                        if let Err(error) = s.settings.save(&s.settings_path) {
                            eprintln!("proto_theme: cannot save settings: {error}");
                        }
                    })
                    .build(kit)
                    .key("gallery-theme-switch"),
            ),
    )
}

/// Every role the app draws, as a chip plus its name and hex.
fn swatch_column(kit: &Kit) -> El {
    let r = Roles::of(kit);
    let entries: [(&str, Color); 21] = [
        ("bg", r.bg),
        ("surface 1", r.surface1),
        ("surface 2", r.surface2),
        ("surface 3", r.surface3),
        ("border", r.border),
        ("text primary", r.text_primary),
        ("text secondary", r.text_secondary),
        ("text muted", r.text_muted),
        ("accent", r.accent),
        ("accent text", r.accent_text),
        ("accent fill", r.accent_fill),
        ("accent link", r.accent_link),
        ("success", r.success),
        ("warn", r.warn),
        ("warn bg", r.warn_bg),
        ("danger", r.danger),
        ("danger bg", r.danger_bg),
        ("bubble in", r.bubble_in),
        ("bubble out", r.bubble_out),
        ("badge", r.badge),
        ("focus ring", r.focus_ring),
    ];
    let mut column = col()
        .key("gallery-swatches")
        .grow(1.0)
        .gap(spacing::S1)
        .child(text("Palette").font(kit.ty.small).color(kit.c.text_muted));
    for (name, color) in entries {
        column = column.child(swatch_row(kit, name, color));
    }
    column
}

fn swatch_row(kit: &Kit, name: &str, color: Color) -> El {
    row()
        .w_full()
        .center_y()
        .gap(spacing::S2)
        .child(
            row()
                .size(18.0, 18.0)
                .radius(4.0)
                .fill(color)
                .border(1.0, kit.c.border_weak),
        )
        .child(text(name).font(kit.ty.text_xsmall).color(kit.c.text_base))
        .child(text(color.hex()).font(kit.ty.text_xsmall).color(kit.c.text_muted))
}

/// The type scale, one row per style, with its size and weight.
fn type_column(kit: &Kit) -> El {
    let entries: [(&str, TextStyle); 12] = [
        ("ui", kit.ty.ui),
        ("ui medium", kit.ty.ui_medium),
        ("ui compact", kit.ty.ui_compact),
        ("small", kit.ty.small),
        ("small medium", kit.ty.small_medium),
        ("body", kit.ty.body),
        ("body medium", kit.ty.body_medium),
        ("text small", kit.ty.text_small),
        ("text small medium", kit.ty.text_small_medium),
        ("text xsmall", kit.ty.text_xsmall),
        ("text xsmall medium", kit.ty.text_xsmall_medium),
        ("mono", kit.ty.mono),
    ];
    let mut column = col()
        .key("gallery-type")
        .grow(1.0)
        .gap(spacing::S1)
        .child(text("Type").font(kit.ty.small).color(kit.c.text_muted));
    for (name, style) in entries {
        let caption = format!("{:.0}/{}", style.size, style.weight);
        column = column.child(
            row()
                .w_full()
                .center_y()
                .gap(spacing::S2)
                .child(text(name).font(style).color(kit.c.text_base).grow(1.0))
                .child(text(caption).font(kit.ty.text_xsmall).color(kit.c.text_muted)),
        );
    }
    column
}

/// A sample chat: a date separator, one received and one sent bubble, and an
/// unread badge — every surface the roles cover.
fn chat_card(kit: &Kit) -> El {
    let r = Roles::of(kit);
    // Own bubbles carry white ink on the accent fill, like the chat apps.
    let bubble = |body: &str, sender: &str, time: &str, fill: Color, out: bool| {
        let ink = if out { r.accent_text } else { kit.c.text_base };
        let meta = if out { r.accent_text.alpha(0.8) } else { kit.c.text_muted };
        col()
            .gap(2.0)
            .padding(spacing::S2)
            .radius(theme::BUBBLE_RADIUS)
            .fill(fill)
            .border(1.0, if out { r.accent_fill } else { r.border })
            .child(text(sender).font(kit.ty.text_xsmall_medium).color(meta))
            .child(text(body).font(kit.ty.body).color(ink))
            .child(
                row()
                    .items_end()
                    .gap(spacing::S1)
                    .child(text(time).font(kit.ty.text_xsmall).color(meta))
                    .child(if out {
                        text("✓✓").font(kit.ty.text_xsmall).color(meta)
                    } else {
                        text("")
                    }),
            )
    };
    card(
        kit,
        "gallery-chat",
        "Chat",
        col()
            .gap(spacing::S3)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(spacing::S2)
                    .child(
                        row()
                            .grow(1.0)
                            .h(1.0)
                            .fill(kit.c.border_weak),
                    )
                    .child(text("Today").font(kit.ty.text_xsmall).color(kit.c.text_muted))
                    .child(
                        row()
                            .grow(1.0)
                            .h(1.0)
                            .fill(kit.c.border_weak),
                    ),
            )
            .child(callout(kit, r.warn, r.warn_bg, "Warning", "The sidecar restarted; missed history is being recovered."))
            .child(callout(kit, r.danger, r.danger_bg, "Error", "WhatsApp sign-in expired; relink to reconnect."))
            .child(col().items_start().child(bubble("The list stutters when a long session scrolls.", "Mira", "10:41", r.bubble_in, false)))
            .child(col().items_end().child(bubble("Virtualising keeps layout to the viewport.", "You", "10:42", r.bubble_out, true)))
            .child(
                row()
                    .gap(spacing::S2)
                    .center_y()
                    .child(
                        row()
                            .key("gallery-badge")
                            .h(18.0)
                            .padding(6.0)
                            .center()
                            .radius(9.0)
                            .fill(r.badge)
                            .child(text("3").font(kit.ty.text_xsmall_medium).color(r.accent_text)),
                    )
                    .child(text("unread badge").font(kit.ty.text_xsmall).color(kit.c.text_muted)),
            ),
    )
}

/// A status callout: the status ink on its wash, so a warning reads as amber
/// instead of a dark brown block.
fn callout(kit: &Kit, ink: Color, wash: Color, title: &str, body: &str) -> El {
    row()
        .key(format!("callout-{title}"))
        .w_full()
        .padding(spacing::S3)
        .radius(kit.radius.md)
        .fill(wash)
        .border(1.0, ink.alpha(0.35))
        .gap(spacing::S3)
        .center_y()
        .child(text(title).font(kit.ty.ui_medium).color(ink))
        .child(text(body).font(kit.ty.text_small).color(ink).grow(1.0).wrap())
}

fn platform_sidebar(s: &Gallery, kit: &Kit) -> El {
    let mut sidebar = Sidebar::new().label("Platforms");
    for platform in [
        Platform::Telegram,
        Platform::WhatsApp,
        Platform::Slack,
        Platform::Instagram,
        Platform::Messenger,
    ] {
        sidebar = sidebar.child(platform_row(s, platform, kit));
    }
    sidebar.build(kit)
}

/// One sidebar row: a brand lettermark chip, the name, and the status dot.
fn platform_row(s: &Gallery, platform: Platform, kit: &Kit) -> El {
    let brand = theme::brand(platform);
    let initial = platform
        .as_str()
        .chars()
        .next()
        .map_or(' ', |c| c.to_ascii_uppercase());
    let chip = row()
        .size(22.0, 22.0)
        .radius(5.0)
        .center()
        .fill(brand)
        .child(text(initial.to_string()).font(kit.ty.small_medium).color(theme::on_accent(brand)));
    let mut row = SidebarRow::new(platform_name(platform).to_owned())
        .avatar(chip)
        .selected(s.selected == platform);
    if s.selected == platform {
        row = row.status(RowStatus::Unread);
    }
    row.on_select(move |s: &mut Gallery, _| s.selected = platform)
        .build(kit)
        .key(platform.as_str())
}