//! PostgreSQL's `jsonb` (PostgreSQL-dialect databases), normalised as the emulator's
//! `ParseJsonb` (spanner_pg `datatypes/common/jsonb`) does: an RFC 8259 document; object keys
//! sorted by length, then bytewise, the last of duplicate keys kept; numbers printed by
//! PostgreSQL's `numeric_out` (`1.50` stays `1.50`, `1e2` is `100`) with at most 4932 digits
//! before the point; `", "` and `": "` separators; strings with only `"`, `\` and control
//! characters escaped. `\u0000` is refused, as PostgreSQL's text can't hold it.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

use crate::pg_numeric::PgNumeric;

/// Spanner's limit on digits before the point in a jsonb number.
pub const MAX_WHOLE_DIGITS: usize = 4932;
/// Deeper documents are refused rather than recursed into.
const MAX_DEPTH: usize = 1000;

/// Why text is not jsonb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Syntax,
    /// `\u0000` in a string or key.
    NulCharacter,
    /// A number beyond `long double`, which nlohmann parses numbers into: its text.
    NumberOverflow(String),
    /// A number with more than [`MAX_WHOLE_DIGITS`] digits before the point: its text.
    NumberTooLarge(String),
}

/// The leading digits of `LDBL_MAX` (x86's 80-bit `long double`, 4933 whole digits).
const LDBL_MAX_DIGITS: &str = "118973149535723176502";

/// The normalised text of a jsonb document.
pub fn normalize(s: &str) -> Result<String, ParseError> {
    let v = parse(s)?;
    let mut out = String::with_capacity(s.len());
    v.print(&mut out);
    Ok(out)
}

fn parse(s: &str) -> Result<Node, ParseError> {
    let mut p = Parser {
        b: s.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(ParseError::Syntax);
    }
    Ok(v)
}

/// What a jsonb that `jsonb_array_elements` can't unpack holds instead of an array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAnArray {
    Object,
    Scalar,
    /// Not jsonb text at all.
    Invalid,
}

/// The elements of a jsonb array, each as normalised text.
pub fn array_elements(s: &str) -> Result<Vec<String>, NotAnArray> {
    match parse(s) {
        Ok(Node::Array(items)) => Ok(items.iter().map(Node::text).collect()),
        Ok(Node::Object(_)) => Err(NotAnArray::Object),
        Ok(_) => Err(NotAnArray::Scalar),
        Err(_) => Err(NotAnArray::Invalid),
    }
}

/// PostgreSQL's `jsonb_get_element` (`utils/adt/jsonfuncs.c`), behind `#>` / `jsonb_extract_path`
/// (`as_text` false: the element's normalised text) and `#>>` / `jsonb_extract_path_text` (`as_text`
/// true: a string element unquoted, a JSON null as SQL NULL). Each step is an object key, or in an
/// array an index as `strtol` reads it (leading whitespace and a sign allowed, nothing after it,
/// within `int`), negative counting from the end. A missing key or element, a step into a scalar
/// or a bad index is NULL (`None`); an empty path is the whole document. Cloud Spanner answers
/// the same (`conformance/cases/pg/jsonb_path.case`).
pub fn extract_path(doc: &str, path: &[&str], as_text: bool) -> Option<String> {
    let root = parse(doc).ok()?;
    let mut node = &root;
    for step in path {
        node = match node {
            Node::Object(members) => members.get(&Key((*step).to_owned()))?,
            Node::Array(items) => {
                let i = array_index(step)?;
                let len = i64::try_from(items.len()).ok()?;
                let i = if i < 0 { len + i } else { i };
                items.get(usize::try_from(i).ok()?)?
            }
            _ => return None,
        };
    }
    match node {
        Node::String(s) if as_text => Some(s.clone()),
        Node::Null if as_text => None,
        n => Some(n.text()),
    }
}

/// An array index as PostgreSQL's `strtoint` reads it, or `None` where `jsonb_get_element` gives
/// up: no digits, anything after them, beyond `int`, or `INT_MIN` (which it can't negate).
fn array_index(step: &str) -> Option<i64> {
    let s = step.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let magnitude: i64 = digits
        .trim_start_matches('0')
        .parse()
        .ok()
        .or_else(|| digits.bytes().all(|b| b == b'0').then_some(0))?;
    let i = if negative { -magnitude } else { magnitude };
    (i > i64::from(i32::MIN) && i <= i64::from(i32::MAX)).then_some(i)
}

/// PostgreSQL's `jsonb || jsonb`: two objects merge, the right one's value winning a shared key;
/// anything else is the elements of both, left first, an object or a scalar counting as a
/// one-element array.
pub fn concat(left: &str, right: &str) -> Result<String, ParseError> {
    let node = match (parse(left)?, parse(right)?) {
        (Node::Object(mut l), Node::Object(r)) => {
            l.extend(r);
            Node::Object(l)
        }
        (l, r) => {
            let mut items = l.into_items();
            items.extend(r.into_items());
            Node::Array(items)
        }
    };
    Ok(node.text())
}

/// PostgreSQL's `jsonb_cmp` (`compareJsonbContainers`, `utils/adt/jsonb_util.c`) over two
/// normalised documents, the order Cloud Spanner sorts and compares jsonb by. Kinds order
/// null < string < number < boolean < array < object; arrays then compare by length and objects
/// by number of pairs, then element by element (objects key, value, key, ... in storage order:
/// shorter keys first). Strings compare bytewise, numbers by value (`1.0` equals `1`). A
/// top-level scalar is a one-element "raw scalar" array to PostgreSQL: it sorts below any
/// non-empty array but above an empty one, so `[]` sorts before `null`.
pub fn cmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    match (parse(a).ok(), parse(b).ok()) {
        (Some(x), Some(y)) => cmp_top(&x, &y),
        _ => a.cmp(b),
    }
}

/// Hashes a normalised document consistently with [`cmp`]: documents that compare equal hash
/// alike (`1.0` and `1`).
pub fn hash_value<H: Hasher>(s: &str, h: &mut H) {
    match parse(s).ok() {
        Some(n) => n.hash_value(h),
        None => s.hash(h),
    }
}

fn cmp_top(a: &Node, b: &Node) -> Ordering {
    match (a.is_scalar(), b.is_scalar()) {
        // A raw scalar has one element: above `[]`, below other arrays (and objects).
        (true, false) => match b {
            Node::Array(items) if items.is_empty() => Ordering::Greater,
            _ => Ordering::Less,
        },
        (false, true) => cmp_top(b, a).reverse(),
        _ => a.cmp_node(b),
    }
}

enum Node {
    Null,
    Bool(bool),
    /// Normalised number text.
    Number(String),
    String(String),
    Array(Vec<Node>),
    Object(BTreeMap<Key, Node>),
}

/// An object key in PostgreSQL's jsonb order: shorter first, then bytewise.
#[derive(PartialEq, Eq)]
struct Key(String);

impl Ord for Key {
    fn cmp(&self, other: &Key) -> std::cmp::Ordering {
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.as_bytes().cmp(other.0.as_bytes()))
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Key) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Node {
    fn is_scalar(&self) -> bool {
        !matches!(self, Node::Array(_) | Node::Object(_))
    }

    /// PostgreSQL's `JsonbValue` type order: jbvNull, jbvString, jbvNumeric, jbvBool, then
    /// jbvArray and jbvObject.
    fn rank(&self) -> u8 {
        match self {
            Node::Null => 0,
            Node::String(_) => 1,
            Node::Number(_) => 2,
            Node::Bool(_) => 3,
            Node::Array(_) => 4,
            Node::Object(_) => 5,
        }
    }

    fn cmp_node(&self, other: &Node) -> Ordering {
        match (self, other) {
            (Node::Null, Node::Null) => Ordering::Equal,
            (Node::String(x), Node::String(y)) => x.as_bytes().cmp(y.as_bytes()),
            (Node::Number(x), Node::Number(y)) => number(x).cmp_value(&number(y)),
            (Node::Bool(x), Node::Bool(y)) => x.cmp(y),
            (Node::Array(x), Node::Array(y)) => x.len().cmp(&y.len()).then_with(|| {
                x.iter()
                    .zip(y)
                    .map(|(p, q)| p.cmp_node(q))
                    .find(|o| o.is_ne())
                    .unwrap_or(Ordering::Equal)
            }),
            (Node::Object(x), Node::Object(y)) => x.len().cmp(&y.len()).then_with(|| {
                x.iter()
                    .zip(y)
                    .map(|((ka, va), (kb, vb))| {
                        ka.0.as_bytes()
                            .cmp(kb.0.as_bytes())
                            .then_with(|| va.cmp_node(vb))
                    })
                    .find(|o| o.is_ne())
                    .unwrap_or(Ordering::Equal)
            }),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    fn hash_value<H: Hasher>(&self, h: &mut H) {
        self.rank().hash(h);
        match self {
            Node::Null => {}
            Node::Bool(b) => b.hash(h),
            Node::Number(n) => number(n).hash_value(h),
            Node::String(s) => s.hash(h),
            Node::Array(items) => {
                items.len().hash(h);
                for v in items {
                    v.hash_value(h);
                }
            }
            Node::Object(members) => {
                members.len().hash(h);
                for (k, v) in members {
                    k.0.hash(h);
                    v.hash_value(h);
                }
            }
        }
    }

    fn text(&self) -> String {
        let mut out = String::new();
        self.print(&mut out);
        out
    }

    fn into_items(self) -> Vec<Node> {
        match self {
            Node::Array(items) => items,
            other => vec![other],
        }
    }

    fn print(&self, out: &mut String) {
        match self {
            Node::Null => out.push_str("null"),
            Node::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Node::Number(n) => out.push_str(n),
            Node::String(s) => print_string(s, out),
            Node::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.print(out);
                }
                out.push(']');
            }
            Node::Object(members) => {
                out.push('{');
                for (i, (k, v)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    print_string(&k.0, out);
                    out.push_str(": ");
                    v.print(out);
                }
                out.push('}');
            }
        }
    }
}

fn number(text: &str) -> PgNumeric {
    PgNumeric::from_normalized(text.into())
}

/// nlohmann's `dump` without `ensure_ascii`.
pub fn print_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> u8 {
        self.b.get(self.i).copied().unwrap_or(0)
    }

    fn ws(&mut self) {
        while matches!(self.peek(), b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn lit(&mut self, word: &str, node: Node) -> Result<Node, ParseError> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(node)
        } else {
            Err(ParseError::Syntax)
        }
    }

    fn value(&mut self, depth: usize) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(ParseError::Syntax);
        }
        match self.peek() {
            b'n' => self.lit("null", Node::Null),
            b't' => self.lit("true", Node::Bool(true)),
            b'f' => self.lit("false", Node::Bool(false)),
            b'"' => Ok(Node::String(self.string()?)),
            b'-' | b'0'..=b'9' => self.number(),
            b'[' => {
                self.i += 1;
                self.ws();
                let mut items = Vec::new();
                if self.peek() == b']' {
                    self.i += 1;
                    return Ok(Node::Array(items));
                }
                loop {
                    self.ws();
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    match self.peek() {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Ok(Node::Array(items));
                        }
                        _ => return Err(ParseError::Syntax),
                    }
                }
            }
            b'{' => {
                self.i += 1;
                self.ws();
                let mut members = BTreeMap::new();
                if self.peek() == b'}' {
                    self.i += 1;
                    return Ok(Node::Object(members));
                }
                loop {
                    self.ws();
                    if self.peek() != b'"' {
                        return Err(ParseError::Syntax);
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.peek() != b':' {
                        return Err(ParseError::Syntax);
                    }
                    self.i += 1;
                    self.ws();
                    let v = self.value(depth + 1)?;
                    // The last of duplicate keys wins.
                    members.insert(Key(k), v);
                    self.ws();
                    match self.peek() {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Ok(Node::Object(members));
                        }
                        _ => return Err(ParseError::Syntax),
                    }
                }
            }
            _ => Err(ParseError::Syntax),
        }
    }

    fn number(&mut self) -> Result<Node, ParseError> {
        let start = self.i;
        if self.peek() == b'-' {
            self.i += 1;
        }
        match self.peek() {
            b'0' => self.i += 1,
            b'1'..=b'9' => {
                while self.peek().is_ascii_digit() {
                    self.i += 1;
                }
            }
            _ => return Err(ParseError::Syntax),
        }
        let mut integer = true;
        if self.peek() == b'.' {
            integer = false;
            self.i += 1;
            if !self.peek().is_ascii_digit() {
                return Err(ParseError::Syntax);
            }
            while self.peek().is_ascii_digit() {
                self.i += 1;
            }
        }
        if matches!(self.peek(), b'e' | b'E') {
            integer = false;
            self.i += 1;
            if matches!(self.peek(), b'+' | b'-') {
                self.i += 1;
            }
            if !self.peek().is_ascii_digit() {
                return Err(ParseError::Syntax);
            }
            while self.peek().is_ascii_digit() {
                self.i += 1;
            }
        }
        // ASCII only, so this slice is on char boundaries.
        let text = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| ParseError::Syntax)?;
        // nlohmann keeps an integer that fits in int64/uint64 as an integer (`-0` is 0); others
        // go through PostgreSQL's numeric.
        if integer {
            if let Ok(v) = text.parse::<i64>() {
                return Ok(Node::Number(v.to_string()));
            }
            if let Ok(v) = text.parse::<u64>() {
                return Ok(Node::Number(v.to_string()));
            }
        }
        let n = PgNumeric::parse(text).map_err(|_| ParseError::NumberOverflow(text.to_string()))?;
        let s = n.as_str();
        let whole = s.trim_start_matches('-').split('.').next().unwrap_or("");
        let past_ldbl = |w: &str| {
            w.len() > MAX_WHOLE_DIGITS + 1
                || (w.len() == MAX_WHOLE_DIGITS + 1
                    && w[..LDBL_MAX_DIGITS.len()] > *LDBL_MAX_DIGITS)
        };
        if past_ldbl(whole) {
            return Err(ParseError::NumberOverflow(text.to_string()));
        }
        if whole.len() > MAX_WHOLE_DIGITS {
            return Err(ParseError::NumberTooLarge(text.to_string()));
        }
        Ok(Node::Number(s.to_string()))
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let h = self.b.get(self.i..self.i + 4).ok_or(ParseError::Syntax)?;
        let h = std::str::from_utf8(h).map_err(|_| ParseError::Syntax)?;
        if !h.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(ParseError::Syntax);
        }
        self.i += 4;
        u32::from_str_radix(h, 16).map_err(|_| ParseError::Syntax)
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1; // the opening quote
        let mut out = String::new();
        loop {
            let start = self.i;
            while !matches!(self.peek(), b'"' | b'\\') && self.peek() >= 0x20 {
                self.i += 1;
            }
            // Invalid UTF-8 is a syntax error, as in nlohmann's lexer.
            out.push_str(
                std::str::from_utf8(&self.b[start..self.i]).map_err(|_| ParseError::Syntax)?,
            );
            match self.peek() {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    let e = self.peek();
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return Err(ParseError::Syntax);
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(ParseError::Syntax);
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return Err(ParseError::Syntax);
                            } else {
                                hi
                            };
                            if cp == 0 {
                                return Err(ParseError::NulCharacter);
                            }
                            out.push(char::from_u32(cp).ok_or(ParseError::Syntax)?);
                        }
                        _ => return Err(ParseError::Syntax),
                    }
                }
                // End of input or an unescaped control character.
                _ => return Err(ParseError::Syntax),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded from production (`conformance/cases/pg/jsonb_path.case`).
    #[test]
    fn extracts_paths() {
        let obj = r#"{"a": {"b": [10, {"c": "x"}, null]}, "n": null, "s": "str", "num": 1.50, "arr": [1, [2, 3]], "1": "one", "": "empty"}"#;
        let arr = r#"[1, [2, 3], {"k": "v"}]"#;
        let get = |doc: &str, path: &str, text: bool| {
            let steps: Vec<&str> = if path.is_empty() {
                vec![]
            } else {
                path.split(',').collect()
            };
            extract_path(doc, &steps, text)
        };
        for (doc, path, text, want) in [
            (obj, "a,b,1", false, Some(r#"{"c": "x"}"#)),
            (obj, "a,b,1,c", true, Some("x")),
            (obj, "a,b", false, Some(r#"[10, {"c": "x"}, null]"#)),
            (arr, "1,0", false, Some("2")),
            (arr, "2,k", true, Some("v")),
            (arr, "-1", false, Some(r#"{"k": "v"}"#)),
            (arr, "-3", false, Some("1")),
            (arr, "-4", false, None),
            (arr, "1,-1", true, Some("3")),
            (arr, " 1", false, Some("[2, 3]")),
            (arr, "+1", false, Some("[2, 3]")),
            (arr, "1 ", false, None),
            (arr, "01", false, Some("[2, 3]")),
            (arr, "1.0", false, None),
            (arr, "0x1", false, None),
            (arr, "3", false, None),
            (arr, "2147483647", false, None),
            (arr, "2147483648", false, None),
            (arr, "-2147483648", false, None),
            (obj, "1", false, Some(r#""one""#)),
            (obj, "a,b,x", false, None),
            (obj, "s,x", false, None),
            (obj, "a,b,0,x", false, None),
            (obj, "n,x", false, None),
            (obj, "n", true, None),
            (obj, "n", false, Some("null")),
            (obj, "num", true, Some("1.50")),
            (obj, "arr", true, Some("[1, [2, 3]]")),
            (obj, "arr,0", true, Some("1")),
            (r#""scalar""#, "", true, Some("scalar")),
            (r#""scalar""#, "", false, Some(r#""scalar""#)),
            ("null", "", true, None),
            ("null", "", false, Some("null")),
            ("7", "0", false, None),
            ("[]", "-1", false, None),
        ] {
            assert_eq!(
                get(doc, path, text).as_deref(),
                want,
                "{doc} path {path:?} text {text}"
            );
        }
        assert_eq!(extract_path(obj, &[""], true).as_deref(), Some("empty"));
        let whole = normalize(obj).ok();
        assert_eq!(extract_path(obj, &[], true), whole);
        assert_eq!(extract_path(obj, &[], false), whole);
    }

    /// Recorded from production (`conformance/cases/pg/function_fidelity.case`).
    #[test]
    fn concatenates_left_operand_first() {
        for (l, r, want) in [
            ("[5, 6]", "7", "[5, 6, 7]"),
            (r#"{"q": 1}"#, "[2]", r#"[{"q": 1}, 2]"#),
            (r#""t""#, "8", r#"["t", 8]"#),
            ("[1]", r#"{"w": 0}"#, r#"[1, {"w": 0}]"#),
            ("3", "[4]", "[3, 4]"),
            ("0", r#"[7, "eight"]"#, r#"[0, 7, "eight"]"#),
            (
                r#"{"a": 1, "b": 2}"#,
                r#"{"b": 3, "c": 4}"#,
                r#"{"a": 1, "b": 3, "c": 4}"#,
            ),
            ("{}", "{}", "{}"),
            ("[]", "[]", "[]"),
        ] {
            assert_eq!(concat(l, r).as_deref(), Ok(want), "{l} || {r}");
        }
    }

    #[test]
    fn unpacks_arrays_only() {
        assert_eq!(
            array_elements(r#"[1, "two", null, {"n": [1]}]"#),
            Ok(vec![
                "1".into(),
                r#""two""#.into(),
                "null".into(),
                r#"{"n": [1]}"#.into()
            ])
        );
        assert_eq!(array_elements("[]"), Ok(vec![]));
        assert_eq!(array_elements(r#"{"a": 1}"#), Err(NotAnArray::Object));
        assert_eq!(array_elements("5"), Err(NotAnArray::Scalar));
        assert_eq!(array_elements("null"), Err(NotAnArray::Scalar));
    }

    #[test]
    fn normalizes_like_the_emulator() {
        for (input, want) in [
            (r#"{"b":1,"a":2}"#, r#"{"a": 2, "b": 1}"#),
            (r#"{"aa":1,"b":2}"#, r#"{"b": 2, "aa": 1}"#),
            (r#"{"a":1,"a":2}"#, r#"{"a": 2}"#),
            (
                r#" [1, 2.50, -0, 1e2, 1.5E-3, -0.0] "#,
                "[1, 2.50, 0, 100, 0.0015, 0.0]",
            ),
            (r#"{}"#, "{}"),
            (r#"[]"#, "[]"),
            (r#""aé\n\"/""#, "\"aé\\n\\\"/\""),
            (r#""\u0001\u001f\u007f""#, "\"\\u0001\\u001f\u{7f}\""),
            (r#""😀""#, "\"😀\""),
            ("null", "null"),
            ("true", "true"),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890",
            ),
            ("18446744073709551615", "18446744073709551615"),
            (
                r#"{"x":{"z":[true,false,null],"y":"s"}}"#,
                r#"{"x": {"y": "s", "z": [true, false, null]}}"#,
            ),
        ] {
            assert_eq!(normalize(input).as_deref(), Ok(want), "{input}");
        }
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\"}",
            "01",
            "1.",
            ".5",
            "+1",
            "'a'",
            "nul",
            "[1] x",
            "\"\t\"",
            "NaN",
            r#""\ud800""#,
        ] {
            assert_eq!(normalize(bad), Err(ParseError::Syntax), "{bad:?}");
        }
        assert_eq!(normalize(r#""a\u0000""#), Err(ParseError::NulCharacter));
        assert_eq!(
            normalize(&format!("1{}.5", "0".repeat(MAX_WHOLE_DIGITS))),
            Err(ParseError::NumberTooLarge(format!(
                "1{}.5",
                "0".repeat(MAX_WHOLE_DIGITS)
            )))
        );
        assert_eq!(
            normalize("2e4932"),
            Err(ParseError::NumberOverflow("2e4932".into()))
        );
        assert_eq!(
            normalize("1.1e4932"),
            Err(ParseError::NumberTooLarge("1.1e4932".into()))
        );
        assert!(normalize(&format!("1{}.5", "0".repeat(MAX_WHOLE_DIGITS - 1))).is_ok());
    }

    /// Production's order (`conformance/cases/pg/jsonb_compare.case`, `order_by`).
    #[test]
    fn orders_like_jsonb_cmp() {
        let sorted = [
            "[]",
            "null",
            r#""""#,
            r#""A""#,
            r#""B""#,
            r#""a""#,
            r#""ab""#,
            "\"\u{e9}\"",
            "-1",
            "1",
            "2",
            "100",
            "false",
            "true",
            "[null]",
            r#"["a"]"#,
            "[1]",
            "[2]",
            "[[]]",
            "[1, 2]",
            "{}",
            r#"{"a": 1}"#,
            r#"{"a": 2}"#,
            r#"{"a": [1]}"#,
            r#"{"a": {}}"#,
            r#"{"aa": 1}"#,
            r#"{"b": 1}"#,
            r#"{"a": 1, "b": 2}"#,
            r#"{"b": 1, "ab": 1}"#,
            r#"{"c": 1, "aa": 1}"#,
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(cmp(a, b), i.cmp(&j), "{a} vs {b}");
            }
        }
    }

    #[test]
    fn equal_by_value_hashes_alike() {
        use std::collections::hash_map::DefaultHasher;
        let hash = |s: &str| {
            let mut h = DefaultHasher::new();
            hash_value(s, &mut h);
            h.finish()
        };
        for (a, b) in [
            ("1", "1.0"),
            ("[1, 2.50]", "[1.00, 2.5]"),
            (r#"{"a": 0.10}"#, r#"{"a": 0.1}"#),
            ("100", "100.000"),
        ] {
            assert_eq!(cmp(a, b), Ordering::Equal, "{a} = {b}");
            assert_eq!(hash(a), hash(b), "{a} hashes as {b}");
        }
        assert_ne!(cmp("1", "[1]"), Ordering::Equal);
        assert_ne!(cmp("\"1\"", "1"), Ordering::Equal);
    }
}
