//! One terminal pane: a VTE widget attached to its tmux session (or a
//! plain shell for non-stashed workflows).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use vte4::prelude::*;

use stashee_core::config::Config;
use stashee_core::model::{PaneKind, PaneSpec, Workflow};
use stashee_core::{ssh, tmux};

use crate::proxy;

/// GNOME-flavored 16-color palette; exact values are an open question
/// in SPEC.md and live only here.
const PALETTE: [&str; 16] = [
    "#242832", "#f66151", "#8ff0a4", "#f9f06b", "#62a0ea", "#dc8add", "#93ddc2", "#deddda",
    "#5e6272", "#ff7b63", "#b5f5c0", "#f8e45c", "#99c1f1", "#e8a6ec", "#b0e8d4", "#f6f5f4",
];
const FOREGROUND: &str = "#e2e4ea";

const NO_TMUX_BANNER: &str = "Not stashed — tmux not found on host";
const RECONNECT_BANNER: &str = "Connection lost — reconnecting…";
/// A reattached client outliving this window means the link is back.
const RECONNECT_SETTLED: Duration = Duration::from_secs(10);

/// Drag payload for Alt+drag pane moves: the pane id under a private
/// boxed type, so nothing else — VTE's own text drop target included —
/// can ever accept (and paste) it.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "StasheePaneDrag")]
pub struct PaneDrag(pub String);

pub struct Pane {
    pub id: String,
    pub root: gtk::Widget,
    pub terminal: vte4::Terminal,
    /// The pane's tmux session name. Shared with the SSH reconnect
    /// path, and updated in place on workflow rename and cross-workflow
    /// move — a reconnect must attach the session's *current* name, or
    /// it would recreate the old one on the remote.
    pub session: Rc<RefCell<String>>,
    /// Whether this pane runs inside tmux — fixed at build time
    /// (`Workflow::pane_stashed`), so flipping the workflow's stash
    /// toggle never changes how an existing pane is closed.
    pub stashed: bool,
    /// Set once an SSH pane has fallen back to a plain connection (no
    /// tmux on the host): there is no remote session to kill or
    /// reattach — the pane is effectively not stashed.
    pub ssh_fallback: Rc<Cell<bool>>,
    /// Set while an SSH pane's transport is down and a reattach is
    /// pending: there is no live client, so close-pane cannot rely on a
    /// client exit to drive the removal.
    pub reconnecting: Rc<Cell<bool>>,
    /// pid of the pane's direct child (the OSC 52 proxy, or the bare
    /// command when the proxy could not wrap); `None` between an exit
    /// and the next spawn. The post-resume transport probe
    /// (window.rs) sends it SIGWINCH.
    pub child_pid: Rc<Cell<Option<gtk::glib::Pid>>>,
    /// Only SSH panes have a transport worth probing after resume.
    pub is_ssh: bool,
    /// Hover OSD zoom toggle; shown only when the workflow has >1 pane.
    pub zoom_button: gtk::Button,
    /// Hover OSD microphone toggle; shown only when `[voice] enabled = true`.
    pub voice_button: gtk::Button,
    /// Hover OSD mute-notifications toggle for this pane.
    pub mute_button: gtk::Button,
    /// In-pane search bar overlay (`Ctrl+Shift+F`).
    pub search: crate::search::SearchBar,
}

/// Shared by all panes: `on_exited` fires when the pane's process ends
/// (tmux client exit = session ended — one code path, see
/// ARCHITECTURE.md); `on_focus` tracks which pane close-pane acts on.
pub struct Callbacks {
    pub on_exited: Rc<dyn Fn(&str)>,
    pub on_focus: Rc<dyn Fn(&str)>,
    /// OSC 7: the pane's shell reported a new working directory.
    pub on_dir_changed: OnDirChanged,
    /// Alt+drag dropped one pane onto another: `(dragged, target)`.
    pub on_pane_drop: OnPaneDrop,
    /// Right-click paste in this pane; the smart text-or-image
    /// dispatch lives with the window (dnd.rs), not the widget.
    pub on_paste: Rc<dyn Fn(&str)>,
    /// Files dragged onto the pane from outside the app.
    pub on_file_drop: OnFileDrop,
    /// Hover OSD zoom toggle clicked for this pane.
    pub on_zoom: Rc<dyn Fn(&str)>,
    /// Hover OSD microphone button clicked for this pane.
    pub on_voice: Rc<dyn Fn(&str)>,
    /// Hover OSD mute-notifications button clicked for this pane.
    pub on_mute: Rc<dyn Fn(&str)>,
    /// Hover OSD close button clicked for this pane (routed through close_guard).
    pub on_close: Rc<dyn Fn(&str)>,
    /// `Ctrl+Click` on a previewable media file path (image/PDF).
    pub on_open_media: OnOpenMedia,
}

pub type OnDirChanged = Rc<dyn Fn(&str, PathBuf)>;
pub type OnPaneDrop = Rc<dyn Fn(&str, &str)>;
pub type OnFileDrop = Rc<dyn Fn(&str, Vec<PathBuf>)>;
pub type OnOpenMedia = Rc<dyn Fn(&str, String)>;

pub fn build(
    spec: &PaneSpec,
    workflow: &Workflow,
    stashed: bool,
    config: &Config,
    tmux_conf: &Path,
    callbacks: &Callbacks,
) -> Pane {
    let terminal = vte4::Terminal::builder()
        .hexpand(true)
        .vexpand(true)
        .build();
    style(&terminal, config);
    install_links(&terminal, &spec.id, &callbacks.on_open_media);

    let focus = gtk::EventControllerFocus::new();
    let id = spec.id.clone();
    let on_focus = callbacks.on_focus.clone();
    focus.connect_enter(move |_| on_focus(&id));
    terminal.add_controller(focus);

    // Right-click pastes the clipboard. Capture phase, claimed: VTE
    // must not forward button 3 to the application in the pane (tmux
    // mouse reporting would swallow it).
    let paste = gtk::GestureClick::new();
    paste.set_button(gtk::gdk::BUTTON_SECONDARY);
    paste.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let id = spec.id.clone();
        let on_paste = callbacks.on_paste.clone();
        paste.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(terminal) = gesture.widget().and_downcast::<vte4::Terminal>() {
                terminal.grab_focus();
            }
            on_paste(&id);
        });
    }
    terminal.add_controller(paste);

    let session = Rc::new(RefCell::new(tmux::session_name(&workflow.name, &spec.id)));
    // A remembered directory may have been deleted since the last run;
    // spawning there would fail and silently drop the pane.
    let dir = spec
        .last_dir
        .clone()
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(|| workflow.default_dir.clone());
    let working_dir = dir.display().to_string();

    let banner = adw::Banner::new(NO_TMUX_BANNER);
    let ssh_fallback = Rc::new(Cell::new(false));
    let reconnecting = Rc::new(Cell::new(false));
    let child_pid = Rc::new(Cell::new(None));

    let id = spec.id.clone();
    let on_exited = callbacks.on_exited.clone();
    match &spec.kind {
        // A host without tmux makes the wrapper exit 127; the pane
        // falls back to a plain connection instead of disappearing
        // (SPEC.md "SSH panes").
        PaneKind::Ssh { host, cwd } => {
            let host = host.clone();
            let cwd = cwd.clone();
            let run = spec.run.clone();
            let banner = banner.clone();
            let fallback = ssh_fallback.clone();
            let reconnecting = reconnecting.clone();
            let child_pid = child_pid.clone();
            let working_dir = working_dir.clone();
            let session = session.clone();
            let attempts = Rc::new(Cell::new(0u32));
            let exits = Rc::new(Cell::new(0u64));
            terminal.connect_child_exited(move |terminal, status| {
                exits.set(exits.get() + 1);
                child_pid.set(None);
                match ssh::exit_action(status, fallback.get()) {
                    ssh::ExitAction::FallBackToPlain => {
                        fallback.set(true);
                        banner.set_title(NO_TMUX_BANNER);
                        banner.set_revealed(true);
                        spawn(
                            terminal,
                            proxy::wrap(ssh::plain_argv(&host)),
                            &working_dir,
                            &id,
                            &on_exited,
                            &child_pid,
                        );
                    }
                    ssh::ExitAction::Reconnect => {
                        // A dead transport or a killed child (logout,
                        // shutdown) is not a user exit: the pane must
                        // survive in state, so reattach after a backoff
                        // instead of dropping it (SPEC.md "SSH panes").
                        reconnecting.set(true);
                        banner.set_title(RECONNECT_BANNER);
                        banner.set_revealed(true);
                        let attempt = attempts.get();
                        attempts.set(attempt.saturating_add(1));
                        let delay = ssh::reconnect_delay(attempt);
                        let host = host.clone();
                        let cwd = cwd.clone();
                        let run = run.clone();
                        let session = session.clone();
                        let terminal = terminal.downgrade();
                        let banner = banner.downgrade();
                        let fallback = fallback.clone();
                        let reconnecting = reconnecting.clone();
                        let child_pid = child_pid.clone();
                        let attempts = attempts.clone();
                        let exits = exits.clone();
                        let working_dir = working_dir.clone();
                        let id = id.clone();
                        let on_exited = on_exited.clone();
                        gtk::glib::timeout_add_local_once(delay, move || {
                            // The pane may have been closed while waiting.
                            let Some(terminal) = terminal.upgrade() else {
                                return;
                            };
                            // Built when the retry fires, not when the link
                            // dropped: a workflow rename or pane move during
                            // the backoff changes the session name, and a
                            // stale one would recreate the old session on the
                            // host. cwd/run only apply if the remote session
                            // has to be recreated (remote reboot).
                            let argv = if fallback.get() {
                                ssh::plain_argv(&host)
                            } else {
                                ssh::attach_remote_argv(
                                    &host,
                                    &session.borrow(),
                                    cwd.as_deref(),
                                    run.as_deref(),
                                )
                            };
                            spawn(
                                &terminal,
                                proxy::wrap(argv),
                                &working_dir,
                                &id,
                                &on_exited,
                                &child_pid,
                            );
                            let seen = exits.get();
                            gtk::glib::timeout_add_local_once(RECONNECT_SETTLED, move || {
                                if exits.get() != seen {
                                    return; // died again; the next attempt owns the banner
                                }
                                attempts.set(0);
                                reconnecting.set(false);
                                if let Some(banner) = banner.upgrade() {
                                    if fallback.get() {
                                        banner.set_title(NO_TMUX_BANNER);
                                    } else {
                                        banner.set_revealed(false);
                                    }
                                }
                            });
                        });
                    }
                    ssh::ExitAction::Close => on_exited(&id),
                }
            });
        }
        PaneKind::Local => {
            let child_pid = child_pid.clone();
            terminal.connect_child_exited(move |_, _| {
                child_pid.set(None);
                on_exited(&id);
            });
            // tmux does not forward OSC 7, so this only ever fires for
            // plain-shell panes; stashed panes get their `last_dir`
            // from tmux at save time (window::capture_last_dirs).
            let id = spec.id.clone();
            let on_dir_changed = callbacks.on_dir_changed.clone();
            terminal.connect_current_directory_uri_notify(move |terminal| {
                if let Some(uri) = terminal.current_directory_uri()
                    && let Some(dir) = local_path_from_uri(&uri, &gtk::glib::host_name())
                {
                    on_dir_changed(&id, dir);
                }
            });
        }
    }

    // Every pane runs under the OSC 52 proxy: VTE silently drops
    // OSC 52, so copies made by anything inside the pane — a remote
    // tmux, the local tmux, a TUI selecting text itself — only reach
    // the system clipboard through it (SPEC.md "Selection & clipboard").
    let argv = match (&spec.kind, stashed) {
        (PaneKind::Ssh { host, cwd }, _) => proxy::wrap(ssh::attach_remote_argv(
            host,
            &session.borrow(),
            cwd.as_deref(),
            spec.run.as_deref(),
        )),
        (PaneKind::Local, true) => proxy::wrap(tmux::attach_local_argv(
            tmux_conf,
            &session.borrow(),
            &dir,
            spec.run.as_deref(),
        )),
        // A plain shell has no session to hang create-time semantics
        // on, so a template `run` fires on every spawn — that *is*
        // creation for a shell that dies with the app.
        (PaneKind::Local, false) => match spec.run.as_deref() {
            Some(run) => proxy::wrap(vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                tmux::run_then_shell(run),
            ]),
            None => proxy::wrap(vec![default_shell()]),
        },
    };
    spawn(
        &terminal,
        argv,
        &working_dir,
        &spec.id,
        &callbacks.on_exited,
        &child_pid,
    );

    let inner = gtk::Box::new(gtk::Orientation::Vertical, 0);
    inner.add_css_class("pane");
    inner.append(&banner);
    inner.append(&terminal);

    // Hover-revealed OSD pill in the top-right corner: drag handle,
    // zoom toggle (when the workflow has multiple panes), and close.
    // Floats above the terminal with zero layout impact.
    let handle = gtk::Image::from_icon_name("list-drag-handle-symbolic");
    handle.add_css_class("pane-control-handle");
    handle.set_tooltip_text(Some(
        "Move pane: drop on a pane to swap, on a workflow to transfer",
    ));
    handle.set_cursor_from_name(Some("grab"));

    let voice_button = gtk::Button::from_icon_name("audio-input-microphone-symbolic");
    voice_button.add_css_class("flat");
    voice_button.add_css_class("pane-control-btn");
    voice_button.set_focusable(false);
    voice_button.set_visible(config.voice.enabled);
    voice_button.set_tooltip_text(Some("Dictate into pane (Ctrl+Shift+Space)"));
    {
        let id = spec.id.clone();
        let on_voice = callbacks.on_voice.clone();
        voice_button.connect_clicked(move |_| on_voice(&id));
    }

    let mute_button = gtk::Button::from_icon_name("notifications-symbolic");
    mute_button.add_css_class("flat");
    mute_button.add_css_class("pane-control-btn");
    mute_button.set_focusable(false);
    mute_button.set_tooltip_text(Some("Mute notifications for this pane"));
    {
        let id = spec.id.clone();
        let on_mute = callbacks.on_mute.clone();
        mute_button.connect_clicked(move |_| on_mute(&id));
    }

    let zoom_button = gtk::Button::from_icon_name("view-fullscreen-symbolic");
    zoom_button.add_css_class("flat");
    zoom_button.add_css_class("pane-control-btn");
    zoom_button.set_focusable(false);
    zoom_button.set_visible(false);
    zoom_button.set_tooltip_text(Some("Zoom pane (Ctrl+Shift+Z)"));
    {
        let id = spec.id.clone();
        let on_zoom = callbacks.on_zoom.clone();
        zoom_button.connect_clicked(move |_| on_zoom(&id));
    }

    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("pane-control-btn");
    close_button.set_focusable(false);
    close_button.set_tooltip_text(Some("Close pane (Ctrl+Shift+W)"));
    {
        let id = spec.id.clone();
        let on_close = callbacks.on_close.clone();
        close_button.connect_clicked(move |_| on_close(&id));
    }

    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    controls.add_css_class("pane-controls");
    controls.set_halign(gtk::Align::End);
    controls.set_valign(gtk::Align::Start);
    controls.set_margin_top(10);
    controls.set_margin_end(10);
    controls.append(&handle);
    controls.append(&voice_button);
    controls.append(&mute_button);
    controls.append(&zoom_button);
    controls.append(&close_button);

    let root = gtk::Overlay::new();
    root.set_child(Some(&inner));
    crate::scrollbar::attach(
        &root,
        &terminal,
        &session,
        stashed,
        matches!(spec.kind, PaneKind::Ssh { .. }),
    );
    root.add_overlay(&controls);

    let search = crate::search::SearchBar::new(&terminal, &root);
    root.add_overlay(search.widget());

    let motion = gtk::EventControllerMotion::new();
    {
        let root = root.downgrade();
        motion.connect_enter(move |_, _, _| {
            if let Some(root) = root.upgrade() {
                root.add_css_class("pane-hover");
            }
        });
    }
    {
        let root = root.downgrade();
        motion.connect_leave(move |_| {
            if let Some(root) = root.upgrade() {
                root.remove_css_class("pane-hover");
            }
        });
    }
    root.add_controller(motion);

    handle.add_controller(pane_drag_source(
        &spec.id,
        &root,
        gtk::PropagationPhase::Bubble,
    ));
    // Alt+drag from anywhere in the pane still works (capture phase
    // with a modifier gate — without Alt, `prepare` declines and the
    // terminal keeps its text selection).
    root.add_controller(pane_drag_source(
        &spec.id,
        &root,
        gtk::PropagationPhase::Capture,
    ));

    let drop = gtk::DropTarget::new(PaneDrag::static_type(), gtk::gdk::DragAction::MOVE);
    {
        let id = spec.id.clone();
        let on_pane_drop = callbacks.on_pane_drop.clone();
        drop.connect_drop(move |_, value, _, _| match value.get::<PaneDrag>() {
            Ok(dragged) => {
                on_pane_drop(&dragged.0, &id);
                true
            }
            Err(_) => false,
        });
    }
    root.add_controller(drop);

    // Files from outside (a file manager, a screenshot notification)
    // become paths at the pane's prompt — uploaded first when the pane
    // is remote (dnd.rs). Distinct from the pane-move target above:
    // file drags offer `GdkFileList`, pane drags the private boxed
    // type, so GTK routes each drag to its own target.
    let files_drop = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY,
    );
    {
        let id = spec.id.clone();
        let on_file_drop = callbacks.on_file_drop.clone();
        files_drop.connect_drop(
            move |_, value, _, _| match value.get::<gtk::gdk::FileList>() {
                Ok(list) => {
                    let paths: Vec<PathBuf> =
                        list.files().iter().filter_map(|file| file.path()).collect();
                    on_file_drop(&id, paths);
                    true
                }
                Err(_) => false,
            },
        );
    }
    root.add_controller(files_drop);

    Pane {
        id: spec.id.clone(),
        root: root.upcast(),
        terminal,
        session,
        stashed,
        ssh_fallback,
        reconnecting,
        child_pid,
        is_ssh: matches!(spec.kind, PaneKind::Ssh { .. }),
        zoom_button,
        voice_button,
        mute_button,
        search,
    }
}

/// A drag source carrying the pane id. Capture phase means the pane
/// body: there it is Alt-gated so a plain drag stays VTE text
/// selection. Bubble means the handle chip — no gate. Either way the
/// drag icon is a snapshot of the whole pane.
fn pane_drag_source(
    id: &str,
    pane_root: &gtk::Overlay,
    phase: gtk::PropagationPhase,
) -> gtk::DragSource {
    let drag = gtk::DragSource::new();
    drag.set_actions(gtk::gdk::DragAction::MOVE);
    drag.set_propagation_phase(phase);
    let require_alt = phase == gtk::PropagationPhase::Capture;
    let id = id.to_owned();
    drag.connect_prepare(move |source, _, _| {
        (!require_alt
            || source
                .current_event_state()
                .contains(gtk::gdk::ModifierType::ALT_MASK))
        .then(|| gtk::gdk::ContentProvider::for_value(&PaneDrag(id.clone()).to_value()))
    });
    let pane_root = pane_root.downgrade();
    drag.connect_drag_begin(move |source, _| {
        if let Some(root) = pane_root.upgrade() {
            source.set_icon(Some(&gtk::WidgetPaintable::new(Some(&root))), 0, 0);
        }
    });
    drag
}

fn spawn(
    terminal: &vte4::Terminal,
    argv_owned: Vec<String>,
    working_dir: &str,
    id: &str,
    on_exited: &Rc<dyn Fn(&str)>,
    child_pid: &Rc<Cell<Option<gtk::glib::Pid>>>,
) {
    let argv: Vec<&str> = argv_owned.iter().map(String::as_str).collect();

    // Explicitly inherit our environment — an empty envv would spawn
    // the child with no environment at all. Drop `TERM` so VTE always
    // advertises its own capability (never inheriting `TERM=dumb` from
    // a non-interactive launcher), and tag the pane id so the proxy
    // can attribute notifications and bells to this pane.
    let mut envv_owned: Vec<String> = std::env::vars()
        .filter(|(key, _)| key != "STASHEE_PANE_ID" && key != "TERM")
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    envv_owned.push(format!("STASHEE_PANE_ID={id}"));
    let envv: Vec<&str> = envv_owned.iter().map(String::as_str).collect();

    let id = id.to_owned();
    let on_exited = on_exited.clone();
    let child_pid = child_pid.clone();
    terminal.spawn_async(
        vte4::PtyFlags::DEFAULT,
        Some(working_dir),
        &argv,
        &envv,
        gtk::glib::SpawnFlags::SEARCH_PATH,
        || {},
        -1,
        gtk::gio::Cancellable::NONE,
        move |result| match result {
            Ok(pid) => child_pid.set(Some(pid)),
            Err(err) => {
                // spawn never started, so child-exited will not fire
                tracing::error!("pane spawn failed: {err}");
                on_exited(&id);
            }
        },
    );
}

fn default_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_owned())
}

/// Path from an OSC 7 `file://` URI, if it is on this machine. A shell
/// running `ssh` by hand reports the *remote's* directory — that must
/// never become a local respawn dir.
fn local_path_from_uri(uri: &str, local_host: &str) -> Option<PathBuf> {
    let (path, host) = gtk::glib::filename_from_uri(uri).ok()?;
    match host {
        None => Some(path),
        Some(host) => (host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case(local_host))
        .then_some(path),
    }
}

/// Also called on live config reload; an empty description restores
/// the system monospace font.
pub fn apply_font(terminal: &vte4::Terminal, font: &str) {
    if font.is_empty() {
        terminal.set_font(None);
    } else {
        terminal.set_font(Some(&gtk::pango::FontDescription::from_string(font)));
    }
}

fn style(terminal: &vte4::Terminal, config: &Config) {
    apply_font(terminal, &config.appearance.font);
    // The window carries the glass backdrop; the terminal itself is
    // fully transparent (see data/style.css).
    let background = gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 0.0);
    let palette_owned: Vec<gtk::gdk::RGBA> = PALETTE.iter().map(|hex| color(hex)).collect();
    let palette: Vec<&gtk::gdk::RGBA> = palette_owned.iter().collect();
    terminal.set_colors(Some(&color(FOREGROUND)), Some(&background), &palette);
}

/// Enable OSC 8 hyperlinks, regex URL + media-path detection, and
/// Ctrl+Click to open links in the browser or previewable media files
/// (images/PDFs) locally (downloading first over SSH via scp).
fn install_links(terminal: &vte4::Terminal, pane_id: &str, on_open_media: &OnOpenMedia) {
    // PCRE2_MULTILINE (0x0000_0400) | PCRE2_UTF (0x0008_0000)
    const PCRE2_FLAGS: u32 = 0x0000_0400 | 0x0008_0000;
    const URL_REGEX: &str = r#"https?://[^\s<>"'`{}|\\^\x00-\x1f]+"#;
    const MEDIA_REGEX: &str = r"(?i)(?:/|~/)[A-Za-z0-9._/@~+-]+\.(?:png|jpe?g|webp|gif|svg|pdf)";

    terminal.set_allow_hyperlink(true);
    let url_tag = match vte4::Regex::for_match(URL_REGEX, PCRE2_FLAGS) {
        Ok(regex) => {
            let tag = terminal.match_add_regex(&regex, 0);
            terminal.match_set_cursor_name(tag, "pointer");
            Some(tag)
        }
        Err(err) => {
            tracing::warn!("URL regex compilation failed: {err}");
            None
        }
    };
    let media_tag = match vte4::Regex::for_match(MEDIA_REGEX, PCRE2_FLAGS) {
        Ok(regex) => {
            let tag = terminal.match_add_regex(&regex, 0);
            terminal.match_set_cursor_name(tag, "pointer");
            Some(tag)
        }
        Err(err) => {
            tracing::warn!("media path regex compilation failed: {err}");
            None
        }
    };

    let pane_id = pane_id.to_owned();
    let on_open_media = on_open_media.clone();
    let click = gtk::GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed(move |gesture, n_press, x, y| {
        if n_press != 1 {
            return;
        }
        if !gesture
            .current_event_state()
            .contains(gtk::gdk::ModifierType::CONTROL_MASK)
        {
            return;
        }
        let Some(terminal) = gesture.widget().and_downcast::<vte4::Terminal>() else {
            return;
        };
        if let Some(uri) = terminal.check_hyperlink_at(x, y).map(|s| s.to_string()) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            open_uri(&terminal, uri);
            return;
        }
        if let Some(uri) = wrapped_url_at(&terminal, x, y) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            open_uri(&terminal, uri);
            return;
        }
        let (matched, tag) = terminal.check_match_at(x, y);
        let Some(matched) = matched else {
            return;
        };
        if url_tag == Some(tag) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let uri = stashee_core::url::trim_trailing_punctuation(&matched).to_owned();
            open_uri(&terminal, uri);
        } else if media_tag == Some(tag) && stashee_core::url::is_previewable_media(&matched) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            on_open_media(&pane_id, matched.to_string());
        }
    });
    terminal.add_controller(click);
}

/// Inspect a small window of rows around `(x, y)` to rejoin URLs that
/// TUIs (`codex`, `agy`) hard-wrapped across multiple lines.
fn wrapped_url_at(terminal: &vte4::Terminal, x: f64, y: f64) -> Option<String> {
    let char_w = terminal.char_width() as f64;
    let char_h = terminal.char_height() as f64;
    let cols = terminal.column_count();
    let rows = terminal.row_count();
    if char_w <= 0.0 || char_h <= 0.0 || cols <= 0 || rows <= 0 {
        return None;
    }
    let top_row = terminal
        .vadjustment()
        .map_or(0, |adj| adj.value().floor() as i64);
    let col = (x / char_w).floor().clamp(0.0, (cols - 1) as f64) as usize;
    let rel_row = (y / char_h).floor().clamp(0.0, (rows - 1) as f64) as i64;
    let abs_row = top_row + rel_row;

    let start_row = (abs_row - 3).max(top_row);
    let end_row = (abs_row + 3).min(top_row + rows - 1);
    // Query each screen row individually: a multi-row `text_range_format`
    // omits newlines across VTE soft-wraps, which shifts row indices and
    // causes `clicked_idx` to drift off the clicked line.
    let row_strings: Vec<String> = (start_row..=end_row)
        .map(|row| {
            terminal
                .text_range_format(vte4::Format::Text, row, 0, row, cols - 1)
                .0
                .map(|text| text.trim_end_matches(['\n', '\r']).to_owned())
                .unwrap_or_default()
        })
        .collect();
    let lines: Vec<&str> = row_strings.iter().map(String::as_str).collect();
    let clicked_idx = usize::try_from(abs_row - start_row).ok()?;
    let term_cols = usize::try_from(cols).ok()?;
    stashee_core::url::extract_wrapped_url_at(&lines, clicked_idx, col, term_cols)
}

fn open_uri(terminal: &vte4::Terminal, uri: String) {
    let parent = terminal.root().and_downcast::<gtk::Window>();
    gtk::UriLauncher::new(&uri).launch(
        parent.as_ref(),
        gtk::gio::Cancellable::NONE,
        move |result| {
            if let Err(err) = result {
                tracing::warn!("cannot open link {uri}: {err}");
            }
        },
    );
}

fn color(hex: &str) -> gtk::gdk::RGBA {
    gtk::gdk::RGBA::parse(hex).unwrap_or(gtk::gdk::RGBA::WHITE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostless_uri_gives_the_path() {
        assert_eq!(
            local_path_from_uri("file:///home/e/dev", "fedora"),
            Some(PathBuf::from("/home/e/dev"))
        );
    }

    #[test]
    fn percent_encoding_is_decoded() {
        assert_eq!(
            local_path_from_uri("file:///home/e/my%20dir", "fedora"),
            Some(PathBuf::from("/home/e/my dir"))
        );
    }

    #[test]
    fn this_machine_and_localhost_count_as_local() {
        assert_eq!(
            local_path_from_uri("file://Fedora/home/e", "fedora"),
            Some(PathBuf::from("/home/e"))
        );
        assert_eq!(
            local_path_from_uri("file://localhost/home/e", "fedora"),
            Some(PathBuf::from("/home/e"))
        );
    }

    #[test]
    fn foreign_hostnames_are_ignored() {
        assert_eq!(
            local_path_from_uri("file://server.invalid/root", "fedora"),
            None
        );
    }

    #[test]
    fn non_file_uris_are_ignored() {
        assert_eq!(local_path_from_uri("https://example.com/e", "fedora"), None);
    }
}
