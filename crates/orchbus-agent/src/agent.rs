//! Registry of the terminal agents orchbus can observe and drive.
//!
//! `pane_current_command` tells us which agent runs in a pane; the registry maps
//! that to a short display tag (shown as a column in the cockpit) and — for agents
//! orchbus can *launch* — to a command-line builder used by `spawn`/`revise`/`fork`.
//!
//! Only Claude Code can be launched. `codex` and `fx` are read and approved from
//! their own screens (`classify`), `opencode` is only detected; none of the three
//! has an argv builder yet. Add a kind below to teach orchbus a new agent.

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// What the caller wants an agent invocation to do. Only the fields relevant to a
/// given verb are set (e.g. `spawn` sets `session_id`+`prompt`; `fork` sets
/// `resume`+`fork`). See `Agent::argv`.
#[derive(Default)]
pub struct Launch<'a> {
    /// Pin a new session id (`--session-id`) so we can resume/fork it later.
    pub session_id: Option<&'a str>,
    /// Resume an existing session (`--resume`).
    pub resume: Option<&'a str>,
    /// Fork the resumed session into a fresh id (`--fork-session`).
    pub fork: bool,
    /// Permission mode, e.g. `plan` (`--permission-mode`).
    pub permission_mode: Option<&'a str>,
    /// Bypass permission prompts — only honored when no `permission_mode` is set
    /// (they're the same knob; passing both would conflict). Gated on isolation.
    pub skip_perms: bool,
    /// Extra system-prompt text — how a role/tag is injected (`--append-system-prompt`).
    pub role: Option<&'a str>,
    /// Headless run capturing structured JSON (`-p --output-format json`).
    pub headless: bool,
    /// Raw arguments forwarded verbatim, appended after everything orchbus sets —
    /// how `orchbus claude` hands the user's own flags (and their prompt) straight
    /// to the agent. Later flags win for single-value options, so these override
    /// orchbus's defaults; genuinely conflicting pairs are suppressed by the caller.
    pub extra: &'a [String],
    /// The user prompt (trailing positional).
    pub prompt: Option<&'a str>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    Claude,
    Codex,
    Fx,
    Opencode,
}

pub struct Agent {
    /// Short display tag (cockpit column).
    pub tag: &'static str,
    /// The `pane_current_command` this agent runs as.
    pub command: &'static str,
    pub kind: Kind,
}

/// Every agent orchbus knows. Order is irrelevant; `command` is the key.
static REGISTRY: &[Agent] = &[
    Agent { tag: "CC", command: "claude", kind: Kind::Claude },
    Agent { tag: "CX", command: "codex", kind: Kind::Codex },
    Agent { tag: "FX", command: "fx", kind: Kind::Fx },
    Agent { tag: "OC", command: "opencode", kind: Kind::Opencode },
];

/// The agent behind a `pane_current_command`, or `None` if it isn't one we track.
pub fn for_command(cmd: &str) -> Option<&'static Agent> {
    REGISTRY.iter().find(|a| a.command == cmd)
}

/// Whose screen a pane shows. An unknown command reads as Claude Code, which a
/// wrapper script may be running.
pub fn kind_of(cmd: &str) -> Kind {
    for_command(cmd).map_or(Kind::Claude, |a| a.kind)
}

/// Short tag for a `pane_current_command` (the scanner's filter + display column).
pub fn detect(pane_current_command: &str) -> Option<&'static str> {
    for_command(pane_current_command).map(|a| a.tag)
}

impl Agent {
    /// Build the argv to launch/resume this agent. `None` for agents not yet wired
    /// to drive (callers surface a clear "can't drive <agent> yet" error).
    pub fn argv(&self, o: &Launch) -> Option<Vec<String>> {
        match self.kind {
            Kind::Claude => Some(claude_argv(o)),
            Kind::Codex | Kind::Fx | Kind::Opencode => None,
        }
    }
}

/// Assemble a `claude` command line from `Launch`. Flag order is stable so it's
/// unit-testable; `skip_perms` yields to an explicit `permission_mode` (both map
/// to the same permission knob and Claude rejects the pair).
fn claude_argv(o: &Launch) -> Vec<String> {
    let mut a = vec!["claude".to_string()];
    let mut push = |s: &str| a.push(s.to_string());

    if let Some(id) = o.session_id {
        push("--session-id");
        push(id);
    }
    if let Some(id) = o.resume {
        push("--resume");
        push(id);
    }
    if o.fork {
        push("--fork-session");
    }
    if let Some(m) = o.permission_mode {
        push("--permission-mode");
        push(m);
    } else if o.skip_perms {
        push("--dangerously-skip-permissions");
    }
    if let Some(r) = o.role {
        push("--append-system-prompt");
        push(r);
    }
    if o.headless {
        push("-p");
        push("--output-format");
        push("json");
    }
    for e in o.extra {
        push(e);
    }
    if let Some(p) = o.prompt {
        push(p);
    }
    a
}

/// Run a headless agent `argv` in `cwd`, feeding `input` on stdin (so a large diff
/// isn't crammed onto the command line) and capturing stdout. Used by `review` and
/// `fork` to drive an agent non-interactively.
pub fn run_capture(argv: &[String], cwd: &Path, input: &str) -> Result<String> {
    let (bin, rest) = argv.split_first().context("empty argv")?;
    let mut child = Command::new(bin)
        .args(rest)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn {bin}"))?;
    child
        .stdin
        .take()
        .context("no stdin")?
        .write_all(input.as_bytes())
        .context("writing agent stdin")?;
    let out = child.wait_with_output().context("waiting for agent")?;
    if !out.status.success() {
        bail!("{bin} exited with {}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Pull `(result_text, session_id)` out of a `-p --output-format json` envelope.
/// Claude emits an array of events whose final `type == "result"` element holds
/// the text + session id; a bare object is also accepted. Used by `review`/`fork`.
pub fn parse_result(stdout: &str) -> Result<(String, Option<String>)> {
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).context("parsing agent -p json output")?;
    let obj = match &v {
        serde_json::Value::Array(items) => items
            .iter()
            .rev()
            .find(|e| {
                e.get("type").and_then(|t| t.as_str()) == Some("result") || e.get("result").is_some()
            })
            .cloned()
            .context("no result event in agent -p output")?,
        other => other.clone(),
    };
    let result = obj.get("result").and_then(|r| r.as_str()).unwrap_or("").to_string();
    let session_id = obj.get("session_id").and_then(|s| s.as_str()).map(String::from);
    Ok((result, session_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude() -> &'static Agent {
        for_command("claude").unwrap()
    }

    #[test]
    fn detect_maps_known_agents() {
        assert_eq!(detect("claude"), Some("CC"));
        assert_eq!(detect("codex"), Some("CX"));
        assert_eq!(detect("fx"), Some("FX"));
        assert_eq!(detect("opencode"), Some("OC"));
        assert_eq!(detect("bash"), None);
        assert_eq!(detect("vim"), None);
    }

    #[test]
    fn spawn_plan_argv_pins_session_and_plan_mode_without_skip() {
        let argv = claude()
            .argv(&Launch {
                session_id: Some("uuid-1"),
                permission_mode: Some("plan"),
                skip_perms: true, // must be suppressed by permission_mode
                role: Some("PLAN ROLE"),
                prompt: Some("do the thing"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            argv,
            vec![
                "claude",
                "--session-id",
                "uuid-1",
                "--permission-mode",
                "plan",
                "--append-system-prompt",
                "PLAN ROLE",
                "do the thing",
            ]
        );
        assert!(!argv.iter().any(|s| s == "--dangerously-skip-permissions"));
    }

    #[test]
    fn spawn_implement_argv_uses_skip() {
        let argv = claude()
            .argv(&Launch {
                session_id: Some("uuid-2"),
                skip_perms: true,
                prompt: Some("go"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            argv,
            vec!["claude", "--session-id", "uuid-2", "--dangerously-skip-permissions", "go"]
        );
    }

    #[test]
    fn headless_review_argv() {
        let argv = claude()
            .argv(&Launch {
                role: Some("REVIEW ROLE"),
                headless: true,
                prompt: Some("<diff>"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            argv,
            vec![
                "claude",
                "--append-system-prompt",
                "REVIEW ROLE",
                "-p",
                "--output-format",
                "json",
                "<diff>",
            ]
        );
    }

    #[test]
    fn fork_argv_resumes_forks_and_reskips() {
        let argv = claude()
            .argv(&Launch {
                resume: Some("uuid-3"),
                fork: true,
                skip_perms: true,
                prompt: Some("branch off"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            argv,
            vec![
                "claude",
                "--resume",
                "uuid-3",
                "--fork-session",
                "--dangerously-skip-permissions",
                "branch off",
            ]
        );
    }

    #[test]
    fn undriveable_agents_return_none() {
        for cmd in ["codex", "fx", "opencode"] {
            assert!(for_command(cmd).unwrap().argv(&Launch::default()).is_none());
        }
    }

    #[test]
    fn parse_result_reads_event_array() {
        // Real `claude -p --output-format json` shape: an array of events whose
        // final `type:"result"` element carries result + session_id.
        let json = r#"[
            {"type":"system","subtype":"init"},
            {"type":"assistant","session_id":"sid-9"},
            {"type":"result","subtype":"success","result":"<review>- [spec] a.rs: off</review>","session_id":"sid-9"}
        ]"#;
        let (result, sid) = parse_result(json).unwrap();
        assert!(result.contains("off"));
        assert_eq!(sid.as_deref(), Some("sid-9"));
    }

    #[test]
    fn parse_result_accepts_bare_object() {
        let (result, sid) = parse_result(r#"{"result":"clean","session_id":"sid-1"}"#).unwrap();
        assert_eq!(result, "clean");
        assert_eq!(sid.as_deref(), Some("sid-1"));
    }
}
