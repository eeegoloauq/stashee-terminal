//! App-side receiver for pane notifications (OSC 9 / 99 / 777) and
//! standalone bells forwarded by the pane proxies.
//!
//! Mirrors `clipboard.rs`'s security model: owner-only runtime dir
//! (0700), owner-only socket (0600), peer uid verified against our own,
//! bounded read size and timeout.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use gtk4::glib;

use stashee_core::osc52;

use crate::{paths, window};

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_FRAME: u64 = (osc52::MAX_NOTIFY + 256) as u64;

/// A notification or bell emitted by a pane's child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAlert {
    pub pane_id: String,
    pub title: Option<String>,
    pub body: String,
    pub is_bell: bool,
}

/// Bind the notify socket and dispatch incoming alerts onto the GLib
/// main loop for the life of the process.
pub fn serve() {
    if let Err(err) = paths::private_runtime_dir() {
        tracing::error!("notify socket dir failed, notifications disabled: {err:#}");
        return;
    }
    let path = paths::notify_socket();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!("notify socket failed, notifications disabled: {err}");
            return;
        }
    };
    if let Err(err) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        tracing::error!("cannot restrict the notify socket, notifications disabled: {err}");
        return;
    }
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            match connection {
                Ok(stream) => receive(stream),
                Err(err) => tracing::warn!("notify connection failed: {err}"),
            }
        }
    });
}

fn receive(stream: UnixStream) {
    match stashee_pty::peer_uid(&stream) {
        Ok(uid) if uid == stashee_pty::current_uid() => {}
        Ok(uid) => {
            tracing::warn!("notify: refused an alert from uid {uid}");
            return;
        }
        Err(err) => {
            tracing::warn!("notify: cannot identify the peer, alert refused: {err}");
            return;
        }
    }
    if let Err(err) = stream.set_read_timeout(Some(READ_TIMEOUT)) {
        tracing::warn!("notify receive failed: {err}");
        return;
    }
    let mut payload = Vec::new();
    if let Err(err) = stream.take(MAX_FRAME + 1).read_to_end(&mut payload) {
        tracing::warn!("notify receive failed: {err}");
        return;
    }
    if payload.is_empty() || payload.len() as u64 > MAX_FRAME {
        return;
    }
    let Some(alert) = parse_frame(&payload) else {
        return;
    };
    glib::MainContext::default().invoke(move || window::handle_pane_alert(alert));
}

fn parse_frame(bytes: &[u8]) -> Option<PaneAlert> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parts = text.splitn(4, '\0');
    let pane_id = parts.next()?.trim();
    if pane_id.is_empty() {
        return None;
    }
    let is_bell = match parts.next()? {
        "bell" => true,
        "notify" => false,
        _ => return None,
    };
    let title = parts.next().unwrap_or("").trim();
    let body = parts.next().unwrap_or("").trim();
    Some(PaneAlert {
        pane_id: pane_id.to_owned(),
        title: (!title.is_empty()).then(|| title.to_owned()),
        body: body.to_owned(),
        is_bell,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notify_and_bell_frames() {
        assert_eq!(
            parse_frame(b"ab12\0notify\0Claude\0Ready for review"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                title: Some("Claude".to_owned()),
                body: "Ready for review".to_owned(),
                is_bell: false,
            })
        );
        assert_eq!(
            parse_frame(b"ab12\0bell\0\0"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                title: None,
                body: String::new(),
                is_bell: true,
            })
        );
    }

    #[test]
    fn rejects_empty_pane_or_unknown_kind() {
        assert_eq!(parse_frame(b"\0bell\0\0"), None);
        assert_eq!(parse_frame(b"ab12\0bogus\0\0"), None);
    }
}
