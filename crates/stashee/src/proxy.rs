//! `stashee --osc52-proxy <command…>` — the hidden pane-side mode
//! behind SSH clipboard support. It runs the command on its own pty
//! and relays bytes untouched, lifting OSC 52 clipboard writes (which
//! VTE silently drops) out to the app's clipboard socket (see
//! clipboard.rs). This is what makes "select in a remote tmux, paste
//! locally" work — see SPEC.md "SSH panes". Runs before GTK: no
//! display, no GApplication, no single-instance.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitStatus;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use stashee_core::osc52::{self, Event};
use stashee_core::prompt;

/// Sustained output thresholds for "finished printing" detection:
/// a pane must produce at least this many bytes over at least this
/// span without user input before 3 s of silence counts as "done".
const MIN_BURST_DURATION: Duration = Duration::from_secs(2);
const MIN_BURST_BYTES: usize = 256;
const INPUT_GRACE: Duration = Duration::from_millis(1500);
const IDLE_SETTLE: Duration = Duration::from_secs(3);
/// Interactive prompts (`[y/N]`, password, agent approval) notify
/// faster without waiting for a 2 s sustained burst.
const PROMPT_SETTLE: Duration = Duration::from_millis(1500);
const TAIL_CAP: usize = 512;

enum WatchSignal {
    Input,
    Output(Vec<u8>),
    ExplicitAlert,
}

use crate::paths;

pub const FLAG: &str = "--osc52-proxy";

/// Prefix `cmd` so it runs under the proxy. If our own executable
/// cannot be resolved, the bare command runs instead — the pane still
/// works, it merely cannot copy to the local clipboard.
pub fn wrap(cmd: Vec<String>) -> Vec<String> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned));
    match exe {
        Some(exe) => {
            let mut argv = vec![exe, FLAG.to_owned()];
            argv.extend(cmd);
            argv
        }
        None => {
            tracing::warn!("cannot resolve own executable; pane loses OSC 52 clipboard");
            cmd
        }
    }
}

/// The relay. Blocks until the wrapped command exits and mirrors its
/// exit code — the SSH no-tmux fallback depends on seeing 127.
pub fn run(cmd: &[OsString]) -> i32 {
    if cmd.is_empty() {
        eprintln!("stashee: {FLAG} needs a command to run");
        return 2;
    }
    stashee_pty::block_sigwinch();
    let (master, mut child) = match stashee_pty::spawn_on_pty(cmd) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("stashee: {}: {err}", cmd[0].display());
            return 1;
        }
    };
    let (keys_fd, resize_fd) = match (master.try_clone(), master.try_clone()) {
        (Ok(keys), Ok(resize)) => (keys, resize),
        _ => {
            eprintln!("stashee: cannot clone pty fd");
            return 1;
        }
    };
    let raw_mode = stashee_pty::enter_raw_mode();

    let pane_id = std::env::var("STASHEE_PANE_ID").unwrap_or_default();
    let (watch_tx, watch_rx) = mpsc::channel::<WatchSignal>();
    if !pane_id.is_empty() {
        spawn_idle_watcher(pane_id.clone(), watch_rx);
    }

    // Keys: pane → child. Exits with the process; a stuck read here
    // holds nothing the child's exit does not release.
    let input_tx = watch_tx.clone();
    std::thread::spawn(move || {
        let mut keys = File::from(keys_fd);
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = input_tx.send(WatchSignal::Input);
                    if keys.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });

    // Resizes: VTE resizes our pty, the kernel sends SIGWINCH, we
    // mirror the new size onto the child's pty. Forward the signal
    // explicitly too: TIOCSWINSZ only signals the child when the size
    // actually changed, and the app's post-resume transport probe
    // (window.rs) is a SIGWINCH with an *unchanged* size.
    let child_pid = child.id();
    std::thread::spawn(move || {
        while stashee_pty::wait_sigwinch() {
            stashee_pty::resize_to_stdin(&resize_fd);
            stashee_pty::send_sigwinch(child_pid.cast_signed());
        }
    });

    // The child's exit, not pty EOF, decides when the proxy is done.
    // EOF alone can never come: a tmux client that had to fork the
    // server leaves it holding a copy of our pty slave for the
    // server's whole lifetime, so after that client exits the read
    // loop below would block until the *server* died — the pane that
    // started the server could not close until the last other session
    // ended. The grace sleep lets the loop drain what the dead child
    // left in the pty buffer before the process leaves.
    let (send_status, recv_status) = mpsc::channel();
    std::thread::spawn(move || {
        let code = match child.wait() {
            Ok(status) => exit_code(status),
            Err(_) => 1,
        };
        let _ = send_status.send(code);
        std::thread::sleep(Duration::from_millis(200));
        std::process::exit(code);
    });

    // Output: child → pane, watched for OSC 52 copies, notifications, and bells.
    let mut output = File::from(master);
    let mut stdout = io::stdout().lock();
    let mut scanner = osc52::Scanner::default();
    let mut last_bell: Option<Instant> = None;
    let bell_cooldown = Duration::from_secs(2);
    let mut buf = [0u8; 8192];
    loop {
        match output.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stdout
                    .write_all(&buf[..n])
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    break;
                }
                let slice = &buf[..n];
                let tail_chunk = if slice.len() > TAIL_CAP {
                    slice[slice.len() - TAIL_CAP..].to_vec()
                } else {
                    slice.to_vec()
                };
                let _ = watch_tx.send(WatchSignal::Output(tail_chunk));
                for event in scanner.feed_events(&buf[..n]) {
                    match event {
                        Event::Copy(text) => copy_to_clipboard(text),
                        Event::Notify { title, body } if !pane_id.is_empty() => {
                            let _ = watch_tx.send(WatchSignal::ExplicitAlert);
                            send_alert(pane_id.clone(), "notify", title.unwrap_or_default(), body);
                        }
                        Event::Bell if !pane_id.is_empty() => {
                            let now = Instant::now();
                            if last_bell
                                .is_none_or(|prev| now.duration_since(prev) >= bell_cooldown)
                            {
                                last_bell = Some(now);
                                let _ = watch_tx.send(WatchSignal::ExplicitAlert);
                                send_alert(pane_id.clone(), "bell", String::new(), String::new());
                            }
                        }
                        Event::Notify { .. } | Event::Bell => {}
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            // EIO: the child hung up its side of the pty
            Err(_) => break,
        }
    }
    drop(raw_mode);
    recv_status.recv().unwrap_or(1)
}

/// Hand the copy to the app over its clipboard socket; the app sets
/// the clipboard through GDK — it owns a window, so no focus games.
/// A dedicated thread with a write timeout: the relay loop above must
/// never wait on the clipboard, whatever the other side is doing.
/// Failures are deliberately silent here (our stderr *is* the user's
/// terminal); the app side logs its own.
fn copy_to_clipboard(text: Vec<u8>) {
    std::thread::spawn(move || {
        let Ok(mut stream) = UnixStream::connect(paths::clipboard_socket()) else {
            return;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = stream.write_all(&text);
    });
}

/// Event-driven watcher that detects both interactive prompts
/// (`[y/N]`, `Password:`, agent tool approvals → 1.5 s settle) and
/// sustained pane output settling into 3 s of silence. Sleeps with
/// zero wakeups when the pane is idle.
fn spawn_idle_watcher(pane_id: String, rx: mpsc::Receiver<WatchSignal>) {
    std::thread::spawn(move || {
        let mut last_input: Option<Instant> = None;
        let mut burst_start: Option<Instant> = None;
        let mut burst_bytes: usize = 0;
        let mut tail: Vec<u8> = Vec::with_capacity(TAIL_CAP);
        let mut armed_idle = false;
        let mut armed_prompt = false;
        let mut explicit_sent = false;

        loop {
            let timeout = if armed_prompt {
                Some(PROMPT_SETTLE)
            } else if armed_idle {
                Some(IDLE_SETTLE)
            } else {
                None
            };

            let signal = match timeout {
                Some(dur) => match rx.recv_timeout(dur) {
                    Ok(sig) => sig,
                    Err(RecvTimeoutError::Timeout) => {
                        if !explicit_sent {
                            let kind = if armed_prompt { "prompt" } else { "idle" };
                            send_alert(pane_id.clone(), kind, String::new(), String::new());
                        }
                        burst_start = None;
                        burst_bytes = 0;
                        tail.clear();
                        armed_idle = false;
                        armed_prompt = false;
                        explicit_sent = false;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(sig) => sig,
                    Err(_) => break,
                },
            };

            let now = Instant::now();
            match signal {
                WatchSignal::Input => {
                    last_input = Some(now);
                    burst_start = None;
                    burst_bytes = 0;
                    tail.clear();
                    armed_idle = false;
                    armed_prompt = false;
                    explicit_sent = false;
                }
                WatchSignal::ExplicitAlert => {
                    explicit_sent = true;
                }
                WatchSignal::Output(chunk) => {
                    // Ignore echo/redraws immediately following user typing.
                    if last_input.is_some_and(|t| now.duration_since(t) < INPUT_GRACE) {
                        continue;
                    }
                    let start = *burst_start.get_or_insert(now);
                    burst_bytes = burst_bytes.saturating_add(chunk.len());
                    tail.extend_from_slice(&chunk);
                    if tail.len() > TAIL_CAP {
                        let excess = tail.len() - TAIL_CAP;
                        tail.drain(..excess);
                    }
                    armed_prompt = prompt::looks_like_prompt(&tail);
                    if !armed_idle
                        && burst_bytes >= MIN_BURST_BYTES
                        && now.duration_since(start) >= MIN_BURST_DURATION
                    {
                        armed_idle = true;
                    }
                }
            }
        }
    });
}

/// Forward a notification, bell, or idle-settled alert to the app's
/// notify socket (`<pane_id>\0<kind>\0<title>\0<body>`).
fn send_alert(pane_id: String, kind: &'static str, title: String, body: String) {
    std::thread::spawn(move || {
        let Ok(mut stream) = UnixStream::connect(paths::notify_socket()) else {
            return;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let frame = format!("{pane_id}\0{kind}\0{title}\0{body}");
        let _ = stream.write_all(frame.as_bytes());
    });
}

fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}
