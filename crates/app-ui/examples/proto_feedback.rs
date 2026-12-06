//! T-41 prototype gallery: the feedback components — toast stack, skeleton
//! loaders, sync progress and empty states — in the active theme.
//!
//! - `cargo run -p app-ui --example proto_feedback` — windowed, try it live
//!   (push toasts, hover the stack to pause its timers).
//! - `cargo run -p app-ui --example proto_feedback -- --snap-all` — headless:
//!   layout check plus dark/light PNGs at 1440x900 and 1024x640 into
//!   `target/ux/`, one child process per shot (the ui_smoke approach).

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::feedback::{
    EmptyPreset, ToastDeck, ToastKind, ToastMsg, ToastSpec, empty_state, message_list_skeleton,
    room_list_skeleton, sync_progress,
};
use rune::{App, AppSpec, Cx, El, Env, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Loader, Spinner, root};

/// Snapshot sizes and themes, in shot order.
const SHOTS: [(&str, u32, u32); 4] = [
    ("dark", 1440, 900),
    ("light", 1440, 900),
    ("dark", 1024, 640),
    ("light", 1024, 640),
];

/// The gallery's state: the toast stack and the app clock its timers run on.
#[derive(Debug)]
struct Gallery {
    toasts: ToastDeck,
    now: f64,
}

fn gallery_init() -> Gallery {
    let mut gallery = Gallery { toasts: ToastDeck::new(), now: 0.0 };
    // Seed the stack past its cap on purpose: the oldest toast (info) is
    // dismissed first, so a still shows the bound made visible — three
    // toasts, the error among them persisting (it carries no timer).
    gallery.toasts.show(
        ToastSpec::new(ToastKind::Info, "Signed in").description("Welcome back."),
        0.0,
    );
    gallery.toasts.show(
        ToastSpec::new(ToastKind::Success, "Telegram linked").description("History recovered."),
        0.0,
    );
    gallery.toasts.show(
        ToastSpec::new(ToastKind::Warn, "Slow network").description("Sync may take a moment."),
        0.0,
    );
    gallery.toasts.show(
        ToastSpec::new(ToastKind::Error, "Send failed")
            .description("Message not delivered.")
            .action("Retry", true, ToastMsg::Retry),
        0.0,
    );
    gallery
}

fn gallery_spec() -> AppSpec<Gallery> {
    let mut spec = AppSpec::new("ChatMux feedback", (1440.0, 900.0), gallery_init, gallery);
    spec.poll = Some(poll);
    spec
}

/// The app clock: every frame steps the toast timers; true when one closed.
fn poll(s: &mut Gallery, now: f64, _tx: &mut Tx) -> bool {
    s.now = now;
    s.toasts.tick(now)
}

/// A titled card in the kit's tokens: an inset rounded surface with a soft
/// border, as the demo's content cards are.
fn card(k: &Kit, title: &str, body: El) -> El {
    col()
        .gap(12.0)
        .padding(16.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
        .child(body)
}

fn kind_button(k: &Kit, kind: ToastKind) -> El {
    let label = match kind {
        ToastKind::Info => "Info",
        ToastKind::Success => "Success",
        ToastKind::Warn => "Warn",
        ToastKind::Error => "Error",
    };
    Button::new(label)
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .on_press(move |s: &mut Gallery| {
            s.toasts.show(ToastSpec::new(kind, format!("{label} toast")), s.now);
        })
        .build(k)
}

fn toast_card(k: &Kit) -> El {
    col()
        .key("toast-card")
        .gap(12.0)
        .w(380.0)
        .child(
            text("The stack holds three; the oldest goes first. Hover it to pause the timers. Errors stay until dismissed.")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .gap(8.0)
                .flex_wrap()
                .children(ToastKind::ALL.iter().map(|&kind| kind_button(k, kind))),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    Button::new("With action")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut Gallery| {
                            s.toasts.show(
                                ToastSpec::new(ToastKind::Info, "History marked read")
                                    .action("Undo", false, ToastMsg::Undo),
                                s.now,
                            );
                        })
                        .build(k),
                )
                .child(
                    Button::new("Dismiss all")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut Gallery| s.toasts.dismiss(None, s.now))
                        .build(k),
                ),
        )
}

fn sync_card(k: &Kit) -> El {
    col()
        .key("sync-card")
        .gap(16.0)
        .w(380.0)
        .child(sync_progress(k, "sync-telegram", "Telegram · syncing history", Some(0.62)))
        .child(sync_progress(k, "sync-whatsapp", "WhatsApp · reconnecting", None))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(Loader::new().build(k))
                .child(
                    text("Loader — activity that isn't AI")
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                )
                .child(Spinner::new().build(k))
                .child(text("Spinner — AI activity").font(k.ty.small).color(k.c.text_muted)),
        )
}

fn skeleton_card(k: &Kit, title: &str, body: El) -> El {
    card(k, title, el().w(380.0).child(body))
}

fn empty_card(k: &Kit) -> El {
    row()
        .key("empty-card")
        .gap(12.0)
        .items_start()
        .children(EmptyPreset::ALL.iter().map(|&preset| {
            el()
                .w(200.0)
                .border(1.0, k.c.border_muted)
                .radius(k.radius.md)
                .child(empty_state(k, preset, |s: &mut Gallery| {
                    s.toasts.show(ToastSpec::new(ToastKind::Info, "Action fired"), s.now);
                }))
        }))
}

fn gallery(s: &Gallery, cx: &mut Cx<Gallery>) -> El {
    let k = Kit::neutral(cx.system_dark());
    let cards = row()
        .key("feedback-cards")
        .gap(16.0)
        .items_start()
        .flex_wrap()
        .child(card(&k, "Toasts", toast_card(&k)))
        .child(card(&k, "Sync", sync_card(&k)))
        .child(skeleton_card(&k, "Room list — loading", room_list_skeleton(&k, 5)))
        .child(skeleton_card(&k, "Messages — loading", message_list_skeleton(&k, 4)))
        .child(card(&k, "Empty states", empty_card(&k)));

    let base = col()
        .key("feedback-gallery")
        .w_full()
        .h_full()
        .fill(k.c.page)
        .gap(16.0)
        .px(24.0)
        .py(20.0)
        .child(text("ChatMux feedback").font(k.ty.body_medium).color(k.c.text_base))
        .child(cards);

    let region = s.toasts.build(
        &k,
        |s: &mut Gallery, id| s.toasts.dismiss(Some(id), s.now),
        |s: &mut Gallery, id, msg| match msg {
            ToastMsg::Retry => {
                s.toasts.show(
                    ToastSpec::new(ToastKind::Error, "Send failed")
                        .description("Still retrying.")
                        .action("Retry", true, ToastMsg::Retry),
                    s.now,
                );
            }
            ToastMsg::Undo => {
                s.toasts.dismiss(Some(id), s.now);
            }
            ToastMsg::Open => {}
        },
        |s: &mut Gallery, inside| s.toasts.hover(inside, s.now),
    );
    root(base, [region])
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--snap") {
        return child();
    }
    if args.iter().any(|arg| arg == "--snap-all") {
        return shots();
    }
    App::new(gallery_spec()).run();
    ExitCode::SUCCESS
}

/// Child mode: one headless PNG at the size and theme the parent passed.
fn child() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut parsed = rune::tooling::Args::parse_from(args);
    // 1x keeps the PNGs small and matches the windowed default.
    parsed.scale = Some(1.0);
    // Mid-sweep (SHIMMER_PERIOD / 2), so the still shows the sheen.
    parsed.at = Some(0.8);
    rune::tooling::headless(App::new(gallery_spec()), parsed);
    ExitCode::SUCCESS
}

/// Parent mode: the layout check, then one child process per shot.
fn shots() -> ExitCode {
    if let Err(reason) = layout_check() {
        eprintln!("proto_feedback: {reason}");
        return ExitCode::FAILURE;
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("proto_feedback: no current exe");
        return ExitCode::FAILURE;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("proto_feedback: cannot create {}", dir.display());
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    for (theme, width, height) in SHOTS {
        let path = dir.join(format!("t41-feedback-{theme}-{width}x{height}.png"));
        let status = Command::new(&exe)
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(format!("{width}x{height}"))
            .arg("--theme")
            .arg(theme)
            .arg("--scale")
            .arg("1.0")
            .status();
        match status {
            Ok(status) if status.success() => println!("proto_feedback: wrote {}", path.display()),
            _ => {
                eprintln!("proto_feedback: {} skipped (headless GPU unavailable)", path.display());
                failed = true;
            }
        }
    }
    if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

/// Every card must lay out with a drawn frame, in both appearances, and the
/// seeded stack must show the bound: three toasts, the oldest evicted.
fn layout_check() -> Result<(), String> {
    for dark in [true, false] {
        let mut runtime =
            App::new(gallery_spec()).headless_runtime((1440.0, 900.0), Env::new(dark, 1.0));
        runtime.frame(0.0);
        runtime.frame(0.0);
        let elements = runtime.elements();
        let drawn = elements
            .iter()
            .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
            .count();
        if elements.is_empty() || drawn == 0 {
            return Err(format!("empty frame ({drawn} drawn)"));
        }
        for key in [
            "feedback-gallery",
            "feedback-cards",
            "toast-card",
            "sync-card",
            "skeleton-rooms",
            "skeleton-messages",
            "sync-telegram",
            "sync-whatsapp",
            "empty-no-chats",
            "empty-no-results",
            "empty-signed-out",
            "toast-region",
        ] {
            if runtime.find(key).is_none() {
                return Err(format!("{key}: missing"));
            }
        }
        // The cap (law toast_queue_bounded): the seeded info toast was the
        // oldest and is gone; the three newer ones remain.
        if runtime.find("Info:Signed in").is_some() {
            return Err(String::from("Info:Signed in: the cap did not evict the oldest toast"));
        }
        for key in ["Success:Telegram linked", "Warn:Slow network", "Error:Send failed"] {
            if runtime.find(key).is_none() {
                return Err(format!("{key}: toast missing"));
            }
        }
    }
    Ok(())
}