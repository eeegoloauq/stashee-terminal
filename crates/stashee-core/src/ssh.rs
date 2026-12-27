//! SSH pane commands. Remote sessions use the remote's *default* tmux
//! socket on purpose: the same session stays reachable from any other
//! machine, not just from stashee.

/// Transport keepalive for pane connections. Without it, an idle ssh
/// on a half-open TCP link — the normal aftermath of suspend/resume —
/// blocks in read forever: no exit status, no reconnect, a frozen
/// pane. With it, ssh itself notices a dead transport within ~30 s
/// and exits 255, which is exactly what [`connection_lost`] feeds on.
/// `ConnectTimeout` bounds reconnect attempts made while the network
/// is still coming back up. Command-line `-o` outranks `~/.ssh/config`
/// deliberately: pane reconnection depends on these being in force.
const PANE_OPTS: [&str; 6] = [
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "ConnectTimeout=10",
];

/// One-shot commands (kill/rename) run headless — no tty to answer a
/// prompt with — so fail fast instead of hanging on a dead network or
/// an interactive auth request.
const ONESHOT_OPTS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

fn with_opts(opts: &[&str], rest: &[&str]) -> Vec<String> {
    let mut argv = vec!["ssh".to_owned()];
    argv.extend(opts.iter().map(|&opt| opt.to_owned()));
    argv.extend(rest.iter().map(|&arg| arg.to_owned()));
    argv
}

/// argv to create-or-attach a stashed SSH pane.
///
/// Besides attaching, the sequence turns `set-clipboard` on and advertises
/// the outer terminal's `clipboard` feature (version-gated tmux >= 3.2,
/// set *before* `new-session` so the attaching client picks it up; fixed
/// index keeps reattaches idempotent) so remote tmux and apps inside it
/// emit OSC 52 copies (the local proxy picks them up — see the frontend).
/// After attaching, it enables mouse handling, hides the status bar, and
/// version-gates `allow-passthrough on` (tmux >= 3.3, for OSC 9/99/777
/// notifications and DCS-wrapped OSC 52 copies) and `pane-scrollbars on`
/// (tmux >= 3.6) on this session only. The remote uses the user's default
/// tmux socket, so session options must not be changed globally; targeting
/// our session keeps the rest of their tmux untouched while matching
/// local-pane scroll and selection behavior. `\;` survives the remote
/// shell as tmux's command separator. Two constraints shape this: a failed
/// command aborts the whole sequence, so newer options are gated via
/// `if-shell -F`; and `set` alone cannot start a server, hence the
/// explicit `start-server`.
///
/// `cwd` and `run` come from workflow templates and ride on
/// `new-session`, which applies them only when the call creates the
/// session — a reattach ignores both, so `run` can never fire twice.
/// Both are quoted to survive the remote shell as single words; `cwd`
/// is the one option here younger than the rest (`new-session -c`,
/// tmux 1.9, 2013) and is only emitted when a template asks for it.
#[must_use]
pub fn attach_remote_argv(
    host: &str,
    session: &str,
    cwd: Option<&str>,
    run: Option<&str>,
) -> Vec<String> {
    let clipboard_feature_cmd =
        crate::tmux::shell_quote("set-option -s terminal-features[98] *:clipboard");
    let mut argv = with_opts(
        &PANE_OPTS,
        &[
            "-t",
            host,
            "--",
            "tmux",
            "start-server",
            "\\;",
            "set",
            "-s",
            "set-clipboard",
            "on",
            "\\;",
            "if-shell",
            "-F",
            "'#{>=:#{version},3.2}'",
            &clipboard_feature_cmd,
            "\\;",
            "new-session",
            "-A",
            "-s",
            session,
        ],
    );
    if let Some(cwd) = cwd {
        argv.push("-c".to_owned());
        argv.push(remote_path(cwd));
    }
    if let Some(run) = run {
        argv.push(crate::tmux::shell_quote(&crate::tmux::run_then_shell(run)));
    }
    let passthrough_cmd =
        crate::tmux::shell_quote(&format!("set-option -t {session} allow-passthrough on"));
    let scrollbars_cmd =
        crate::tmux::shell_quote(&format!("set-option -t {session} pane-scrollbars on"));
    argv.extend([
        "\\;".to_owned(),
        "set-option".to_owned(),
        "-t".to_owned(),
        session.to_owned(),
        "mouse".to_owned(),
        "on".to_owned(),
        "\\;".to_owned(),
        "set-option".to_owned(),
        "-t".to_owned(),
        session.to_owned(),
        "status".to_owned(),
        "off".to_owned(),
        "\\;".to_owned(),
        "if-shell".to_owned(),
        "-F".to_owned(),
        "'#{>=:#{version},3.3}'".to_owned(),
        passthrough_cmd,
        "\\;".to_owned(),
        "if-shell".to_owned(),
        "-F".to_owned(),
        "'#{>=:#{version},3.6}'".to_owned(),
        scrollbars_cmd,
    ]);
    argv
}

/// Quote a template path for the remote shell. A leading `~` becomes
/// `$HOME` *outside* the quotes — the remote home is unknowable here,
/// and quoting would keep tilde literal; everything else is
/// single-quoted so spaces survive the ssh join.
fn remote_path(path: &str) -> String {
    if path == "~" {
        return "\"$HOME\"".to_owned();
    }
    match path.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"{}", crate::tmux::shell_quote(&format!("/{rest}"))),
        None => crate::tmux::shell_quote(path),
    }
}

/// Fallback when the remote has no tmux: a plain connection, with the
/// pane showing a "Not stashed" banner (see SPEC.md "SSH panes").
#[must_use]
pub fn plain_argv(host: &str) -> Vec<String> {
    with_opts(&PANE_OPTS, &[host])
}

/// True when the ssh child's wait status means the remote command was
/// not found (exit code 127): the host has no tmux, and the pane
/// should fall back to a plain connection.
#[must_use]
pub fn remote_tmux_missing(wait_status: i32) -> bool {
    // raw waitpid(2) status, as GLib's child watch delivers it: low
    // 7 bits zero = exited normally, exit code in the next byte
    wait_status & 0x7f == 0 && (wait_status >> 8) & 0xff == 127
}

/// True when the ssh client's wait status means the *transport* died
/// (suspend/resume, network change, remote reboot) rather than a user
/// exit: ssh reserves exit code 255 for its own errors, and the OSC 52
/// proxy mirrors exit codes. A detach or a remote `kill-session` exits
/// 0 — those close the pane; this one reattaches it.
#[must_use]
pub fn connection_lost(wait_status: i32) -> bool {
    wait_status & 0x7f == 0 && (wait_status >> 8) & 0xff == 255
}

/// True when the ssh child was killed rather than exiting on its own:
/// a signal death, or an exit code of 128+sig (the OSC 52 proxy maps
/// its child's signal death to that). This is session teardown — a
/// GNOME logout or system shutdown SIGTERMs pane children while the
/// app is still alive — not a user exit, so the pane must survive in
/// state; callers treat it like a lost connection.
#[must_use]
pub fn killed(wait_status: i32) -> bool {
    wait_status & 0x7f != 0 || (wait_status >> 8) & 0xff >= 128
}

/// What an SSH pane does when its ssh client exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitAction {
    /// The host has no tmux: reconnect once as plain `ssh`.
    FallBackToPlain,
    /// The transport died or the client was killed: keep the pane and
    /// reattach after [`reconnect_delay`].
    Reconnect,
    /// A clean exit (detach, `exit`, the close key's remote kill).
    Close,
}

/// Decide from the client's raw wait status. On a plain connection a
/// 127 is just the remote shell's last command failing, not missing
/// tmux, so it closes like any other clean exit.
#[must_use]
pub fn exit_action(wait_status: i32, on_plain_fallback: bool) -> ExitAction {
    if remote_tmux_missing(wait_status) && !on_plain_fallback {
        ExitAction::FallBackToPlain
    } else if connection_lost(wait_status) || killed(wait_status) {
        ExitAction::Reconnect
    } else {
        ExitAction::Close
    }
}

/// Delay before reconnect attempt `attempt` (0 for the first): 1 s,
/// doubling to a 16 s cap, retried until it succeeds or the pane is
/// closed.
#[must_use]
pub fn reconnect_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1 << attempt.min(4))
}

/// argv to copy a local file onto `host`, for a file drop / image
/// paste into one of its panes (the frontend's dnd module). Same
/// fail-fast stance as [`ONESHOT_OPTS`]: scp runs headless, so
/// BatchMode turns a would-be password prompt into a clean error —
/// key or agent auth is the contract (a user-side ControlMaster in
/// `~/.ssh/config` is honored automatically, but never injected here:
/// the pane transport's reconnect semantics stay untouched).
#[must_use]
pub fn upload_argv(host: &str, local: &std::path::Path, remote: &str) -> Vec<String> {
    let mut argv = vec!["scp".to_owned(), "-q".to_owned()];
    argv.extend(ONESHOT_OPTS.iter().map(|&opt| opt.to_owned()));
    argv.push("--".to_owned());
    argv.push(local.display().to_string());
    argv.push(format!("{host}:{remote}"));
    argv
}

/// argv to copy a remote file from `host` to a local preview path,
/// used when the user `Ctrl+Click`s a previewable media path in an SSH pane.
#[must_use]
pub fn download_argv(host: &str, remote: &str, local: &std::path::Path) -> Vec<String> {
    let mut argv = vec!["scp".to_owned(), "-q".to_owned()];
    argv.extend(ONESHOT_OPTS.iter().map(|&opt| opt.to_owned()));
    argv.push("--".to_owned());
    argv.push(format!("{host}:{remote}"));
    argv.push(local.display().to_string());
    argv
}

/// A remote filename for an upload: ASCII alphanumerics and `.-_`
/// survive, everything else (spaces, quotes, non-ASCII) becomes `_`.
/// The typed remote path must never need quoting at whatever prompt
/// ends up receiving it — a shell, or a CLI reading its own input.
#[must_use]
pub fn remote_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned
    }
}

/// `ssh <host> -- tmux <args…>` — a one-shot remote tmux command (no
/// tty, unlike the attach).
fn remote_tmux_argv(host: &str, args: &[&str]) -> Vec<String> {
    let mut argv = with_opts(&ONESHOT_OPTS, &[host, "--", "tmux"]);
    argv.extend(args.iter().map(|&arg| arg.to_owned()));
    argv
}

/// argv to rename a remote session (workflow rename keeps sessions in
/// step, so the next app start reattaches instead of creating a
/// duplicate).
#[must_use]
pub fn rename_remote_argv(host: &str, old: &str, new: &str) -> Vec<String> {
    remote_tmux_argv(host, &["rename-session", "-t", old, new])
}

/// argv to kill a remote session (close-pane on an SSH pane); the
/// remote session ending makes the local ssh client exit, which drives
/// the UI update — the same code path as local panes.
#[must_use]
pub fn kill_remote_argv(host: &str, session: &str) -> Vec<String> {
    remote_tmux_argv(host, &["kill-session", "-t", session])
}

/// argv printing the foreground command of a remote session's active
/// pane (see `tmux::current_command_argv`). ssh hands the words to the
/// remote shell, where an unquoted `#` would start a comment.
#[must_use]
pub fn remote_current_command_argv(host: &str, session: &str) -> Vec<String> {
    let format = crate::tmux::shell_quote(crate::tmux::CURRENT_COMMAND);
    remote_tmux_argv(host, &["display-message", "-p", "-t", session, &format])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_decides_fallback_reconnect_or_close() {
        let exited = |code: i32| code << 8;
        let sigterm = 15;
        assert_eq!(exit_action(exited(127), false), ExitAction::FallBackToPlain);
        assert_eq!(exit_action(exited(127), true), ExitAction::Close);
        assert_eq!(exit_action(exited(255), false), ExitAction::Reconnect);
        assert_eq!(exit_action(exited(255), true), ExitAction::Reconnect);
        assert_eq!(exit_action(sigterm, false), ExitAction::Reconnect);
        assert_eq!(exit_action(exited(128 + 15), true), ExitAction::Reconnect);
        assert_eq!(exit_action(exited(0), false), ExitAction::Close);
        assert_eq!(exit_action(exited(1), false), ExitAction::Close);
    }

    #[test]
    fn reconnect_backs_off_from_one_second_to_sixteen() {
        let secs: Vec<u64> = (0..7).map(|n| reconnect_delay(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 16, 16]);
        assert_eq!(reconnect_delay(u32::MAX).as_secs(), 16);
    }

    #[test]
    fn remote_current_command_quotes_the_format_for_the_remote_shell() {
        let argv = remote_current_command_argv("dev", "stashee-dev-ab12");
        assert_eq!(argv.first().map(String::as_str), Some("ssh"));
        assert!(argv.contains(&"BatchMode=yes".to_owned()));
        assert_eq!(
            argv[argv.len() - 6..],
            [
                "tmux",
                "display-message",
                "-p",
                "-t",
                "stashee-dev-ab12",
                "'#{pane_current_command}'",
            ]
        );
    }

    #[test]
    fn remote_attach_argv_matches_spec() {
        assert_eq!(
            attach_remote_argv("e@server", "stashee-srv-abc123", None, None),
            [
                "ssh",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ConnectTimeout=10",
                "-t",
                "e@server",
                "--",
                "tmux",
                "start-server",
                "\\;",
                "set",
                "-s",
                "set-clipboard",
                "on",
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.2}'",
                "'set-option -s terminal-features[98] *:clipboard'",
                "\\;",
                "new-session",
                "-A",
                "-s",
                "stashee-srv-abc123",
                "\\;",
                "set-option",
                "-t",
                "stashee-srv-abc123",
                "mouse",
                "on",
                "\\;",
                "set-option",
                "-t",
                "stashee-srv-abc123",
                "status",
                "off",
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.3}'",
                "'set-option -t stashee-srv-abc123 allow-passthrough on'",
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.6}'",
                "'set-option -t stashee-srv-abc123 pane-scrollbars on'",
            ]
        );
    }

    #[test]
    fn template_cwd_and_run_ride_on_new_session_quoted() {
        let argv = attach_remote_argv(
            "dev",
            "stashee-myproj-abc123",
            Some("/opt/my proj"),
            Some("claude"),
        );
        let tail: Vec<&str> = argv
            .iter()
            .rev()
            .take(26)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "stashee-myproj-abc123",
                "-c",
                "'/opt/my proj'",
                "'claude; exec \"${SHELL:-/bin/sh}\"'",
                "\\;",
                "set-option",
                "-t",
                "stashee-myproj-abc123",
                "mouse",
                "on",
                "\\;",
                "set-option",
                "-t",
                "stashee-myproj-abc123",
                "status",
                "off",
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.3}'",
                "'set-option -t stashee-myproj-abc123 allow-passthrough on'",
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.6}'",
                "'set-option -t stashee-myproj-abc123 pane-scrollbars on'",
            ]
        );
    }

    #[test]
    fn remote_session_options_are_session_scoped() {
        let argv = attach_remote_argv("dev", "stashee-work-abc123", None, None);
        assert!(argv.windows(6).any(|args| {
            args == [
                "\\;",
                "set-option",
                "-t",
                "stashee-work-abc123",
                "mouse",
                "on",
            ]
        }));
        assert!(argv.windows(6).any(|args| {
            args == [
                "\\;",
                "set-option",
                "-t",
                "stashee-work-abc123",
                "status",
                "off",
            ]
        }));
        assert!(argv.windows(5).any(|args| {
            args == [
                "\\;",
                "if-shell",
                "-F",
                "'#{>=:#{version},3.3}'",
                "'set-option -t stashee-work-abc123 allow-passthrough on'",
            ]
        }));
        // terminal-features must run before new-session so the attaching
        // client receives the clipboard capability.
        let feat_pos = argv
            .iter()
            .position(|arg| arg == "'set-option -s terminal-features[98] *:clipboard'");
        let new_sess_pos = argv.iter().position(|arg| arg == "new-session");
        assert!(feat_pos.is_some() && new_sess_pos.is_some() && feat_pos < new_sess_pos);
        assert!(!argv.iter().any(|arg| arg == "-g"));
    }

    #[test]
    fn remote_tilde_paths_lean_on_the_remote_home() {
        assert_eq!(remote_path("~"), "\"$HOME\"");
        assert_eq!(remote_path("~/proj"), "\"$HOME\"'/proj'");
        assert_eq!(remote_path("/opt/x"), "'/opt/x'");
    }

    #[test]
    fn plain_fallback_keeps_the_keepalive() {
        assert_eq!(
            plain_argv("e@server"),
            [
                "ssh",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ConnectTimeout=10",
                "e@server",
            ]
        );
    }

    #[test]
    fn only_a_clean_exit_127_means_tmux_is_missing() {
        assert!(remote_tmux_missing(127 << 8));
        assert!(!remote_tmux_missing(0)); // clean exit
        assert!(!remote_tmux_missing(1 << 8)); // remote command failed
        assert!(!remote_tmux_missing(255 << 8)); // ssh itself failed
        assert!(!remote_tmux_missing(9)); // killed by a signal
    }

    #[test]
    fn only_a_clean_exit_255_means_the_connection_died() {
        assert!(connection_lost(255 << 8));
        assert!(!connection_lost(0)); // detach / remote kill-session
        assert!(!connection_lost(127 << 8)); // tmux missing on host
        assert!(!connection_lost(1 << 8)); // remote command failed
        assert!(!connection_lost(9)); // killed by a signal
    }

    #[test]
    fn only_a_violent_death_counts_as_killed() {
        assert!(killed(15)); // SIGTERM (logout/shutdown)
        assert!(killed(9)); // SIGKILL
        assert!(killed(143 << 8)); // proxy's 128+SIGTERM mapping
        assert!(!killed(0)); // detach / user exit
        assert!(!killed(1 << 8)); // remote command failed
        assert!(!killed(127 << 8)); // tmux missing on host
    }

    #[test]
    fn upload_argv_matches_spec() {
        assert_eq!(
            upload_argv(
                "e@server",
                std::path::Path::new("/run/user/1000/stashee/paste/paste-1a2b-1.png"),
                "/tmp/stashee-1a2b-1-paste.png",
            ),
            [
                "scp",
                "-q",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
                "/run/user/1000/stashee/paste/paste-1a2b-1.png",
                "e@server:/tmp/stashee-1a2b-1-paste.png",
            ]
        );
    }

    #[test]
    fn remote_file_names_never_need_quoting() {
        assert_eq!(
            remote_file_name("Screenshot from 2026-07-21 12-00-00.png"),
            "Screenshot_from_2026-07-21_12-00-00.png"
        );
        assert_eq!(remote_file_name("скрин.png"), "_____.png");
        assert_eq!(remote_file_name("a'b\"c$d.txt"), "a_b_c_d.txt");
        assert_eq!(remote_file_name(""), "file");
    }

    #[test]
    fn remote_rename_argv_matches_spec() {
        assert_eq!(
            rename_remote_argv("e@server", "stashee-srv-abc123", "stashee-prod-abc123"),
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "e@server",
                "--",
                "tmux",
                "rename-session",
                "-t",
                "stashee-srv-abc123",
                "stashee-prod-abc123",
            ]
        );
    }

    #[test]
    fn remote_kill_argv_matches_spec() {
        assert_eq!(
            kill_remote_argv("e@server", "stashee-srv-abc123"),
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "e@server",
                "--",
                "tmux",
                "kill-session",
                "-t",
                "stashee-srv-abc123",
            ]
        );
    }

    #[test]
    fn download_argv_matches_spec() {
        let argv = download_argv("dev", "/tmp/shot.png", std::path::Path::new("/run/a.png"));
        assert_eq!(
            argv,
            [
                "scp",
                "-q",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
                "dev:/tmp/shot.png",
                "/run/a.png",
            ]
        );
    }
}
