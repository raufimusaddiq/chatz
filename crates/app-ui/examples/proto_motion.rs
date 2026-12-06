//! T-39: the motion gallery. Every motion role loops on its own period inside
//! a rune-kit shell, next to a reduced-motion variant of the same gallery.
//!
//! ```text
//! cargo run -p app-ui --example proto_motion                      # windowed, loops
//! cargo run -p app-ui --example proto_motion -- --snap-motion gallery --snap out.png --at 0.25
//! ```
//!
//! The snapshot mode is a child process of the screenshots below, as in
//! `ui_smoke.rs`: `--snap-motion NAME` plus Rune's own `--snap/--size/--theme`
//! args, at the virtual time `--at` (default 0.25 s — every panel is
//! mid-flight there because the loops all fire on the first poll).

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::motion::{Motion, NORMAL};
use rune::tok;
use rune::{App, AppSpec, Cx, El, GrowthSpec, Tx, col, el, row, text};
use rune_kit::shell::{PaneMotion, PaneState, Sidebar, SidebarRow, SplitView, Toolbar};
use rune_kit::Kit;

/// The five gallery panels' loop periods in seconds. Staggered so one
/// keyframe catches several panels mid-flight.
const PERIODS: [f64; 5] = [0.9, 1.3, 1.7, 1.1, 2.1];

/// The keyframe every screenshot is taken at: mid-flight for all panels
/// (presence fades half done, reflow rows between slots, page dissolved).
const KEYFRAME: f64 = 0.1;

/// Frame 0 is the initial mount and never animates, so the loops start here.
const FIRST_TOGGLE: f64 = 0.05;

struct Demo {
    sidebar: PaneState,
    reduced: bool,
    press: bool,
    rows: usize,
    overlay: bool,
    order: [usize; 4],
    page: usize,
    /// Last fired loop phase per panel; `u32::MAX` fires on the first poll.
    phases: [u32; 5],
}

fn init() -> Demo {
    demo(false)
}

fn init_reduced() -> Demo {
    demo(true)
}

fn demo(reduced: bool) -> Demo {
    Demo {
        sidebar: PaneState::new(232.0).range(160.0, 420.0),
        reduced,
        press: false,
        rows: 2,
        overlay: false,
        order: [0, 1, 2, 3],
        page: 0,
        phases: [u32::MAX; 5],
    }
}

fn spec(reduced: bool) -> AppSpec<Demo> {
    AppSpec {
        poll: Some(poll),
        ..AppSpec::new(
            "Motion gallery",
            (1440.0, 900.0),
            if reduced { init_reduced } else { init },
            view,
        )
    }
}

/// Toggle each panel when its loop period rolls over. A commit no input
/// caused would land at once; the gallery means the motion anyway.
fn poll(s: &mut Demo, now: f64, tx: &mut Tx) -> bool {
    if now < FIRST_TOGGLE {
        return false;
    }
    let mut changed = false;
    for (i, (slot, period)) in s.phases.iter_mut().zip(PERIODS).enumerate() {
        let phase = (now / period) as u32;
        if phase == *slot {
            continue;
        }
        *slot = phase;
        changed = true;
        match i {
            0 => s.press = !s.press,
            1 => s.rows = if s.rows >= 3 { 1 } else { s.rows + 1 },
            2 => s.overlay = !s.overlay,
            3 => s.order.rotate_left(1),
            _ => s.page = (s.page + 1) % 2,
        }
    }
    if changed {
        tx.animated();
    }
    changed
}

fn view(s: &Demo, cx: &mut Cx<Demo>) -> El {
    if s.reduced {
        cx.reduced_motion(true);
    }
    let kit = Kit::neutral(cx.system_dark());
    let m = Motion::new(cx.is_reduced_motion());
    SplitView::new(gallery(s, &m, cx.system_dark(), &kit))
        .sidebar(&s.sidebar, |s: &mut Demo| &mut s.sidebar, sidebar_rows(&kit))
        .toolbar(Toolbar::new().title("Motion gallery (T-39)"))
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .pane_motion(PaneMotion::new().spring(NORMAL))
        .reduced_motion(cx.is_reduced_motion())
        .build(&kit)
}

fn sidebar_rows(kit: &Kit) -> El {
    let mut sidebar = Sidebar::new().label("Motion");
    for (key, title) in [
        ("sb-press", "Hover / press"),
        ("sb-rows", "List rows"),
        ("sb-overlay", "Overlay"),
        ("sb-reflow", "Reflow"),
        ("sb-page", "Page switch"),
    ] {
        sidebar = sidebar.child(
            SidebarRow::new(title)
                .height(32.0)
                .build(kit)
                .key(key),
        );
    }
    sidebar.build(kit)
}

fn gallery(s: &Demo, m: &Motion, dark: bool, kit: &Kit) -> El {
    let c = &kit.c;
    let panel = |key: &'static str, title: &'static str, body: El| {
        col()
            .key(key)
            .grow(1.0)
            .h(240.0)
            .padding(12.0)
            .gap(8.0)
            .radius(kit.radius.md)
            .fill(c.layer_01)
            .border(1.0, c.border_weak)
            .child(text(title).font(kit.ty.ui_medium).color(c.text_base))
            .child(body)
    };
    let strip = row()
        .key("gallery")
        .w_full()
        .gap(12.0)
        .child(panel("panel-press", "Hover / press", press_panel(s, m, dark, kit)))
        .child(panel("panel-rows", "List rows", rows_panel(s, m, kit)))
        .child(panel("panel-overlay", "Overlay", overlay_panel(s, m, kit)))
        .child(panel("panel-reflow", "Reflow", reflow_panel(s, m, kit)))
        .child(panel("panel-page", "Page switch", page_panel(s, m, kit)));
    col()
        .key("gallery-root")
        .w_full()
        .h_full()
        .padding(16.0)
        .gap(12.0)
        .child(
            text("Five motion roles, looping. Reduced motion collapses travel to instant; opacity, colour and presence keep their fade.")
                .font(kit.ty.small)
                .color(c.text_muted)
                .wrap(),
        )
        .child(strip)
}

fn press_panel(s: &Demo, m: &Motion, dark: bool, kit: &Kit) -> El {
    col()
        .key("press-demo")
        .w_full()
        .grow(1.0)
        .center()
        .child(m.control(
            el()
                .key("press-button")
                .role("button")
                .label("Send")
                .w(110.0)
                .h(38.0)
                .center()
                .radius(kit.radius.md)
                .fill(tok::accent(0, dark))
                .scale(if s.press { 0.94 } else { 1.0 })
                .child(text("Send").font(kit.ty.ui_medium).color(rune::Color::WHITE)),
            kit.c.hover,
            kit.c.pressed,
        ))
}

fn rows_panel(s: &Demo, m: &Motion, kit: &Kit) -> El {
    let c = &kit.c;
    let mut list = col().key("rows-demo").w_full().gap(6.0);
    for i in 0..s.rows {
        list = list.child(m.row(
            el()
                .key(format!("row-{i}"))
                .w_full()
                .h(30.0)
                .px(10.0)
                .center_y()
                .radius(kit.radius.sm)
                .fill(c.layer_02)
                .child(text(format!("Message {i}")).font(kit.ty.ui).color(c.text_base)),
        ));
    }
    list
}

fn overlay_panel(s: &Demo, m: &Motion, kit: &Kit) -> El {
    let c = &kit.c;
    let slot = col().key("overlay-slot").w_full().grow(1.0).center();
    if !s.overlay {
        return slot;
    }
    slot.child(m.overlay(
        el()
            .key("overlay-card")
            .w_full()
            .h(72.0)
            .center()
            .radius(kit.radius.md)
            .fill(c.layer_02)
            .border(1.0, c.border_weak)
            .child(text("Panel").font(kit.ty.ui_medium).color(c.text_base)),
    ))
}

fn reflow_panel(s: &Demo, m: &Motion, kit: &Kit) -> El {
    let c = &kit.c;
    let mut list = col().key("reflow-demo").w_full().gap(6.0).growth(GrowthSpec::default());
    for id in s.order {
        list = list.child(m.row(
            el()
                .key(format!("reflow-{id}"))
                .w_full()
                .h(30.0)
                .px(10.0)
                .center_y()
                .radius(kit.radius.sm)
                .fill(c.layer_02)
                .child(text(format!("Room {}", id + 1)).font(kit.ty.ui).color(c.text_base)),
        ));
    }
    list
}

fn page_panel(s: &Demo, m: &Motion, kit: &Kit) -> El {
    let c = &kit.c;
    let (key, title, hint) = if s.page == 0 {
        ("page-home", "Inbox", "Unified chats")
    } else {
        ("page-settings", "Settings", "Preferences")
    };
    m.page(
        col()
            .key(key)
            .w_full()
            .grow(1.0)
            .center()
            .gap(4.0)
            .child(text(title).font(kit.ty.ui_medium).color(c.text_base))
            .child(text(hint).font(kit.ty.small).color(c.text_muted)),
    )
}

fn main() -> ExitCode {
    if let Some(scene) = snap_scene() {
        return snap(scene);
    }
    screenshots();
    App::new(spec(false)).run();
    ExitCode::SUCCESS
}

/// The child mode: `--snap-motion gallery|reduced` plus Rune's own args.
fn snap_scene() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--snap-motion" {
            return args.next();
        }
    }
    None
}

fn snap(scene: String) -> ExitCode {
    let mut keep = Vec::new();
    let mut skip = false;
    for arg in std::env::args().skip(1) {
        if skip {
            skip = false;
            continue;
        }
        if arg == "--snap-motion" {
            skip = true;
            continue;
        }
        keep.push(arg);
    }
    let mut parsed = rune::tooling::Args::parse_from(keep);
    if parsed.snap.is_none() {
        eprintln!("proto_motion: --snap-motion needs --snap PATH");
        return ExitCode::FAILURE;
    }
    if parsed.at.is_none() {
        parsed.at = Some(KEYFRAME);
    }
    // A dark, 1x still keeps the PNG small and matches the windowed default.
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(spec(scene == "reduced")), parsed);
    ExitCode::SUCCESS
}

/// Best effort: a machine without a headless GPU renderer still passes the
/// windowed run; the PNGs are for the ticket report.
fn screenshots() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    const SHOTS: [(&str, &str, &str, &str); 6] = [
        ("gallery", "dark", "1440x900", "gallery-dark-1440x900"),
        ("gallery", "light", "1440x900", "gallery-light-1440x900"),
        ("gallery", "dark", "1024x640", "gallery-dark-1024x640"),
        ("gallery", "light", "1024x640", "gallery-light-1024x640"),
        ("reduced", "dark", "1440x900", "reduced-dark-1440x900"),
        ("reduced", "light", "1024x640", "reduced-light-1024x640"),
    ];
    for (scene, theme, size, file) in SHOTS {
        let path = dir.join(format!("T-39-motion-{file}.png"));
        let status = Command::new(&exe)
            .arg("--snap-motion")
            .arg(scene)
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(size)
            .arg("--theme")
            .arg(theme)
            .arg("--at")
            .arg(KEYFRAME.to_string())
            .status();
        match status {
            Ok(status) if status.success() => println!("proto_motion: wrote {}", path.display()),
            _ => eprintln!(
                "proto_motion: screenshot {} skipped (headless GPU unavailable)",
                path.display()
            ),
        }
    }
}