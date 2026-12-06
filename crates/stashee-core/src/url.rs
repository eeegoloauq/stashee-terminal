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
}
