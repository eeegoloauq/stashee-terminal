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
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use stashee_core::osc52::{self, Event};
use stashee_core::prompt;

use crate::paths;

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
    let watcher = (!pane_id.is_empty()).then(|| Arc::new(IdleWatcher::spawn(pane_id.clone())));

    // Keys: pane → child. Exits with the process; a stuck read here
    // holds nothing the child's exit does not release.
    let input_watcher = watcher.clone();
    std::thread::spawn(move || {
        let mut keys = File::from(keys_fd);
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(watcher) = &input_watcher {
                        watcher.on_input();
                    }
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
                if let Some(watcher) = &watcher {
                    watcher.on_output(&buf[..n]);
                }
                for event in scanner.feed_events(&buf[..n]) {
                    match event {
                        Event::Copy(text) => copy_to_clipboard(text),
                        Event::Notify { title, body } if !pane_id.is_empty() => {
                            if let Some(watcher) = &watcher {
                                watcher.on_explicit_alert();
                            }
                            send_alert(pane_id.clone(), "notify", title.unwrap_or_default(), body);
                        }
                        Event::Bell if !pane_id.is_empty() => {
                            let now = Instant::now();
                            if last_bell
                                .is_none_or(|prev| now.duration_since(prev) >= bell_cooldown)
                            {
                                last_bell = Some(now);
                                if let Some(watcher) = &watcher {
                                    watcher.on_explicit_alert();
                                }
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

#[derive(Clone, Copy)]
struct WatchConfig {
    min_burst_duration: Duration,
    min_burst_bytes: usize,
    input_grace: Duration,
    prompt_settle: Duration,
    idle_settle: Duration,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            min_burst_duration: MIN_BURST_DURATION,
            min_burst_bytes: MIN_BURST_BYTES,
            input_grace: INPUT_GRACE,
            prompt_settle: PROMPT_SETTLE,
            idle_settle: IDLE_SETTLE,
        }
    }
}

struct WatchState {
    closed: bool,
    last_input: Option<Instant>,
    burst_start: Option<Instant>,
    burst_bytes: usize,
    last_output: Option<Instant>,
    /// Bounded latest-tail ring (capped at `TAIL_CAP`), updated in place
    /// on the relay hot path with zero heap allocations.
    tail: Vec<u8>,
    prompt_checked: bool,
    explicit_sent: bool,
}

impl WatchState {
    fn new() -> Self {
        Self {
            closed: false,
            last_input: None,
            burst_start: None,
            burst_bytes: 0,
            last_output: None,
            tail: Vec::with_capacity(TAIL_CAP),
            prompt_checked: false,
            explicit_sent: false,
        }
    }

    fn reset_burst(&mut self) {
        self.burst_start = None;
        self.burst_bytes = 0;
        self.last_output = None;
        self.tail.clear();
        self.prompt_checked = false;
        self.explicit_sent = false;
    }

    fn push_tail(&mut self, slice: &[u8]) {
        if slice.len() >= TAIL_CAP {
            self.tail.clear();
            self.tail
                .extend_from_slice(&slice[slice.len() - TAIL_CAP..]);
        } else {
            let total = self.tail.len() + slice.len();
            if total > TAIL_CAP {
                self.tail.drain(..total - TAIL_CAP);
            }
            self.tail.extend_from_slice(slice);
        }
    }
}

/// Event-driven watcher that detects both interactive prompts
/// (`[y/N]`, `Password:`, agent tool approvals → 1.5 s settle) and
/// sustained pane output settling into 3 s of silence.
///
/// The relay hot path only updates a bounded `TAIL_CAP` byte buffer in
/// place (no per-chunk cloning or unbounded channel); `looks_like_prompt`
/// is evaluated at most once after the output has been silent for
/// `PROMPT_SETTLE`, and the watcher sleeps with zero wakeups while idle.
struct IdleWatcher {
    inner: Arc<(Mutex<WatchState>, Condvar)>,
    config: WatchConfig,
}

impl IdleWatcher {
    fn spawn(pane_id: String) -> Self {
        Self::spawn_with(WatchConfig::default(), move |kind| {
            send_alert(pane_id.clone(), kind, String::new(), String::new());
        })
    }

    fn spawn_with<F>(config: WatchConfig, on_alert: F) -> Self
    where
        F: Fn(&'static str) + Send + 'static,
    {
        let inner = Arc::new((Mutex::new(WatchState::new()), Condvar::new()));
        let worker_inner = Arc::clone(&inner);
        std::thread::spawn(move || {
            let (lock, cvar) = &*worker_inner;
            loop {
                let Ok(mut state) = lock.lock() else {
                    break;
                };
                while !state.closed && state.last_output.is_none() {
                    state = match cvar.wait(state) {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };
                }
                if state.closed {
                    break;
                }
                let Some(last_out) = state.last_output else {
                    continue;
                };
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(last_out);

                if !state.prompt_checked {
                    if let Some(remaining) = config.prompt_settle.checked_sub(elapsed)
                        && !remaining.is_zero()
                    {
                        if cvar.wait_timeout(state, remaining).is_err() {
                            break;
                        }
                        continue;
                    }
                    state.prompt_checked = true;
                    if state.explicit_sent {
                        continue;
                    }
                    // Snapshot once after 1.5 s of silence so the lock is not
                    // held during ANSI stripping / prompt matching.
                    let snapshot = state.tail.clone();
                    drop(state);

                    if prompt::looks_like_prompt(&snapshot) {
                        let Ok(mut state) = lock.lock() else {
                            break;
                        };
                        if !state.closed
                            && state.last_output == Some(last_out)
                            && !state.explicit_sent
                        {
                            state.reset_burst();
                            drop(state);
                            on_alert("prompt");
                        }
                    }
                    continue;
                }

                let qualified_idle = state.burst_bytes >= config.min_burst_bytes
                    && state.burst_start.is_some_and(|start| {
                        last_out.saturating_duration_since(start) >= config.min_burst_duration
                    });
                if !qualified_idle {
                    state.reset_burst();
                    continue;
                }

                if let Some(remaining) = config.idle_settle.checked_sub(elapsed)
                    && !remaining.is_zero()
                {
                    if cvar.wait_timeout(state, remaining).is_err() {
                        break;
                    }
                    continue;
                }

                let should_send = !state.explicit_sent;
                state.reset_burst();
                drop(state);
                if should_send {
                    on_alert("idle");
                }
            }
        });
        Self { inner, config }
    }

    fn on_input(&self) {
        let (lock, cvar) = &*self.inner;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        let was_active = state.last_output.is_some();
        state.last_input = Some(Instant::now());
        state.reset_burst();
        if was_active {
            cvar.notify_one();
        }
    }

    fn on_output(&self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        let now = Instant::now();
        let (lock, cvar) = &*self.inner;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        // Ignore echo/redraws immediately following user typing.
        if state
            .last_input
            .is_some_and(|t| now.saturating_duration_since(t) < self.config.input_grace)
        {
            return;
        }
        let was_silent = state.last_output.is_none();
        state.burst_start.get_or_insert(now);
        state.burst_bytes = state.burst_bytes.saturating_add(slice.len());
        state.last_output = Some(now);
        state.prompt_checked = false;
        state.push_tail(slice);
        if was_silent {
            cvar.notify_one();
        }
    }

    fn on_explicit_alert(&self) {
        let (lock, _) = &*self.inner;
        if let Ok(mut state) = lock.lock() {
            state.explicit_sent = true;
        }
    }
}

impl Drop for IdleWatcher {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.inner;
        if let Ok(mut state) = lock.lock() {
            state.closed = true;
            cvar.notify_one();
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_buffer_stays_bounded_at_tail_cap() {
        let mut state = WatchState::new();
        state.push_tail(&vec![b'a'; 300]);
        state.push_tail(&vec![b'b'; 300]);
        assert_eq!(state.tail.len(), TAIL_CAP);
        assert!(state.tail.starts_with(b"aa"));
        assert!(state.tail.ends_with(b"bb"));

        let huge = [vec![b'x'; 2000], b"Is this ok [y/N]: ".to_vec()].concat();
        state.push_tail(&huge);
        assert_eq!(state.tail.len(), TAIL_CAP);
        assert!(state.tail.ends_with(b"Is this ok [y/N]: "));
    }

    #[test]
    fn prompt_evaluates_once_after_silence_and_suppresses_when_overwritten() {
        let (tx, rx) = mpsc::channel();
        let cfg = WatchConfig {
            min_burst_duration: Duration::from_millis(20),
            min_burst_bytes: 16,
            input_grace: Duration::from_millis(5),
            prompt_settle: Duration::from_millis(40),
            idle_settle: Duration::from_millis(90),
        };
        let watcher = IdleWatcher::spawn_with(cfg, move |kind| {
            let _ = tx.send(kind);
        });

        // A prompt chunk immediately followed by normal output should not fire
        // a prompt alert once output settles on non-prompt text.
        watcher.on_output(b"Proceed? [y/N] ");
        std::thread::sleep(Duration::from_millis(25));
        watcher.on_output(b"\nstep 1\nstep 2\nstep 3\nCompiling crate...\nFinished build\n");
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok("idle"));

        // A settled prompt fires promptly after `prompt_settle`.
        watcher.on_output(b"Is this ok [y/N]: ");
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok("prompt"));

        // User input cancels any pending prompt alert.
        watcher.on_output(b"Password: ");
        std::thread::sleep(Duration::from_millis(10));
        watcher.on_input();
        assert!(rx.recv_timeout(Duration::from_millis(120)).is_err());
    }
}
