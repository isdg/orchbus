//! Emit one row per agent pane for the cockpit, and keep a cache so
//! a single-pane rescan (after approve/cancel) updates instantly without
//! re-scanning every pane.
//!
//! Cache row (10 fields): rank <TAB> since <TAB> pane_id <TAB> glyph <TAB> agent <TAB> session:win <TAB> window_name <TAB> dir <TAB> topic <TAB> question
//! List row  (2 fields): pane_id <TAB> "glyph dir session:win window_name agent topic [· question]"
//!
//! `dir` is the pane's working directory, stored home-relative (`~/cosmos-stih`)
//! because that is both what it is displayed as and what it is grouped by — a
//! second, absolute copy would only be a chance for the two to disagree.
//!
//! pane_id (e.g. %23) is the sole tmux target the UI uses; fields 2.. are display
//! only (the UI hides field 1 from fzf matching with --with-nth=2..). `agent` is
//! the running-agent tag (e.g. CC = Claude Code) so mixed-agent fleets stay
//! legible as we scale beyond Claude Code.

use crate::tmux;
use anyhow::{Context, Result};
use orchbus_agent::agent::{self, Agent, Kind};
use orchbus_agent::classify::{classify, meta, shows_approve_menu, state_from_rank, State};
use orchbus_agent::probe::{self, Probe, Server};
use std::collections::HashMap;
use std::sync::OnceLock;

pub(crate) const TAIL_LINES: usize = 25;

fn cache_path() -> String {
    let tmp = std::env::var("TMPDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".into());
    format!("{}/orchbus.cache", tmp.trim_end_matches('/'))
}

pub(crate) struct Row {
    pub(crate) rank: u8,
    /// Unix seconds when this pane last entered its current state; 0 = unknown.
    pub(crate) since: u64,
    /// The window's `@seen` visit ticket; 0 = never visited. Read fresh on
    /// every order rather than cached: a window switch doesn't trigger a scan.
    pub(crate) seen: u64,
    pub(crate) pid: String,
    pub(crate) agent: String,
    pub(crate) glyph: String,
    pub(crate) swin: String,
    /// tmux window name — equals the spawn slug for orchbus-launched agents, so a
    /// driving session can map `scan --json` rows back to a `spawn`.
    pub(crate) name: String,
    /// The pane's working directory, home-relative (`~/cosmos-stih`). The grouping
    /// key for the directory view, and the displayed column.
    pub(crate) cwd: String,
    pub(crate) title: String,
    pub(crate) question: String,
}

impl Row {
    /// The classifier state this row carries, recovered from its cached rank.
    pub(crate) fn state(&self) -> State {
        state_from_rank(self.rank)
    }

    fn cache_line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.rank,
            self.since,
            self.pid,
            self.glyph,
            self.agent,
            self.swin,
            self.name,
            self.cwd,
            self.title,
            self.question
        )
    }
    /// `pane_id <TAB> display` — exactly one tab. Everything after it is a single
    /// pre-padded field, because fzf reproduces the row verbatim and renders a
    /// literal tab at the next 8-column stop, so a multi-tab row cannot be made to
    /// line up. Padding here makes the columns exact.
    ///
    /// Column order: `glyph  dir  agent  topic [· question]  session:win  name`.
    /// The three that say *what this work is* come first — where it runs, which
    /// agent runs it, what it is doing — because that is what you read to pick a
    /// row. The tmux coordinates trail: `session:win` and the window name address
    /// the pane, which matters once you have already chosen it.
    ///
    /// `name` is last, so it is the one column that runs free; it is also the
    /// spawn slug on orchbus-launched agents, and it stays inside the fzf display
    /// field, so typing a slug filters the cockpit to that agent.
    fn list_line(&self, dir_w: usize, agent_w: usize, tail_w: usize, win_w: usize) -> String {
        format!(
            "{}\t{}  {:dir_w$}  {:agent_w$}  {:tail_w$}  {:win_w$}  {}",
            self.pid,
            self.glyph,
            self.cwd,
            self.agent,
            self.tail(),
            self.swin,
            self.name
        )
    }

    /// The trailing free-text cell: the pane topic always, and the on-screen
    /// question after it when there is one. The topic is what the pane is *about*
    /// and is present on every row, so it holds the column; the question is what
    /// the pane wants *now* and only exists while something is asking — appending
    /// it (rather than substituting, as this used to) means a waiting pane no
    /// longer loses its topic just when you most need to know which work is
    /// blocked.
    pub(crate) fn tail(&self) -> String {
        match (self.title.as_str(), self.question.as_str()) {
            ("", q) => q.into(),
            (t, "") => t.into(),
            (t, q) => format!("{t} · {q}"),
        }
    }
    fn from_cache_line(line: &str) -> Option<Row> {
        let f: Vec<&str> = line.splitn(10, '\t').collect();
        if f.len() != 10 {
            return None;
        }
        Some(Row {
            rank: f[0].parse().unwrap_or(6),
            since: f[1].parse().unwrap_or(0),
            seen: 0,
            pid: f[2].into(),
            glyph: f[3].into(),
            agent: f[4].into(),
            swin: f[5].into(),
            name: f[6].into(),
            cwd: f[7].into(),
            title: f[8].into(),
            question: f[9].into(),
        })
    }
}

/// `$HOME/x` -> `~/x`, `$HOME` -> `~`, anything else unchanged. Pure over `home`
/// so it tests without touching the environment.
fn home_relative_in(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_string();
    }
    if path == home {
        return "~".into();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn home_relative(path: &str) -> String {
    home_relative_in(path, &std::env::var("HOME").unwrap_or_default())
}

/// Which order the cockpit is showing. Persisted in a file rather than held by
/// fzf, because the ~1s auto-reload re-runs `scan` as a fresh process — the mode
/// has to outlive the command that renders it or every refresh would snap back.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Sort {
    /// Rank, then the most recently visited window inside it — where you were
    /// working leads its tier. Unstamped windows fall back to `Rank`'s order.
    Visited,
    /// Attention first: rank, then the most recent state change, then pane_id.
    /// The triage order — a pane that just finished leads its group.
    Rank,
    /// Directory first — the current one leading — then rank inside it.
    Dir,
}

fn sort_path() -> String {
    format!("{}.sort", cache_path())
}

/// The persisted word for a mode — also what `orchbus sort` prints.
pub(crate) fn sort_label(mode: Sort) -> &'static str {
    match mode {
        Sort::Visited => "visited",
        Sort::Dir => "dir",
        Sort::Rank => "rank",
    }
}

pub(crate) fn sort_mode() -> Sort {
    match std::fs::read_to_string(sort_path()).as_deref().map(str::trim) {
        Ok("rank") => Sort::Rank,
        Ok("dir") => Sort::Dir,
        _ => Sort::Visited,
    }
}

/// Cycle the persisted mode and report the new one (`orchbus sort --toggle`).
pub(crate) fn toggle_sort() -> Sort {
    let next = match sort_mode() {
        Sort::Visited => Sort::Rank,
        Sort::Rank => Sort::Dir,
        Sort::Dir => Sort::Visited,
    };
    let _ = std::fs::write(sort_path(), sort_label(next));
    next
}

/// Gather the sorted rows for one of the three scan modes — the single scan path
/// that every formatter (fzf TSV, human table, JSON, status) is built on:
///   collect(true, _)         -> the cached rows instantly (no scan)
///   collect(false, None)     -> full scan of every CC pane
///   collect(false, Some(id)) -> rescan only that pane, splice into the cache
pub(crate) fn collect(cache: bool, pane: Option<String>) -> Result<Vec<Row>> {
    if cache {
        let mut rows = read_cache_rows();
        arrange(&mut rows);
        return Ok(rows);
    }
    match pane {
        Some(p) => splice(&p),
        None => full(),
    }
}

/// The fzf list rows: `pane_id <TAB> aligned display` for each.
pub fn dispatch(cache: bool, pane: Option<String>) -> Result<String> {
    Ok(format_list(&collect(cache, pane)?))
}

/// Pane ids of rows currently showing an approval menu — the `approve/cancel
/// --all` bulk target. Pure over the rows so the selection is unit-testable.
pub(crate) fn approvable(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.state() == State::Approve)
        .map(|r| r.pid.clone())
        .collect()
}

/// Pad the dir column to the widest entry so the columns after it line up; fzf
/// renders the row verbatim, so alignment has to be baked in here.
fn format_list(rows: &[Row]) -> String {
    let dir_w = rows.iter().map(|r| r.cwd.chars().count()).max().unwrap_or(0);
    let agent_w = rows.iter().map(|r| r.agent.chars().count()).max().unwrap_or(0);
    let tail_w = rows.iter().map(|r| r.tail().chars().count()).max().unwrap_or(0);
    let win_w = rows.iter().map(|r| r.swin.chars().count()).max().unwrap_or(0);
    rows.iter()
        .map(|r| r.list_line(dir_w, agent_w, tail_w, win_w))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Last N lines of `s`, rejoined, less the blank rows under an inline TUI that
/// has not filled its pane yet.
pub(crate) fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.trim_end().lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// The question a pane is asking *right now* — the first on-screen line ending in
/// `?`, and only while the pane is actually waiting on you. Empty otherwise.
///
/// The state gate is what keeps the tail honest: the last 25 lines of a busy pane
/// are full of questions it already answered, and since the topic now holds the
/// column unconditionally, an ungated match would staple stale scrollback onto
/// every idle row. Whitespace is collapsed and tabs dropped so the TSV stays clean.
pub(crate) fn live_question(text: &str, state: State) -> String {
    if !matches!(state, State::Approve | State::Input) {
        return String::new();
    }
    text.lines()
        .find(|l| l.trim_end().ends_with('?'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

/// What a pane is doing: from its probe when it has a usable one (contract
/// §5), else from the screen alone.
#[derive(Debug, PartialEq)]
pub(crate) struct Observation {
    pub(crate) state: State,
    pub(crate) question: String,
    pub(crate) tool_use_id: String,
    pub(crate) source: &'static str,
}

pub(crate) fn observe(kind: Kind, screen: &str, probe: Option<&Probe>) -> Observation {
    let text = last_lines(screen, TAIL_LINES);
    let scraped = classify(kind, &text);
    let Some(p) = probe::of_kind(kind, probe) else {
        return Observation {
            state: scraped,
            question: live_question(&text, scraped),
            tool_use_id: String::new(),
            source: "screen",
        };
    };
    // The whole visible screen: a tall dialog's menu can sit above the tail.
    let state = p.decide(scraped, shows_approve_menu(kind, screen));
    let asking = matches!(state, State::Approve | State::Input);
    Observation {
        state,
        question: match (asking, p.question.is_empty()) {
            (false, _) => String::new(),
            (true, true) => live_question(&text, state),
            (true, false) => p.question.replace('\t', " "),
        },
        tool_use_id: if state == State::Approve { p.tool_use_id.clone() } else { String::new() },
        source: "probe",
    }
}

/// The default tmux server, asked once per process.
fn server() -> Option<&'static Server> {
    static SERVER: OnceLock<Option<Server>> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            let line = tmux::query(["display-message", "-p", probe::SERVER_FORMAT]);
            line.ok().as_deref().and_then(Server::parse)
        })
        .as_ref()
}

/// The usable probe of a pane on the default server, if any.
pub(crate) fn probe_of(pane: &str) -> Option<Probe> {
    probe::read(server()?, pane)
}

/// One agent pane as listed by [`list_panes`].
struct Listed<'a> {
    pid: &'a str,
    agent: &'static Agent,
    swin: &'a str,
    name: &'a str,
    cwd: &'a str,
    title: &'a str,
}

impl<'a> Listed<'a> {
    /// `None` when the line is malformed or the pane runs no known agent.
    fn parse(line: &'a str) -> Option<Self> {
        let f: Vec<&str> = line.splitn(6, '\t').collect();
        let &[pid, command, swin, name, cwd, title] = f.as_slice() else {
            return None;
        };
        let agent = agent::for_command(command)?;
        Some(Listed { pid, agent, swin, name, cwd, title })
    }
}

/// Build a row for each pane whose screen shows a live agent.
fn scan_panes(panes: &[Listed]) -> Result<Vec<Row>> {
    let pids: Vec<&str> = panes.iter().map(|p| p.pid).collect();
    let screens = tmux::capture_all(&pids)?;
    Ok(panes.iter().filter_map(|p| scan_pane(p, screens.get(p.pid)?)).collect())
}

/// Build a row for one pane from its screen, or `None` if that is blank.
fn scan_pane(pane: &Listed, full: &str) -> Option<Row> {
    let &Listed { pid, agent, swin, name, cwd, title } = pane;
    if last_lines(full, TAIL_LINES).trim().is_empty() {
        return None;
    }
    let Observation { state, question, .. } = observe(agent.kind, full, probe_of(pid).as_ref());
    let (rank, glyph) = meta(state);

    Some(Row {
        rank,
        since: 0,
        seen: 0,
        pid: pid.into(),
        agent: agent.tag.into(),
        glyph: glyph.into(),
        swin: swin.into(),
        name: name.replace('\t', ""),
        cwd: home_relative(cwd).replace('\t', ""),
        title: title.replace('\t', ""),
        question,
    })
}

/// `pane_id \t command \t session:win \t window_name \t cwd \t pane_title` for every
/// pane, all sessions. `pane_title` stays last — it's the only free-text field, so
/// the `splitn(6)` parsers can't be tripped by a tab in it.
fn list_panes() -> Result<String> {
    tmux::query([
        "list-panes",
        "-a",
        "-F",
        "#{pane_id}\t#{pane_current_command}\t#{session_name}:#{window_index}\t#{window_name}\t#{pane_current_path}\t#{pane_title}",
    ])
    .context("list-panes failed")
}

/// The live pane id for a window named `name` running a known agent, or `None` if
/// the window/pane is gone. Used to resolve a spawn slug (`orchbus status <slug>`,
/// `revise`) back to its pane without guessing.
pub(crate) fn pane_for_window(name: &str) -> Result<Option<String>> {
    let panes = tmux::query([
        "list-panes",
        "-a",
        "-F",
        "#{pane_id}\t#{window_name}\t#{pane_current_command}",
    ])?;
    Ok(pane_for_window_in(&panes, name))
}

/// Pure core of [`pane_for_window`] over a `list-panes` listing — unit-testable.
fn pane_for_window_in(listing: &str, name: &str) -> Option<String> {
    listing.lines().find_map(|l| {
        let f: Vec<&str> = l.splitn(3, '\t').collect();
        (f.len() == 3 && f[1] == name && agent::detect(f[2]).is_some()).then(|| f[0].to_string())
    })
}

/// Whose screen a pane shows, asked of tmux.
pub(crate) fn kind_of(pane: &str) -> Kind {
    let cmd = tmux::query(["display-message", "-p", "-t", pane, "#{pane_current_command}"]);
    agent::kind_of(cmd.unwrap_or_default().trim())
}

/// The live state of a spawned agent's window (by name), or `None` if it's gone.
/// The `orchbus status <slug>` / `wait` core: resolve the window, capture its tail,
/// classify it — reusing the same signals the cockpit does.
pub(crate) fn window_state(name: &str) -> Result<Option<(String, State)>> {
    let Some(pid) = pane_for_window(name)? else {
        return Ok(None);
    };
    let full = tmux::query(["capture-pane", "-p", "-t", &pid]).unwrap_or_default();
    let state = observe(kind_of(&pid), &full, probe_of(&pid).as_ref()).state;
    Ok(Some((pid, state)))
}

/// Scan every agent pane across all sessions.
fn full() -> Result<Vec<Row>> {
    let panes = list_panes()?;
    let listed: Vec<Listed> = panes.lines().filter_map(Listed::parse).collect();
    let rows = scan_panes(&listed)?;
    let prev = std::fs::read_to_string(cache_path()).ok();
    let prev: Option<Vec<Row>> =
        prev.map(|c| c.lines().filter_map(Row::from_cache_line).collect());
    Ok(finalize(stamp(rows, prev.as_deref(), now())))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Carry each pane's `since` over from `prev` while its state holds, and set it
/// to `now` when the state changed or the pane is new. With no previous scan at
/// all nothing is known to be recent, so every pane starts at 0.
fn stamp(mut rows: Vec<Row>, prev: Option<&[Row]>, now: u64) -> Vec<Row> {
    for r in &mut rows {
        r.since = match prev {
            None => 0,
            Some(prev) => match prev.iter().find(|p| p.pid == r.pid) {
                Some(p) if p.rank == r.rank => p.since,
                _ => now,
            },
        };
    }
    rows
}

/// Rescan only `pid`, splicing its fresh row into the cached list (falls back to
/// a full scan if there's no cache yet).
fn splice(pid: &str) -> Result<Vec<Row>> {
    let cache = match std::fs::read_to_string(cache_path()) {
        Ok(c) => c,
        Err(_) => return full(),
    };

    let cached: Vec<Row> =
        cache.lines().filter_map(Row::from_cache_line).collect();
    let (old, mut rows): (Vec<Row>, Vec<Row>) =
        cached.into_iter().partition(|r| r.pid == pid);

    // Add this pane's fresh row if it's still a live agent pane.
    let panes = list_panes()?;
    let listed: Vec<Listed> =
        panes.lines().filter_map(Listed::parse).filter(|p| p.pid == pid).collect();
    rows.extend(stamp(scan_panes(&listed)?, Some(&old), now()));
    Ok(finalize(rows))
}

/// The directory the cockpit was opened from, home-relative — the group that
/// leads in `Sort::Dir`. Empty when it can't be resolved, which simply means no
/// group is privileged.
fn here() -> String {
    std::env::current_dir()
        .map(|p| home_relative(&p.to_string_lossy()))
        .unwrap_or_default()
}

/// The tmux session the cockpit was opened from — the second ring of "near me".
fn here_session() -> String {
    tmux::query(["display-message", "-p", "#{session_name}"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// The session half of a row's `session:window`.
fn session_of(swin: &str) -> &str {
    swin.split(':').next().unwrap_or(swin)
}

/// Order rows for display. Pure over `mode`/`here`/`here_session` so both orders
/// test without a tmux server or a real working directory.
///
/// `Sort::Dir` sorts in widening rings around where you are: the panes in this
/// directory, then the rest of this tmux session, then everyone else by
/// directory. Two panes can share a directory without sharing a session (a
/// worktree opened twice) and share a session without sharing a directory (a
/// session whose windows wandered), so neither key subsumes the other — and
/// "near me" means the directory first, since that is what the work is.
pub(crate) fn order(rows: &mut [Row], mode: Sort, here: &str, here_session: &str) {
    match mode {
        Sort::Visited => rows.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| b.seen.cmp(&a.seen))
                .then_with(|| b.since.cmp(&a.since))
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        Sort::Rank => rows.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| b.since.cmp(&a.since))
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        // Each `!=` is false (0) for a match, so matches sort first. An empty
        // `here`/`here_session` never equals a real value, which degrades to plain
        // alphabetical rather than privileging an arbitrary group.
        Sort::Dir => rows.sort_by(|a, b| {
            (
                a.cwd != here,
                session_of(&a.swin) != here_session,
                &a.cwd,
                a.rank,
                &a.pid,
            )
                .cmp(&(
                    b.cwd != here,
                    session_of(&b.swin) != here_session,
                    &b.cwd,
                    b.rank,
                    &b.pid,
                ))
        }),
    }
}

/// Each pane's window `@seen` ticket, which the user's tmux config stamps on
/// every window change. Without that hook it is empty and `Visited` reads as
/// `Rank`.
fn visits() -> HashMap<String, u64> {
    let out = tmux::query(["list-panes", "-a", "-F", "#{pane_id}\t#{@seen}"]);
    parse_visits(&out.unwrap_or_default())
}

fn parse_visits(listing: &str) -> HashMap<String, u64> {
    listing
        .lines()
        .filter_map(|l| {
            let (pid, seen) = l.split_once('\t')?;
            Some((pid.to_string(), seen.parse().ok()?))
        })
        .collect()
}

/// Order rows for the active view as of now. The cached paint goes through
/// this too, since visits and the opening directory move without a rescan.
fn arrange(rows: &mut [Row]) {
    let mode = sort_mode();
    if mode == Sort::Visited {
        let seen = visits();
        for r in rows.iter_mut() {
            r.seen = seen.get(&r.pid).copied().unwrap_or(0);
        }
    }
    order(rows, mode, &here(), &here_session());
}

/// Order the rows for the active view and cache atomically (WITH rank so a later
/// splice can re-sort), returning them for a formatter to render.
fn finalize(mut rows: Vec<Row>) -> Vec<Row> {
    arrange(&mut rows);

    let cache_body = rows
        .iter()
        .map(Row::cache_line)
        .collect::<Vec<_>>()
        .join("\n");
    write_cache_atomic(&cache_body);

    rows
}

fn write_cache_atomic(body: &str) {
    let path = cache_path();
    let tmp = format!("{path}.{}", std::process::id());
    // Best-effort: a failed cache write just means the next open does a full scan.
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn read_cache_rows() -> Vec<Row> {
    match std::fs::read_to_string(cache_path()) {
        Ok(c) => c.lines().filter_map(Row::from_cache_line).collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_line_round_trips_and_list_drops_rank() {
        let r = Row {
            rank: 1,
            since: 1700000000,
            seen: 0,
            pid: "%3".into(),
            agent: "CC".into(),
            glyph: "[!]".into(),
            swin: "s:1".into(),
            name: "fix-flaky".into(),
            cwd: "~/rc".into(),
            title: "topic".into(),
            question: "proceed?".into(),
        };
        let back = Row::from_cache_line(&r.cache_line()).unwrap();
        assert_eq!(back.pid, "%3");
        assert_eq!(back.agent, "CC");
        assert_eq!(back.name, "fix-flaky");
        assert_eq!(back.since, 1700000000);
        assert_eq!(back.question, "proceed?");
        // list_line (fzf display) drops only rank: what the work is leads (dir,
        // agent, topic · question) and the tmux coordinates trail it.
        assert_eq!(
            r.list_line(0, 0, 0, 0),
            "%3\t[!]  ~/rc  CC  topic · proceed?  s:1  fix-flaky"
        );
    }

    #[test]
    fn cache_survives_an_empty_question() {
        // The trailing field goes empty on every pane that isn't asking anything,
        // so the 9-field split has to keep round-tripping with a trailing tab.
        let r = Row {
            rank: 3,
            since: 0,
            seen: 0,
            pid: "%3".into(),
            agent: "CC".into(),
            glyph: "[*]".into(),
            swin: "s:1".into(),
            name: "w".into(),
            cwd: "~/rc".into(),
            title: "topic".into(),
            question: String::new(),
        };
        let back = Row::from_cache_line(&r.cache_line()).unwrap();
        assert_eq!(back.title, "topic");
        assert_eq!(back.question, "");
        assert_eq!(back.rank, 3);
    }

    #[test]
    fn live_question_only_when_the_pane_is_waiting_on_you() {
        let asking = "  ❯ 1. Yes\nDo you want to proceed?";
        assert_eq!(
            live_question(asking, State::Approve),
            "Do you want to proceed?"
        );
        assert_eq!(live_question(asking, State::Input), "Do you want to proceed?");
        // Same text, a state that isn't waiting: scrollback, not a live ask.
        assert_eq!(live_question(asking, State::Idle), "");
        assert_eq!(live_question(asking, State::Running), "");
        // Waiting, but nothing on screen ends in '?'.
        assert_eq!(live_question("Interrupted by user", State::Input), "");
    }

    #[test]
    fn tail_keeps_the_topic_and_appends_a_question_only_when_there_is_one() {
        let mut r = drow(1, "%1", "~/rc");
        r.title = "refactor the scanner".into();
        r.question = String::new();
        assert_eq!(r.tail(), "refactor the scanner");
        r.question = "Do you want to proceed?".into();
        assert_eq!(r.tail(), "refactor the scanner · Do you want to proceed?");
        r.title = String::new();
        assert_eq!(r.tail(), "Do you want to proceed?", "no separator with no topic");
    }

    #[test]
    fn pane_for_window_matches_named_agent_pane_only() {
        let listing = "\
%1\tother\tvim
%2\tfix-flaky\tclaude
%3\tfix-flaky\tbash
%4\tbuild\tcodex";
        // Matches the agent pane in the window named `fix-flaky`, not the bash pane
        // that shares the name, nor a non-agent (vim) pane.
        assert_eq!(pane_for_window_in(listing, "fix-flaky"), Some("%2".into()));
        assert_eq!(pane_for_window_in(listing, "build"), Some("%4".into()));
        assert_eq!(pane_for_window_in(listing, "missing"), None);
    }

    #[test]
    fn last_lines_takes_tail() {
        assert_eq!(last_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(last_lines("only", 25), "only");
        assert_eq!(last_lines("a\nb\n\n  \n\n", 2), "a\nb", "a half-empty pane");
    }

    #[test]
    fn approvable_selects_only_approve_state() {
        let mk = |rank: u8, pid: &str| Row {
            cwd: "~/rc".into(),
            rank,
            since: 0,
            seen: 0,
            pid: pid.into(),
            agent: "CC".into(),
            glyph: String::new(),
            swin: "s:1".into(),
            name: String::new(),
            title: String::new(),
            question: String::new(),
        };
        // rank 1 == Approve; everything else is excluded.
        let rows = vec![mk(1, "%1"), mk(3, "%2"), mk(1, "%3"), mk(2, "%4")];
        assert_eq!(approvable(&rows), vec!["%1", "%3"]);
    }

    fn drow(rank: u8, pid: &str, cwd: &str) -> Row {
        Row {
            rank,
            since: 0,
            seen: 0,
            pid: pid.into(),
            agent: "CC".into(),
            glyph: "[=]".into(),
            swin: "s:1".into(),
            name: "n".into(),
            cwd: cwd.into(),
            title: "t".into(),
            question: "q".into(),
        }
    }

    #[test]
    fn home_relative_only_rewrites_a_real_home_prefix() {
        assert_eq!(home_relative_in("/Users/isg/rc", "/Users/isg"), "~/rc");
        assert_eq!(home_relative_in("/Users/isg", "/Users/isg"), "~");
        // a sibling that merely shares the prefix text must not be rewritten
        assert_eq!(home_relative_in("/Users/isgore/x", "/Users/isg"), "/Users/isgore/x");
        assert_eq!(home_relative_in("/etc", "/Users/isg"), "/etc");
        assert_eq!(home_relative_in("/Users/isg/rc", ""), "/Users/isg/rc");
    }

    #[test]
    fn rank_sort_ignores_directories() {
        let mut rows = vec![drow(4, "%2", "~/a"), drow(1, "%9", "~/z"), drow(1, "%3", "~/a")];
        order(&mut rows, Sort::Rank, "~/z", "");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        assert_eq!(got, vec!["%3", "%9", "%2"], "rank then pane_id");
    }

    #[test]
    fn rank_sort_puts_the_latest_change_first_within_a_rank() {
        let at = |rank, pid, since| Row { since, ..drow(rank, pid, "~/a") };
        let mut rows = vec![
            at(4, "%1", 100),
            at(4, "%2", 300),
            at(1, "%3", 50),
            at(4, "%4", 200),
            at(4, "%5", 200),
        ];
        order(&mut rows, Sort::Rank, "", "");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        assert_eq!(got, vec!["%3", "%2", "%4", "%5", "%1"]);
    }

    #[test]
    fn visited_sort_keeps_rank_then_leads_each_tier_with_the_last_visit() {
        let at = |rank, pid, seen, since| Row {
            seen,
            since,
            ..drow(rank, pid, "~/a")
        };
        let mut rows = vec![
            at(4, "%1", 9, 100),
            at(1, "%2", 2, 500),
            at(1, "%3", 7, 50),
            at(4, "%4", 0, 900),
            at(1, "%5", 7, 80),
        ];
        order(&mut rows, Sort::Visited, "", "");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        // A visit never lifts a pane out of its tier; within one, the newer
        // visit leads, a shared window falls to `since`, then the unvisited.
        assert_eq!(got, vec!["%5", "%3", "%2", "%1", "%4"]);
    }

    #[test]
    fn visited_sort_without_stamps_is_the_rank_sort() {
        let at = |rank, pid, since| Row { since, ..drow(rank, pid, "~/a") };
        let rows = || vec![at(4, "%1", 100), at(4, "%2", 300), at(1, "%3", 50)];
        let (mut v, mut r) = (rows(), rows());
        order(&mut v, Sort::Visited, "", "");
        order(&mut r, Sort::Rank, "", "");
        let pids = |x: &[Row]| -> Vec<String> {
            x.iter().map(|r| r.pid.clone()).collect()
        };
        assert_eq!(pids(&v), pids(&r));
    }

    #[test]
    fn parse_visits_skips_unstamped_windows() {
        let got = parse_visits("%1\t41\n%2\t\n%3\t7");
        assert_eq!(got.get("%1"), Some(&41));
        assert_eq!(got.get("%2"), None);
        assert_eq!(got.get("%3"), Some(&7));
    }

    #[test]
    fn stamp_keeps_since_while_the_state_holds_and_resets_on_change() {
        let at = |rank, pid, since| Row { since, ..drow(rank, pid, "~/a") };
        let prev = vec![at(3, "%1", 10), at(3, "%2", 20)];
        let rows = vec![at(3, "%1", 0), at(4, "%2", 0), at(4, "%3", 0)];
        let got: Vec<(String, u64)> = stamp(rows, Some(&prev), 99)
            .into_iter()
            .map(|r| (r.pid, r.since))
            .collect();
        // %1 unchanged keeps 10; %2 just finished and %3 is new: both now.
        assert_eq!(
            got,
            vec![("%1".into(), 10), ("%2".into(), 99), ("%3".into(), 99)]
        );
    }

    #[test]
    fn stamp_without_a_previous_scan_claims_no_recency() {
        let rows = stamp(vec![drow(4, "%1", "~/a")], None, 99);
        assert_eq!(rows[0].since, 0);
    }

    #[test]
    fn dir_sort_leads_with_here_then_rank_inside_each_group() {
        let mut rows = vec![
            drow(4, "%1", "~/a"),
            drow(1, "%2", "~/a"),
            drow(4, "%3", "~/here"),
            drow(1, "%4", "~/here"),
            drow(1, "%5", "~/b"),
        ];
        order(&mut rows, Sort::Dir, "~/here", "");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        // ~/here first (rank inside it), then the rest alphabetically
        assert_eq!(got, vec!["%4", "%3", "%2", "%1", "%5"]);
    }

    fn srow(rank: u8, pid: &str, cwd: &str, swin: &str) -> Row {
        let mut r = drow(rank, pid, cwd);
        r.swin = swin.into();
        r
    }

    #[test]
    fn dir_sort_rings_outward_dir_then_session_then_the_rest() {
        let mut rows = vec![
            srow(1, "%1", "~/other", "far:1"),      // neither
            srow(1, "%2", "~/other", "here-sess:2"), // same session, different dir
            srow(4, "%3", "~/here", "far:3"),        // same dir, other session
            srow(1, "%4", "~/here", "here-sess:4"),  // both
        ];
        order(&mut rows, Sort::Dir, "~/here", "here-sess");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        // dir wins first (both %4/%3, rank inside), then the session ring (%2),
        // then everything else.
        assert_eq!(got, vec!["%4", "%3", "%2", "%1"]);
    }

    #[test]
    fn session_ring_does_not_outrank_the_directory() {
        // A pane sharing only the session must never beat one sharing the dir.
        let mut rows = vec![
            srow(1, "%same-session", "~/zzz", "here-sess:1"),
            srow(6, "%same-dir", "~/here", "far:1"),
        ];
        order(&mut rows, Sort::Dir, "~/here", "here-sess");
        assert_eq!(rows[0].pid, "%same-dir", "directory is the stronger ring");
    }

    #[test]
    fn dir_sort_without_a_current_dir_is_plain_alphabetical() {
        let mut rows = vec![drow(1, "%1", "~/z"), drow(1, "%2", "~/a")];
        order(&mut rows, Sort::Dir, "", "");
        let got: Vec<&str> = rows.iter().map(|r| r.pid.as_str()).collect();
        assert_eq!(got, vec!["%2", "%1"]);
    }

    fn probe(state: &str) -> Probe {
        let server = Server { socket: "/s".into(), pid: 1 };
        let text = format!(
            r#"{{"v":1,"state":"{state}","question":"Bash: git push",
            "tool":"Bash","tool_use_id":"t1","server_pid":1}}"#
        );
        probe::parse(&text, &server).unwrap()
    }

    const MENU: &str = "Do you want to proceed?\n ❯ 1. Yes\n   2. No";

    #[test]
    fn observe_reads_the_screen_without_a_probe() {
        let o = observe(Kind::Claude, MENU, None);
        assert_eq!(o.state, State::Approve);
        assert_eq!(o.question, "Do you want to proceed?");
        assert_eq!((o.tool_use_id.as_str(), o.source), ("", "screen"));
    }

    #[test]
    fn observe_takes_the_question_and_call_from_the_probe() {
        let o = observe(Kind::Claude, MENU, Some(&probe("approve")));
        assert_eq!(o.state, State::Approve);
        assert_eq!(o.question, "Bash: git push");
        assert_eq!((o.tool_use_id.as_str(), o.source), ("t1", "probe"));
    }

    #[test]
    fn observe_drops_the_question_once_nothing_is_asked() {
        let o = observe(Kind::Claude, "✻ Running (3s · esc to interrupt)", Some(&probe("approve")));
        assert_eq!(o.state, State::Running, "dialog answered, tool running");
        assert_eq!((o.question.as_str(), o.tool_use_id.as_str()), ("", ""));
        let o = observe(Kind::Claude, MENU, Some(&probe("idle")));
        assert_eq!((o.state, o.question.as_str()), (State::Idle, ""));
    }

    #[test]
    fn observe_keeps_a_menu_the_probe_missed() {
        let mut p = probe("running");
        p.question.clear();
        let o = observe(Kind::Claude, MENU, Some(&p));
        assert_eq!(o.state, State::Approve);
        assert_eq!(o.question, "Do you want to proceed?");
    }
}
