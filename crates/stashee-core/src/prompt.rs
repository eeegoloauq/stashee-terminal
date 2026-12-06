//! Lightweight detector for terminal output that is waiting on user
//! confirmation or choice (`[y/N]`, `Password:`, `Proceed?`, agent
//! tool-approval prompts, etc.).
//!
//! Pure string/byte logic — no UI, no regex crate dependency.

/// Strip ANSI CSI (`ESC [ ... final`) and OSC (`ESC ] ... BEL/ST`)
/// sequences from `raw`, returning plain UTF-8 text.
#[must_use]
pub fn strip_ansi(raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0x1b {
            match raw.get(i + 1) {
                Some(b'[') => {
                    // CSI: ESC [ <params/intermediates> <0x40..=0x7e>
                    i += 2;
                    while i < raw.len() && !(0x40..=0x7e).contains(&raw[i]) {
                        i += 1;
                    }
                    if i < raw.len() {
                        i += 1;
                    }
                }
                Some(b']') => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 2;
                    while i < raw.len() {
                        if raw[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if raw[i] == 0x1b && raw.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                Some(_) => i += 2,
                None => break,
            }
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// True when the trailing bytes of a pane's output look like an
/// interactive confirmation, password, or agent approval prompt.
#[must_use]
pub fn looks_like_prompt(tail: &[u8]) -> bool {
    let clean = strip_ansi(tail);
    // Inspect the last few non-empty lines (TUI approval boxes often
    // render a footer hint line right under the question).
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let start = lines.len().saturating_sub(4);
    lines[start..]
        .iter()
        .any(|line| line_looks_like_prompt(line))
}

fn line_looks_like_prompt(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();

    // Explicit yes/no choice markers (`[y/N]`, `[Y/n]`, `(y/n)`, `[yes/no]`)
    if [
        "[y/n]", "(y/n)", "[yes/no]", "(yes/no)", "[y/n/a]", "[y/n/q]",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return true;
    }

    // Credential prompts
    if lower.ends_with("password:")
        || lower.contains("password for ")
        || lower.contains("enter passphrase")
        || lower.ends_with("passphrase:")
    {
        return true;
    }

    // Classic confirmation questions
    if [
        "do you want to continue",
        "do you want to proceed",
        "want to proceed?",
        "is this ok",
        "are you sure",
        "press enter to continue",
        "press any key to continue",
        "overwrite?",
        "approve this",
        "allow once",
        "allow always",
        "yes, allow",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dnf_and_cli_yes_no_prompts() {
        assert!(looks_like_prompt(
            b"Total download size: 12 M\nIs this ok [y/N]: "
        ));
        assert!(looks_like_prompt(b"Proceed with installation? [Y/n] "));
        assert!(looks_like_prompt(b"Continue? (y/n) "));
        assert!(looks_like_prompt(b"Overwrite file? [yes/no] "));
    }

    #[test]
    fn detects_sudo_and_ssh_password_prompts() {
        assert!(looks_like_prompt(b"[sudo] password for e: "));
        assert!(looks_like_prompt(
            b"Enter passphrase for key '/home/e/.ssh/id_ed25519': "
        ));
    }

    #[test]
    fn detects_agent_approval_prompts_with_ansi() {
        let tui = b"\x1b[1mDo you want to proceed?\x1b[0m\n  > 1. Yes, allow once\n    2. No\n\x1b[2mEsc to cancel\x1b[0m";
        assert!(looks_like_prompt(tui));
    }

    #[test]
    fn ignores_ordinary_shell_output() {
        assert!(!looks_like_prompt(b"root@dev:/opt/stashee-terminal# "));
        assert!(!looks_like_prompt(
            b"Compiling stashee v0.2.1\nFinished dev profile\n"
        ));
        assert!(!looks_like_prompt(b"Allowing connections on port 8080\n"));
    }
}
