//! The keystrokes that drive an agent's TUI, as a sequence of `tmux send-keys` calls.

use crate::agent::Kind;

/// One `tmux send-keys` call: literal text (`-l`) or a named key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Keys {
    Literal(String),
    Key(&'static str),
}

impl Keys {
    /// The arguments after `send-keys -t <pane>`.
    pub fn args(&self) -> Vec<&str> {
        match self {
            Keys::Literal(s) => vec!["-l", s],
            Keys::Key(k) => vec![k],
        }
    }
}

/// Accept the highlighted option, or pick menu option `choice` (1-9). The digit and the
/// Enter go as separate calls so tmux flushes between them, avoiding the TUI's debounce.
/// Codex and fx act on the digit alone: an Enter would answer whatever comes next.
pub fn approve(kind: Kind, choice: Option<u8>) -> Vec<Keys> {
    match choice {
        None => vec![Keys::Key("Enter")],
        Some(d) if matches!(kind, Kind::Codex | Kind::Fx) => vec![Keys::Literal(d.to_string())],
        Some(d) => vec![Keys::Literal(d.to_string()), Keys::Key("Enter")],
    }
}

/// Dismiss a prompt, or interrupt the running turn.
pub fn escape() -> Vec<Keys> {
    vec![Keys::Key("Escape")]
}

/// Type one line and submit it.
pub fn send(text: &str) -> Vec<Keys> {
    vec![Keys::Literal(text.to_string()), Keys::Key("Enter")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approve_default_is_a_bare_enter() {
        assert_eq!(approve(Kind::Claude, None), [Keys::Key("Enter")]);
    }

    #[test]
    fn approve_choice_types_the_digit_then_enter_separately() {
        let k = approve(Kind::Claude, Some(2));
        assert_eq!(k, [Keys::Literal("2".into()), Keys::Key("Enter")]);
        assert_eq!(k[0].args(), ["-l", "2"]);
    }

    #[test]
    fn approve_choice_is_the_digit_alone_where_it_decides() {
        for kind in [Kind::Codex, Kind::Fx] {
            assert_eq!(approve(kind, Some(2)), [Keys::Literal("2".into())]);
            assert_eq!(approve(kind, None), [Keys::Key("Enter")]);
        }
    }

    #[test]
    fn send_submits_the_line() {
        assert_eq!(send("fix it"), [Keys::Literal("fix it".into()), Keys::Key("Enter")]);
    }
}
