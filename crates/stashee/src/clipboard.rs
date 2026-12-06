//! App-side receiver for OSC 52 copies caught by the pane proxies.
//!
//! The clipboard is set here, through GDK, because this process owns
//! the window. A headless helper (`wl-copy` and friends) has to create
//! an invisible surface and wait for focus to claim the selection;
//! under GNOME's focus-stealing prevention that wait can hang forever
//! — the proxy's relay loop once blocked on it and froze the pane.
//! Instead each proxy hands its copies over a unix socket: one
//! connection per copy, the payload is the bytes until EOF.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use gtk4 as gtk;
use gtk4::gdk::prelude::DisplayExt;
use gtk4::glib;

use stashee_core::osc52;

use crate::paths;

/// A proxy writes its payload and closes immediately; a peer that
/// stalls longer than this is broken and must not hold up the queue.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Bind the socket and serve copies for the life of the process. A
/// leftover socket from a crashed run is replaced — the D-Bus
/// single-instance guarantee means no other live listener exists.
/// On failure the app still runs; copies are lost and the loss is
/// logged.
///
/// Whoever can connect can set the clipboard, and clipboard text ends
/// up pasted into shells — so only this user may connect: the socket
/// sits in an owner-only directory, is itself owner-only, and every
/// connection's peer uid is checked.
pub fn serve() {
    if let Err(err) = paths::private_runtime_dir() {
        tracing::error!("clipboard socket dir failed, copies will not land: {err:#}");
        return;
    }
    let path = paths::clipboard_socket();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!("clipboard socket failed, copies will not land: {err}");
            return;
        }
    };
    if let Err(err) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        tracing::error!("cannot restrict the clipboard socket, copies will not land: {err}");
        return;
    }
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            match connection {
                Ok(stream) => receive(stream),
                Err(err) => tracing::warn!("clipboard connection failed: {err}"),
            }
        }
    });
}

fn receive(stream: UnixStream) {
    // The file permissions already keep other users out; the kernel's
    // record of who connected makes that a check, not an assumption.
    match stashee_pty::peer_uid(&stream) {
        Ok(uid) if uid == stashee_pty::current_uid() => {}
        Ok(uid) => {
            tracing::warn!("clipboard: refused a copy from uid {uid}");
            return;
        }
        Err(err) => {
            tracing::warn!("clipboard: cannot identify the peer, copy refused: {err}");
            return;
        }
    }
    if let Err(err) = stream.set_read_timeout(Some(READ_TIMEOUT)) {
        tracing::warn!("clipboard receive failed: {err}");
        return;
    }
    let mut payload = Vec::new();
    let limit = osc52::MAX_PAYLOAD as u64;
    if let Err(err) = stream.take(limit + 1).read_to_end(&mut payload) {
        tracing::warn!("clipboard receive failed: {err}");
        return;
    }
    if payload.is_empty() || payload.len() as u64 > limit {
        return; // an empty copy must not clobber the clipboard
    }
    // GDK objects live on the main thread; only the text crosses over.
    let raw = String::from_utf8_lossy(&payload);
    let text = stashee_core::url::unwrap_copied_url(&raw).unwrap_or_else(|| raw.into_owned());
    glib::MainContext::default().invoke(move || match gtk::gdk::Display::default() {
        Some(display) => display.clipboard().set_text(&text),
        None => tracing::warn!("no display; dropping an OSC 52 copy"),
    });
}
