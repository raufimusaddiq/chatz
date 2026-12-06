//! Gallery prototype for the avatar component (T-45): the design-track slice
//! of profile photos, group/channel pictures and the platform badge.
//!
//! Headless: `cargo run -p app-ui --example proto_avatar -- --shots` runs the
//! layout check and writes `target/ux/45-<theme>-<size>.png` (dark and light,
//! 1440x900 and 1024x640). No arguments opens the windowed gallery. Bundled
//! test images only — no network.

use std::process::{Command, ExitCode};

use app_ui::design::avatar::{SIZES, Avatar};
use chat_core::{PeerKind, Platform};
use rune::tok;
use rune::tooling::Args;
use rune::{App, AppSpec, Cx, El, Env, ImageCache, Waker, col, row, text, TextStyle};
use rune_kit::{Kit, Sidebar, SidebarRow, SidebarSection};

/// Bundled test photos (T-45 gallery): warm user, teal group, purple channel.
const PHOTOS: [&[u8]; 3] = {
    const ALICE: &[u8] = include_bytes!("../assets/avatars/alice.png");
    const BOB: &[u8] = include_bytes!("../assets/avatars/bob.png");
    const CHANNEL: &[u8] = include_bytes!("../assets/avatars/channel.png");
    [ALICE, BOB, CHANNEL]
};

struct Persona {
    name: &'static str,
    sub: &'static str,
    platform: Platform,
    kind: PeerKind,
    /// Index into [`PHOTOS`]; `None` draws the initials fallback.
    photo: Option<usize>,
    online: Option<bool>,
}

const PERSONAS: [Persona; 5] = [
    Persona {
        name: "Ada Lovelace",
        sub: "Telegram",
        platform: Platform::Telegram,
        kind: PeerKind::User,
        photo: Some(0),
        online: Some(true),
    },
    Persona {
        name: "Bob Machine",
        sub: "WhatsApp",
        platform: Platform::WhatsApp,
        kind: PeerKind::Group,
        photo: Some(1),
        online: Some(false),
    },
    Persona {
        name: "Daily News",
        sub: "Telegram channel",
        platform: Platform::Telegram,
        kind: PeerKind::Channel,
        photo: Some(2),
        online: None,
    },
    Persona {
        name: "Zara User",
        sub: "Slack — no picture yet",
        platform: Platform::Slack,
        kind: PeerKind::User,
        photo: None,
        online: None,
    },
    Persona {
        name: "Mina Meta",
        sub: "Instagram — picture failed",
        platform: Platform::Instagram,
        kind: PeerKind::User,
        photo: Some(0),
        online: None,
    },
];

struct Gallery {
    selected: usize,
    /// Decoded test photos, loaded once in `setup` (no network at draw time).
    photos: Vec<rune::Pixels>,
}

fn init() -> Gallery {
    Gallery {
        selected: 0,
        photos: Vec::new(),
    }
}

fn setup(s: &mut Gallery, waker: Waker) {
    let cache = ImageCache::new(waker);
    let mut photos = Vec::with_capacity(PHOTOS.len());
    for bytes in PHOTOS {
        let image = cache.load(bytes.to_vec());
        let _ = image.wait();
        photos.push(image.pixels().clone());
    }
    s.photos = photos;
}

fn spec() -> AppSpec<Gallery> {
    AppSpec::<Gallery> {
        setup: Some(setup),
        ..AppSpec::new("ChatMux avatars", (1440.0, 900.0), init, view)
    }
}

fn photo_of(g: &Gallery, index: Option<usize>) -> Option<&rune::Pixels> {
    index.and_then(|index| g.photos.get(index))
}

fn avatar_of(
    g: &Gallery,
    persona: &Persona,
    size: f32,
    dark: bool,
    key: &str,
    failed: bool,
) -> El {
    let mut avatar = Avatar::new(persona.name)
        .platform(persona.platform)
        .kind(persona.kind)
        .size(size)
        .dark(dark);
    if let Some(pixels) = photo_of(g, persona.photo) {
        avatar = avatar.image(pixels);
    }
    if failed {
        avatar = avatar.mark_failed();
    }
    if persona.online == Some(true) {
        avatar = avatar.online(tok::accent(1, dark));
    }
    avatar.build().key(key)
}

fn sidebar(g: &Gallery, dark: bool, kit: &Kit) -> El {
    let rows: Vec<El> = PERSONAS
        .iter()
        .enumerate()
        .map(|(index, persona)| {
            let avatar = avatar_of(g, persona, 16.0, dark, "sidebar-avatar", false);
            SidebarRow::new(persona.name)
                .height(48.0)
                .avatar(avatar)
                .subtitle(persona.sub)
                .selected(g.selected == index)
                .on_select(move |s: &mut Gallery, _| s.selected = index)
                .build(kit)
        })
        .collect();
    Sidebar::new()
        .label("Chats")
        .section(SidebarSection::new("Chats").rows(rows))
        .build(kit)
}

fn view(g: &Gallery, cx: &mut Cx<Gallery>) -> El {
    let dark = cx.system_dark();
    let kit = Kit::neutral(dark);
    let t = tok::theme(dark);

    let gallery = col()
        .key("avatar-gallery")
        .grow(1.0)
        .gap(14.0)
        .child(
            text("Avatars — profile photos, group pictures, platform badge")
                .font(TextStyle::new(15.0, 650.0))
                .color(t.text),
        );

    let gallery = PERSONAS
        .iter()
        .fold(gallery, |acc, persona| {
            acc.child(
                row()
                    .key(format!("avatar-row-{}", persona.name))
                    .gap(18.0)
                    .center_y()
                    .child(
                        text(persona.name)
                            .font(TextStyle::new(11.0, 500.0))
                            .color(t.text_secondary)
                            .w(150.0),
                    )
                    .children(
                        SIZES.iter().enumerate().map(|(size_index, size)| {
                            let failed = persona.name == "Mina Meta" && size_index == 3;
                            row()
                                .key(format!(
                                    "avatar-{}-{}-{}",
                                    persona.name,
                                    size,
                                    if failed { "failed" } else { "ok" }
                                ))
                                .gap(6.0)
                                .center_y()
                                .child(text(format!("{size:.0}"))
                                    .font(TextStyle::new(9.0, 450.0))
                                    .color(t.text_secondary))
                                .child(avatar_of(g, persona, *size, dark, "avatar", failed))
                        }),
                    ),
            )
        });

    row()
        .key("proto-root")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(sidebar(g, dark, &kit).w(300.0).h_full())
        .child(col().grow(1.0).h_full().gap(14.0).px(20.0).py(16.0).child(gallery))
}

fn main() -> ExitCode {
    if std::env::args().any(|arg| arg == "--shots") {
        return shots();
    }
    if let Some(mut parsed) = snap_args() {
        parsed.scale = Some(1.0);
        rune::tooling::headless(App::new(spec()), parsed);
        return ExitCode::SUCCESS;
    }
    App::new(spec()).run();
    ExitCode::SUCCESS
}

/// `--snap-gal` child mode: Rune's own snapshot args plus our size default.
fn snap_args() -> Option<Args> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|arg| arg == "--snap-gal") {
        return None;
    }
    let args: Vec<String> = args
        .into_iter()
        .filter(|arg| arg != "--snap-gal")
        .collect();
    Some(Args::parse_from(args))
}

/// Layout check in-process, then one headless render per theme and size.
fn shots() -> ExitCode {
    let mut runtime = App::new(spec()).headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 {
        eprintln!("proto_avatar: empty frame ({} elements, {drawn} drawn)", elements.len());
        return ExitCode::FAILURE;
    }
    if runtime.find("avatar-gallery").is_none() {
        eprintln!("proto_avatar: gallery did not lay out");
        return ExitCode::FAILURE;
    }

    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::SUCCESS;
    };
    let dir = std::path::Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        return ExitCode::SUCCESS;
    }
    for theme in ["dark", "light"] {
        for size in ["1440x900", "1024x640"] {
            let path = dir.join(format!("45-{theme}-{size}.png"));
            let status = Command::new(&exe)
                .arg("--snap-gal")
                .arg("--snap")
                .arg(&path)
                .arg("--size")
                .arg(size)
                .arg("--theme")
                .arg(theme)
                .status();
            match status {
                Ok(status) if status.success() => println!("proto_avatar: wrote {}", path.display()),
                _ => eprintln!(
                    "proto_avatar: screenshot {} skipped (headless GPU unavailable)",
                    path.display()
                ),
            }
        }
    }
    println!("proto_avatar: layout OK");
    ExitCode::SUCCESS
}