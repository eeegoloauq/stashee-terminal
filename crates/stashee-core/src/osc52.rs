//! OSC 52 / 9 / 99 / 777 extraction from a terminal byte stream.
//!
//! OSC 52 is the escape sequence applications (and tmux) use to copy
//! text into the terminal's clipboard. Every major terminal engine
//! implements it except VTE, which refuses on principle — so the pane
//! proxy scans the child's output with [`Scanner`] and lifts copies and
//! notifications out itself. The stream is only observed, never modified:
//! rendering can not be corrupted by a scanner bug.
//!
//! Grammar:
//! - Plain OSC: `ESC ] <code> ; ... (BEL | ESC \)`.
//! - tmux DCS passthrough: `ESC P tmux; <inner with doubled ESC> ESC \`.

/// Longer payloads are runaway sequences, not copies (tmux sends at
/// most a few hundred kilobytes); collection is abandoned past this.
/// Public so the app-side clipboard receiver caps reads identically.
pub const MAX_PAYLOAD: usize = 8 * 1024 * 1024;

/// Cap on notification text (OSC 9 / 99 / 777) so a malformed sequence
/// cannot consume unbounded memory.
pub const MAX_NOTIFY: usize = 16 * 1024;

/// OSC parameter numbers are short; anything longer is not for us.
const MAX_PARAM: usize = 8;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const TMUX_DCS_PREFIX: &[u8] = b"tmux;";

/// Events lifted out of a pane's output byte stream by [`Scanner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Decoded OSC 52 clipboard write.
    Copy(Vec<u8>),
    /// Desktop notification from OSC 9, OSC 99, or OSC 777.
    Notify { title: Option<String>, body: String },
    /// Standalone terminal bell (`BEL` outside any OSC sequence).
    Bell,
}

#[derive(Clone, Copy)]
enum NotifyKind {
    /// `OSC 9 ; <body>` (iTerm2 / Ghostty / agent CLIs).
    Osc9,
    /// `OSC 99 ; <meta> ; <payload>` (Kitty desktop notifications).
    Osc99,
    /// `OSC 777 ; notify ; <title> ; <body>` (rxvt / VTE).
    Osc777,
}

/// Outer DCS-passthrough layer so `ESC P tmux; ... ESC \` wrappers
/// (emitted by TUIs targeting `$TMUX` or forwarded through nested tmux)
/// unwrap cleanly into the OSC state machine below.
enum DcsState {
    /// Ordinary stream outside DCS.
    None,
    /// Buffered `ESC` in ordinary stream while checking for `P`.
    Esc,
    /// Saw `ESC P`; matching `TMUX_DCS_PREFIX` (`tmux;`).
    Prefix(usize),
    /// Inside `ESC P tmux;`: unescaping doubled `ESC` until `ESC \`.
    TmuxBody { esc: bool },
    /// Inside a non-tmux DCS (e.g. Sixel, XTGETTCAP): skip until `ESC \`.
    Other { esc: bool },
}

enum State {
    /// Ordinary output; looking for `ESC` or standalone `BEL`.
    Ground,
    /// After `ESC`; `]` opens an OSC.
    Escape,
    /// Collecting the OSC parameter up to `;`.
    Param(Vec<u8>),
    /// OSC 52: skipping the target list (`c`, `p`, …) up to `;`.
    Targets,
    /// OSC 52: collecting the base64 payload up to `BEL` or `ESC \`.
    Payload { data: Vec<u8>, esc: bool },
    /// OSC 9 / 99 / 777: collecting the notification payload up to `BEL` or `ESC \`.
    Notify {
        kind: NotifyKind,
        data: Vec<u8>,
        esc: bool,
    },
    /// An OSC we do not care about; waiting for its terminator.
    Skip { esc: bool },
}

/// Incremental scanner; sequences may span any chunk boundary.
pub struct Scanner {
    dcs: DcsState,
    state: State,
}

impl Default for Scanner {
    fn default() -> Self {
        Self {
            dcs: DcsState::None,
            state: State::Ground,
        }
    }
}

impl Scanner {
    /// Feed the next chunk of terminal output; returns the decoded
    /// text of every complete OSC 52 copy it contained. Queries (`?`),
    /// empty payloads, and invalid base64 yield nothing.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.feed_events(chunk)
            .into_iter()
            .filter_map(|event| match event {
                Event::Copy(text) => Some(text),
                Event::Notify { .. } | Event::Bell => None,
            })
            .collect()
    }

    /// Feed the next chunk of terminal output; returns every complete
    /// OSC 52 copy, desktop notification (OSC 9 / 99 / 777), and
    /// standalone BEL it contained, including sequences wrapped in
    /// tmux DCS passthrough (`ESC P tmux; ... ESC \`).
    pub fn feed_events(&mut self, chunk: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        for &byte in chunk {
            self.dcs = match std::mem::replace(&mut self.dcs, DcsState::None) {
                DcsState::None => {
                    if byte == ESC {
                        DcsState::Esc
                    } else {
                        self.feed_osc(byte, &mut events);
                        DcsState::None
                    }
                }
                DcsState::Esc => match byte {
                    b'P' if matches!(self.state, State::Ground) => DcsState::Prefix(0),
                    ESC => {
                        self.feed_osc(ESC, &mut events);
                        DcsState::Esc
                    }
                    _ => {
                        self.feed_osc(ESC, &mut events);
                        self.feed_osc(byte, &mut events);
                        DcsState::None
                    }
                },
                DcsState::Prefix(matched) => match byte {
                    CAN | SUB => DcsState::None,
                    _ if byte == TMUX_DCS_PREFIX[matched] => {
                        if matched + 1 == TMUX_DCS_PREFIX.len() {
                            DcsState::TmuxBody { esc: false }
                        } else {
                            DcsState::Prefix(matched + 1)
                        }
                    }
                    ESC => DcsState::Other { esc: true },
                    _ => DcsState::Other { esc: false },
                },
                DcsState::TmuxBody { esc } => match (esc, byte) {
                    (_, CAN | SUB) => {
                        self.state = State::Ground;
                        DcsState::None
                    }
                    (false, ESC) => DcsState::TmuxBody { esc: true },
                    (false, _) => {
                        self.feed_osc(byte, &mut events);
                        DcsState::TmuxBody { esc: false }
                    }
                    // Doubled ESC inside tmux passthrough represents a single inner ESC.
                    (true, ESC) => {
                        self.feed_osc(ESC, &mut events);
                        DcsState::TmuxBody { esc: false }
                    }
                    // Unescaped `ESC \` terminates the outer DCS passthrough.
                    (true, b'\\') => {
                        self.state = State::Ground;
                        DcsState::None
                    }
                    // Lenient fallback if a tool forgot to double an inner ESC.
                    (true, _) => {
                        self.feed_osc(ESC, &mut events);
                        self.feed_osc(byte, &mut events);
                        DcsState::TmuxBody { esc: false }
                    }
                },
                DcsState::Other { esc } => match (esc, byte) {
                    (_, CAN | SUB) | (true, b'\\') => DcsState::None,
                    (_, ESC) => DcsState::Other { esc: true },
                    _ => DcsState::Other { esc: false },
                },
            };
        }
        events
    }

    fn feed_osc(&mut self, byte: u8, events: &mut Vec<Event>) {
        self.state = match std::mem::replace(&mut self.state, State::Ground) {
            State::Ground => match byte {
                ESC => State::Escape,
                BEL => {
                    events.push(Event::Bell);
                    State::Ground
                }
                _ => State::Ground,
            },
            State::Escape => match byte {
                b']' => State::Param(Vec::new()),
                ESC => State::Escape,
                _ => State::Ground,
            },
            State::Param(mut param) => match byte {
                b';' if param == b"52" => State::Targets,
                b';' if param == b"9" => State::Notify {
                    kind: NotifyKind::Osc9,
                    data: Vec::new(),
                    esc: false,
                },
                b';' if param == b"99" => State::Notify {
                    kind: NotifyKind::Osc99,
                    data: Vec::new(),
                    esc: false,
                },
                b';' if param == b"777" => State::Notify {
                    kind: NotifyKind::Osc777,
                    data: Vec::new(),
                    esc: false,
                },
                b';' => State::Skip { esc: false },
                BEL => State::Ground,
                ESC => State::Skip { esc: true },
                _ if param.len() >= MAX_PARAM => State::Skip { esc: false },
                _ => {
                    param.push(byte);
                    State::Param(param)
                }
            },
            State::Targets => match byte {
                b';' => State::Payload {
                    data: Vec::new(),
                    esc: false,
                },
                BEL => State::Ground,
                ESC => State::Skip { esc: true },
                _ => State::Targets,
            },
            State::Payload { mut data, esc } => match (esc, byte) {
                (true, b'\\') => {
                    if let Some(text) = complete(&data) {
                        events.push(Event::Copy(text));
                    }
                    State::Ground
                }
                // ESC followed by anything else: malformed, drop it
                (true, _) => State::Ground,
                (false, BEL) => {
                    if let Some(text) = complete(&data) {
                        events.push(Event::Copy(text));
                    }
                    State::Ground
                }
                (false, ESC) => State::Payload { data, esc: true },
                (false, _) if data.len() >= MAX_PAYLOAD => State::Skip { esc: false },
                (false, _) => {
                    data.push(byte);
                    State::Payload { data, esc: false }
                }
            },
            State::Notify {
                kind,
                mut data,
                esc,
            } => match (esc, byte) {
                (true, b'\\') => {
                    if let Some(event) = complete_notify(kind, &data) {
                        events.push(event);
                    }
                    State::Ground
                }
                (true, _) => State::Ground,
                (false, BEL) => {
                    if let Some(event) = complete_notify(kind, &data) {
                        events.push(event);
                    }
                    State::Ground
                }
                (false, ESC) => State::Notify {
                    kind,
                    data,
                    esc: true,
                },
                (false, _) if data.len() >= MAX_NOTIFY => State::Skip { esc: false },
                (false, _) => {
                    data.push(byte);
                    State::Notify {
                        kind,
                        data,
                        esc: false,
                    }
                }
            },
            State::Skip { esc } => match (esc, byte) {
                (true, b'\\') => State::Ground,
                (true, _) => State::Skip { esc: false },
                (false, BEL) => State::Ground,
                (false, ESC) => State::Skip { esc: true },
                (false, _) => State::Skip { esc: false },
            },
        };
    }
}

fn complete_notify(kind: NotifyKind, payload: &[u8]) -> Option<Event> {
    let text = std::str::from_utf8(payload).ok()?;
    match kind {
        NotifyKind::Osc9 => {
            // Ignore ConEmu/Windows Terminal progress sequences (`9;4;...`).
            if text.starts_with("4;") {
                return None;
            }
            let body = text.trim();
            (!body.is_empty()).then(|| Event::Notify {
                title: None,
                body: body.to_owned(),
            })
        }
        NotifyKind::Osc99 => {
            // Kitty protocol: `99;<meta>;<payload>`. Skip non-display
            // metadata chunks (`d=0`) and capability queries (`p=alive`).
            let (meta, body) = text.split_once(';')?;
            if meta.split(':').any(|kv| kv == "d=0" || kv == "p=alive") {
                return None;
            }
            let body = body.trim();
            (!body.is_empty()).then(|| Event::Notify {
                title: None,
                body: body.to_owned(),
            })
        }
        NotifyKind::Osc777 => {
            // rxvt / VTE: `777;notify;<title>;<body>`.
            let rest = text.strip_prefix("notify;")?;
            let (title, body) = rest.split_once(';')?;
            let title = title.trim();
            let body = body.trim();
            if title.is_empty() && body.is_empty() {
                return None;
            }
            Some(Event::Notify {
                title: (!title.is_empty()).then(|| title.to_owned()),
                body: body.to_owned(),
            })
        }
    }
}

/// A finished payload: `?` is a clipboard *read* — never answered,
/// deliberately — and an empty copy must not clobber the clipboard.
fn complete(payload: &[u8]) -> Option<Vec<u8>> {
    if payload == b"?" {
        return None;
    }
    decode_base64(payload).filter(|text| !text.is_empty())
}

/// Standard-alphabet base64. `None` on any foreign byte — corrupt
/// payloads are dropped, never half-decoded onto the clipboard.
fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let digit = |byte: u8| -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut end = input.len();
    while end > 0 && input.len() - end < 2 && input[end - 1] == b'=' {
        end -= 1;
    }
    let mut out = Vec::with_capacity(end * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &byte in &input[..end] {
        acc = (acc << 6) | digit(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut scanner = Scanner::default();
        chunks
            .iter()
            .flat_map(|chunk| scanner.feed(chunk))
            .collect()
    }

    #[test]
    fn plain_output_yields_nothing() {
        assert!(feed_all(&[b"hello\r\nworld"]).is_empty());
    }

    #[test]
    fn bel_terminated_copy_is_decoded() {
        // "hello" = aGVsbG8=
        assert_eq!(feed_all(&[b"\x1b]52;c;aGVsbG8=\x07"]), [b"hello".to_vec()]);
    }

    #[test]
    fn st_terminated_copy_is_decoded() {
        assert_eq!(
            feed_all(&[b"\x1b]52;c;aGVsbG8=\x1b\\"]),
            [b"hello".to_vec()]
        );
    }

    #[test]
    fn empty_target_list_still_parses() {
        // tmux sends `52;;` when no explicit targets are configured
        assert_eq!(feed_all(&[b"\x1b]52;;aGVsbG8=\x07"]), [b"hello".to_vec()]);
    }

    #[test]
    fn sequences_survive_any_chunk_boundary() {
        let stream = b"before \x1b]52;c;aGVsbG8=\x07 after";
        for split in 0..stream.len() {
            let (a, b) = stream.split_at(split);
            assert_eq!(feed_all(&[a, b]), [b"hello".to_vec()], "split at {split}");
        }
    }

    #[test]
    fn byte_at_a_time_feeding_works() {
        let stream: Vec<&[u8]> = b"\x1b]52;c;aGVsbG8=\x1b\\".chunks(1).collect();
        assert_eq!(feed_all(&stream), [b"hello".to_vec()]);
    }

    #[test]
    fn dcs_wrapped_osc52_bel_and_st_are_unwrapped() {
        let bel = b"\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\";
        assert_eq!(feed_all(&[bel]), [b"hello".to_vec()]);

        let st = b"\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x1b\x1b\\\x1b\\";
        assert_eq!(feed_all(&[st]), [b"hello".to_vec()]);

        // Survives every 2-chunk split and 1-byte feeding.
        for split in 0..st.len() {
            let (a, b) = st.split_at(split);
            assert_eq!(feed_all(&[a, b]), [b"hello".to_vec()], "split at {split}");
        }
        let bytes: Vec<&[u8]> = st.chunks(1).collect();
        assert_eq!(feed_all(&bytes), [b"hello".to_vec()]);

        // Scanner returns to normal ground state for subsequent plain copies.
        assert_eq!(
            feed_all(&[st, b" plain \x1b]52;c;YQ==\x07"]),
            [b"hello".to_vec(), b"a".to_vec()]
        );
    }

    #[test]
    fn dcs_wrapped_notifications_are_unwrapped() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed_events(b"\x1bPtmux;\x1b\x1b]9;Remote done\x1b\x1b\\\x1b\\"),
            [Event::Notify {
                title: None,
                body: "Remote done".to_owned(),
            }]
        );
        assert_eq!(
            scanner.feed_events(b"\x1bPtmux;\x1b\x1b]99;;Build ok\x1b\x1b\\\x1b\\"),
            [Event::Notify {
                title: None,
                body: "Build ok".to_owned(),
            }]
        );
        assert_eq!(
            scanner.feed_events(b"\x1bPtmux;\x1b\x1b]777;notify;Codex;Ready\x07\x1b\\"),
            [Event::Notify {
                title: Some("Codex".to_owned()),
                body: "Ready".to_owned(),
            }]
        );
    }

    #[test]
    fn non_tmux_dcs_is_ignored_without_false_bells() {
        let mut scanner = Scanner::default();
        // Sixel / XTGETTCAP / empty DCS with a stray BEL inside must not fire Bell.
        assert!(
            scanner
                .feed_events(b"\x1bP+q544e\x07\x1b\\\x1bP\x1b\\")
                .is_empty()
        );
        assert_eq!(
            scanner.feed_events(b"\x1b]52;c;aGVsbG8=\x07"),
            [Event::Copy(b"hello".to_vec())]
        );
    }

    #[test]
    fn other_osc_sequences_are_ignored() {
        assert!(feed_all(&[b"\x1b]0;window title\x07"]).is_empty());
        assert!(feed_all(&[b"\x1b]7;file:///home/e\x1b\\"]).is_empty());
        // "520" must not match a "52" prefix
        assert!(feed_all(&[b"\x1b]520;c;aGVsbG8=\x07"]).is_empty());
    }

    #[test]
    fn clipboard_queries_are_never_answered() {
        assert!(feed_all(&[b"\x1b]52;c;?\x07"]).is_empty());
    }

    #[test]
    fn invalid_base64_is_dropped() {
        assert!(feed_all(&[b"\x1b]52;c;not base64!\x07"]).is_empty());
        assert!(feed_all(&[b"\x1b]52;c;aG=sbG8=\x07"]).is_empty());
    }

    #[test]
    fn empty_copies_are_dropped() {
        assert!(feed_all(&[b"\x1b]52;c;\x07"]).is_empty());
    }

    #[test]
    fn multiple_copies_in_one_chunk() {
        assert_eq!(
            feed_all(&[b"\x1b]52;c;YQ==\x07 mid \x1b]52;c;Yg==\x07"]),
            [b"a".to_vec(), b"b".to_vec()]
        );
    }

    #[test]
    fn scanning_resumes_after_an_oversized_payload() {
        let mut huge = b"\x1b]52;c;".to_vec();
        huge.extend(std::iter::repeat_n(b'A', MAX_PAYLOAD + 8));
        huge.push(0x07);
        huge.extend_from_slice(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(feed_all(&[&huge]), [b"hello".to_vec()]);
    }

    #[test]
    fn esc_inside_payload_aborts_cleanly() {
        assert!(feed_all(&[b"\x1b]52;c;aGVs\x1bXbG8=\x07"]).is_empty());
        // and the scanner is back in ground state afterwards
        assert_eq!(
            feed_all(&[b"\x1b]52;c;aG\x1bX\x07\x1b]52;c;aGVsbG8=\x07"]),
            [b"hello".to_vec()]
        );
    }

    #[test]
    fn base64_padding_variants_decode() {
        assert_eq!(decode_base64(b"YQ=="), Some(b"a".to_vec()));
        assert_eq!(decode_base64(b"YWI="), Some(b"ab".to_vec()));
        assert_eq!(decode_base64(b"YWJj"), Some(b"abc".to_vec()));
        assert_eq!(decode_base64(b""), Some(Vec::new()));
        assert_eq!(decode_base64(b"===="), None);
    }

    #[test]
    fn osc9_notifications_are_parsed_and_progress_ignored() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed_events(b"\x1b]9;Agent finished\x07"),
            [Event::Notify {
                title: None,
                body: "Agent finished".to_owned(),
            }]
        );
        // ConEmu progress sequence `9;4;...` must not become a notification
        assert!(scanner.feed_events(b"\x1b]9;4;1;50\x07").is_empty());
        assert!(scanner.feed_events(b"\x1b]9;   \x1b\\").is_empty());
    }

    #[test]
    fn osc99_notifications_respect_done_and_queries() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed_events(b"\x1b]99;;Build complete\x1b\\"),
            [Event::Notify {
                title: None,
                body: "Build complete".to_owned(),
            }]
        );
        assert!(
            scanner
                .feed_events(b"\x1b]99;i=1:d=0;partial\x1b\\")
                .is_empty()
        );
        assert!(scanner.feed_events(b"\x1b]99;p=alive;\x1b\\").is_empty());
    }

    #[test]
    fn osc777_notify_splits_title_and_body() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed_events(b"\x1b]777;notify;Claude;Ready for review\x07"),
            [Event::Notify {
                title: Some("Claude".to_owned()),
                body: "Ready for review".to_owned(),
            }]
        );
        assert!(
            scanner
                .feed_events(b"\x1b]777;other;foo;bar\x07")
                .is_empty()
        );
    }

    #[test]
    fn standalone_bel_emits_bell_but_osc_terminator_does_not() {
        let mut scanner = Scanner::default();
        assert_eq!(scanner.feed_events(b"done\x07"), [Event::Bell]);
        // BEL terminating an OSC 0 title must not fire Event::Bell
        assert!(scanner.feed_events(b"\x1b]0;my title\x07").is_empty());
    }
}
