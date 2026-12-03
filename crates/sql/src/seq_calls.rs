//! `GET_NEXT_SEQUENCE_VALUE(SEQUENCE name)` and `GET_INTERNAL_SEQUENCE_STATE(SEQUENCE name)` in
//! GoogleSQL statements (#245).
//!
//! The shim's GoogleSQL catalog has neither function nor SEQUENCE arguments, so each call is
//! rewritten before analysis into an INT64 query parameter whose name says which function and
//! which sequence it is (`@__sbseqn_seq`), and the planner evaluates such a parameter by drawing
//! from the counter or reading it ([`spanbolt_storage::sequence`]). The parameter takes the call's
//! place, padded with spaces and keeping its line breaks, so the analyser's `[at line:column]`
//! locations are those of the original text.

use spanbolt_ddl::{Schema, SqlToken, sql_tokens};
use spanbolt_storage::Error;

/// The start of the marker parameters' names.
const PREFIX: &str = "__sbseq";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeqFn {
    /// `GET_NEXT_SEQUENCE_VALUE`.
    Next,
    /// `GET_INTERNAL_SEQUENCE_STATE`.
    State,
}

/// One rewritten call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    pub f: SeqFn,
    /// The sequence's name as written (path parts joined with `.`).
    pub name: String,
    /// Byte offset of the name in the original text.
    pub at: usize,
    /// Named with a string literal (a PostgreSQL database's `nextval('seq')`).
    pub string: bool,
}

pub(crate) struct Rewritten {
    pub sql: String,
    pub calls: Vec<Call>,
}

/// The marker parameter's name (without `@`) for a call of `f` on `name`. Names are compared
/// case-insensitively, so the marker spells them in lower case: letters and digits as they are,
/// `_` as `__`, `.` as `_d` and other bytes as `_x` and two hex digits.
pub(crate) fn marker(f: SeqFn, name: &str) -> String {
    let mut s = String::from(PREFIX);
    s.push(match f {
        SeqFn::Next => 'n',
        SeqFn::State => 's',
    });
    s.push('_');
    for b in name.bytes() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => s.push(b as char),
            b'A'..=b'Z' => s.push(b.to_ascii_lowercase() as char),
            b'_' => s.push_str("__"),
            b'.' => s.push_str("_d"),
            other => s.push_str(&format!("_x{other:02x}")),
        }
    }
    s
}

/// The call a marker parameter stands for.
pub(crate) fn parse_marker(param: &str) -> Option<(SeqFn, String)> {
    let rest = param.strip_prefix(PREFIX)?;
    let f = match rest.as_bytes().first()? {
        b'n' => SeqFn::Next,
        b's' => SeqFn::State,
        _ => return None,
    };
    let enc = rest[1..].strip_prefix('_')?.as_bytes();
    let mut out = Vec::with_capacity(enc.len());
    let mut i = 0;
    while i < enc.len() {
        if enc[i] != b'_' {
            out.push(enc[i]);
            i += 1;
            continue;
        }
        match enc.get(i + 1)? {
            b'_' => out.push(b'_'),
            b'd' => out.push(b'.'),
            b'x' => {
                let hex = std::str::from_utf8(enc.get(i + 2..i + 4)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            _ => return None,
        }
        i += 2;
    }
    Some((f, String::from_utf8(out).ok()?))
}

fn function(text: &str) -> Option<SeqFn> {
    if text.eq_ignore_ascii_case("GET_NEXT_SEQUENCE_VALUE") {
        Some(SeqFn::Next)
    } else if text.eq_ignore_ascii_case("GET_INTERNAL_SEQUENCE_STATE") {
        Some(SeqFn::State)
    } else {
        None
    }
}

/// Whether `sql` may call one of the functions (a cheap test before lexing).
fn mentions(sql: &str) -> bool {
    let has = |needle: &str| {
        sql.as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
    };
    has("_SEQUENCE_VALUE") || has("_SEQUENCE_STATE")
}

/// `sql` with its sequence calls replaced by marker parameters, or `None` when it has none (or
/// doesn't lex). With `strings`, a call may also name its sequence with a string literal
/// (`GET_NEXT_SEQUENCE_VALUE("seq")`): how a PostgreSQL database's translated `nextval('seq')`
/// reads.
pub(crate) fn rewrite(sql: &str, strings: bool) -> Option<Rewritten> {
    replace_calls(sql, strings, |c| format!("@{}", marker(c.f, &c.name)))
}

/// `sql` with its sequence calls replaced by `CAST(NULL AS INT64)`: what a view body is checked
/// as, since the analyser takes no parameters there.
pub(crate) fn as_null_ints(sql: &str, strings: bool) -> Option<Rewritten> {
    replace_calls(sql, strings, |_| "CAST(NULL AS INT64)".to_string())
}

/// The text of the plain string literal (no escapes) `rest` starts with.
fn string_literal(rest: &str) -> Option<&str> {
    let q = rest.chars().next().filter(|&c| c == '\'' || c == '"')?;
    let end = rest[1..].find(q)?;
    let body = &rest[1..1 + end];
    (!body.contains('\\')).then_some(body)
}

fn replace_calls(
    sql: &str,
    strings: bool,
    replacement: impl Fn(&Call) -> String,
) -> Option<Rewritten> {
    if !mentions(sql) {
        return None;
    }
    let toks = sql_tokens(sql)?;
    let ident = |j: usize| match toks.get(j) {
        Some((SqlToken::Ident { text, quoted }, at)) => Some((text.as_str(), *quoted, *at)),
        _ => None,
    };
    let sym = |j: usize, s: &str| matches!(toks.get(j), Some((SqlToken::Sym(x), _)) if *x == s);
    // (start, end, call), in text order.
    let mut found: Vec<(usize, usize, Call)> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let call = ident(i).and_then(|(text, quoted, start)| {
            let f = function(text).filter(|_| !quoted)?;
            // `x.GET_NEXT_SEQUENCE_VALUE(...)` is some other function.
            if i > 0 && sym(i - 1, ".") {
                return None;
            }
            if !sym(i + 1, "(") {
                return None;
            }
            if strings
                && let Some((SqlToken::Literal, lit)) = toks.get(i + 2)
                && let Some(name) = string_literal(&sql[*lit..])
                && let Some((SqlToken::Sym(")"), close)) = toks.get(i + 3)
            {
                return Some((
                    i + 3,
                    (
                        start,
                        close + 1,
                        Call {
                            f,
                            name: name.to_string(),
                            at: lit + 1,
                            string: true,
                        },
                    ),
                ));
            }
            let (kw, kw_quoted, _) = ident(i + 2)?;
            if kw_quoted || !kw.eq_ignore_ascii_case("SEQUENCE") {
                return None;
            }
            let mut j = i + 3;
            let at = ident(j)?.2;
            let mut parts = Vec::new();
            loop {
                let (part, _, _) = ident(j)?;
                parts.push(part.to_string());
                j += 1;
                if sym(j, ".") {
                    j += 1;
                } else {
                    break;
                }
            }
            let Some((SqlToken::Sym(")"), close)) = toks.get(j) else {
                return None;
            };
            Some((
                j,
                (
                    start,
                    close + 1,
                    Call {
                        f,
                        name: parts.join("."),
                        at,
                        string: false,
                    },
                ),
            ))
        });
        match call {
            Some((last, c)) => {
                found.push(c);
                i = last + 1;
            }
            None => i += 1,
        }
    }
    if found.is_empty() {
        return None;
    }
    let mut out = sql.as_bytes().to_vec();
    // From the end, so a marker longer than its call (a long name with many `_`) shifts nothing
    // still to be replaced.
    for (start, end, call) in found.iter().rev() {
        let m = replacement(call);
        let mut text: Vec<u8> = out[*start..*end]
            .iter()
            .map(|&b| if b == b'\n' { b'\n' } else { b' ' })
            .collect();
        let line = text.iter().position(|&b| b == b'\n').unwrap_or(text.len());
        if m.len() <= line {
            text[..m.len()].copy_from_slice(m.as_bytes());
        } else {
            text.splice(..m.len().min(line), m.bytes());
        }
        out.splice(*start..*end, text);
    }
    Some(Rewritten {
        sql: String::from_utf8(out).ok()?,
        calls: found.into_iter().map(|(_, _, c)| c).collect(),
    })
}

/// The `[at line:column]` of byte offset `at` in `sql`.
pub(crate) fn location(sql: &str, at: usize) -> (usize, usize) {
    let before = &sql.as_bytes()[..at.min(sql.len())];
    let line = 1 + before.iter().filter(|&&b| b == b'\n').count();
    let col = 1 + before.len()
        - before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
    (line, col)
}

/// The first call naming a sequence `schema` lacks, with the error the analyser gives for it
/// (`production`: Cloud Spanner's wording for a PostgreSQL database's string form).
pub(crate) fn missing(
    sql: &str,
    calls: &[Call],
    schema: &Schema,
    production: bool,
) -> Option<(usize, Error)> {
    calls.iter().find_map(|c| {
        if schema
            .sequences
            .contains_key(&spanbolt_storage::sequence::sequence_key(&c.name))
        {
            return None;
        }
        // PostgreSQL's DDL names no position.
        if c.string {
            return Some((
                c.at,
                Error::invalid_argument(not_found_message(&c.name, production)),
            ));
        }
        let (line, col) = location(sql, c.at);
        Some((
            c.at,
            Error::invalid_argument(format!("Sequence not found: {} [at {line}:{col}]", c.name)),
        ))
    })
}

/// A PostgreSQL database's error for a sequence name that names none: the emulator's, or Cloud
/// Spanner's with `production`.
pub(crate) fn not_found_message(name: &str, production: bool) -> String {
    if production {
        format!("Sequence {name} does not exist")
    } else {
        format!("Sequence not found: {name}")
    }
}

/// The byte offset in `sql` of an analyser error's `[at line:column]`.
pub(crate) fn error_offset(sql: &str, message: &str) -> Option<usize> {
    let i = message.rfind("[at ")?;
    let (pos, _) = message[i + 4..].split_once(']')?;
    let (line, col) = pos.split_once(':')?;
    let (line, col): (usize, usize) = (line.parse().ok()?, col.parse().ok()?);
    let start = if line <= 1 {
        0
    } else {
        sql.match_indices('\n').nth(line - 2)?.0 + 1
    };
    Some(start + col.saturating_sub(1))
}

/// The analyser's "Function not found" for one of the functions called without a `SEQUENCE`
/// argument (`GET_NEXT_SEQUENCE_VALUE('Seq')`): its function and location.
pub(crate) fn not_found(message: &str) -> Option<(SeqFn, &str)> {
    let rest = message.strip_prefix("Function not found: ")?;
    let name: &str = rest
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()?;
    let at = rest.rfind(" [at ").map_or("", |i| &rest[i..]);
    Some((function(name)?, at))
}

/// `sql` with the function name at byte offset `at` (`GET_NEXT_SEQUENCE_VALUE` or
/// `GET_INTERNAL_SEQUENCE_STATE`) replaced by `GENERATE_UUID`, which takes no arguments: the
/// analyser's error then names the argument types.
pub(crate) fn as_generate_uuid(sql: &str, at: usize) -> Option<String> {
    let name_len = sql[at..]
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    function(&sql[at..at + name_len])?;
    let mut out = String::with_capacity(sql.len());
    out.push_str(&sql[..at]);
    out.push_str("GENERATE_UUID");
    out.push_str(&" ".repeat(name_len.saturating_sub("GENERATE_UUID".len())));
    out.push_str(&sql[at + name_len..]);
    Some(out)
}

/// The argument types an analyser "No matching signature" error lists.
pub(crate) fn argument_types(message: &str) -> Option<String> {
    if let Some(i) = message.find("Argument types: ") {
        let rest = &message[i + "Argument types: ".len()..];
        return Some(rest.split('\n').next()?.trim().to_string());
    }
    let i = message.find("for argument types: ")?;
    let rest = &message[i + "for argument types: ".len()..];
    Some(rest.split(". Supported").next()?.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_round_trip() {
        for name in ["Seq", "sch.S", "a_b__c", "x-y"] {
            for f in [SeqFn::Next, SeqFn::State] {
                let m = marker(f, name);
                assert_eq!(
                    parse_marker(&m),
                    Some((f, name.to_ascii_lowercase())),
                    "{m}"
                );
            }
        }
        assert_eq!(parse_marker("__row"), None);
        assert_eq!(parse_marker("p"), None);
    }

    #[test]
    fn rewrite_keeps_positions() {
        let sql = "SELECT GET_NEXT_SEQUENCE_VALUE(SEQUENCE Seq) AS v, Nope";
        let r = rewrite(sql, false).expect("rewritten");
        assert_eq!(r.sql.len(), sql.len());
        assert!(r.sql.starts_with("SELECT @__sbseqn_seq "));
        assert_eq!(r.sql.find("Nope"), sql.find("Nope"));
        assert_eq!(
            r.calls,
            [Call {
                f: SeqFn::Next,
                name: "Seq".into(),
                at: 40,
                string: false,
            }]
        );
        assert_eq!(location(sql, 40), (1, 41));
    }

    #[test]
    fn rewrite_paths_comments_and_lines() {
        let sql = "SELECT GET_NEXT_SEQUENCE_VALUE( /* c */ SEQUENCE\n  sch . `S` ) AS v,\n get_internal_sequence_state(SEQUENCE T), 'GET_NEXT_SEQUENCE_VALUE(SEQUENCE Seq)'";
        let r = rewrite(sql, false).expect("rewritten");
        let names: Vec<_> = r.calls.iter().map(|c| (c.f, c.name.as_str())).collect();
        assert_eq!(names, [(SeqFn::Next, "sch.S"), (SeqFn::State, "T")]);
        assert_eq!(r.sql.matches('\n').count(), 2);
        assert!(r.sql.contains("'GET_NEXT_SEQUENCE_VALUE(SEQUENCE Seq)'"));
        assert_eq!(r.sql.find(" AS v"), sql.find(" AS v"));
        assert!(r.sql.contains("@__sbseqs_t"));
    }

    #[test]
    fn string_arguments_and_other_functions_stay() {
        assert!(rewrite("SELECT GET_NEXT_SEQUENCE_VALUE('Seq')", false).is_none());
        assert!(rewrite("SELECT x.GET_NEXT_SEQUENCE_VALUE(SEQUENCE s)", false).is_none());
        assert!(rewrite("SELECT 1", false).is_none());
    }

    #[test]
    fn string_arguments_with_strings() {
        let r = rewrite("GET_NEXT_SEQUENCE_VALUE(\"seq\") + 1", true).expect("rewritten");
        assert!(r.sql.starts_with("@__sbseqn_seq"));
        assert_eq!(
            r.calls,
            [Call {
                f: SeqFn::Next,
                name: "seq".into(),
                at: 25,
                string: true,
            }]
        );
        assert!(rewrite("GET_NEXT_SEQUENCE_VALUE(CONCAT('a', 'b'))", true).is_none());
    }

    #[test]
    fn error_offsets() {
        let sql = "SELECT 1,\n  x";
        assert_eq!(error_offset(sql, "Unrecognized name: x [at 2:3]"), Some(12));
        assert_eq!(
            not_found("Function not found: GET_NEXT_SEQUENCE_VALUE [at 1:8]"),
            Some((SeqFn::Next, " [at 1:8]"))
        );
        assert_eq!(
            as_generate_uuid("SELECT GET_NEXT_SEQUENCE_VALUE('a')", 7).as_deref(),
            Some("SELECT GENERATE_UUID          ('a')")
        );
        assert_eq!(
            argument_types(
                "No matching signature for function GENERATE_UUID\n  Argument types: STRING\n  Signature: GENERATE_UUID()"
            )
            .as_deref(),
            Some("STRING")
        );
    }
}
