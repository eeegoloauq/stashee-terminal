//! Everything the app says to tmux, in one place: pure functions that
//! build argv vectors or parse output. The frontend does the spawning.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Dedicated socket name — keeps our sessions out of the user's own
/// tmux server, and `tmux -L stashee ls` cleanly lists what we own.
pub const SOCKET: &str = "stashee";

/// Every session we own starts with this.
pub const SESSION_PREFIX: &str = "stashee-";

/// Workflow name → session-name slug: lowercased, `[a-z0-9]` kept,
/// runs of anything else collapsed to a single `-`. tmux forbids `.`
/// and `:` in session names; we are stricter so names stay readable.
#[must_use]
pub fn sanitize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        for lower in ch.to_lowercase() {
            if lower.is_ascii_alphanumeric() {
                out.push(lower);
            } else if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "workflow".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `("My Work", "abc123")` → `stashee-my-work-abc123`.
#[must_use]
pub fn session_name(workflow_name: &str, pane_id: &str) -> String {
    format!("{SESSION_PREFIX}{}-{pane_id}", sanitize(workflow_name))
}

/// Inverse of [`session_name`]:
/// `stashee-my-work-abc123` → `("my-work", "abc123")`.
/// `None` for sessions that are not ours.
#[must_use]
pub fn parse_session_name(session: &str) -> Option<(&str, &str)> {
    let rest = session.strip_prefix(SESSION_PREFIX)?;
    let (slug, id) = rest.rsplit_once('-')?;
    if slug.is_empty() || id.is_empty() {
        return None;
    }
    Some((slug, id))
}

/// `tmux -L stashee <args…>` — every command against our socket
/// starts the same way.
fn socket_argv(args: &[&str]) -> Vec<String> {
    let mut argv = vec!["tmux".to_owned(), "-L".to_owned(), SOCKET.to_owned()];
    argv.extend(args.iter().map(|&arg| arg.to_owned()));
    argv
}

/// argv to create-or-attach a stashed local pane.
///
/// Server options and keybindings in the bundled conf are only read on
/// server start — a server left running across upgrades would stay on
/// old bindings forever. Re-sourcing the idempotent conf on attach keeps
/// running servers current (`;` is tmux's command separator; no shell
/// involved here, so it needs no escaping). `source-file` alone cannot
/// start a server, hence the explicit `start-server`.
///
/// `run` (a workflow-template command) rides on `new-session`, which
/// executes it only when the call actually creates the session —
/// reattaching ignores it, so the command can never fire twice.
#[must_use]
pub fn attach_local_argv(
    tmux_conf: &Path,
    session: &str,
    dir: &Path,
    run: Option<&str>,
) -> Vec<String> {
    let conf = tmux_conf.display().to_string();
    let mut argv = socket_argv(&[
        "-f",
        &conf,
        "start-server",
        ";",
        "source-file",
        &conf,
        ";",
        "new-session",
        "-A",
        "-s",
        session,
        "-c",
        &dir.display().to_string(),
    ]);
    if let Some(run) = run {
        argv.push(run_then_shell(run));
    }
    argv
}

/// `<command>; exec $SHELL` — a session's startup command that leaves
/// a shell behind when it exits, so the pane never dies with it. tmux
/// hands session commands to `sh -c`, which resolves the fallback.
#[must_use]
pub fn run_then_shell(command: &str) -> String {
    format!("{command}; exec \"${{SHELL:-/bin/sh}}\"")
}

/// argv to pre-create the very first launch's pane session, detached:
/// it prints the welcome greeting (`stashee --welcome`), then execs the
/// user's shell. The pane itself attaches with [`attach_local_argv`] —
/// `new-session -A` ignores the command on attach, so the greeting can
/// never reappear on a reattach.
#[must_use]
pub fn welcome_session_argv(
    tmux_conf: &Path,
    session: &str,
    dir: &Path,
    exe: &Path,
) -> Vec<String> {
    let command = run_then_shell(&format!(
        "{} --welcome",
        shell_quote(&exe.display().to_string())
    ));
    socket_argv(&[
        "-f",
        &tmux_conf.display().to_string(),
        "new-session",
        "-d",
        "-s",
        session,
        "-c",
        &dir.display().to_string(),
        &command,
    ])
}

/// Single-quote `text` for sh — tmux hands the session command to
/// `sh -c`, and the executable path is not ours to trust. The SSH
/// module reuses it to keep template arguments whole across the
/// remote shell; the frontend's dnd module reuses it to type dropped
/// paths that a shell prompt would otherwise split.
#[must_use]
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// argv to kill one session (used by close-pane; the resulting client
/// exit drives the UI update — one code path).
#[must_use]
pub fn kill_session_argv(session: &str) -> Vec<String> {
    socket_argv(&["kill-session", "-t", session])
}

/// tmux format naming a pane's foreground command: the shell (`bash`)
/// at an idle prompt, the program (`vim`, `cargo`) while one runs.
pub const CURRENT_COMMAND: &str = "#{pane_current_command}";

/// argv printing the foreground command of a session's active pane —
/// asked before closing, so a running program is never killed unasked.
#[must_use]
pub fn current_command_argv(session: &str) -> Vec<String> {
    socket_argv(&["display-message", "-p", "-t", session, CURRENT_COMMAND])
}

/// argv to rename a session (workflow rename keeps sessions in step).
#[must_use]
pub fn rename_session_argv(old: &str, new: &str) -> Vec<String> {
    socket_argv(&["rename-session", "-t", old, new])
}

/// argv to list live session names on our socket, one per line.
#[must_use]
pub fn list_sessions_argv() -> Vec<String> {
    socket_argv(&["list-sessions", "-F", "#{session_name}"])
}

/// argv to list every pane's working directory. Tab-separated because
/// paths contain spaces; the activity flags disambiguate hand-made
/// splits (see [`parse_pane_dirs`]). Falls back to `pane_start_path`
/// when `pane_current_path` is unavailable (e.g. restricted `/proc`).
#[must_use]
pub fn list_pane_dirs_argv() -> Vec<String> {
    socket_argv(&[
        "list-panes",
        "-a",
        "-F",
        "#{session_name}\t#{window_active}#{pane_active}\t#{?pane_current_path,#{pane_current_path},#{pane_start_path}}",
    ])
}

/// Working directory per session from [`list_pane_dirs_argv`] output.
/// A session normally holds one pane, but power users may split it by
/// hand (`Ctrl+B` passes through) — then the active pane's directory
/// wins. Foreign sessions and malformed lines are ignored.
#[must_use]
pub fn parse_pane_dirs(output: &str) -> HashMap<String, PathBuf> {
    let mut dirs = HashMap::new();
    for line in output.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(session), Some(active), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !session.starts_with(SESSION_PREFIX) || path.is_empty() {
            continue;
        }
        if active == "11" {
            dirs.insert(session.to_owned(), PathBuf::from(path));
        } else {
            dirs.entry(session.to_owned())
                .or_insert_with(|| PathBuf::from(path));
        }
    }
    dirs
}

/// Scrollback geometry of one tmux pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollInfo {
    /// Total lines above the visible viewport.
    pub history_size: u64,
    /// Lines scrolled up from the bottom (`0` when at the live bottom).
    pub scroll_position: u64,
    /// Visible rows in the pane.
    pub pane_height: u64,
    /// True when an alternate-screen app (`vim`, `htop`, `agy`) owns the pane.
    pub alternate_on: bool,
    /// True when tmux copy-mode is active.
    pub in_mode: bool,
}

/// argv querying a local session's scrollback geometry.
#[must_use]
pub fn scroll_info_argv(session: &str) -> Vec<String> {
    socket_argv(&[
        "display-message",
        "-p",
        "-t",
        session,
        "#{history_size}\t#{scroll_position}\t#{pane_height}\t#{alternate_on}\t#{pane_in_mode}",
    ])
}

/// Parse [`scroll_info_argv`] output.
#[must_use]
pub fn parse_scroll_info(output: &str) -> Option<ScrollInfo> {
    let line = output.lines().next()?;
    let mut parts = line.split('\t');
    let history_size = parts.next()?.trim().parse().ok()?;
    let scroll_position = parts.next()?.trim().parse().unwrap_or(0);
    let pane_height = parts.next()?.trim().parse().ok()?;
    let alternate_on = parts.next()?.trim() == "1";
    let in_mode = parts.next()?.trim() == "1";
    Some(ScrollInfo {
        history_size,
        scroll_position,
        pane_height,
        alternate_on,
        in_mode,
    })
}

/// argv to scroll a local tmux pane to `lines_from_bottom` above the live
/// bottom (`0` exits copy-mode and returns to live output).
#[must_use]
pub fn scroll_to_argv(session: &str, lines_from_bottom: u64) -> Vec<String> {
    if lines_from_bottom == 0 {
        socket_argv(&["send-keys", "-t", session, "-X", "cancel"])
    } else {
        let line = lines_from_bottom.to_string();
        socket_argv(&[
            "copy-mode",
            "-t",
            session,
            ";",
            "send-keys",
            "-t",
            session,
            "-X",
            "goto-line",
            &line,
        ])
    }
}

/// argv to capture the visible contents of a local session's active pane.
#[must_use]
pub fn capture_pane_argv(session: &str) -> Vec<String> {
    socket_argv(&["capture-pane", "-p", "-t", session])
}

/// Extract the last non-empty visible line from `capture-pane -p` output,
/// truncated to `max_chars` for notification bodies.
#[must_use]
pub fn last_non_empty_line(output: &str, max_chars: usize) -> Option<String> {
    let line = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut out: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        out.push('…');
    }
    Some(out)
}

/// Our sessions from [`list_sessions_argv`] output; foreign lines are
/// ignored (power users may create sessions on our socket by hand).
#[must_use]
pub fn parse_session_list(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(SESSION_PREFIX))
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_command_asks_our_socket_for_the_active_pane() {
        assert_eq!(
            current_command_argv("stashee-dev-ab12"),
            [
                "tmux",
                "-L",
                "stashee",
                "display-message",
                "-p",
                "-t",
                "stashee-dev-ab12",
                "#{pane_current_command}",
            ]
        );
    }

    #[test]
    fn sanitize_keeps_simple_names() {
        assert_eq!(sanitize("work"), "work");
        assert_eq!(sanitize("Work"), "work");
        assert_eq!(sanitize("web3"), "web3");
    }

    #[test]
    fn sanitize_collapses_junk_to_single_dashes() {
        assert_eq!(sanitize("My Work!"), "my-work");
        assert_eq!(sanitize("a__b"), "a-b");
        assert_eq!(sanitize("  spaced  out  "), "spaced-out");
    }

    #[test]
    fn sanitize_falls_back_when_nothing_survives() {
        assert_eq!(sanitize(""), "workflow");
        assert_eq!(sanitize("///"), "workflow");
        assert_eq!(sanitize("мой"), "workflow");
    }

    #[test]
    fn session_names_round_trip() {
        let session = session_name("My Work", "abc123");
        assert_eq!(session, "stashee-my-work-abc123");
        assert_eq!(parse_session_name(&session), Some(("my-work", "abc123")));
    }

    #[test]
    fn foreign_sessions_do_not_parse() {
        assert_eq!(parse_session_name("main"), None);
        assert_eq!(parse_session_name("stashee-"), None);
        assert_eq!(parse_session_name("stashee-noid"), None);
    }

    #[test]
    fn attach_argv_matches_spec() {
        let argv = attach_local_argv(
            Path::new("/usr/share/stashee/tmux.conf"),
            "stashee-work-abc123",
            Path::new("/home/e/dev"),
            None,
        );
        assert_eq!(
            argv,
            [
                "tmux",
                "-L",
                "stashee",
                "-f",
                "/usr/share/stashee/tmux.conf",
                "start-server",
                ";",
                "source-file",
                "/usr/share/stashee/tmux.conf",
                ";",
                "new-session",
                "-A",
                "-s",
                "stashee-work-abc123",
                "-c",
                "/home/e/dev",
            ]
        );
    }

    #[test]
    fn a_template_run_rides_on_new_session_and_keeps_the_shell() {
        let argv = attach_local_argv(
            Path::new("/data/tmux.conf"),
            "stashee-work-abc123",
            Path::new("/home/e/dev"),
            Some("claude"),
        );
        assert_eq!(
            argv.last().map(String::as_str),
            Some("claude; exec \"${SHELL:-/bin/sh}\"")
        );
    }

    #[test]
    fn welcome_argv_runs_detached_and_quotes_the_exe() {
        let argv = welcome_session_argv(
            Path::new("/data/tmux.conf"),
            "stashee-welcome-abc123",
            Path::new("/home/e"),
            Path::new("/home/e/my bin/stashee"),
        );
        assert_eq!(
            argv,
            [
                "tmux",
                "-L",
                "stashee",
                "-f",
                "/data/tmux.conf",
                "new-session",
                "-d",
                "-s",
                "stashee-welcome-abc123",
                "-c",
                "/home/e",
                "'/home/e/my bin/stashee' --welcome; exec \"${SHELL:-/bin/sh}\"",
            ]
        );
    }

    #[test]
    fn shell_quote_survives_embedded_quotes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn session_list_parsing_skips_foreign_lines() {
        let output = "stashee-work-abc123\nmain\n\nstashee-srv-x1y2z3\n";
        assert_eq!(
            parse_session_list(output),
            ["stashee-work-abc123", "stashee-srv-x1y2z3"]
        );
    }

    #[test]
    fn pane_dirs_argv_matches_spec() {
        assert_eq!(
            list_pane_dirs_argv(),
            [
                "tmux",
                "-L",
                "stashee",
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{window_active}#{pane_active}\t#{?pane_current_path,#{pane_current_path},#{pane_start_path}}",
            ]
        );
    }

    #[test]
    fn pane_dirs_survive_spaces_and_skip_foreign_sessions() {
        let output = "stashee-work-abc123\t11\t/home/e/my dir\nmain\t11\t/root\n";
        let dirs = parse_pane_dirs(output);
        assert_eq!(dirs.len(), 1);
        assert_eq!(
            dirs.get("stashee-work-abc123"),
            Some(&PathBuf::from("/home/e/my dir"))
        );
    }

    #[test]
    fn the_active_pane_wins_a_hand_split_session() {
        // active pane last, then active pane first: both orders
        let last = "stashee-work-abc123\t10\t/tmp\nstashee-work-abc123\t11\t/home/e\n";
        assert_eq!(
            parse_pane_dirs(last).get("stashee-work-abc123"),
            Some(&PathBuf::from("/home/e"))
        );
        let first = "stashee-work-abc123\t11\t/home/e\nstashee-work-abc123\t10\t/tmp\n";
        assert_eq!(
            parse_pane_dirs(first).get("stashee-work-abc123"),
            Some(&PathBuf::from("/home/e"))
        );
    }

    #[test]
    fn malformed_pane_dir_lines_are_ignored() {
        let output = "stashee-work-abc123\t11\nno tabs at all\nstashee-x-y\t11\t\n";
        assert!(parse_pane_dirs(output).is_empty());
    }

    #[test]
    fn scroll_info_parses_live_and_copy_mode() {
        assert_eq!(
            parse_scroll_info("120\t\t30\t0\t0\n"),
            Some(ScrollInfo {
                history_size: 120,
                scroll_position: 0,
                pane_height: 30,
                alternate_on: false,
                in_mode: false,
            })
        );
        assert_eq!(
            parse_scroll_info("120\t45\t30\t0\t1\n"),
            Some(ScrollInfo {
                history_size: 120,
                scroll_position: 45,
                pane_height: 30,
                alternate_on: false,
                in_mode: true,
            })
        );
        assert_eq!(parse_scroll_info("bad"), None);
    }

    #[test]
    fn scroll_to_argv_cancels_at_bottom_and_jumps_above() {
        assert_eq!(
            scroll_to_argv("stashee-dev-ab12", 0),
            [
                "tmux",
                "-L",
                "stashee",
                "send-keys",
                "-t",
                "stashee-dev-ab12",
                "-X",
                "cancel",
            ]
        );
        assert_eq!(
            scroll_to_argv("stashee-dev-ab12", 42),
            [
                "tmux",
                "-L",
                "stashee",
                "copy-mode",
                "-t",
                "stashee-dev-ab12",
                ";",
                "send-keys",
                "-t",
                "stashee-dev-ab12",
                "-X",
                "goto-line",
                "42",
            ]
        );
    }

    #[test]
    fn last_non_empty_line_trims_and_truncates() {
        assert_eq!(
            last_non_empty_line("hello\n  world  \n\n   \n", 80).as_deref(),
            Some("world")
        );
        assert_eq!(
            last_non_empty_line("abcdefghij", 5).as_deref(),
            Some("abcde…")
        );
        assert_eq!(last_non_empty_line("  \n\t\n", 80), None);
    }
}
