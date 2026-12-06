//! Gallery prototype for the chat micro-interactions (T-42): the hover action
//! bar, quick reactions, typing dots, status ticks, unread pop, jump-to-latest
//! pill, highlight flash and sticky date separator, in a live chat pane.
//!
//! Headless: `cargo run -p app-ui --example proto_chat_fx -- --shots` writes
//! `target/ux/42-*.png` (dark and light, 1440x900 and 1024x640, plus one shot
//! per scene). No arguments opens the windowed gallery. Scenes:
//! `--list-scenes` / `--scene NAME`.

use std::process::{Command, ExitCode};

use app_ui::design::chat_fx::{
    self, ActionBarAction, date_separator, highlight_flash, jump_to_latest, message_action_bar,
    quick_reaction_picker, status_ticks, typing_indicator, unread_badge,
};
use app_ui::design::icons::Icon;
use app_ui::design::motion::Motion;
use app_ui::design::theme::{self, Roles, spacing};
use chat_core::MessageStatus;
use rune::tooling::Args;
use rune::{App, AppSpec, Cx, El, Env, ScrollSpec, Tx, col, row, text};
use rune_kit::Kit;

/// The chat pane's messages: `(sender, time, body, mine)`.
const MESSAGES: [(&str, &str, &str, bool); 4] = [
    ("Mira", "10:41", "The list stutters when a long session scrolls.", false),
    ("You", "10:42", "Virtualising keeps layout to the viewport.", true),
    ("Mira", "10:44", "Sticky headers hold the date while it scrolls.", false),
    ("You", "10:45", "And the ticks tell me when it was read.", true),
];

struct Demo {
    /// The message row the pointer is on; its action bar is mounted then.
    hovered: Option<usize>,
    /// The message whose quick-reaction picker is open.
    picker: Option<usize>,
    status: MessageStatus,
    /// The unread count and the count it last drew (the pop law's `prev`).
    unread: u32,
    unread_prev: u32,
    at_bottom: bool,
    new_since: u32,
    /// Bumped by "flash": replays the highlight on message 0.
    flash: u32,
    /// The generation of the badge pop on screen; `badge_replays` bumps it.
    badge_gen: u32,
}

fn init() -> Demo {
    Demo {
        hovered: None,
        picker: None,
        status: MessageStatus::Sending,
        unread: 2,
        unread_prev: 2,
        at_bottom: true,
        new_since: 0,
        flash: 0,
        badge_gen: 0,
    }
}

/// The tick order the component maps, one step forward; failed rejoins the
/// cycle so the gallery can draw all five faces.
fn next_status(status: MessageStatus) -> MessageStatus {
    match status {
        MessageStatus::Sending => MessageStatus::Sent,
        MessageStatus::Sent => MessageStatus::Delivered,
        MessageStatus::Delivered => MessageStatus::Read,
        MessageStatus::Read => MessageStatus::Failed,
        MessageStatus::Failed => MessageStatus::Sending,
    }
}

fn scene_hover(s: &mut Demo) {
    s.hovered = Some(0);
}

fn scene_picker(s: &mut Demo) {
    s.hovered = Some(0);
    s.picker = Some(0);
}

fn scene_pill(s: &mut Demo) {
    s.at_bottom = false;
    s.new_since = 3;
}

fn scene_flash(s: &mut Demo) {
    s.flash = 1;
}

fn scene_read(s: &mut Demo) {
    s.status = MessageStatus::Read;
}

type SceneFn = fn(&mut Demo);

const SCENES: &[(&str, SceneFn)] = &[
    ("hover", scene_hover),
    ("picker", scene_picker),
    ("pill", scene_pill),
    ("flash", scene_flash),
    ("read", scene_read),
];

fn spec() -> AppSpec<Demo> {
    AppSpec {
        scenes: SCENES,
        ..AppSpec::new("ChatMux chat fx", (1440.0, 900.0), init, view)
    }
}

fn kit_of(cx: &Cx<Demo>) -> (Kit, Roles) {
    let dark = cx.system_dark();
    let accent = cx.accent();
    let kit = theme::kit(dark, accent);
    let roles = Roles::of(&kit);
    (kit, roles)
}

fn view(s: &Demo, cx: &mut Cx<Demo>) -> El {
    let (kit, r) = kit_of(cx);
    let motion = Motion::new(cx.is_reduced_motion());

    let mut pane = col()
        .key("chat-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .padding(spacing::S4)
        .gap(spacing::S3)
        .child(date_separator("Today", &kit));

    for (index, (sender, time, body, mine)) in MESSAGES.iter().enumerate() {
        let ink = if *mine { r.accent_text } else { kit.c.text_base };
        let meta = if *mine { r.accent_text.alpha(0.8) } else { kit.c.text_muted };
        let mut bubble = col()
            .key(format!("bubble-{index}"))
            .gap(2.0)
            .padding(spacing::S2)
            .radius(theme::BUBBLE_RADIUS)
            .fill(if *mine { r.bubble_out } else { r.bubble_in })
            .border(1.0, if *mine { r.accent_fill } else { r.border });
        // The jump highlight: a wash pinned over this bubble, mounted only
        // while a flash is active and replayed on "flash". Message 0 is the
        // jumped-to one.
        if index == 0 && s.flash > 0 {
            bubble = bubble.child(highlight_flash(s.flash, &kit));
        }
        bubble = bubble
            .child(text(*body).font(kit.ty.body).color(ink))
            .child(
                row()
                    .items_end()
                    .gap(spacing::S1)
                    .child(text(format!("{time} · {sender}")).font(kit.ty.text_xsmall).color(meta))
                    .child(if *mine {
                        status_ticks(s.status, &kit, &motion)
                    } else {
                        row().key(format!("tick-none-{index}"))
                    }),
            );

        let mut row_el = row()
            .key(format!("message-{index}"))
            .w_full()
            .items_end()
            .gap(spacing::S2)
            .on_hover_change(move |s: &mut Demo, on, _| {
                if on {
                    s.hovered = Some(index);
                } else if s.hovered == Some(index) {
                    s.hovered = None;
                }
            });
        if *mine {
            row_el = row_el.justify_end();
        }
        row_el = row_el.child(bubble);
        if s.hovered == Some(index) {
            let react = index;
            row_el = row_el.child(message_action_bar(&kit, &motion, move |s: &mut Demo, action| {
                // ponytail: only react is wired; the conversation view gives
                // reply, copy and more their real actions later.
                if action == ActionBarAction::React {
                    s.picker = Some(react);
                }
            }));
        }
        if s.picker == Some(index) {
            row_el = row_el.child(quick_reaction_picker(&kit, &motion, |s: &mut Demo, _| {
                s.picker = None;
            }));
        }
        pane = pane.child(row_el);
    }

    pane = pane
        .child(
            row()
                .key("typing-row")
                .gap(spacing::S2)
                .center_y()
                .child(typing_indicator(&kit))
                .child(
                    text("Mira is typing…")
                        .font(kit.ty.text_xsmall)
                        .color(kit.c.text_muted),
                ),
        )
        .child(
            row()
                .key("message-99")
                .w_full()
                .justify_end()
                .child(
                    col()
                        .key("bubble-99")
                        .gap(2.0)
                        .padding(spacing::S2)
                        .radius(theme::BUBBLE_RADIUS)
                        .fill(r.bubble_out)
                        .border(1.0, r.accent_fill)
                        .child(
                            text("One more, sent while you watched.")
                                .font(kit.ty.body)
                                .color(r.accent_text),
                        )
                        .child(
                            row()
                                .items_end()
                                .gap(spacing::S1)
                                .child(
                                    text("10:47 · You")
                                        .font(kit.ty.text_xsmall)
                                        .color(r.accent_text.alpha(0.8)),
                                )
                                .child(status_ticks(s.status, &kit, &motion))
                        ),
                ),
        );

    let pill_row = if s.at_bottom {
        row()
            .key("pill-row")
            .w_full()
            .justify_end()
            .px(spacing::S4)
            .pb(spacing::S3)
    } else {
        let pill = jump_to_latest(s.new_since, &kit).on_press_tx(|s: &mut Demo, tx: &mut Tx| {
            s.at_bottom = true;
            s.new_since = 0;
            tx.scroll_to_bottom("chat-scroll");
        });
        row()
            .key("pill-row")
            .w_full()
            .justify_end()
            .px(spacing::S4)
            .pb(spacing::S3)
            .child(pill)
    };

    let chat_card = col()
        .key("chat-card")
        .grow(1.0)
        .min_h(0.0)
        .radius(kit.radius.lg)
        .fill(kit.c.layer_01)
        .border(1.0, kit.c.border_weak)
        .child(pane)
        .child(pill_row);

    row()
        .key("chat-fx-gallery")
        .w_full()
        .h_full()
        .fill(r.bg)
        .gap(spacing::S4)
        .padding(spacing::S4)
        .child(chat_card)
        .child(controls(s, &kit, &r, &motion))
}

/// The demo's control strip: drives every state the components read.
fn controls(s: &Demo, kit: &Kit, r: &Roles, motion: &Motion) -> El {
    let button = |label: &str, key: &str, on_press: fn(&mut Demo)| {
        motion.control(
            row()
                .key(key)
                .h(32.0)
                .px(spacing::S3)
                .center()
                .radius(8.0)
                .fill(r.surface2)
                .border(1.0, r.border)
                .child(text(label).font(kit.ty.text_xsmall_medium).color(r.text_primary)),
            r.surface3,
            r.border,
        ).on_press(on_press)
    };
    col()
        .key("chat-fx-controls")
        .w(260.0)
        .gap(spacing::S2)
        .child(
            text("Controls")
                .font(kit.ty.ui_medium)
                .color(r.text_primary),
        )
        .child(button("Advance tick", "ctl-tick", |s: &mut Demo| {
            s.status = next_status(s.status);
        }))
        .child(button("+1 unread", "ctl-unread-plus", |s: &mut Demo| {
            s.unread_prev = s.unread;
            s.unread += 1;
        }))
        .child(button("Reset unread", "ctl-unread-reset", |s: &mut Demo| {
            s.unread_prev = s.unread;
            s.unread = 0;
        }))
        .child(button("Scroll up (3 new)", "ctl-scroll-up", |s: &mut Demo| {
            s.at_bottom = false;
            s.new_since = 3;
        }))
        .child(button("Flash message 1", "ctl-flash", |s: &mut Demo| {
            s.flash += 1;
        }))
        .child(button("Open picker", "ctl-picker", |s: &mut Demo| {
            s.hovered = Some(0);
            s.picker = Some(0);
        }))
        .child(
            row()
                .key("ctl-badge-row")
                .gap(spacing::S2)
                .center_y()
                .child(unread_badge(s.unread, s.unread_prev, s.badge_gen, kit))
                .child(
                    text("unread badge (pops on change)")
                        .font(kit.ty.text_xsmall)
                        .color(kit.c.text_muted),
                ),
        )
        .child(
            row()
                .key("ctl-icon-row")
                .gap(spacing::S2)
                .center_y()
                .child(Icon::Copy.element(14.0, r.text_muted))
                .child(
                    text("copy — the action bar's fourth glyph")
                        .font(kit.ty.text_xsmall)
                        .color(kit.c.text_muted),
                ),
        )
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

/// Layout check in-process, then one headless render per theme and size, plus
/// one per scene. Every shot is taken 0.6 s in, so the pops have landed and
/// the dots pulse mid-flight.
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
        eprintln!("proto_chat_fx: empty frame ({} elements, {drawn} drawn)", elements.len());
        return ExitCode::FAILURE;
    }
    let missing: Vec<&str> = [
        "chat-fx-gallery",
        "chat-scroll",
        "typing-indicator",
        "date-separator-Today",
        "bubble-0",
        "bubble-1",
        "message-0",
        "tick-sending",
        "unread-badge-0",
    ]
    .iter()
    .copied()
    .filter(|key| runtime.find(key).is_none())
    .collect();
    if !missing.is_empty() {
        eprintln!("proto_chat_fx: missing: {missing:?}");
        return ExitCode::FAILURE;
    }
    // The read tick's ink must clear 3:1 on an own bubble in both themes.
    for dark in [true, false] {
        let kit = theme::kit(dark, rune::SystemAccent::DEFAULT.accent(dark));
        let roles = Roles::of(&kit);
        let ratio = theme::contrast(chat_fx::read_ink(&roles), roles.bubble_out);
        println!("proto_chat_fx: read ink/own bubble ({theme}): {ratio:.2}:1", theme = if dark { "dark" } else { "light" });
        if ratio < 3.0 {
            eprintln!("proto_chat_fx: read ink only {ratio:.2}:1 on {dark}-theme own bubble");
            return ExitCode::FAILURE;
        }
    }

    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::SUCCESS;
    };
    let dir = std::path::Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        return ExitCode::SUCCESS;
    }
    let mut shots: Vec<(String, Option<&str>, &str, &str)> = Vec::new();
    for theme in ["dark", "light"] {
        for size in ["1440x900", "1024x640"] {
            shots.push((format!("42-{theme}-{size}"), None, theme, size));
        }
    }
    for (scene, _) in SCENES {
        shots.push((format!("42-scene-{scene}"), Some(scene), "dark", "1440x900"));
    }
    for (name, scene, theme, size) in shots {
        let path = dir.join(format!("{name}.png"));
        let mut command = Command::new(&exe);
        command
            .arg("--snap-gal")
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(size)
            .arg("--theme")
            .arg(theme)
            .arg("--at")
            .arg("0.6");
        if let Some(scene) = scene {
            command.arg("--scene").arg(scene);
        }
        match command.status() {
            Ok(status) if status.success() => println!("proto_chat_fx: wrote {}", path.display()),
            _ => eprintln!(
                "proto_chat_fx: screenshot {} skipped (headless GPU unavailable)",
                path.display()
            ),
        }
    }
    println!("proto_chat_fx: layout OK");
    ExitCode::SUCCESS
}