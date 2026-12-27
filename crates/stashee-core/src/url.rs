//! URL and media-path helpers for terminal clicks and multi-line copy
//! normalization.
//!
//! Agentic CLIs and TUIs often hard-wrap long URLs across multiple lines
//! with left padding or box-drawing gutters (e.g. two leading spaces or
//! `│ ` on each continuation line). Because the wrapping is drawn with
//! explicit newlines and gutters rather than terminal soft-wrap, neither
//! tmux nor VTE can rejoin it on copy. [`unwrap_copied_url`] repairs that
//! exact case without ever mutating code blocks, prose, or multi-URL lists.

/// If `text` is a single `http://` or `https://` URL split across lines
/// (optionally with leading/trailing indentation on each line), return
/// the rejoined single-line URL. Otherwise return `None`.
#[must_use]
pub fn unwrap_copied_url(text: &str) -> Option<String> {
    if !text.contains('\n') && !text.contains('\r') {
        return None;
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let raw_lines: Vec<&str> = trimmed.lines().collect();
    if raw_lines.len() < 2 {
        return None;
    }

    let mut joined = String::with_capacity(trimmed.len());
    for (idx, raw) in raw_lines.iter().enumerate() {
        let line = raw.trim();
        // A blank line in the middle separates paragraphs/blocks, not a wrapped URL.
        if line.is_empty() {
            return None;
        }
        // Any whitespace inside a line means prose, a command, or multiple tokens.
        if line.chars().any(char::is_whitespace) {
            return None;
        }
        if idx == 0 {
            let rest = strip_http_scheme(line)?;
            if rest.is_empty() {
                return None;
            }
        } else if strip_http_scheme(line).is_some() {
            // A second URL on its own line: this is a list of URLs, not one wrapped URL.
            return None;
        }
        if !line.chars().all(is_url_char) {
            return None;
        }
        joined.push_str(line);
    }

    Some(joined)
}

/// Strip trailing sentence punctuation from a regex-matched URL while
/// keeping balanced parentheses/brackets (e.g. Wikipedia links).
#[must_use]
pub fn trim_trailing_punctuation(mut url: &str) -> &str {
    while let Some(last) = url.chars().last() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => true,
            ')' => unmatched_closer(url, '(', ')'),
            ']' => unmatched_closer(url, '[', ']'),
            '}' => unmatched_closer(url, '{', '}'),
            _ => false,
        };
        if strip {
            url = &url[..url.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    url
}

struct FoundUrl<'a> {
    end_col: usize,
    end_byte: usize,
    token: &'a str,
}

struct Continuation<'a> {
    token: &'a str,
    start_col: usize,
    end_col: usize,
    full_line: bool,
    reached_edge: bool,
}

/// Extract a URL at `(clicked_idx, clicked_col)` from a small slice of
/// consecutive terminal rows, rejoining soft-wrapped or TUI hard-wrapped
/// continuation lines (e.g. `codex`, `agy`). Works whether the user
/// clicked the first line or a continuation line.
#[must_use]
pub fn extract_wrapped_url_at(
    lines: &[&str],
    clicked_idx: usize,
    clicked_col: usize,
    term_cols: usize,
) -> Option<String> {
    if clicked_idx >= lines.len() {
        return None;
    }

    // Walk backward from `clicked_idx` to locate the row where the URL
    // starts (either the clicked row itself, or an earlier row whose URL
    // continues seamlessly down through `clicked_idx`).
    for start_idx in (0..=clicked_idx).rev() {
        let Some(first) = find_url_on_line(lines[start_idx], start_idx == clicked_idx, clicked_col)
        else {
            continue;
        };

        let mut joined = first.token.to_owned();
        let mut hit_click = start_idx == clicked_idx;

        if let Some(first_right_col) =
            line_end_right_col(lines[start_idx], first.end_byte, first.end_col, term_cols)
        {
            let mut prev_reached_edge = first.end_col + 4 >= first_right_col;
            let mut prev_part = first.token;
            let mut prev_end_col = first.end_col;
            let first_wrap_col = first.end_col;

            for (offset, &next_line) in lines[start_idx + 1..].iter().enumerate() {
                let row_idx = start_idx + 1 + offset;
                let has_path = strip_http_scheme(&joined).is_some_and(|rest| rest.contains('/'));
                let wrap_col = (offset > 0).then_some(first_wrap_col);
                let Some(cont) = continuation_token(
                    prev_part,
                    next_line,
                    prev_reached_edge,
                    prev_end_col,
                    wrap_col,
                    has_path,
                    term_cols,
                ) else {
                    break;
                };
                if row_idx == clicked_idx {
                    if clicked_col >= cont.start_col && clicked_col < cont.end_col {
                        hit_click = true;
                    } else {
                        break;
                    }
                }
                joined.push_str(cont.token);
                if !cont.full_line {
                    break;
                }
                prev_part = cont.token;
                prev_end_col = cont.end_col;
                prev_reached_edge = cont.reached_edge;
            }
        }

        if hit_click {
            let trimmed = trim_trailing_punctuation(&joined);
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
    }

    None
}

/// Find an `http://` or `https://` token on `line`. When `must_cover_col`
/// is true, only returns the token covering `col`; otherwise returns the
/// last URL token on the line.
fn find_url_on_line(line: &str, must_cover_col: bool, col: usize) -> Option<FoundUrl<'_>> {
    let mut best = None;
    let mut search_from = 0usize;
    while let Some(rel) = line[search_from..]
        .find("https://")
        .into_iter()
        .chain(line[search_from..].find("http://"))
        .min()
    {
        let byte_start = search_from + rel;
        let rest = &line[byte_start..];
        let byte_len = rest
            .char_indices()
            .find(|&(_, ch)| !is_url_char(ch))
            .map_or(rest.len(), |(idx, _)| idx);
        let token = &rest[..byte_len];
        let start_col = str_display_width(&line[..byte_start]);
        let end_col = start_col + str_display_width(token);
        let end_byte = byte_start + byte_len;
        if must_cover_col {
            if col >= start_col && col < end_col {
                return Some(FoundUrl {
                    end_col,
                    end_byte,
                    token,
                });
            }
        } else {
            best = Some(FoundUrl {
                end_col,
                end_byte,
                token,
            });
        }
        search_from = byte_start + byte_len.max(1);
    }
    best
}

/// If nothing other than trailing whitespace and/or a right-side TUI
/// border follows `end_byte`, returns the effective right-edge column
/// (the border's column when bordered, otherwise `term_cols`).
fn line_end_right_col(
    line: &str,
    end_byte: usize,
    end_col: usize,
    term_cols: usize,
) -> Option<usize> {
    let suffix = &line[end_byte..];
    let ws_bytes = suffix
        .char_indices()
        .find(|&(_, ch)| !ch.is_whitespace())
        .map_or(suffix.len(), |(idx, _)| idx);
    let after_ws = &suffix[ws_bytes..];
    let Some(first) = after_ws.chars().next() else {
        return Some(term_cols);
    };
    let border_col = end_col + str_display_width(&suffix[..ws_bytes]);
    if is_vertical_gutter(first) && first != '|' {
        // Unicode box/block border ends this column even if a split pane
        // renders more text to the right of it.
        return Some(border_col);
    }
    if first == '|'
        && after_ws
            .chars()
            .all(|ch| ch.is_whitespace() || is_vertical_gutter(ch))
    {
        return Some(border_col);
    }
    None
}

/// Strip leading whitespace and vertical TUI gutter characters (`│`, `┃`,
/// `▎`, `║`, `|`, …), returning `(display_col, rest)`.
fn strip_leading_gutter(line: &str) -> (usize, &str) {
    let byte_idx = line
        .char_indices()
        .find(|&(_, ch)| !ch.is_whitespace() && !is_vertical_gutter(ch))
        .map_or(line.len(), |(idx, _)| idx);
    (str_display_width(&line[..byte_idx]), &line[byte_idx..])
}

/// Split off a right-side TUI border (if any) from `rest`, returning the
/// trimmed content slice and the effective right-edge column.
fn split_trailing_gutter(rest: &str, start_col: usize, term_cols: usize) -> (&str, usize) {
    if let Some((idx, _)) = rest
        .char_indices()
        .find(|&(_, ch)| is_vertical_gutter(ch) && ch != '|')
    {
        let before = &rest[..idx];
        let right_col = start_col + str_display_width(before);
        return (before.trim_end(), right_col);
    }
    let trimmed = rest.trim_end();
    if trimmed.ends_with('|') {
        let content = trimmed.trim_end_matches(|ch: char| ch == '|' || ch.is_whitespace());
        let after_content = &trimmed[content.len()..];
        let pipe_rel = after_content.find('|').unwrap_or(0);
        let right_col = start_col + str_display_width(&trimmed[..content.len() + pipe_rel]);
        return (content, right_col);
    }
    (trimmed, term_cols)
}

/// Decide whether `next_line` continues a wrapped URL ending with `prev_part`.
fn continuation_token<'a>(
    prev_part: &str,
    next_line: &'a str,
    prev_reached_edge: bool,
    prev_end_col: usize,
    first_wrap_col: Option<usize>,
    has_path: bool,
    term_cols: usize,
) -> Option<Continuation<'a>> {
    let (start_col, rest) = strip_leading_gutter(next_line);
    let (content, right_col) = split_trailing_gutter(rest, start_col, term_cols);
    if content.is_empty() || strip_http_scheme(content).is_some() {
        return None;
    }

    let first_token = content.split_whitespace().next()?;
    let full_line = first_token.len() == content.len();
    if !first_token.chars().all(is_url_char) {
        return None;
    }

    // If the previous part already ended with sentence-ending punctuation,
    // don't glue the next line onto it (except `?` starting a query string).
    if let Some(last) = prev_part.chars().last()
        && (matches!(last, '.' | ',' | ';' | '!') || (last == '?' && !first_token.contains('=')))
    {
        return None;
    }

    let end_col = start_col + str_display_width(first_token);
    let reached_edge = full_line && end_col + 4 >= right_col;

    if prev_reached_edge {
        // Previous line hit the terminal or box right margin: take the
        // leading URL token.
        return Some(Continuation {
            token: first_token,
            start_col,
            end_col,
            full_line,
            reached_edge,
        });
    }

    // Hard-wrapped inside a narrower unbordered TUI column: require the
    // continuation line to be a single URL token, and for 3+ line wraps
    // require the previous line to have reached near the first wrap width.
    if !full_line {
        return None;
    }
    if first_wrap_col.is_some_and(|wrap_col| prev_end_col + 6 < wrap_col) {
        return None;
    }

    let prev_last = prev_part.chars().last()?;
    let prev_ends_delim = matches!(
        prev_last,
        '/' | '-' | '_' | '=' | '&' | '?' | '%' | '#' | '~' | '+' | ':'
    );
    let prev_mid_token = prev_last.is_ascii_alphanumeric() || prev_ends_delim;
    if !prev_mid_token {
        return None;
    }

    let core = trim_trailing_punctuation(first_token);
    if core.is_empty() {
        return None;
    }

    let has_url_syntax = core
        .chars()
        .any(|c| matches!(c, '/' | '?' | '&' | '=' | '#' | '%' | '_' | '-' | '.'));
    if has_url_syntax {
        return Some(Continuation {
            token: first_token,
            start_col,
            end_col,
            full_line: true,
            reached_edge,
        });
    }

    // Pure ASCII-alphanumeric continuation (slug tail, commit SHA, issue/PR
    // number, token) inside a narrower TUI column.
    if core.chars().all(|c| c.is_ascii_alphanumeric()) {
        let has_digit = core.chars().any(|c| c.is_ascii_digit());
        let looks_like_title_word = {
            let mut chars = core.chars();
            chars.next().is_some_and(|c| c.is_ascii_uppercase())
                && chars.clone().next().is_some()
                && chars.all(|c| c.is_ascii_lowercase())
        };
        let allow_plain_alnum = prev_ends_delim
            || (has_digit && (has_path || prev_end_col >= 24))
            || (!looks_like_title_word && ((has_path && prev_end_col >= 32) || prev_end_col >= 45));
        if allow_plain_alnum {
            return Some(Continuation {
                token: first_token,
                start_col,
                end_col,
                full_line: true,
                reached_edge,
            });
        }
    }

    None
}

/// True when `path` is a safe read-only previewable media file (image
/// or PDF) eligible for `Ctrl+Click` open/download. Rejects executables,
/// archives, scripts, control characters, and `..` traversal.
#[must_use]
pub fn is_previewable_media(path: &str) -> bool {
    let path = path.trim();
    if path.is_empty()
        || path.chars().any(char::is_control)
        || path.split('/').any(|seg| seg == "..")
    {
        return false;
    }
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "pdf"
    )
}

fn strip_http_scheme(s: &str) -> Option<&str> {
    s.strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
}

fn is_box_drawing(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}')
}

/// Vertical box-drawing, block-element, or ASCII pipe characters used as
/// TUI pane/card borders and quote gutters (`│`, `┃`, `▎`, `║`, `|`, …).
fn is_vertical_gutter(ch: char) -> bool {
    matches!(
        ch,
        '|' | '│'
            | '┃'
            | '┆'
            | '┇'
            | '┊'
            | '┋'
            | '║'
            | '▏'
            | '▎'
            | '▍'
            | '▌'
            | '▋'
            | '▊'
            | '▉'
            | '█'
            | '▕'
            | '▐'
    )
}

fn is_url_char(ch: char) -> bool {
    if ch.is_ascii() {
        ch.is_ascii_graphic() && !matches!(ch, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '\\' | '^')
    } else {
        // Allow non-ASCII IRI characters (e.g. Cyrillic Wikipedia paths),
        // excluding box-drawing/block borders so adjacent TUI frames never
        // glue onto a URL.
        !ch.is_whitespace() && !ch.is_control() && !is_box_drawing(ch)
    }
}

/// Terminal display cell width of `s` (0 for combining/control marks, 2
/// for East Asian Wide/Fullwidth and common emoji, 1 otherwise).
fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn char_display_width(ch: char) -> usize {
    if ch.is_ascii() {
        return usize::from(!ch.is_control());
    }
    if ch.is_control() || is_zero_width(ch) {
        return 0;
    }
    if is_wide_char(ch) { 2 } else { 1 }
}

fn is_zero_width(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200F}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{FEFF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

fn is_wide_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{115F}'
            | '\u{231A}'..='\u{231B}'
            | '\u{2329}'..='\u{232A}'
            | '\u{23E9}'..='\u{23F3}'
            | '\u{23F8}'..='\u{23FA}'
            | '\u{25FD}'..='\u{25FE}'
            | '\u{2614}'..='\u{2615}'
            | '\u{2648}'..='\u{2653}'
            | '\u{267F}'
            | '\u{2693}'
            | '\u{26A1}'
            | '\u{26AA}'..='\u{26AB}'
            | '\u{26BD}'..='\u{26BE}'
            | '\u{26C4}'..='\u{26C5}'
            | '\u{26CE}'
            | '\u{26D4}'
            | '\u{26EA}'
            | '\u{26F2}'..='\u{26F3}'
            | '\u{26F5}'
            | '\u{26FA}'
            | '\u{26FD}'
            | '\u{2705}'
            | '\u{270A}'..='\u{270B}'
            | '\u{2728}'
            | '\u{274C}'
            | '\u{274E}'
            | '\u{2753}'..='\u{2755}'
            | '\u{2757}'
            | '\u{2795}'..='\u{2797}'
            | '\u{27B0}'
            | '\u{27BF}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{2E80}'..='\u{303E}'
            | '\u{3040}'..='\u{3247}'
            | '\u{3250}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{A4CF}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE10}'..='\u{FE19}'
            | '\u{FE30}'..='\u{FE6B}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F004}'
            | '\u{1F0CF}'
            | '\u{1F18E}'
            | '\u{1F191}'..='\u{1F19A}'
            | '\u{1F200}'..='\u{1F2FF}'
            | '\u{1F300}'..='\u{1F64F}'
            | '\u{1F680}'..='\u{1F6FF}'
            | '\u{1F900}'..='\u{1FAFF}'
            | '\u{20000}'..='\u{3FFFD}'
    )
}

fn unmatched_closer(s: &str, open: char, close: char) -> bool {
    let opens = s.chars().filter(|&c| c == open).count();
    let closes = s.chars().filter(|&c| c == close).count();
    closes > opens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_url_returns_none() {
        assert_eq!(unwrap_copied_url("https://example.com/path"), None);
    }

    #[test]
    fn wrapped_url_with_tui_indentation_is_rejoined() {
        let raw = "  https://github.com/org/repo/pull/\n  1234/files?diff=unified\n  &w=1  ";
        assert_eq!(
            unwrap_copied_url(raw).as_deref(),
            Some("https://github.com/org/repo/pull/1234/files?diff=unified&w=1")
        );
    }

    #[test]
    fn wrapped_url_with_crlf_is_rejoined() {
        let raw = "https://accounts.google.com/o/oauth2/auth?client_id=abc\r\n  &scope=email";
        assert_eq!(
            unwrap_copied_url(raw).as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?client_id=abc&scope=email")
        );
    }

    #[test]
    fn list_of_separate_urls_is_not_joined() {
        let raw = "https://one.example.com\nhttps://two.example.com";
        assert_eq!(unwrap_copied_url(raw), None);
    }

    #[test]
    fn url_followed_by_prose_is_not_joined() {
        let raw = "https://example.com/a\nsome explanation here";
        assert_eq!(unwrap_copied_url(raw), None);
    }

    #[test]
    fn blank_line_prevents_joining() {
        let raw = "https://example.com/a\n\n/b";
        assert_eq!(unwrap_copied_url(raw), None);
    }

    #[test]
    fn indented_prose_and_code_are_untouched() {
        let prose = "  2. По DNS всё закрыто\n  идеально (подмена From:\n  больше не пройдёт).";
        assert_eq!(unwrap_copied_url(prose), None);
        let code = "fn main() {\n    println!(\"https://example.com\");\n}";
        assert_eq!(unwrap_copied_url(code), None);
    }

    #[test]
    fn trailing_punctuation_is_trimmed_but_balanced_parens_stay() {
        assert_eq!(
            trim_trailing_punctuation("https://example.com/foo)."),
            "https://example.com/foo"
        );
        assert_eq!(
            trim_trailing_punctuation("https://en.wikipedia.org/wiki/Rust_(programming_language)."),
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(
            trim_trailing_punctuation("https://example.com/a?b=1,"),
            "https://example.com/a?b=1"
        );
    }

    #[test]
    fn previewable_media_allows_only_images_and_pdfs() {
        assert!(is_previewable_media("/tmp/shot.png"));
        assert!(is_previewable_media("~/Pictures/diagram.JPG"));
        assert!(is_previewable_media("/opt/report.pdf"));
        assert!(!is_previewable_media("/tmp/archive.zip"));
        assert!(!is_previewable_media("/tmp/install.sh"));
        assert!(!is_previewable_media("/tmp/app.rpm"));
        assert!(!is_previewable_media("/tmp/../secret.png"));
    }

    #[test]
    fn wrapped_url_click_rejoins_from_either_line() {
        let lines = [
            "  Дифф для ревью:",
            "  http://192.168.1.127:3000/eeegoloauq/homelab-in",
            "  fra/compare/main...dev",
            "  готово",
        ];
        let expected = Some(
            "http://192.168.1.127:3000/eeegoloauq/homelab-infra/compare/main...dev".to_owned(),
        );
        // Click on first line
        assert_eq!(extract_wrapped_url_at(&lines, 1, 10, 80), expected);
        // Click on second line
        assert_eq!(extract_wrapped_url_at(&lines, 2, 5, 80), expected);
        // Click on prose line
        assert_eq!(extract_wrapped_url_at(&lines, 3, 2, 80), None);
    }

    #[test]
    fn wrapped_url_click_does_not_glue_separate_urls_or_prose() {
        let separate = ["https://one.example.com", "https://two.example.com"];
        assert_eq!(
            extract_wrapped_url_at(&separate, 0, 5, 80).as_deref(),
            Some("https://one.example.com")
        );
        let prose = ["See https://example.com", "for more details"];
        assert_eq!(
            extract_wrapped_url_at(&prose, 0, 8, 80).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(extract_wrapped_url_at(&prose, 1, 2, 80), None);

        let short_then_word = ["  See https://example.com", "  done"];
        assert_eq!(
            extract_wrapped_url_at(&short_then_word, 0, 10, 80).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(extract_wrapped_url_at(&short_then_word, 1, 3, 80), None);

        let long_then_title_word = [
            "  See https://github.com/eeegoloauq/stashee-terminal/issues/14",
            "  Thanks",
        ];
        assert_eq!(
            extract_wrapped_url_at(&long_then_title_word, 0, 10, 120).as_deref(),
            Some("https://github.com/eeegoloauq/stashee-terminal/issues/14")
        );
        assert_eq!(
            extract_wrapped_url_at(&long_then_title_word, 1, 3, 120),
            None
        );
    }

    #[test]
    fn soft_wrapped_url_at_terminal_edge_rejoins_even_before_prose() {
        // 80-col terminal where line 0 fills all 80 cells and soft-wraps into line 1.
        let line0 =
            "https://github.com/eeegoloauq/stashee-terminal/commit/0123456789abcdef0123456789";
        assert_eq!(line0.len(), 80);
        let lines = [line0, "abcdef0123456789 is the fix"];
        let expected = Some(
            "https://github.com/eeegoloauq/stashee-terminal/commit/0123456789abcdef0123456789abcdef0123456789"
                .to_owned(),
        );
        assert_eq!(extract_wrapped_url_at(&lines, 0, 20, 80), expected);
        assert_eq!(extract_wrapped_url_at(&lines, 1, 4, 80), expected);
        // Clicking prose after the wrapped tail does not trigger the URL.
        assert_eq!(extract_wrapped_url_at(&lines, 1, 20, 80), None);
    }

    #[test]
    fn codex_and_agy_box_guttered_wrapped_urls_are_clickable() {
        // Bordered TUI card inside a wide 120-col pane: right border `│` marks edge.
        let card = [
            "╭──────────────────────────────────────────────────────╮",
            "│ https://github.com/eeegoloauq/stashee-terminal/issu │",
            "│ es/14                                                │",
            "╰──────────────────────────────────────────────────────╯",
        ];
        let expected = Some("https://github.com/eeegoloauq/stashee-terminal/issues/14".to_owned());
        assert_eq!(extract_wrapped_url_at(&card, 1, 10, 120), expected);
        assert_eq!(extract_wrapped_url_at(&card, 2, 3, 120), expected);
        // Clicking the box border itself or the footer does not match.
        assert_eq!(extract_wrapped_url_at(&card, 2, 0, 120), None);
        assert_eq!(extract_wrapped_url_at(&card, 3, 10, 120), None);

        // Left-only quote bar (`▎`, `┃`, `║`) with pure-alphanumeric SHA/slug tail.
        let quote_sha = [
            "  ▎ https://github.com/eeegoloauq/stashee-terminal/commit/a1b2c3d4",
            "  ▎ e5f67890abcdef",
        ];
        let expected_sha = Some(
            "https://github.com/eeegoloauq/stashee-terminal/commit/a1b2c3d4e5f67890abcdef"
                .to_owned(),
        );
        assert_eq!(extract_wrapped_url_at(&quote_sha, 0, 12, 120), expected_sha);
        assert_eq!(extract_wrapped_url_at(&quote_sha, 1, 6, 120), expected_sha);

        let quote_slug = [
            "  ┃ https://forgejo.example.com/eeegoloauq/stashee-term",
            "  ┃ inal",
            "  ┃ done",
        ];
        let expected_slug =
            Some("https://forgejo.example.com/eeegoloauq/stashee-terminal".to_owned());
        assert_eq!(
            extract_wrapped_url_at(&quote_slug, 0, 15, 120),
            expected_slug
        );
        assert_eq!(
            extract_wrapped_url_at(&quote_slug, 1, 5, 120),
            expected_slug
        );
        // Line 1 was much shorter than line 0, so line 2 (`done`) is not glued.
        assert_eq!(extract_wrapped_url_at(&quote_slug, 2, 5, 120), None);
    }

    #[test]
    fn alphanumeric_issue_and_sha_continuations_inside_tui_columns() {
        let after_slash = [
            "  https://github.com/eeegoloauq/stashee-terminal/issues/",
            "  14",
        ];
        let expected = Some("https://github.com/eeegoloauq/stashee-terminal/issues/14".to_owned());
        assert_eq!(extract_wrapped_url_at(&after_slash, 0, 10, 120), expected);
        assert_eq!(extract_wrapped_url_at(&after_slash, 1, 2, 120), expected);

        let split_num = [
            "  https://github.com/eeegoloauq/stashee-terminal/pull/12",
            "  34)",
        ];
        let expected_pr =
            Some("https://github.com/eeegoloauq/stashee-terminal/pull/1234".to_owned());
        assert_eq!(extract_wrapped_url_at(&split_num, 0, 10, 120), expected_pr);
        assert_eq!(extract_wrapped_url_at(&split_num, 1, 3, 120), expected_pr);

        let split_query = [
            "  https://example.com/oauth/authorize?",
            "  client_id=abc123",
        ];
        let expected_query =
            Some("https://example.com/oauth/authorize?client_id=abc123".to_owned());
        assert_eq!(
            extract_wrapped_url_at(&split_query, 0, 10, 120),
            expected_query
        );
        assert_eq!(
            extract_wrapped_url_at(&split_query, 1, 4, 120),
            expected_query
        );
    }

    #[test]
    fn wide_emoji_and_cjk_prefixes_preserve_click_columns() {
        // `🔗` takes 2 terminal cells, so `"  🔗 "` is 5 cells wide (col 5 = `h`).
        let lines = [
            "  🔗 https://github.com/eeegoloauq/stashee-terminal/issues/",
            "     14",
        ];
        let expected = Some("https://github.com/eeegoloauq/stashee-terminal/issues/14".to_owned());
        // Clicking the emoji itself (cols 2..4) does not hit the URL.
        assert_eq!(extract_wrapped_url_at(&lines, 0, 2, 120), None);
        assert_eq!(extract_wrapped_url_at(&lines, 0, 4, 120), None);
        // Clicking `h` at cell 5 or the last char `/` at cell 58 hits the URL.
        assert_eq!(extract_wrapped_url_at(&lines, 0, 5, 120), expected);
        assert_eq!(extract_wrapped_url_at(&lines, 0, 58, 120), expected);
        assert_eq!(extract_wrapped_url_at(&lines, 1, 5, 120), expected);
    }

    #[test]
    fn split_pane_border_does_not_leak_neighbor_text_or_break_wrap() {
        let split = [
            "https://github.com/org/repo/commit/deadbeef│right pane text",
            "cafe1234                                   │more right pane",
        ];
        let expected = Some("https://github.com/org/repo/commit/deadbeefcafe1234".to_owned());
        assert_eq!(extract_wrapped_url_at(&split, 0, 10, 100), expected);
        assert_eq!(extract_wrapped_url_at(&split, 1, 2, 100), expected);
        assert_eq!(extract_wrapped_url_at(&split, 0, 46, 100), None);
    }
}
