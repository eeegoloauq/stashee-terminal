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

/// What triggered a pane alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    /// Explicit OSC 9 / 99 / 777 desktop notification.
    Notify,
    /// Standalone terminal bell (`BEL`).
    Bell,
    /// Sustained output settled into silence (e.g. agent finished printing).
    Idle,
    /// Interactive confirmation, password, or agent approval prompt.
    Prompt,
}

/// A notification, bell, or idle-settled alert emitted by a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAlert {
    pub pane_id: String,
    pub kind: AlertKind,
    pub title: Option<String>,
    pub body: String,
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
    let kind = match parts.next()? {
        "bell" => AlertKind::Bell,
        "notify" => AlertKind::Notify,
        "idle" => AlertKind::Idle,
        "prompt" => AlertKind::Prompt,
        _ => return None,
    };
    let title = parts.next().unwrap_or("").trim();
    let body = parts.next().unwrap_or("").trim();
    Some(PaneAlert {
        pane_id: pane_id.to_owned(),
        kind,
        title: (!title.is_empty()).then(|| title.to_owned()),
        body: body.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notify_bell_and_idle_frames() {
        assert_eq!(
            parse_frame(b"ab12\0notify\0Claude\0Ready for review"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                kind: AlertKind::Notify,
                title: Some("Claude".to_owned()),
                body: "Ready for review".to_owned(),
            })
        );
        assert_eq!(
            parse_frame(b"ab12\0bell\0\0"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                kind: AlertKind::Bell,
                title: None,
                body: String::new(),
            })
        );
        assert_eq!(
            parse_frame(b"ab12\0idle\0\0"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                kind: AlertKind::Idle,
                title: None,
                body: String::new(),
            })
        );
        assert_eq!(
            parse_frame(b"ab12\0prompt\0\0"),
            Some(PaneAlert {
                pane_id: "ab12".to_owned(),
                kind: AlertKind::Prompt,
                title: None,
                body: String::new(),
            })
        );
    }

    #[test]
    fn rejects_empty_pane_or_unknown_kind() {
        assert_eq!(parse_frame(b"\0bell\0\0"), None);
        assert_eq!(parse_frame(b"ab12\0bogus\0\0"), None);
    }
}
