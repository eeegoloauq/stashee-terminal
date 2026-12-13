//! URL and media-path helpers for terminal clicks and multi-line copy
//! normalization.
//!
//! Agentic CLIs and TUIs often hard-wrap long URLs across multiple lines
//! with left padding (e.g. two leading spaces on each continuation line).
//! Because the wrapping is drawn with explicit newlines and spaces rather
//! than terminal soft-wrap, neither tmux nor VTE can rejoin it on copy.
//! [`unwrap_copied_url`] repairs that exact case without ever mutating
//! code blocks, prose, or multi-URL lists.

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

/// Extract a URL at `(clicked_idx, clicked_col)` from a small slice of
/// consecutive terminal rows, rejoining hard-wrapped continuation lines
/// emitted by TUIs (e.g. `codex`, `agy`). Works whether the user clicked
/// the first line or a continuation line.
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
        let Some((url_start_col, url_end_col, first_part)) =
            find_url_on_line(lines[start_idx], start_idx == clicked_idx, clicked_col)
        else {
            continue;
        };

        if start_idx == clicked_idx {
            // Clicked directly on the row containing `http(s)://`.
            let mut joined = first_part.to_owned();
            // Only look ahead if this URL runs to the end of its line.
            if is_at_line_end(lines[start_idx], url_end_col) {
                let mut prev_reached_edge = url_end_col + 4 >= term_cols;
                let mut prev_part = first_part;
                for &next_line in &lines[start_idx + 1..] {
                    let Some((cont, full_line_token, cont_end_col)) =
                        continuation_token(prev_part, next_line, prev_reached_edge)
                    else {
                        break;
                    };
                    joined.push_str(cont);
                    if !full_line_token {
                        break;
                    }
                    prev_part = cont;
                    prev_reached_edge = cont_end_col + 4 >= term_cols;
                }
            }
            let trimmed = trim_trailing_punctuation(&joined);
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }

        // Clicked on a later row: the URL on `start_idx` must run to the
        // end of its line and chain continuously through `clicked_idx`,
        // with `clicked_col` landing inside the continuation token.
        if !is_at_line_end(lines[start_idx], url_end_col) {
            continue;
        }
        let mut joined = first_part.to_owned();
        let mut prev_reached_edge = url_end_col + 4 >= term_cols;
        let mut prev_part = first_part;
        let mut hit_click = false;

        for (offset, &next_line) in lines[start_idx + 1..].iter().enumerate() {
            let row_idx = start_idx + 1 + offset;
            let Some((cont, full_line_token, cont_end_col)) =
                continuation_token(prev_part, next_line, prev_reached_edge)
            else {
                break;
            };
            let cont_start_col = next_line.chars().take_while(|c| c.is_whitespace()).count();
            if row_idx == clicked_idx {
                if clicked_col >= cont_start_col && clicked_col < cont_end_col {
                    hit_click = true;
                } else {
                    break;
                }
            }
            joined.push_str(cont);
            if !full_line_token {
                break;
            }
            prev_part = cont;
            prev_reached_edge = cont_end_col + 4 >= term_cols;
        }

        if hit_click {
            let trimmed = trim_trailing_punctuation(&joined);
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let _ = url_start_col;
    }

    None
}

/// Find an `http://` or `https://` token on `line`. When `must_cover_col`
/// is true, only returns the token covering `col`; otherwise returns the
/// last URL token on the line. Returns `(start_col, end_col, token)`.
fn find_url_on_line(line: &str, must_cover_col: bool, col: usize) -> Option<(usize, usize, &str)> {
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
        let start_col = line[..byte_start].chars().count();
        let end_col = start_col + token.chars().count();
        if must_cover_col {
            if col >= start_col && col < end_col {
                return Some((start_col, end_col, token));
            }
        } else {
            best = Some((start_col, end_col, token));
        }
        search_from = byte_start + byte_len.max(1);
    }
    best
}

fn is_at_line_end(line: &str, end_col: usize) -> bool {
    line.chars().skip(end_col).all(char::is_whitespace)
}

/// Decide whether `next_line` continues a wrapped URL ending with `prev_part`.
/// Returns `(continuation_token, is_only_token_on_line, token_end_col)`.
fn continuation_token<'a>(
    prev_part: &str,
    next_line: &'a str,
    prev_reached_edge: bool,
) -> Option<(&'a str, bool, usize)> {
    let trimmed = next_line.trim();
    if trimmed.is_empty() || strip_http_scheme(trimmed).is_some() {
        return None;
    }
    // If the previous part already ended with sentence-ending punctuation,
    // don't glue the next line onto it.
    if prev_part
        .chars()
        .last()
        .is_some_and(|ch| matches!(ch, '.' | ',' | ';' | '!' | '?'))
    {
        return None;
    }

    let leading_ws = next_line.chars().take_while(|c| c.is_whitespace()).count();
    let first_token = trimmed.split_whitespace().next()?;
    let full_line_token = first_token.len() == trimmed.len();
    if !first_token.chars().all(is_url_char) {
        return None;
    }

    let end_col = leading_ws + first_token.chars().count();

    if prev_reached_edge {
        // Previous line hit the right margin: take the leading URL token.
        return Some((first_token, full_line_token, end_col));
    }

    // Hard-wrapped inside a narrower TUI column: require the continuation
    // line to be a single URL token with URL-like structure (e.g. path
    // slash, query/fragment delimiters, or mid-word lowercase continuation).
    if !full_line_token {
        return None;
    }
    let has_url_syntax = first_token
        .chars()
        .any(|c| matches!(c, '/' | '?' | '&' | '=' | '#' | '%' | '_' | '-' | '.'));
    let prev_mid_token = prev_part.chars().last().is_some_and(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '=' | '&' | '?' | '%')
    });
    if has_url_syntax && prev_mid_token {
        Some((first_token, true, end_col))
    } else {
        None
    }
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

fn is_url_char(ch: char) -> bool {
    if ch.is_ascii() {
        ch.is_ascii_graphic() && !matches!(ch, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '\\' | '^')
    } else {
        // Allow non-ASCII IRI characters (e.g. Cyrillic Wikipedia paths)
        !ch.is_whitespace() && !ch.is_control()
    }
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
    }
}
