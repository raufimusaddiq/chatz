//! T-41: Feedback — the app always tells the user what's happening.
//!
//! - [`ToastDeck`]: the toast stack — info/success/warn/error toasts with
//!   auto-dismiss, pause on hover, action buttons and a bounded queue (laws
//!   `toast_queue_bounded`, `toast_errors_persist`). Built on Rune's own Sonner
//!   machine (`rune_kit::ToastStack`: timers, hover pause, coalescing) and its
//!   `Toast`/`ToastRegion` cards.
//! - [`room_list_skeleton`], [`message_list_skeleton`]: placeholder loaders
//!   with a sliding sheen. The sheen is Rune's own shimmer recipe — a
//!   `LoopSpec::slide` window (`rune/src/runtime/paint/slide.rs`) at a constant
//!   speed ("LINEAR sweeps at a constant speed (a shimmer)", rune-motion) —
//!   clipped to the bar. Reduced motion holds the sweep's midpoint, so both
//!   skeletons respect it with no app code. (rune-fx's `Fx::shimmer` was
//!   researched and passed over: it rides the `FxLayer`/`FxRenderer` compositor
//!   pass, which the app's plain window does not have.)
//! - [`sync_progress`]: the sidebar's sync bar — `rune_kit::Progress` with the
//!   platform's label and percentage; `None` is indeterminate.
//! - [`empty_state`]: no chats / no results / signed out — an icon and one
//!   action.
//!
//! Rationale, sources, tokens and screenshots: `docs/design/feedback.md`.

use rune::{Color, El, Easing, Icon as RuneIcon, LoopSpec, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, Progress, Toast, ToastEntry, ToastEvent, ToastRegion,
    ToastStack,
};

use crate::design::icons::Icon;

// ---------------------------------------------------------------------------
// Laws
// ---------------------------------------------------------------------------

/// Toasts the stack shows; the queue is trimmed to this, oldest first.
/// Sonner's `visibleToasts`, and Rune's own `toast_stack::VISIBLE`.
pub const MAX_VISIBLE: usize = 3;

/// Seconds a non-error toast counts down before it dismisses itself. An error
/// carries no timer: it persists until dismissed. Sonner's default duration.
const TOAST_SECS: f64 = 5.0;

/// The sheen's period, seconds: every sheen shares the wall clock's phase (as
/// every Rune spinner does). The band enters and leaves fully outside the bar
/// (`[-1, 2]` fractions of its own width), so the wrap is seamless; a still
/// frame renders at `--at period/2`, mid-sweep. Under reduced motion the
/// runtime holds the sweep's midpoint.
const SHIMMER_PERIOD: f64 = 1.6;

/// Mirrors `tq_trim`: how many of the queue's oldest entries a push must
/// dismiss to stay within `cap`. Called by [`ToastDeck::show`], which drops
/// that many oldest ids.
///
/// LAW: toast_queue_bounded
pub fn evict_count(len: usize, cap: usize) -> usize {
    len.saturating_sub(cap)
}

/// Mirrors `auto_closes`: only a non-error toast counts down. Called by
/// [`ToastDeck::show`] to pick a toast's timer.
///
/// LAW: toast_errors_persist
pub fn auto_closes(err: bool) -> bool {
    !err
}

// ---------------------------------------------------------------------------
// Glyphs the app's icon set does not carry (Lucide, ISC — same bodies the
// bundled `assets/icons/*.svg` carry; promoting them into `design::icons` is
// the upgrade path).
// ---------------------------------------------------------------------------

static INFO_GLYPH: RuneIcon = RuneIcon {
    name: "info",
    view: 24.0,
    body: r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10" /><path d="M12 16v-4" /><path d="M12 8h.01" /></svg>"#,
};

static WARN_GLYPH: RuneIcon = RuneIcon {
    name: "triangle-alert",
    view: 24.0,
    body: r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3" /><path d="M12 9v4" /><path d="M12 17h.01" /></svg>"#,
};

static CHATS_GLYPH: RuneIcon = RuneIcon {
    name: "messages-square",
    view: 24.0,
    body: r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 9a2 2 0 0 1-2 2H6l-4 4V4a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2z" /><path d="M18 10h2a2 2 0 0 1 2 2v11l-4-4h-6a2 2 0 0 1-2-2v-1" /></svg>"#,
};

static USER_GLYPH: RuneIcon = RuneIcon {
    name: "user-round",
    view: 24.0,
    body: r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8" r="5" /><path d="M20 21a8 8 0 0 0-16 0" /></svg>"#,
};

// ---------------------------------------------------------------------------
// Toasts
// ---------------------------------------------------------------------------

/// A toast's role: which glyph and status colour it draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warn,
    Error,
}

impl ToastKind {
    /// Every kind, in gallery order.
    pub const ALL: [ToastKind; 4] = [
        ToastKind::Info,
        ToastKind::Success,
        ToastKind::Warn,
        ToastKind::Error,
    ];

    fn is_error(self) -> bool {
        matches!(self, ToastKind::Error)
    }

    fn glyph(self) -> &'static RuneIcon {
        match self {
            ToastKind::Info => &INFO_GLYPH,
            ToastKind::Success => Icon::Check.glyph(),
            ToastKind::Warn => &WARN_GLYPH,
            ToastKind::Error => Icon::Error.glyph(),
        }
    }

    /// The role's icon colour from the kit's status palette.
    fn ink(self, k: &Kit) -> Color {
        match self {
            ToastKind::Info => k.c.info.icon,
            ToastKind::Success => k.c.success.icon,
            ToastKind::Warn => k.c.warning.icon,
            ToastKind::Error => k.c.danger.icon,
        }
    }

    /// The 16 point leading element of a toast, as `Toast::lead` takes it.
    fn lead(self, k: &Kit) -> El {
        icon(self.glyph(), 16.0).color(self.ink(k))
    }
}

/// What an action button means to the app. Screens match on it; the feedback
/// module owns the vocabulary.
///
/// ponytail: three messages cover the gallery and the screens this ticket
/// seeds; add variants as integration needs them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastMsg {
    Retry,
    Undo,
    Open,
}

#[derive(Clone, Debug, PartialEq)]
struct ToastAction {
    label: String,
    primary: bool,
    msg: ToastMsg,
}

/// One toast: its role, title, optional description and optional action.
/// [`ToastStack`] coalesces copies by key (role + title), as Sonner's registry
/// does: a copy of the front toast updates in place and pulses instead of
/// stacking.
#[derive(Clone, Debug, PartialEq)]
pub struct ToastSpec {
    kind: ToastKind,
    title: String,
    description: Option<String>,
    action: Option<ToastAction>,
}

impl ToastSpec {
    pub fn new(kind: ToastKind, title: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            description: None,
            action: None,
        }
    }

    pub fn description(self, d: impl Into<String>) -> Self {
        Self { description: Some(d.into()), ..self }
    }

    pub fn action(self, label: impl Into<String>, primary: bool, msg: ToastMsg) -> Self {
        Self {
            action: Some(ToastAction { label: label.into(), primary, msg }),
            ..self
        }
    }

    fn key(&self) -> String {
        format!("{:?}:{}", self.kind, self.title)
    }
}

/// The app's toast stack: a bounded [`ToastStack`] of [`ToastSpec`]s.
///
/// Time flows through [`ToastDeck::show`], [`ToastDeck::tick`] (the app clock)
/// and [`ToastDeck::hover`] (the pointer over the region — every timer pauses
/// while it holds and resumes with what it had left, as Sonner does).
#[derive(Debug)]
pub struct ToastDeck {
    stack: ToastStack<ToastSpec>,
}

impl ToastDeck {
    pub fn new() -> Self {
        Self { stack: ToastStack::default() }
    }

    /// Shows a toast. An error never counts down (law `toast_errors_persist`);
    /// the queue is trimmed to [`MAX_VISIBLE`], oldest first (law
    /// `toast_queue_bounded`).
    pub fn show(&mut self, spec: ToastSpec, now: f64) {
        let secs = auto_closes(spec.kind.is_error()).then_some(TOAST_SECS);
        let key = spec.key();
        let _ = self.stack.step(ToastEvent::Shown { key, options: spec, secs, now });
        let evictions = evict_count(self.stack.entries().len(), MAX_VISIBLE);
        let doomed: Vec<u64> =
            self.stack.entries().iter().take(evictions).map(|entry| entry.id).collect();
        for id in doomed {
            let _ = self.stack.step(ToastEvent::Dismissed { id: Some(id), now });
        }
    }

    /// One toast closed (its close button, an action, the app), or every toast
    /// (`None`).
    pub fn dismiss(&mut self, id: Option<u64>, now: f64) {
        let _ = self.stack.step(ToastEvent::Dismissed { id, now });
    }

    /// The clock reached a timer: toasts whose time is up close. Returns
    /// whether any closed, so a poll can report the change.
    pub fn tick(&mut self, now: f64) -> bool {
        let before = self.stack.entries().len();
        let _ = self.stack.step(ToastEvent::Tick { now });
        before != self.stack.entries().len()
    }

    /// The pointer came onto the stack or left it.
    pub fn hover(&mut self, inside: bool, now: f64) {
        let event = if inside {
            ToastEvent::PointerOver { now }
        } else {
            ToastEvent::PointerLeft { now }
        };
        let _ = self.stack.step(event);
    }

    /// The visible toasts, oldest first.
    pub fn entries(&self) -> &[ToastEntry<ToastSpec>] {
        self.stack.entries()
    }

    /// Renders the stack as a [`ToastRegion`] (32×48 from the window's
    /// bottom-right, 12 apart): each toast with its role's glyph and colour,
    /// its description, its action and a close button. The handlers reach the
    /// app state `S`; mount the result at the root (rune_kit's `root`) so the
    /// region pins above the screens.
    ///
    /// ponytail: the region renders every visible toast at full size; Sonner's
    /// collapsed peek/shrink stack (`ToastStack::place`) is left for the day a
    /// screen asks for it.
    pub fn build<S: 'static>(
        &self,
        k: &Kit,
        on_dismiss: impl Fn(&mut S, u64) + 'static + Clone,
        on_action: impl Fn(&mut S, u64, ToastMsg) + 'static + Clone,
        on_hover: impl Fn(&mut S, bool) + 'static,
    ) -> El {
        let mut region = ToastRegion::new();
        for entry in self.stack.entries() {
            let mut toast = Toast::new(entry.key.clone(), &entry.options.title);
            if let Some(description) = &entry.options.description {
                toast = toast.description(description.clone());
            }
            toast = toast.lead(entry.options.kind.lead(k));
            if let Some(action) = &entry.options.action {
                let msg = action.msg;
                let id = entry.id;
                let dispatch = on_action.clone();
                toast = toast.action(k, &action.label, action.primary, move |s: &mut S, _tx| {
                    dispatch(s, id, msg);
                });
            }
            let id = entry.id;
            let close = on_dismiss.clone();
            toast = toast.on_close(move |s: &mut S| close(s, id));
            region = region.toast(toast.build(k));
        }
        region.build(k).on_hover_change(move |s: &mut S, inside, _tx| on_hover(s, inside))
    }
}

impl Default for ToastDeck {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Skeleton loaders
// ---------------------------------------------------------------------------

/// The sheen: Rune's shimmer recipe — a `LoopSpec::slide` window at a constant
/// speed, half the bar's width so `[-1, 2]` (fractions of its own size) sweeps
/// it fully across, clipped inside the bar. The gradient's ends are the bar's
/// own colour, so the band has no seams.
fn sheen(k: &Kit) -> El {
    el()
        .absolute(0.0, 0.0)
        .w_frac(0.5)
        .h_full()
        .linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, k.c.layer_02), (0.5, k.c.layer_03), (1.0, k.c.layer_02)],
        )
        .looping(LoopSpec::slide(SHIMMER_PERIOD, [-1.0, 0.0], [2.0, 0.0]).easing(Easing::LINEAR))
        .a11y_hidden()
}

/// One placeholder bar: a kit elevation step, clipped to its radius, with the
/// sheen sliding inside.
fn bar(k: &Kit, width: f32, height: f32, radius: f32) -> El {
    el()
        .w_frac(width)
        .h(height)
        .radius(radius)
        .fill(k.c.layer_02)
        .clip_rounded(radius)
        .child(sheen(k))
        .a11y_hidden()
}

/// The avatar placeholder: a circle of the same step and sheen.
fn dot(k: &Kit, diameter: f32) -> El {
    el()
        .size(diameter, diameter)
        .radius(diameter / 2.0)
        .fill(k.c.layer_02)
        .clip_rounded(diameter / 2.0)
        .child(sheen(k))
        .a11y_hidden()
}

/// The room list's skeleton: an avatar dot plus a name and a meta bar per row.
/// Widths vary by row so the shimmer reads as content, not stripes.
pub fn room_list_skeleton(k: &Kit, rows: usize) -> El {
    let mut list = col()
        .key("skeleton-rooms")
        .role("progressbar")
        .label("Loading")
        .w_full()
        .gap(16.0);
    for i in 0..rows {
        let name = 0.55 + (i % 3) as f32 * 0.12;
        list = list.child(
            row()
                .key(format!("skeleton-room-{i}"))
                .w_full()
                .gap(12.0)
                .center_y()
                .child(dot(k, 40.0))
                .child(
                    col()
                        .grow(1.0)
                        .gap(8.0)
                        .child(bar(k, name, 12.0, 6.0))
                        .child(bar(k, name * 0.7, 10.0, 5.0)),
                ),
        );
    }
    list
}

/// The message list's skeleton: alternating incoming and outgoing bubbles, as
/// the chat view lays them out.
pub fn message_list_skeleton(k: &Kit, rows: usize) -> El {
    let mut list = col()
        .key("skeleton-messages")
        .role("progressbar")
        .label("Loading")
        .w_full()
        .gap(12.0);
    for i in 0..rows {
        let width = 0.45 + (i % 3) as f32 * 0.1;
        let bubble = bar(k, width, if i % 2 == 0 { 40.0 } else { 32.0 }, 12.0);
        let line = if i % 2 == 0 {
            row().w_full().child(bubble)
        } else {
            row().w_full().justify_end().child(bubble)
        };
        list = list.child(line.key(format!("skeleton-msg-{i}")));
    }
    list
}

// ---------------------------------------------------------------------------
// Sync progress
// ---------------------------------------------------------------------------

/// The sidebar's sync bar: [`Progress`] with the platform's label and its
/// percentage. `None` is indeterminate — a segment crosses the track (Rune's
/// own indeterminate progress), for a sync that cannot report a fraction yet.
pub fn sync_progress(k: &Kit, key: &str, label: &str, value: Option<f32>) -> El {
    el()
        .key(key)
        .w_full()
        .child(Progress::new(value).label(label).show_value().build(k))
}

// ---------------------------------------------------------------------------
// Empty states
// ---------------------------------------------------------------------------

/// The three empty states the app shows, each with an icon and one action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyPreset {
    NoChats,
    NoResults,
    SignedOut,
}

impl EmptyPreset {
    /// Every preset, in gallery order.
    pub const ALL: [EmptyPreset; 3] = [
        EmptyPreset::NoChats,
        EmptyPreset::NoResults,
        EmptyPreset::SignedOut,
    ];

    fn glyph(self) -> &'static RuneIcon {
        match self {
            EmptyPreset::NoChats => &CHATS_GLYPH,
            EmptyPreset::NoResults => Icon::Search.glyph(),
            EmptyPreset::SignedOut => &USER_GLYPH,
        }
    }

    fn title(self) -> &'static str {
        match self {
            EmptyPreset::NoChats => "No conversations yet",
            EmptyPreset::NoResults => "No results",
            EmptyPreset::SignedOut => "Signed out",
        }
    }

    fn body(self) -> &'static str {
        match self {
            EmptyPreset::NoChats => "Connect a platform to start chatting.",
            EmptyPreset::NoResults => "Nothing matches your search. Try different words.",
            EmptyPreset::SignedOut => "Reconnect a platform to pick up where you left off.",
        }
    }

    fn action(self) -> &'static str {
        match self {
            EmptyPreset::NoChats => "Connect a platform",
            EmptyPreset::NoResults => "Clear search",
            EmptyPreset::SignedOut => "Sign in",
        }
    }

    /// The element key of the rendered state.
    pub fn key(self) -> &'static str {
        match self {
            EmptyPreset::NoChats => "empty-no-chats",
            EmptyPreset::NoResults => "empty-no-results",
            EmptyPreset::SignedOut => "empty-signed-out",
        }
    }
}

/// An empty state: the icon at 40 pt in `icon_muted` (3:1), the title in
/// `text_base`, the body in `text_muted` (4.5:1) and one action button.
pub fn empty_state<S: 'static>(
    k: &Kit,
    preset: EmptyPreset,
    on_action: impl Fn(&mut S) + 'static,
) -> El {
    col()
        .key(preset.key())
        .w_full()
        .items_center()
        .gap(12.0)
        .px(16.0)
        .py(24.0)
        .child(icon(preset.glyph(), 40.0).color(k.c.icon_muted).a11y_hidden())
        .child(text(preset.title()).font(k.ty.body_medium).color(k.c.text_base))
        .child(
            text(preset.body())
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .w_full()
                .wrap(),
        )
        .child(
            Button::new(preset.action())
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(on_action)
                .build(k),
        )
}