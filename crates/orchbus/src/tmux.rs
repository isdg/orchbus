//! Thin wrappers around `tmux` and `fzf`.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::process::{Command, Stdio};

/// Is a tmux *server* running? (server-level — true even when not attached, so a
/// shell outside tmux can still drive `scan`/`approve`/`cancel`/`list`/`status`
/// against a live server.) `tmux has-session` exits non-zero when no server runs.
pub fn server_running() -> bool {
    Command::new("tmux")
        .arg("has-session")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Are we *inside* a tmux client? (client-level — `$TMUX` is set only when
/// attached.) Required by commands that switch the client or open a window.
pub fn inside() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Guard for commands that read/act on panes: a tmux server must be running.
pub fn require_server() -> Result<()> {
    if !server_running() {
        bail!("no tmux server running (start tmux first)");
    }
    Ok(())
}

/// Guard for commands that switch the client or open a window: must be inside tmux.
pub fn require_inside() -> Result<()> {
    if !inside() {
        bail!("not inside a tmux session (run this from a tmux client)");
    }
    Ok(())
}

/// Run `tmux <args>` and return stdout (lossy UTF-8), trailing newline trimmed.
pub fn query<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = Command::new("tmux")
        .args(args)
        .output()
        .context("failed to run tmux (is it on PATH?)")?;
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    if s.ends_with('\n') {
        s.pop();
    }
    Ok(s)
}

/// The visible screens of `panes`, by pane id, from a single tmux call. A pane
/// that has closed since it was listed maps to an empty screen.
pub fn capture_all(panes: &[&str]) -> Result<HashMap<String, String>> {
    capture_with(Command::new("tmux"), panes)
}

/// Sourced from stdin rather than chained with `;`, which would stop at the
/// first closed pane and lose every screen after it.
fn capture_with(mut tmux: Command, panes: &[&str]) -> Result<HashMap<String, String>> {
    if panes.is_empty() {
        return Ok(HashMap::new());
    }
    // Random, so no screen can hold it, even one showing this file.
    let marker = format!("orchbus-{}", uuid::Uuid::new_v4());
    // `%%`, because display-message runs its text through strftime.
    let script: String = panes
        .iter()
        .map(|p| {
            let label = p.replace('%', "%%");
            format!("display-message -p '{marker} {label}'\ncapture-pane -p -t '{p}'\n")
        })
        .collect();

    let mut child = tmux
        .args(["source-file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to run tmux (is it on PATH?)")?;
    // Dropped at the end of the statement: tmux reads to EOF before it runs any.
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes())
        .context("failed to write to tmux")?;
    let out = child.wait_with_output().context("tmux wait failed")?;
    Ok(split_screens(&String::from_utf8_lossy(&out.stdout), &marker))
}

/// Split the output of [`capture_with`]'s script at its `marker <pane>` lines.
fn split_screens(out: &str, marker: &str) -> HashMap<String, String> {
    out.split(&format!("{marker} "))
        .skip(1)
        .filter_map(|part| part.split_once('\n'))
        .map(|(pane, screen)| {
            let screen = screen.strip_suffix('\n').unwrap_or(screen);
            (pane.to_string(), screen.to_string())
        })
        .collect()
}

/// Run `tmux <args>` for its side effect.
pub fn run<I, S>(args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new("tmux")
        .args(args)
        .status()
        .context("failed to run tmux")?;
    Ok(())
}

/// Spawn an interactive `fzf <args>`, feeding `input` as the initial list. fzf
/// draws on /dev/tty and drives all actions through its own `--bind`s (which call
/// back into this binary), so we don't capture a selection — we just run to exit.
pub fn fzf_interactive(args: &[String], input: String) -> Result<()> {
    let mut child = Command::new("fzf")
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .context("failed to spawn fzf (>= 0.36 required)")?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    child.wait().context("fzf wait failed")?;
    let _ = writer.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn splits_screens_at_the_marker_only() {
        let out = "M %1\none\n\ntwo\nM %2\nM %3\norchbus-x %9\n\n";
        let screens = split_screens(out, "M");
        assert_eq!(screens.len(), 3);
        assert_eq!(screens["%1"], "one\n\ntwo");
        assert_eq!(screens["%2"], "", "a closed pane prints nothing");
        assert_eq!(screens["%3"], "orchbus-x %9\n", "marker-like text stays");
    }

    /// A private server on its own socket path, killed on drop.
    struct Server(PathBuf);

    impl Server {
        fn tmux(&self) -> Command {
            let mut c = Command::new("tmux");
            c.args(["-f", "/dev/null", "-S"]).arg(&self.0);
            c
        }

        fn window(&self, verb: &[&str], text: &str) -> String {
            let out = self
                .tmux()
                .args(verb)
                .args(["-d", "-P", "-F", "#{pane_id}"])
                .arg(format!("printf '{text}'; exec sleep 60"))
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().into()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.tmux().arg("kill-server").output();
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_closed_pane_does_not_hide_the_ones_after_it() {
        if Command::new("tmux").arg("-V").output().is_err() {
            return;
        }
        let s = Server(format!("/tmp/orchbus-c{}", std::process::id()).into());
        let a = s.window(&["new-session"], "first");
        let gone = s.window(&["new-window"], "gone");
        let b = s.window(&["new-window"], "last");
        assert!(s.tmux().args(["kill-pane", "-t", &gone]).status().unwrap().success());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let got = capture_with(s.tmux(), &[&a, &gone, &b]).unwrap();
            assert_eq!(got.get(&gone).map(String::as_str), Some(""));
            if got[&a].starts_with("first") && got[&b].starts_with("last") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{got:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn no_panes_is_no_call() {
        let screens = capture_with(Command::new("/nonexistent"), &[]).unwrap();
        assert!(screens.is_empty());
    }
}
