//! T-39: ChatMux's motion system — motion tokens and ready helpers over
//! rune-motion, plus the reduced-motion law.
//!
//! # Research (pinned rune rev `8b877aa`)
//!
//! - `rune-motion/src/tokens.rs:12-52` — Kit's motion presets: INSTANT 0.1/0,
//!   SNAP 0.25/0, SETTLE 0.3/0, REFLOW 0.4/0, GLIDE 0.32/0, MORPH 0.3/0.16,
//!   POP 0.25/0.15, DRIFT 0.85/0, each with an `_EXIT` partner 10–25 % shorter,
//!   plus the CSS_ENTER/CSS_EXIT tweens and REDUCED_FADE. A spring is
//!   duration + bounce; bounce 0 by default.
//! - `rune-motion/src/transition.rs:180-278` — `Transition::opacity/scale/
//!   offset/push/blur_replace/asymmetric/combined/springs`; symmetric presets
//!   default to `pair::SETTLE` and pop-layout exits. `Transition::scale(s)`
//!   already carries the fade.
//! - `rune/src/el/motion.rs:81-255` — `El::motion/token_motion/transition/
//!   offset/matched/animate_layout`; `rune/src/el/tx.rs:703-748` —
//!   `Tx::animated/motion/motion_curve/settle`. A commit no input caused (a
//!   poll) lands at once unless the handler calls `Tx::animated`.
//! - Reduced motion: `rune/src/runtime/cx.rs:315-335` — `system_reduced_motion`
//!   (the host's), `is_reduced_motion` (host or view override),
//!   `reduced_motion(on)` (the override). The OS setting enters at
//!   `rune/src/window/host.rs:338` via `platform::preferences::reduced_motion`
//!   (Win32 `SPI_GETCLIENTAREAANIMATION`, `platform/preferences.rs:20-26`).
//! - Kit's reduced rules (rune-motion README:66): travel, scale, shape and
//!   blur land instantly; opacity, colour and presence take a 0.18 s fade
//!   (REDUCED_FADE). Exits run 10–25 % shorter than entrances.
//!
//! # Decisions
//!
//! - Use the tokens; hand-roll nothing. ChatMux roles map onto them 1:1
//!   below: FAST = SNAP, NORMAL = SETTLE, REFLOW = REFLOW, SURFACE = GLIDE,
//!   PRESS = POP. The durations live in Rune, so a token edit lands
//!   everywhere.
//! - Reduced motion resolves once per view run into [`Motion`], whose fields
//!   are private: a non-essential role's spring collapses to `Spring::NONE`
//!   (instant landing) while essential feedback keeps its curve — law
//!   `motion_reduced_disables_nonessential`. Rune's runtime already applies
//!   the same rule internally; resolving here keeps the law in our types,
//!   not only in the host.
//! - Presence transitions pass through unchanged: the runtime splits their
//!   classes under reduced motion itself, so a helper must not double-resolve.
//! - Prototype gallery: `examples/proto_motion.rs`; screenshots and token
//!   table: `docs/design/motion.md`.

use rune::tok::motion;
use rune::{Color, El, Spring, Transition};

// ---------------------------------------------------------------------------
// Tokens: ChatMux roles mapped onto Rune's presets. One source of truth.
// ---------------------------------------------------------------------------

/// Fast feedback on small controls: hover fills, indicators, widths that
/// lead. Rune `SNAP` — 0.25 s, bounce 0 (`tokens.rs:15`).
pub const FAST: Spring = motion::SNAP;
/// The default state change: arrives and stops, no drama. Rune `SETTLE` —
/// 0.3 s, bounce 0 (`tokens.rs:18`).
pub const NORMAL: Spring = motion::SETTLE;
/// Layout moving out of the way: siblings sliding into a gap, containers
/// resizing. Rune `REFLOW` — 0.4 s (`tokens.rs:21`).
pub const REFLOW: Spring = motion::REFLOW;
/// Big surfaces travelling: drawers, sheets, pages. Rune `GLIDE` — 0.32 s
/// (`tokens.rs:24`).
pub const SURFACE: Spring = motion::GLIDE;
/// A release with a little life in it: presses and confirmations only. Rune
/// `POP` — 0.25 s, bounce 0.15 (`tokens.rs:30`).
pub const PRESS: Spring = motion::POP;

// ---------------------------------------------------------------------------
// The law
// ---------------------------------------------------------------------------

/// How long a motion runs under the host's reduced-motion setting: a
/// non-essential motion (travel, scale, reflow) lands at once — 0 s — while
/// essential feedback (opacity, colour, presence) keeps its duration.
///
/// LAW: motion_reduced_disables_nonessential
pub fn duration(reduced: bool, essential: bool, seconds: f32) -> f32 {
    if reduced && !essential {
        0.0
    } else {
        seconds
    }
}

/// The spring a role runs on under reduced motion: [`Spring::NONE`] (instant
/// landing) when the role is non-essential, unchanged when essential.
fn resolve(essential: bool, reduced: bool, s: Spring) -> Spring {
    if duration(reduced, essential, s.duration) == 0.0 {
        Spring::NONE
    } else {
        s
    }
}

// ---------------------------------------------------------------------------
// The system
// ---------------------------------------------------------------------------

/// One view run's motion: the tokens above resolved against the host's
/// reduced-motion setting (`Cx::is_reduced_motion`). Build once per run with
/// `Motion::new(cx.is_reduced_motion())` and hand it to the helpers below;
/// the private fields make an unresolved spring unnameable.
#[derive(Clone, Copy, Debug)]
pub struct Motion {
    /// Control feedback: colour, so essential — kept under reduced motion.
    control: Spring,
    /// Layout travel: non-essential — instant under reduced motion.
    reflow: Spring,
}

impl Motion {
    /// Resolve the tokens for one view run.
    pub fn new(reduced: bool) -> Self {
        Self {
            control: resolve(true, reduced, PRESS),
            reflow: resolve(false, reduced, REFLOW),
        }
    }

    /// A button or control: theme hover/press fills plus the native press
    /// shrink, animated on [`PRESS`]. Colour feedback survives reduced
    /// motion.
    pub fn control(&self, el: El, hover: Color, press: Color) -> El {
        el.hover(hover).press(press).press_scale(0.96).token_motion(self.control)
    }

    /// A list row: fades and slides up 8 pt on enter, pops out of layout on
    /// exit (pop-layout default, siblings reflow meanwhile), and slides to a
    /// new place when the list reorders on [`REFLOW`].
    pub fn row(&self, el: El) -> El {
        el.transition(Transition::offset(0.0, 8.0).combined(Transition::opacity()))
            .motion(self.reflow)
    }

    /// A panel or overlay: fades and scales up from 0.96; exits fade in
    /// place. `Transition::scale` already carries the fade.
    pub fn overlay(&self, el: El) -> El {
        el.transition(Transition::scale(0.96))
    }

    /// A page or room surface: crossfades on switch.
    pub fn page(&self, el: El) -> El {
        el.transition(Transition::opacity())
    }

    /// A content swap in place (a status tick, a counter): the incoming glyph
    /// fades over the outgoing one by the presence transition the caller set,
    /// and the ink colour lands on the control spring — colour feedback, so it
    /// survives reduced motion.
    pub fn swap(&self, el: El) -> El {
        el.token_motion(self.control)
    }
}