//! The widget's row format, and the text protocol that carries it over the
//! daemon socket.
//!
//! One `_complete` reply is a list of lines: an optional history ghost row
//! (`\x1fghost\t<command>`), then one row per suggestion, and an exit code.
//! The CLI bridge prints the lines and exits with the code. The same lines
//! travel over the socket when zsh talks to the daemon directly
//! (`zsh/net/socket`, no process per keystroke), ended by
//! `\x1fend\t<seq>\t<code>`. Both paths render through [`complete_output`],
//! so the widget parses one format whichever way it asked.
//!
//! # Text requests
//!
//! A text request is one line of fields separated by `\x1f` (US), the verb
//! first. A field escapes `\` as `\\`, newline as `\n` and US as `\u`, so
//! it can carry any command. The daemon tells the two protocols apart by
//! the first field ([`is_text_request`]): a known verb is a text request,
//! anything else — JSON or garbage — takes the JSON path.
//!
//! | verb | fields | reply |
//! |---|---|---|
//! | `complete` | seq, line, cursor, cwd, prev, typed, flags | rows, then the end line |
//! | `predict` | seq, prev, cwd | ghost row if any, then the end line |
//! | `record` | command, expanded, cwd, exit, prev | none |
//!
//! `flags` holds `c` when the widget reads the shell-completion exit codes
//! (`--compsys`), and `h` when it wants only the head of a long list: the
//! first [`HEAD_ROWS`] rows, behind a `\x1fsize\t<rows>\t<display cells>\t
//! <description cells>\t<wide icon 0|1>` line that describes the whole list
//! ([`head_reply`]). The popup draws eight rows; building, sending and
//! measuring four hundred was most of an `aws ` keystroke. The widget asks
//! again without `h` when the selection moves past the head. A daemon that
//! does not know the flag sends every row and no size line, and the widget
//! measures them itself. `seq` is echoed on the end line, so a reply that arrives
//! after the widget gave up on it is recognised and skipped.

use crate::{Request, Response, Suggestion};

/// Field separator of a text request.
pub const US: char = '\x1f';

/// Collapse tab/newline/CR to a space and show every other unsafe char
/// as `?` ([`display_text`]). The row format is tab-separated with one
/// suggestion per line, so a stray tab or newline in ANY field (a
/// generator that echoes `git remote -v`'s `origin\t<url>`, a spec with
/// a multi-line description, …) shifts every field after it and tears the
/// popup box; a unit separator would forge the `\x1fend` / `\x1fghost`
/// lines, and an escape would reach the terminal when the widget prints
/// the row. Sanitising every field at the wire boundary makes the format
/// robust no matter what a generator returns.
pub fn wire_field(s: &str) -> String {
    display_text(s)
}

/// Whether `c` must never reach the widget, a terminal or the shell's
/// stdin as itself: a control character — C0 (ESC, BEL, NUL, the unit
/// separator the socket frames with), DEL, or C1 (the one-byte CSI
/// `U+009B`) — a line or paragraph separator, or a bidi control that
/// reorders what the user sees (`evil\u{202e}txt.exe`). Text holding one
/// is never inserted ([`is_safe_insertion`]).
pub fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// Whether `c` is invisible and only makes two names look alike (`main`
/// and `main\u{200b}`): the zero-width space, other scripts' format
/// chars, fillers, tags and the variation selectors that shape nothing a
/// terminal draws. Shown as `?` ([`display_text`]) but
/// still inserted — the name with it is the real name. ZWNJ, ZWJ and
/// VS15/VS16 are not here: emoji and Persian or Indic names need them.
pub fn is_disguising_char(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{2060}'..='\u{2064}'
            | '\u{206a}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0d}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
            | '\u{e0100}'..='\u{e01ef}'
    )
}

/// Printable ASCII only, so nothing here has a char to replace: true of
/// nearly every row, and a byte scan where the replacing walks chars.
fn is_plain(s: &str) -> bool {
    s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Text from outside — file names, spec fields, generator output,
/// history — made safe to show: tab, newline and CR become a space (the
/// row format), every other [`is_unsafe_char`] or [`is_disguising_char`]
/// becomes `?`, as `ls`
/// shows an unprintable name. Removing them instead would make two names
/// look alike.
pub fn display_text(s: &str) -> String {
    if is_plain(s) {
        return s.to_string();
    }
    s.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            c if is_unsafe_char(c) || is_disguising_char(c) => '?',
            c => c,
        })
        .collect()
}

/// A field the widget inserts as-is — a row's insertion, the ghost line:
/// only the row-format chars become a space and an [`is_unsafe_char`]
/// becomes `?` (a reply that went through [`sanitize_suggestions`] has
/// none). An [`is_disguising_char`] stays: it is part of the real name,
/// and `?` in its place would insert another one.
pub fn insertion_field(s: &str) -> String {
    if is_plain(s) {
        return s.to_string();
    }
    s.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            c if is_unsafe_char(c) => '?',
            c => c,
        })
        .collect()
}

/// Whether `s` may be put on a command line — inserted by the widget or
/// written to the shell's stdin by PTY mode. Text holding an
/// [`is_unsafe_char`] may not: a newline runs what follows it, an escape
/// drives the terminal, and a substituted spelling names another file.
pub fn is_safe_insertion(s: &str) -> bool {
    is_plain(s) || !s.chars().any(is_unsafe_char)
}

/// A reply's rows made safe for every client: a row whose insertion is
/// not [`is_safe_insertion`] is dropped, and the rest show their display,
/// description and icon through [`display_text`]. The daemon applies it
/// once, where both the JSON reply (PTY mode) and the text rows (the zsh
/// widget) are built.
pub fn sanitize_suggestions(items: Vec<Suggestion>) -> Vec<Suggestion> {
    let shown = |s: String| if is_plain(&s) { s } else { display_text(&s) };
    items
        .into_iter()
        .filter(|s| is_safe_insertion(&s.insertion))
        .map(|mut s| {
            s.display = shown(s.display);
            s.description = s.description.map(shown);
            s.icon = s.icon.map(shown);
            s
        })
        .collect()
}

/// Characters of a description that travel ([`wire_desc`]).
const DESC_CHARS: usize = 200;

/// The popup footer shows a single clamped line, so shipping a full
/// multi-hundred-char description (aws service blurbs run 500–2000 chars)
/// is pure IPC + zsh-scan overhead — with ~600 aws subcommands it turned
/// a `aws ` completion into a 376 KB response that the widget then
/// re-scanned on every keystroke. Collapse tabs/newlines (they'd corrupt
/// the tab-separated wire format) and cap the length; the widget clamps
/// to the box width anyway.
pub fn wire_desc(desc: &str) -> String {
    let cleaned = wire_field(desc);
    if cleaned.len() <= DESC_CHARS || cleaned.chars().count() <= DESC_CHARS {
        cleaned
    } else {
        let mut out: String = cleaned.chars().take(DESC_CHARS).collect();
        out.push('…');
        out
    }
}

/// One `_complete` row: insertion \t display \t description \t icon \t
/// replace. Icon is empty when None (the widget renders it as a prefix
/// glyph). Replace is `start,end` — the character span of the line the
/// row rewrites (a corrected command word) — and empty for the usual
/// "replace the token under the cursor".
pub fn wire_line(s: &Suggestion) -> String {
    let insertion = insertion_field(&s.insertion);
    let display = wire_field(&s.display);
    let desc = wire_desc(s.description.as_deref().unwrap_or(""));
    let icon = wire_field(s.icon.as_deref().unwrap_or(""));
    let replace = s
        .replace
        .map(|r| format!("{},{}", r.start, r.end))
        .unwrap_or_default();
    format!("{insertion}\t{display}\t{desc}\t{icon}\t{replace}")
}

/// The history ghost rides the row stream as its first line:
/// `\x1fghost\t<command>`, only for a widget that asked (it sets
/// `NERV_TYPED`, or talks over the socket). The unit separator never
/// starts a real row. An empty command means "the history has no match".
pub fn ghost_line(ghost: &str) -> String {
    format!("\x1fghost\t{}", insertion_field(ghost))
}

/// The `_complete` exit code for a reply that printed its rows.
///
/// - 4: the typed token already names one of the candidates. The widget
///   keeps the rows and preselects "run the line" instead of the first
///   longer name.
/// - 5: no hand-written spec covers the command, so the widget may ask
///   the shell's own completion (`__nerv_compsys_capture`).
/// - 6: both.
///
/// 5 and 6 only with `--compsys`: a shell still running a widget from
/// before the flag reads any unknown non-zero code as "daemon down".
pub fn complete_exit_code(token_complete: bool, unspecced: bool, compsys: bool) -> i32 {
    match (token_complete, unspecced && compsys) {
        (false, false) => 0,
        (true, false) => 4,
        (false, true) => 5,
        (true, true) => 6,
    }
}

/// Exit code of a spec-schema mismatch (E5): the daemon is up but its
/// spec cache is the wrong version. The widget shows a one-line hint.
pub const EXIT_SCHEMA_MISMATCH: i32 = 3;

/// Exit code of a still-loading empty reply: the spec parse or `--help`
/// derivation lands on a later keystroke. The widget shows its grey
/// one-line loading hint. An older widget reads any unknown non-zero
/// code as "daemon down" (same caveat as [`EXIT_SCHEMA_MISMATCH`]) —
/// transient while a new daemon meets an old widget after upgrading.
pub const EXIT_SPEC_LOADING: i32 = 7;

/// A rendered `_complete` reply.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CompleteOutput {
    pub lines: Vec<String>,
    pub code: i32,
    /// What the CLI prints on stderr (the E5 reason).
    pub stderr: Option<String>,
}

/// Render a completion reply the way the widget reads it. `ghost`: the
/// caller understands the ghost row.
pub fn complete_output(resp: Response, compsys: bool, ghost: bool) -> CompleteOutput {
    let mut out = CompleteOutput::default();
    if ghost {
        if let Response::Suggestions { ghost: Some(g), .. }
        | Response::Empty { ghost: Some(g), .. } = &resp
        {
            // An older daemon did not judge its ghost: one holding a
            // control char is "no match", not a substituted line.
            let g = if is_safe_insertion(g) { g.as_str() } else { "" };
            out.lines.push(ghost_line(g));
        }
    }
    out.code = match resp {
        Response::Suggestions {
            items,
            token_complete,
            unspecced,
            ..
        } => {
            // The daemon sanitises its reply, but this also renders one
            // from a daemon that predates that: drop unsafe insertions
            // here too rather than insert their `?` spelling.
            out.lines
                .extend(sanitize_suggestions(items).iter().map(wire_line));
            complete_exit_code(token_complete, unspecced, compsys)
        }
        Response::Empty {
            reason: Some(r), ..
        } if r.starts_with("spec schema mismatch") => {
            out.stderr = Some(format!("[nerv] {r}"));
            EXIT_SCHEMA_MISMATCH
        }
        // Still loading: no rows, but not a miss either. The code is
        // the widget's only side channel — the reason string itself
        // never crosses the wire, and no row field is added.
        // A command with no written spec keeps the shell's own completion
        // while its `--help` is read: that answer is ready now.
        Response::Empty {
            reason: Some(r),
            unspecced,
            ..
        } if crate::loading_kind(r.as_str()).is_some() && !(unspecced && compsys) => {
            EXIT_SPEC_LOADING
        }
        // No rows → no popup in zsh, unless the shell may answer.
        Response::Empty { unspecced, .. } => complete_exit_code(false, unspecced, compsys),
        _ => 0,
    };
    out
}

/// Rows a head-only reply carries: five popup screens, so the second
/// request comes only from someone paging through a long list.
pub const HEAD_ROWS: usize = 40;

/// Cut a reply to its first [`HEAD_ROWS`] rows and describe the whole of
/// it in a size line: how many rows there are, and the widths the widget
/// sizes its box by (__nerv_measure_items measures the same things).
///
/// The widget moves the row its ghost names to the top. That row comes
/// along whatever its place, as the last of the head. Without a ranked
/// ghost the widget looks one up itself and may name any row, so nothing
/// is cut then.
fn head_reply(typed: &str, resp: Response) -> (Response, Option<String>) {
    use unicode_width::UnicodeWidthStr;
    let Response::Suggestions {
        mut items,
        token_complete,
        unspecced,
        ghost: Some(ghost),
    } = resp
    else {
        return (resp, None);
    };
    let (mut disp, mut desc, mut wide) = (0, 0, false);
    for s in &items {
        disp = disp.max(s.display.width());
        let d = s.description.as_deref().unwrap_or("");
        // A path is shortened in the footer and never sets the width.
        if !d.starts_with(['/', '~']) {
            desc = desc.max(if d.len() <= DESC_CHARS {
                d.width()
            } else {
                wire_desc(d).width()
            });
        }
        wide |= s.icon.as_deref().is_some_and(|i| !i.is_ascii());
    }
    let size = format!(
        "{US}size\t{}\t{disp}\t{desc}\t{}",
        items.len(),
        u8::from(wide)
    );
    if items.len() > HEAD_ROWS {
        let rest = ghost.strip_prefix(typed).unwrap_or("");
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            let word = typed.len() - typed.rsplit(char::is_whitespace).next().unwrap_or("").len();
            let want = ghost[word..].split_whitespace().next().unwrap_or("");
            if let Some(at) = items.iter().position(|s| s.insertion == want) {
                if at >= HEAD_ROWS {
                    items.swap(at, HEAD_ROWS - 1);
                }
            }
        }
        items.truncate(HEAD_ROWS);
    }
    let resp = Response::Suggestions {
        items,
        token_complete,
        unspecced,
        ghost: Some(ghost),
    };
    (resp, Some(size))
}

/// The last line of a socket reply.
pub fn end_line(seq: &str, code: i32) -> String {
    format!("\x1fend\t{}\t{code}", wire_field(seq))
}

/// Escape one text-request field (see the module docs).
pub fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            US => out.push_str("\\u"),
            c => out.push(c),
        }
    }
    out
}

/// Inverse of [`escape_field`]. An unknown escape keeps its character.
pub fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('u') => out.push(US),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// A parsed text request.
#[derive(Debug, PartialEq, Eq)]
pub enum TextRequest {
    /// Reply with rows and an end line carrying `seq`.
    Complete {
        seq: String,
        request: Request,
        compsys: bool,
        head: bool,
    },
    /// Reply with the ghost row, if any, and an end line.
    Predict { seq: String, request: Request },
    /// Fire-and-forget: no reply at all.
    Record(Request),
}

impl TextRequest {
    /// The line as typed, which the ghost continues.
    fn typed(&self) -> &str {
        match self {
            Self::Complete {
                request: Request::Complete { line, typed, .. },
                ..
            } => typed.as_deref().unwrap_or(line),
            _ => "",
        }
    }
}

/// Whether `line` is a text request: its first field is a known verb.
/// Anything else — JSON, or garbage — stays on the JSON path, which
/// answers garbage with a JSON `Error`.
pub fn is_text_request(line: &str) -> bool {
    matches!(
        line.split(US).next(),
        Some("complete" | "predict" | "record")
    )
}

/// Parse one text request line (without its newline).
pub fn parse_text_request(line: &str) -> Result<TextRequest, String> {
    let fields: Vec<String> = line.split(US).map(unescape_field).collect();
    let field = |i: usize| fields.get(i).cloned().unwrap_or_default();
    let some = |s: String| (!s.is_empty()).then_some(s);
    match fields.first().map(String::as_str) {
        Some("complete") => {
            let cursor = field(3)
                .parse()
                .map_err(|e| format!("complete: bad cursor: {e}"))?;
            Ok(TextRequest::Complete {
                seq: field(1),
                request: Request::Complete {
                    line: field(2),
                    cursor,
                    cwd: some(field(4)),
                    prev: some(field(5)),
                    typed: some(field(6)),
                },
                compsys: field(7).contains('c'),
                head: field(7).contains('h'),
            })
        }
        Some("predict") => Ok(TextRequest::Predict {
            seq: field(1),
            request: Request::Predict {
                prev: field(2),
                cwd: field(3),
            },
        }),
        Some("record") => Ok(TextRequest::Record(Request::RecordCommand {
            command: field(1),
            expanded: field(2),
            cwd: field(3),
            exit: field(4)
                .parse()
                .map_err(|e| format!("record: bad exit: {e}"))?,
            prev: field(5),
        })),
        Some(other) => Err(format!("unknown text verb {other:?}")),
        None => Err("empty text request".to_string()),
    }
}

/// The reply to a text request the daemon could not serve — one that
/// did not parse, or one over the request size cap. It still echoes the
/// request's seq, read from the line's head, so the widget stops waiting
/// at once instead of running out its read bound. A `record` gets no
/// reply at all: nobody reads one, and an unread line would sit in front
/// of the next reply.
pub fn text_error_reply(head: &str) -> Vec<String> {
    let mut fields = head.split(US);
    if fields.next() == Some("record") {
        return Vec::new();
    }
    vec![end_line(&unescape_field(fields.next().unwrap_or("")), 1)]
}

/// Render the reply to a text request: the lines to write, ending with
/// the end line, or nothing for a fire-and-forget verb.
pub fn text_reply(req: &TextRequest, resp: Response) -> Vec<String> {
    match req {
        TextRequest::Complete {
            seq, compsys, head, ..
        } => {
            let (resp, size) = if *head {
                head_reply(req.typed(), resp)
            } else {
                (resp, None)
            };
            let out = complete_output(resp, *compsys, true);
            let mut lines = out.lines;
            if let Some(size) = size {
                // Behind the ghost line, in front of the rows.
                let at = usize::from(lines.first().is_some_and(|l| l.starts_with(US)));
                lines.insert(at, size);
            }
            lines.push(end_line(seq, out.code));
            lines
        }
        TextRequest::Predict { seq, .. } => {
            let mut lines = Vec::new();
            let code = match resp {
                Response::Empty { ghost, .. } => {
                    if let Some(g) = ghost.filter(|g| !g.is_empty()) {
                        lines.push(ghost_line(&g));
                    }
                    0
                }
                _ => 1,
            };
            lines.push(end_line(seq, code));
            lines
        }
        TextRequest::Record(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReplaceSpan;

    /// Exit codes are the widget's only side channel. Without `--compsys`
    /// an unspecced reply must look exactly as it did before the flag
    /// existed: a shell still running an older widget reads any other
    /// non-zero code as "daemon not running".
    #[test]
    fn complete_exit_code_reports_unspecced_only_when_asked() {
        assert_eq!(complete_exit_code(false, false, true), 0);
        assert_eq!(complete_exit_code(true, false, true), 4);
        assert_eq!(complete_exit_code(false, true, true), 5);
        assert_eq!(complete_exit_code(true, true, true), 6);
        assert_eq!(complete_exit_code(false, true, false), 0);
        assert_eq!(complete_exit_code(true, true, false), 4);
    }

    /// The widget splits rows on tabs, so the field order is a contract:
    /// a plain row keeps its first four fields byte-for-byte and gains an
    /// empty fifth; a correction carries its span there.
    #[test]
    fn wire_line_carries_the_replace_span_as_a_fifth_field() {
        let plain = Suggestion {
            insertion: "checkout".into(),
            display: "checkout".into(),
            description: Some("Switch branches".into()),
            ..Suggestion::default()
        };
        assert_eq!(wire_line(&plain), "checkout\tcheckout\tSwitch branches\t\t");
        let fix = Suggestion {
            insertion: "zeph".into(),
            display: "zeph".into(),
            description: Some("did you mean".into()),
            replace: Some(ReplaceSpan { start: 5, end: 9 }),
            ..Suggestion::default()
        };
        assert_eq!(wire_line(&fix), "zeph\tzeph\tdid you mean\t\t5,9");
    }

    #[test]
    fn ghost_line_is_one_marked_row() {
        assert_eq!(ghost_line("git status"), "\x1fghost\tgit status");
        assert_eq!(ghost_line(""), "\x1fghost\t");
        assert!(!ghost_line("a\tb\nc").contains('\n'));
    }

    #[test]
    fn fields_round_trip_any_text() {
        for s in [
            "plain",
            "a\\b",
            "multi\nline",
            "with\x1fus",
            "\\n literal",
            "",
            "한글",
        ] {
            let e = escape_field(s);
            assert!(!e.contains('\n') && !e.contains(US), "{e:?}");
            assert_eq!(unescape_field(&e), s);
        }
    }

    fn text(fields: &[&str]) -> String {
        fields
            .iter()
            .map(|f| escape_field(f))
            .collect::<Vec<_>>()
            .join("\x1f")
    }

    #[test]
    fn parses_the_three_verbs() {
        let req = parse_text_request(&text(&[
            "complete",
            "7",
            "git ch",
            "6",
            "/r",
            "git add .",
            "g ch",
            "c",
        ]))
        .unwrap();
        assert_eq!(
            req,
            TextRequest::Complete {
                seq: "7".into(),
                request: Request::Complete {
                    line: "git ch".into(),
                    cursor: 6,
                    cwd: Some("/r".into()),
                    prev: Some("git add .".into()),
                    typed: Some("g ch".into()),
                },
                compsys: true,
                head: false,
            }
        );
        let bare =
            parse_text_request(&text(&["complete", "1", "ls", "2", "", "", "", ""])).unwrap();
        assert!(matches!(
            bare,
            TextRequest::Complete {
                compsys: false,
                head: false,
                request: Request::Complete {
                    cwd: None,
                    prev: None,
                    typed: None,
                    ..
                },
                ..
            }
        ));
        let rec =
            parse_text_request(&text(&["record", "for f\nin x", "", "/r", "1", "ls"])).unwrap();
        assert_eq!(
            rec,
            TextRequest::Record(Request::RecordCommand {
                command: "for f\nin x".into(),
                expanded: String::new(),
                cwd: "/r".into(),
                exit: 1,
                prev: "ls".into(),
            })
        );
        assert!(matches!(
            parse_text_request(&text(&["predict", "3", "git add .", "/r"])).unwrap(),
            TextRequest::Predict { .. }
        ));
        assert!(parse_text_request("bogus").is_err());
        assert!(is_text_request("complete\x1f1"));
        assert!(!is_text_request("{\"method\":\"ping\"}"));
        assert!(!is_text_request("this is not json at all"));
        // A verb must be the whole first field.
        assert!(!is_text_request("completely wrong"));
        assert!(parse_text_request(&text(&["complete", "1", "ls", "x"])).is_err());
    }

    #[test]
    fn a_failed_text_request_still_ends_with_its_seq() {
        assert_eq!(
            text_error_reply(&text(&["complete", "7", "ls", "x"])),
            ["\x1fend\t7\t1".to_string()]
        );
        // Only the head of an oversized line is kept; the seq is in it.
        assert_eq!(
            text_error_reply("predict\x1f12\x1fgit add"),
            ["\x1fend\t12\t1".to_string()]
        );
        assert!(text_error_reply(&text(&["record", "ls", "", "/", "x"])).is_empty());
    }

    #[test]
    fn text_reply_ends_with_the_seq_and_the_exit_code() {
        let req =
            parse_text_request(&text(&["complete", "42", "git ", "4", "", "", "", "c"])).unwrap();
        let resp = Response::Suggestions {
            items: vec![Suggestion {
                insertion: "status".into(),
                display: "status".into(),
                ..Suggestion::default()
            }],
            token_complete: false,
            unspecced: true,
            ghost: Some("git status".into()),
        };
        assert_eq!(
            text_reply(&req, resp),
            [
                "\x1fghost\tgit status".to_string(),
                "status\tstatus\t\t\t".to_string(),
                "\x1fend\t42\t5".to_string(),
            ]
        );
        let rec = parse_text_request(&text(&["record", "ls", "", "/", "0", ""])).unwrap();
        assert!(text_reply(&rec, Response::empty("recorded")).is_empty());
    }

    fn rows(n: usize, ghost: Option<&str>) -> Response {
        Response::Suggestions {
            items: (1..=n)
                .map(|i| Suggestion {
                    insertion: format!("sub-{i}"),
                    display: format!("sub-{i}"),
                    description: Some(if i == n { "가나다" } else { "/a/long/path" }.into()),
                    ..Suggestion::default()
                })
                .collect(),
            token_complete: false,
            unspecced: false,
            ghost: ghost.map(Into::into),
        }
    }

    fn head_lines(resp: Response) -> Vec<String> {
        let req = parse_text_request(&text(&[
            "complete", "1", "big s", "5", "", "", "big s", "ch",
        ]));
        text_reply(&req.unwrap(), resp)
    }

    /// The size line describes the rows that were cut too: the widest
    /// name and description here are on the last row.
    #[test]
    fn a_head_reply_cuts_long_lists_and_measures_all_of_them() {
        let lines = head_lines(rows(120, Some("")));
        assert_eq!(lines[1], "\x1fsize\t120\t7\t6\t0");
        assert_eq!(lines.len(), 2 + HEAD_ROWS + 1);
        assert!(lines[2].starts_with("sub-1\t"));
        let short = head_lines(rows(3, Some("")));
        assert_eq!(short.len(), 2 + 3 + 1);
        assert_eq!(short[1], "\x1fsize\t3\t5\t6\t0");
    }

    /// The widget puts the row the ghost names first, so a cut must not
    /// lose it; and without a ranked ghost the widget may name any row.
    #[test]
    fn a_head_reply_keeps_the_row_the_ghost_names() {
        let lines = head_lines(rows(120, Some("big sub-99 --now")));
        assert!(lines.iter().any(|l| l.starts_with("sub-99\t")));
        assert_eq!(lines.len(), 2 + HEAD_ROWS + 1);
        // The rows in front of it keep their places.
        assert!(lines[HEAD_ROWS].starts_with("sub-39\t"));
        let uncut = head_lines(rows(120, None));
        assert_eq!(uncut.len(), 120 + 1, "no size line, every row");
    }

    #[test]
    fn complete_output_matches_the_cli_contract() {
        let e5 = complete_output(
            Response::Empty {
                reason: Some("spec schema mismatch — x".into()),
                unspecced: false,
                ghost: None,
            },
            true,
            true,
        );
        assert_eq!(e5.code, EXIT_SCHEMA_MISMATCH);
        assert!(e5.lines.is_empty());
        assert!(
            e5.stderr
                .unwrap()
                .starts_with("[nerv] spec schema mismatch")
        );
        // A widget that did not ask never sees the ghost row.
        let no_ghost = complete_output(
            Response::Empty {
                reason: None,
                unspecced: false,
                ghost: Some("git status".into()),
            },
            false,
            false,
        );
        assert!(no_ghost.lines.is_empty());
    }

    /// M2: a still-loading empty exits with the loading code so the
    /// widget can show its one-line hint; a settled miss stays 0.
    #[test]
    fn loading_empty_exits_with_the_loading_code() {
        let loading = complete_output(
            Response::Empty {
                reason: Some(format!("{}spec", crate::LOADING_REASON_PREFIX)),
                unspecced: false,
                ghost: None,
            },
            true,
            true,
        );
        assert_eq!(loading.code, EXIT_SPEC_LOADING);
        assert!(loading.lines.is_empty());
        assert!(loading.stderr.is_none());
        let settled = complete_output(
            Response::Empty {
                reason: Some(format!("{}aws", crate::NO_SPEC_REASON_PREFIX)),
                unspecced: false,
                ghost: None,
            },
            true,
            true,
        );
        assert_eq!(settled.code, 0);
        // No written spec, and the widget can ask the shell: it does,
        // rather than wait on `--help` with nothing on screen.
        let derived = |compsys| {
            complete_output(
                Response::Empty {
                    reason: Some(format!("{}derived", crate::LOADING_REASON_PREFIX)),
                    unspecced: true,
                    ghost: None,
                },
                compsys,
                true,
            )
            .code
        };
        assert_eq!(derived(true), 5);
        assert_eq!(derived(false), EXIT_SPEC_LOADING);
    }

    /// Slice 01 (security A, items 8–10): a text field never carries a
    /// terminal control, a bidi override or the unit separator to the
    /// widget — each becomes `?`, as `ls` shows them. Tab, newline and
    /// CR still collapse to a space.
    #[test]
    fn sanitize_wire_field_neutralizes_controls() {
        assert_eq!(
            wire_field("a\x1b]0;pwn\x07b\x1fend\u{9b}c\u{202e}d\0e\x7f"),
            "a?]0;pwn?b?end?c?d?e?"
        );
        assert_eq!(wire_field("a\tb\nc\rd"), "a b c d");
        // A forged end line cannot start a row.
        let row = wire_line(&Suggestion {
            insertion: "\x1fend".into(),
            display: "\x1fghost".into(),
            ..Suggestion::default()
        });
        assert!(!row.contains('\x1f'), "{row:?}");
    }

    /// Invisible format and separator chars show as `?` too, so two
    /// names never look alike.
    #[test]
    fn sanitize_wire_field_neutralizes_invisible_chars() {
        assert_eq!(
            wire_field("main\u{200b}|\u{feff}a\u{2028}b\u{ad}c\u{e0041}d\u{3164}e"),
            "main?|?a?b?c?d?e"
        );
    }

    /// A reply from a daemon that predates the boundary is still
    /// rendered safe: its unsafe rows dropped, its unsafe ghost no match.
    #[test]
    fn sanitize_complete_output_judges_an_old_reply() {
        let row = |s: &str| Suggestion {
            insertion: s.into(),
            display: s.into(),
            ..Suggestion::default()
        };
        let out = complete_output(
            Response::Suggestions {
                items: vec![row("safe"), row("w\nid")],
                token_complete: false,
                unspecced: false,
                ghost: Some("echo \x1b]0;x\x07".into()),
            },
            false,
            true,
        );
        assert_eq!(out.lines, ["\x1fghost\t", "safe\tsafe\t\t\t"]);
    }

    /// Names that need a joiner or a variation selector are real names:
    /// shown as they are and still inserted. A disguising char is shown
    /// as `?` but the name with it is still inserted.
    #[test]
    fn sanitize_keeps_names_that_need_joiners() {
        for name in [
            "\u{2764}\u{fe0f}x.md",
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
            "\u{1f468}\u{200d}\u{1f4bb}",
        ] {
            assert_eq!(wire_field(name), name);
            assert!(is_safe_insertion(name), "{name:?}");
        }
        assert!(is_safe_insertion("main\u{200b}"));
        assert!(!is_safe_insertion("evil\u{202e}txt.exe"));
        let kept = sanitize_suggestions(vec![Suggestion {
            insertion: "main\u{200b}".into(),
            display: "main\u{200b}".into(),
            ..Suggestion::default()
        }]);
        assert_eq!(kept.len(), 1, "the real name is still offered");
        assert_eq!(kept[0].display, "main?");
        // The widget inserts the real name; only the shown label is `?`.
        assert_eq!(wire_line(&kept[0]), "main\u{200b}\tmain?\t\t\t");
        assert_eq!(ghost_line("echo a\u{200b}"), "\x1fghost\techo a\u{200b}");
    }

    /// Ordinary text passes untouched: Hangul, emoji icons, punctuation.
    #[test]
    fn sanitize_wire_field_keeps_ordinary_text() {
        for s in [
            "한글 파일.txt",
            "📁",
            "--flag=value",
            "s3://bucket/dir/",
            "→ /usr/bin",
        ] {
            assert_eq!(wire_field(s), s);
        }
    }
}
