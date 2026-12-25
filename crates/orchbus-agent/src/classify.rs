//! PATTERN TABLE — the single source of truth for reading the agents' TUIs.
//!
//! Everything version-fragile about a terminal UI lives here, per agent. `scan` uses
//! `classify` to pick a per-pane state; `approve` uses `shows_approve_menu` to
//! guard a keypress. Both go through this module, so the approve-menu pattern is
//! defined once (it used to be copy-pasted into scan.sh and guard-approve.sh
//! with a "must match" comment).
//!
//! Rust regexes on &str match the multibyte glyphs (❯, ·) directly — no BSD-grep
//! byte-sequence workarounds needed.

use crate::agent::Kind;
use regex::Regex;
use std::sync::LazyLock;

/// Optional "rate this session" prompt — checked first so it's never mistaken
/// for an approvable menu.
static RATING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"How is Claude doing this session").unwrap());

/// The SOLE approve signal: a highlighted numbered menu (`❯ 1.`). Structural, so
/// chatty prose like "…proceed?" can't be mistaken for an approvable menu.
/// `(?m)` so `^` anchors to any line within the captured block.
static APPROVE_MENU: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[[:space:]]*❯[[:space:]]*[0-9]+\.").unwrap());

/// Interrupted / needs a written reply.
static INPUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Interrupted|What should Claude do").unwrap());

/// Live elapsed timer "(16s · " / "(1m 3s · " — the trusted RUNNING signal
/// (needs the middle-dot, so decorative sparkles in FINISHED output don't match).
static RUN_TIMER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([0-9].*s ·").unwrap());

/// Interrupt hint, case-insensitive — the other RUNNING signal.
static RUN_INTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)esc to interrupt").unwrap());

/// Bare input caret (idle).
static PROMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[[:space:]]*❯[[:space:]]").unwrap());

/// Codex marks its composer, past prompts and menus alike with `›`, so a menu
/// counts only with the footer of an approval or of the plan question.
static CX_MENU: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*›\s*[0-9]+\.").unwrap());
static CX_APPROVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"to confirm or [^\n]*\n?[^\n]*\bto\s+cancel|(?m)^\s*Implement this plan\?").unwrap()
});

/// Codex's questions and tool forms: "enter to submit answer | esc to interrupt".
static CX_INPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"to submit( answer| all)?\s*\||Submit with unanswered questions\?").unwrap()
});

/// "Working (1m 03s • esc to interrupt)", the hint cut on a narrow pane. While a
/// reply streams that row is gone, and the footer says "· esc to interrupt".
static CX_RUNNING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\((\d+h )?(\d+m )?\d+s •|· [^·\n]* to interrupt").unwrap()
});

/// Codex's composer, `!` in shell mode.
static CX_PROMPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*[›!]\s").unwrap());

/// fx's `❯ 1.` menu, `❯ ! 1` on a risky command, over its key hints.
static FX_MENU: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*❯\s*(!\s*)?[0-9]+\b").unwrap());
static FX_APPROVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"enter confirm\s+esc cancel").unwrap());

/// fx's questions, and its card offering a retry when a turn is stuck.
static FX_INPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"enter answer\s+(·\s+)?esc cancel|enter run\s+esc cancel this turn").unwrap()
});

/// fx's activity row, "• Thinking (12s)", whose bullet blinks, and its retries.
static FX_RUNNING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?m)^\s*(• )?(Thinking|Generating|Running|Compacting \d+%|Stopping compaction",
        r"|Starting|Reading saved sign-in|Refreshing sign-in|Switching (provider|team)",
        r"|Checking Token Pass|Loading (skills|models)|waiting on \d+ subagents?)",
        r" \((\d+h)?(\d+m)?\d+s\)",
        r"|^\s*[•⚠]? ?[^\n]* · retrying\b",
    ))
    .unwrap()
});

/// fx's composer rail.
static FX_PROMPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^┃").unwrap());

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum State {
    Approve,
    Input,
    Running,
    Idle,
    Rating,
    Unknown,
}

/// Classify a pane's recent on-screen text, by the agent it shows.
pub fn classify(kind: Kind, text: &str) -> State {
    let (input, running, prompt) = match kind {
        Kind::Claude | Kind::Opencode => return classify_claude(text),
        Kind::Codex => (&CX_INPUT, &CX_RUNNING, &CX_PROMPT),
        Kind::Fx => (&FX_INPUT, &FX_RUNNING, &FX_PROMPT),
    };
    if input.is_match(text) {
        State::Input
    } else if shows_approve_menu(kind, text) {
        State::Approve
    } else if running.is_match(text) {
        State::Running
    } else if prompt.is_match(text) {
        State::Idle
    } else {
        State::Unknown
    }
}

/// Order matters (first match wins): rating before approve, the structural ❯N.
/// menu before prose, the elapsed timer as the trusted RUNNING signal.
fn classify_claude(text: &str) -> State {
    if RATING.is_match(text) {
        State::Rating
    } else if APPROVE_MENU.is_match(text) {
        State::Approve
    } else if INPUT.is_match(text) {
        State::Input
    } else if RUN_TIMER.is_match(text) || RUN_INTR.is_match(text) {
        State::Running
    } else if PROMPT.is_match(text) {
        State::Idle
    } else {
        State::Unknown
    }
}

/// `(rank, glyph)` for a state. Rank orders the cockpit list by how much it wants
/// your attention (1 = top). Glyphs are fixed 3-wide so the column aligns.
pub fn meta(state: State) -> (u8, &'static str) {
    match state {
        State::Approve => (1, "[!]"), // act now
        State::Input => (2, "[?]"),   // needs a reply
        State::Running => (3, "[*]"), // running
        State::Idle => (4, "[=]"),    // idle
        State::Rating => (5, "[o]"),  // optional
        State::Unknown => (6, "[.]"), // unknown
    }
}

/// Is the agent's approve menu currently showing? Used by `approve` to close the
/// race between orchbus's periodic scan and the user's keypress.
pub fn shows_approve_menu(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Claude | Kind::Opencode => APPROVE_MENU.is_match(text),
        Kind::Codex => CX_MENU.is_match(text) && CX_APPROVE.is_match(text),
        Kind::Fx => FX_MENU.is_match(text) && FX_APPROVE.is_match(text),
    }
}

/// Lowercase word for a state — the human/JSON label (the glyph's plain-text twin).
pub fn label(state: State) -> &'static str {
    match state {
        State::Approve => "approve",
        State::Input => "input",
        State::Running => "running",
        State::Idle => "idle",
        State::Rating => "rating",
        State::Unknown => "unknown",
    }
}

/// Parse a state label back into a `State` (inverse of `label`) — for CLI flags
/// like `wait --for approve`. `None` for an unrecognized word.
pub fn from_label(s: &str) -> Option<State> {
    Some(match s {
        "approve" => State::Approve,
        "input" => State::Input,
        "running" => State::Running,
        "idle" => State::Idle,
        "rating" => State::Rating,
        "unknown" => State::Unknown,
        _ => return None,
    })
}

/// Inverse of `meta`'s rank: recover the state from a cached rank so a `Row` read
/// back from the cache (which stores rank, not the enum) can report its state.
pub fn state_from_rank(rank: u8) -> State {
    match rank {
        1 => State::Approve,
        2 => State::Input,
        3 => State::Running,
        4 => State::Idle,
        5 => State::Rating,
        _ => State::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approve_menu_beats_prose_question() {
        let t = "Do you want to proceed?\n  ❯ 1. Yes\n    2. No";
        assert_eq!(classify(Kind::Claude, t), State::Approve);
        assert!(shows_approve_menu(Kind::Claude, t));
    }

    #[test]
    fn rating_checked_before_approve() {
        let t = "How is Claude doing this session?\n ❯ 1. Good";
        assert_eq!(classify(Kind::Claude, t), State::Rating);
    }

    #[test]
    fn running_needs_timer_or_interrupt_not_sparkle() {
        assert_eq!(classify(Kind::Claude, "✻ Crunching (16s · esc to interrupt)"), State::Running);
        assert_eq!(classify(Kind::Claude, "esc to interrupt"), State::Running);
        // decorative sparkle in finished output must NOT read as running
        assert_eq!(classify(Kind::Claude, "✻ Crunched for 28s"), State::Unknown);
    }

    #[test]
    fn idle_caret_vs_menu() {
        assert_eq!(classify(Kind::Claude, "  ❯ "), State::Idle);
        assert!(!shows_approve_menu(Kind::Claude, "  ❯ ")); // bare caret is not a menu
    }

    #[test]
    fn input_state() {
        assert_eq!(classify(Kind::Claude, "Interrupted by user"), State::Input);
        assert_eq!(classify(Kind::Claude, "What should Claude do instead?"), State::Input);
    }

    #[test]
    fn from_label_round_trips_and_rejects_junk() {
        for s in [State::Approve, State::Input, State::Running, State::Idle, State::Rating, State::Unknown] {
            assert_eq!(from_label(label(s)), Some(s));
        }
        assert_eq!(from_label("nope"), None);
    }

    #[test]
    fn codex_states() {
        let cx = |t: &str| classify(Kind::Codex, t);
        let idle = "  Worked for 30m 22s • 01:57\n\n› Ask Codex to do anything\n\n  ~/math";
        assert_eq!(cx(idle), State::Idle);
        assert_eq!(cx("! git status\n"), State::Idle);
        for timer in ["0s", "1m 03s", "1h 00m 00s"] {
            let t = format!("• Working ({timer} • esc to interrupt)\n\n› draft");
            assert_eq!(cx(&t), State::Running);
        }
        assert_eq!(cx("Working (0s • esc to in…\n\n› "), State::Running);
        for footer in ["← for agents · esc to interrupt", "tab to queue message · esc to interrupt"] {
            let t = format!("  Line 10 of a reply.\n\n› Ask Codex to do anything\n\n  {footer}");
            assert_eq!(cx(&t), State::Running, "streaming: {footer}");
        }
        let menu = "  Would you like to run the following command?\n\n› 1. Yes, proceed (y)\n  2. No (esc)\n\n  Press enter to confirm or esc to cancel";
        assert_eq!(cx(menu), State::Approve);
        assert_eq!(cx(&menu.replace("to cancel", "to\n  cancel")), State::Approve, "wrapped");
        assert_eq!(cx(&menu.replace("esc to", "esc\n  to")), State::Approve, "wrapped");
        let plan = "  Implement this plan?\n\n› 1. Yes, implement this plan\n  2. No\n\n  enter select · esc back";
        assert_eq!(cx(plan), State::Approve);
        let ask = "  Choose an option.\n\n  › 1. Option 1\n    2. Option 2\n\n  tab to add notes | enter to submit answer | esc to interrupt";
        assert_eq!(cx(ask), State::Input);
        let form = "  Allow this request?\n  › 1. Allow\n    2. Cancel\n\n  enter to submit | esc to cancel";
        assert_eq!(cx(form), State::Input);
        assert_eq!(cx("loading"), State::Unknown);
    }

    #[test]
    fn codex_numbered_text_is_no_approval() {
        let draft = "› 1. rename it\n  2. test it\n\n  ~/math";
        assert_eq!(classify(Kind::Codex, draft), State::Idle);
        let picker = "  Select Model\n\n› 1. gpt-5\n  2. gpt-4\n\n  Press enter to confirm or esc to go back";
        assert!(!shows_approve_menu(Kind::Codex, picker));
    }

    // Screens of fx 0.0.20 against a fake model.
    #[test]
    fn fx_states() {
        let fx = |t: &str| classify(Kind::Fx, t);
        assert_eq!(fx("  Ran 1 command · 7s (↑2 ↓3)\n\n┃\nask · local-model"), State::Idle);
        for row in [
            "  Thinking (2s) (↑3 ↓0)",
            "• Running (1m5s) (↑2 ↓0)",
            "• Compacting 66% (12s)",
            "• waiting on 2 subagents (5s) · ctrl+x to view",
            "⚠ Connection lost · retrying in 4s (try 2) · 3s",
        ] {
            assert_eq!(fx(&format!("{row}\n\n┃\nask")), State::Running, "{row}");
        }
        let menu = "● Running touch, sleep\n  Would you like to run the following command?\n  ❯ 1. Yes\n    2. No\n1–3 choose now    ↑↓ options    tab amend    enter confirm    esc cancel";
        assert_eq!(fx(menu), State::Approve);
        let risky = "  ❯ ! 1  Apply once\n1–3 choose    enter confirm    esc cancel";
        assert_eq!(fx(risky), State::Approve);
        let ask = "  Which colour?\n    1) Red\n    2) Blue\n1–3 choose now    ↑↓ options    enter answer    esc cancel";
        assert_eq!(fx(ask), State::Input);
        assert_eq!(fx("enter answer · esc cancel"), State::Input);
        let card = "  ▸ 1 Retry\n  ↑↓ choose   enter run   esc cancel this turn";
        assert_eq!(fx(card), State::Input);
        assert_eq!(fx("  Thinking about Running a test.\n\n┃"), State::Idle);
        assert_eq!(fx("loading"), State::Unknown);
    }
}
