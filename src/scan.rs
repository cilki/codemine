//! What the tail of a turn's log says about how the turn went. opencode exits
//! 0 even when the turn died on an error (missing auth, a provider refusing
//! the request mid-session), so its exit status settles almost nothing and
//! the log is the witness: it is scanned for opencode's error reports and the
//! agent's own task markers.
//!
//! opencode colors its output, so the tail has to be read through ANSI
//! escapes. That stripping — and the slice of closing lines the markers are
//! looked for in — happens once, in [`Verdict::read`], and every answer below
//! comes off that one copy.

/// What the turn's log says about how it went: the two things the log is the
/// only witness to, read together because they are read from one text.
pub struct Verdict {
    /// The agent reported real forge changes with a `TASK COMPLETED` marker;
    /// a turn that also exited cleanly is `Outcome::Completed`, the only
    /// outcome that counts toward the rate limit.
    pub completed: bool,
    /// The session ended on an opencode error report rather than on the
    /// agent's own marker, which it does while still exiting 0.
    pub died: bool,
}

/// How much of the tail counts as the agent's last word. A `TASK COMPLETED`
/// left further back than this — by a turn that reported and then ran on for
/// pages — is not how the session ended.
const CLOSING_LINES: usize = 50;

impl Verdict {
    /// Read the log tail once and answer both questions off it, rather
    /// than scanning it again wherever one of the answers is wanted.
    pub fn read(tail: &str) -> Verdict {
        let tail = strip_ansi(tail);
        // The markers and how the session ended are the agent's last word, so
        // they are looked for in the closing lines.
        let closing = last_lines(&tail, CLOSING_LINES);
        Verdict {
            completed: reported_completed(closing),
            died: died_on_error(closing),
        }
    }
}

/// The last `count` lines of `text`, counted the way `tail` counts them: a
/// trailing newline ends the last line rather than opening an empty one.
pub fn last_lines(text: &str, count: usize) -> &str {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    match trimmed.rmatch_indices('\n').nth(count.saturating_sub(1)) {
        Some((at, _)) => &text[at + 1..],
        None => text,
    }
}

/// Whether the session ended on an opencode error report instead of on the
/// agent's own sign-off.
///
/// opencode prints a report for every tool call that fails, and a turn is
/// full of calls the agent recovers from: a path that isn't there, a CLI
/// invoked with a flag it doesn't take, a command that exits nonzero on
/// purpose. So an error report says nothing on its own about how the turn
/// went — what tells a session that died from one that carried on is whether
/// the agent reached its closing marker afterwards. Reports and markers are
/// therefore read in order and the last one wins: an error with a marker
/// after it was recovered from, an error with nothing after it is what the
/// turn died of.
fn died_on_error(closing: &str) -> bool {
    let mut died = false;
    for line in closing.lines() {
        if is_marker(line) {
            died = false;
        } else if is_error_report(line) {
            died = true;
        }
    }
    died
}

/// Whether one line is an opencode error report: a line starting with
/// "Error:" or carrying a `"name": "<Something>Error"` JSON field.
fn is_error_report(line: &str) -> bool {
    line.starts_with("Error:") || has_error_name(line)
}

fn has_error_name(line: &str) -> bool {
    line.match_indices("\"name\": \"").any(|(at, prefix)| {
        let rest = &line[at + prefix.len()..];
        let name: &str = &rest[..rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len())];
        rest[name.len()..].starts_with('"') && name.ends_with("Error") && name.len() > "Error".len()
    })
}

/// The two markers the sweep command has the agent end its final message
/// with. One of them is the last thing a session that reached a conclusion of
/// its own printed, whichever conclusion that was.
const COMPLETED: &str = "TASK COMPLETED";
const SKIPPED: &str = "TASK SKIPPED";

/// Whether the agent reported real forge changes: a `TASK COMPLETED` marker
/// line. Only this marker counts as completed, so a turn that skipped, forgot
/// the marker, or died halfway can't eat into the rate limit.
fn reported_completed(closing: &str) -> bool {
    closing
        .lines()
        .any(|line| line.trim_start().starts_with(COMPLETED))
}

/// Whether one line is either marker — the agent signing off, having either
/// changed something or decided there was nothing to change.
fn is_marker(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(COMPLETED) || line.starts_with(SKIPPED)
}

/// The text with ANSI escape sequences removed: CSI (colors, cursor moves),
/// OSC (titles), and the two- and three-byte escapes.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameter and intermediate bytes, then one final byte.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: runs to a BEL or an `ESC \` terminator.
            Some(']') => loop {
                match chars.next() {
                    Some('\x1b') => {
                        chars.next();
                        break;
                    }
                    Some('\x07') | None => break,
                    Some(_) => {}
                }
            },
            // Charset designation carries one more byte.
            Some('(' | ')') => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_line_at_start_only() {
        assert!(died_on_error("some output\nError: unknown command\nmore"));
        assert!(!died_on_error("some output\n  Error: indented\nmore"));
        assert!(!died_on_error("an Error: mid-line mention"));
    }

    #[test]
    fn error_name_json() {
        assert!(died_on_error(r#"{"name": "AuthError", "data": {}}"#));
        assert!(!died_on_error(r#"{"name": "Error"}"#)); // no leading letters
        assert!(!died_on_error(r#"{"name": "AuthErrorFoo"}"#)); // not terminal
        assert!(!died_on_error(r#"{"name": "notanerror"}"#));
        assert!(!died_on_error(r#"{"label": "AuthError"}"#));
    }

    /// Errors and markers are weighed by position, because opencode reports a
    /// tool call that failed exactly the way it reports a session that died.
    /// A turn is full of the former — a path that isn't there, a flag a CLI
    /// doesn't take — and the agent carries on past them to its own sign-off,
    /// which is what settles how the turn went.
    #[test]
    fn the_last_of_the_error_and_the_marker_wins() {
        let recovered = "Error: NotFound: FileSystem.access (/w/gitea/me/rep)\n\
                         I'll try that another way.\n";
        assert!(died_on_error(recovered));
        assert!(!died_on_error(&format!("{recovered}TASK COMPLETED\n")));
        assert!(!died_on_error(&format!("{recovered}TASK SKIPPED\n")));
        // An error after the sign-off is the session dying on its way out,
        // which is a failure however the agent meant to end.
        assert!(died_on_error(&format!(
            "{recovered}TASK COMPLETED\nError: {{\"type\":\"api_error\"}}\n"
        )));
        // Several recovered calls in a row still end up recovered from.
        assert!(!died_on_error(&format!(
            "{recovered}{recovered}TASK SKIPPED\n"
        )));
        // The markers are read through opencode's styling, like everything
        // else here, and are allowed the indentation the renderer gives them.
        assert!(
            !Verdict::read(&format!(
                "{recovered}\x1b[0m  \x1b[1mTASK COMPLETED\x1b[0m — opened PR #5\n"
            ))
            .died
        );
    }

    #[test]
    fn completed_marker() {
        assert!(reported_completed("all done\nTASK COMPLETED\n"));
        assert!(reported_completed("TASK COMPLETED — opened PR #5\nmore"));
        assert!(!reported_completed(
            "the marker is TASK COMPLETED on its own line"
        ));
        // Skipping, or forgetting the marker entirely, is not completion.
        assert!(!reported_completed("TASK SKIPPED\n"));
        assert!(!reported_completed("opened a PR and wandered off\n"));
    }

    /// Every answer is read through opencode's styling, off the one stripped
    /// copy `Verdict::read` makes: an escape sequence around a marker must not
    /// hide it.
    #[test]
    fn markers_survive_ansi_styling() {
        assert!(Verdict::read("\x1b[0m \x1b[1mTASK COMPLETED\x1b[0m — opened PR #5\n").completed);
        assert!(Verdict::read("\x1b[91m\x1b[1mError:\x1b[0m the user rejected permission\n").died);
    }

    /// The agent's markers are its last word, so a `TASK COMPLETED` left far
    /// above the end — by a turn that reported and then ran on for pages — is
    /// not its answer.
    #[test]
    fn markers_are_read_at_the_end() {
        let filler = "filler\n".repeat(CLOSING_LINES + 10);

        let verdict = Verdict::read(&format!("TASK COMPLETED\n{filler}"));
        assert!(!verdict.completed, "a buried marker is not the answer");

        let verdict = Verdict::read(&format!("{filler}TASK COMPLETED\n"));
        assert!(verdict.completed);
        assert!(!verdict.died);

        let verdict = Verdict::read(&format!("{filler}Error: unknown command\n"));
        assert!(verdict.died);
        assert!(!verdict.completed);
    }

    #[test]
    fn last_lines_counts_like_tail() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a\nb\nc\n", 1), "c\n");
        assert_eq!(last_lines("a\nb", 50), "a\nb");
        assert_eq!(last_lines("", 50), "");
    }

    #[test]
    fn ansi_stripping() {
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(strip_ansi("\x1b[38;5;208morange\x1b[0m"), "orange");
        assert_eq!(
            strip_ansi("\x1b]0;title\x07left\x1b]2;t\x1b\\right"),
            "leftright"
        );
        assert_eq!(strip_ansi("a\x1b(Bb\x1b[2Kc\x1b"), "abc");
    }
}
