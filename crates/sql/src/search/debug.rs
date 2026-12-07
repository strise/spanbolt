//! DEBUG_TOKENLIST: prints a TOKENLIST the way Cloud Spanner does (the emulator doesn't have it).
//! The format comes from recordings (`conformance/cases/sql/debug_tokenlist*.case`):
//!
//! - Tokens at one position print as `[a, b]`, sorted by their printed form; positions are
//!   separated by `, `. A token is C-escaped (`\t`, `\"`, `\x01`, a hex digit after a `\x` escape
//!   is escaped too), bytes that aren't UTF-8 print as `?`, and it is quoted when it holds a
//!   space, a comma, a parenthesis or a bracket.
//! - TOKENIZE_FULLTEXT marks the first and last position of every value `(boundary)` and
//!   `(end_boundary)`; alternates (`foo@bar` next to `foo`) share a position.
//! - TOKENIZE_SUBSTRING prints the n-grams shorter than `ngram_size_max` as one sorted set first,
//!   then, `<gap(25)>` on, each word's longest n-grams, with `<gap(1)>` between words.
//! - TOKENIZE_NGRAMS puts the shorter n-grams in the position of the first longest one.
//! - Array elements and TOKENLIST_CONCAT parts are `<gap(25)>` apart. A concatenated list that adds
//!   nothing still leaves its gap behind; an array element that adds nothing doesn't.
//! - With relative search types, TOKENIZE_SUBSTRING marks word and value edges with `^` and `^^`
//!   (and joins words with `^` for `phrase`); see `relative_substring`.
//! - TOKEN prints its values sorted, TOKENIZE_BOOL `y`/`n`, TOKENIZE_NUMBER `==v` and, for range
//!   search, the ranges of its log or prefix tree, or for a DOUBLE the exponent and mantissa
//!   ranges of the floatingpoint algorithm; TOKENIZE_JSON a binary encoding of every path.
//!
//! A DOUBLE's log or prefix tree prints its bounds like `%g`; DOUBLE lists end with a warning that
//! the printed values are approximate.

use spanbolt_storage::{Error, Result, Value};

use super::tokens::{
    self, ALT, BOOL, FILLER, FULLTEXT, GAP, JSON, NGRAMS, NUMBER, PHRASE, SUBSTRING, TOKEN, VALUE,
    VALUE_PREFIX, VALUE_SUFFIX, WORD_PREFIX, WORD_SUFFIX, fmt_g,
};

/// Gap between array elements and between TOKENLIST_CONCAT parts.
const VALUE_GAP: u32 = 25;

fn unimplemented(what: &str) -> Error {
    crate::types::unimplemented(format!("DEBUG_TOKENLIST over {what}"))
}

pub fn debug_tokenlist(args: &[Value]) -> Result<Value> {
    let Value::TokenList(b) = &args[0] else {
        return Ok(Value::Null);
    };
    let toks = tokens::decode(b)?;
    // Only TOKENLIST_CONCAT of no lists has no signature.
    let Some(first) = toks.first() else {
        return Ok(Value::Null);
    };
    let one_value = |kind: &str| -> Result<Option<&[u8]>> {
        match &toks[1..] {
            [] => Ok(None),
            [v] if v.first() == Some(&VALUE) => Ok(Some(&v[1..])),
            _ => Err(unimplemented(&format!("TOKENLIST_CONCAT of {kind} lists"))),
        }
    };
    let printed = match *first {
        t if t == TOKEN.as_bytes() => one_value("TOKEN")?.map(token).transpose()?,
        t if t == BOOL.as_bytes() => one_value("TOKENIZE_BOOL")?.map(fmt_token),
        t if t == NUMBER.as_bytes() => one_value("TOKENIZE_NUMBER")?.map(number).transpose()?,
        t if t == JSON.as_bytes() => one_value("TOKENIZE_JSON")?.map(json).transpose()?,
        _ => text(&toks)?.map(|items| print(&items)),
    };
    Ok(printed.map_or(Value::Null, |s| Value::string(&s)))
}

enum Item {
    Pos(Vec<Vec<u8>>, Vec<String>),
    Gap(u32),
}

fn pos(t: Vec<u8>) -> Item {
    Item::Pos(vec![t], Vec::new())
}

fn print(items: &[Item]) -> String {
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    let mut gap = 0;
    for it in items {
        match it {
            Item::Gap(n) => {
                gap += n;
                continue;
            }
            Item::Pos(toks, attrs) => {
                if gap > 0 {
                    out.push(format!("<gap({gap})>"));
                    gap = 0;
                }
                let mut ps: Vec<String> = toks.iter().map(|t| fmt_token(t)).collect();
                ps.sort();
                ps.dedup();
                let mut s = if ps.len() == 1 {
                    ps.remove(0)
                } else {
                    format!("[{}]", ps.join(", "))
                };
                if !attrs.is_empty() {
                    s = format!("{s}({})", attrs.join(", "));
                }
                out.push(s);
            }
        }
    }
    if gap > 0 {
        out.push(format!("<gap({gap})>"));
    }
    out.join(", ")
}

/// A token as Cloud Spanner prints it: `absl::CHexEscape` that keeps UTF-8, `?` for bytes that
/// aren't UTF-8, quoted when it holds a space, a comma, a parenthesis or a bracket.
fn fmt_token(t: &[u8]) -> String {
    let mut out = String::with_capacity(t.len());
    let mut hex = false;
    let mut rest = t;
    while !rest.is_empty() {
        let (c, n) = match std::str::from_utf8(&rest[..utf8_len(rest[0]).min(rest.len())]) {
            Ok(s) => match s.chars().next() {
                Some(c) => (Some(c), s.len()),
                None => (None, 1),
            },
            Err(_) => (None, 1),
        };
        rest = &rest[n..];
        let Some(c) = c else {
            out.push('?');
            hex = false;
            continue;
        };
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '\x7f' || (hex && c.is_ascii_hexdigit()) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
                hex = true;
                continue;
            }
            c => out.push(c),
        }
        hex = false;
    }
    if t.iter().any(|b| b" ,()[]".contains(b)) {
        format!("\"{out}\"")
    } else {
        out
    }
}

fn utf8_len(b: u8) -> usize {
    match b {
        0xf0..=0xf7 => 4,
        0xe0..=0xef => 3,
        0xc0..=0xdf => 2,
        _ => 1,
    }
}

/// TOKEN: the values, sorted and without duplicates.
fn token(v: &[u8]) -> Result<String> {
    let mut vals = Vec::new();
    let mut rest = v;
    while !rest.is_empty() {
        let mut n = 0usize;
        let mut shift = 0;
        loop {
            let (&b, r) = rest
                .split_first()
                .ok_or_else(|| Error::internal("malformed TOKEN list"))?;
            rest = r;
            n |= ((b & 0x7f) as usize) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
        }
        let (t, r) = rest
            .split_at_checked(n)
            .ok_or_else(|| Error::internal("malformed TOKEN list"))?;
        vals.push(t);
        rest = r;
    }
    vals.sort();
    vals.dedup();
    Ok(vals
        .iter()
        .map(|t| fmt_token(t))
        .collect::<Vec<_>>()
        .join(", "))
}

/// TOKENIZE_NUMBER: `==v`, then (for range search) every range of the log tree that holds `v`.
fn number(v: &[u8]) -> Result<String> {
    let ints: Vec<i64> = v
        .get(1..)
        .unwrap_or_default()
        .chunks_exact(8)
        .map(|c| i64::from_le_bytes(c.try_into().unwrap_or_default()))
        .collect();
    match v.first() {
        Some(b'E') => {
            let mut vs = ints;
            vs.sort();
            vs.dedup();
            Ok(vs
                .iter()
                .map(|v| format!("=={v}"))
                .collect::<Vec<_>>()
                .join(", "))
        }
        Some(k @ (b'L' | b'P')) if ints.len() == 5 => {
            let [base, min, max, g, v] =
                [ints[0], ints[1], ints[2], ints[3], ints[4]].map(i128::from);
            let ranges = if *k == b'L' {
                log_tree(base as u128, min, max, g, v)
            } else {
                prefix_tree(base as u128, min, max, g, v)
            };
            let mut out = vec![format!("=={v}")];
            for (lo, hi) in ranges {
                out.push(format!("[{lo}, {hi}]"));
            }
            Ok(out.join(", "))
        }
        Some(b'Q') => {
            let mut fs: Vec<f64> = v[1..]
                .chunks_exact(8)
                .map(|c| f64::from_le_bytes(c.try_into().unwrap_or_default()))
                .filter(|f| !f.is_nan())
                .collect();
            fs.sort_by(f64::total_cmp);
            fs.dedup_by(|a, b| a.to_bits() == b.to_bits());
            let mut out: Vec<String> = fs.iter().map(|f| format!("=={}", fmt_g(*f))).collect();
            out.push(DOUBLE_WARNING.into());
            Ok(out.join(", "))
        }
        Some(k @ (b'l' | b'p')) if v.len() == 41 => {
            let base = i64::from_le_bytes(v[1..9].try_into().unwrap_or_default());
            let [min, max, g, f] = [9, 17, 25, 33]
                .map(|o| f64::from_le_bytes(v[o..o + 8].try_into().unwrap_or_default()));
            if f.is_nan() {
                return Ok(DOUBLE_WARNING.into());
            }
            let ranges = double_tree(*k == b'p', base.max(2) as u128, min, max, g, f);
            let mut out = vec![format!("=={}", fmt_g(f))];
            for (lo, hi) in ranges {
                out.push(format!("[{}, {}]", fmt_g(lo), fmt_g(hi)));
            }
            out.push(DOUBLE_WARNING.into());
            Ok(out.join(", "))
        }
        Some(b'F') if v.len() == 17 => {
            let f = f64::from_le_bytes(v[1..9].try_into().unwrap_or_default());
            let p = i64::from_le_bytes(v[9..17].try_into().unwrap_or_default());
            Ok(floating_point(f, p.clamp(1, 15) as u32))
        }
        _ => Err(unimplemented("this TOKENIZE_NUMBER list")),
    }
}

const DOUBLE_WARNING: &str = "<warning(printed values for DOUBLE tokens are approximate)>";

/// The prefix tree's ranges that hold `v` (clamped to `[min, max]`), in token order. Over the
/// buckets of `log_tree`, bucket `i` is in a range per power `base^k <= i`: the aligned block of
/// `base^k` buckets around `i` (ending at INT64's max at most), and everything from bucket
/// `base^k` up (for `k >= 1`).
fn prefix_tree(base: u128, min: i128, max: i128, g: i128, v: i128) -> Vec<(i128, i128)> {
    let bucket = |x: i128| ((x - min + g / 2) / g) as u128;
    let lo_of = |b: u128| (min + b as i128 * g - g / 2).max(min);
    let hi_of = |b: u128| (min + (b as i128 + 1) * g - g / 2 - 1).min(i64::MAX as i128);
    prefix_order(base, bucket(v.clamp(min, max)), bucket(max))
        .into_iter()
        .map(|t| match t {
            Prefix::Up(size) => (lo_of(size), i64::MAX as i128),
            Prefix::Block(lo_i, size) => (lo_of(lo_i), hi_of(lo_i + size - 1)),
        })
        .collect()
}

enum Prefix {
    /// Every bucket from this one up.
    Up(u128),
    /// The aligned block of buckets starting at the first, of the second's size.
    Block(u128, u128),
}

/// The prefix tree's tokens for bucket `i` (of `last + 1`), in the order their encodings sort:
/// a block per power `base^k <= i` (`'r'`, the block's first bucket in as few big-endian bytes as
/// `last` takes, then `k`), and for `k >= 1` an "up from bucket `base^k`" token (`'r'`, `k`).
fn prefix_order(base: u128, i: u128, last: u128) -> Vec<Prefix> {
    let width = (16 - last.leading_zeros() as usize / 8).max(1);
    let mut toks: Vec<(Vec<u8>, Prefix)> = Vec::new();
    let (mut k, mut size) = (0u8, 1u128);
    while size <= i.max(1) {
        let lo_i = i - i % size;
        let mut raw = lo_i.to_be_bytes()[16 - width..].to_vec();
        raw.push(k);
        toks.push((raw, Prefix::Block(lo_i, size)));
        if k > 0 {
            toks.push((vec![k], Prefix::Up(size)));
        }
        k += 1;
        size *= base;
    }
    toks.sort_by(|a, b| a.0.cmp(&b.0));
    toks.into_iter().map(|(_, t)| t).collect()
}

/// The log or prefix tree of a DOUBLE: `log_tree` and `prefix_tree` over buckets `granularity`
/// wide, whose ranges run to the next bucket's start, and "up" ranges end at bucket 2^64.
fn double_tree(prefix: bool, base: u128, min: f64, max: f64, g: f64, v: f64) -> Vec<(f64, f64)> {
    let bucket = |x: f64| {
        ((x - min + g / 2.0) / g)
            .floor()
            .clamp(0.0, u64::MAX as f64) as u128
    };
    let lo_of = |b: u128| (min + b as f64 * g - g / 2.0).max(min);
    let hi_of = |b: u128| min + (b + 1) as f64 * g - g / 2.0;
    let i = bucket(v.clamp(min, max));
    let last = bucket(max);
    if prefix {
        return prefix_order(base, i, last)
            .into_iter()
            .map(|t| match t {
                Prefix::Up(size) => (lo_of(size), hi_of(u64::MAX as u128)),
                Prefix::Block(lo_i, size) => (lo_of(lo_i), hi_of(lo_i + size - 1)),
            })
            .collect();
    }
    let mut out = Vec::new();
    let mut size: u128 = 1;
    while size <= last + 1 && size <= u64::MAX as u128 {
        let lo_i = i - i % size;
        out.push((lo_of(lo_i), hi_of(lo_i + size - 1)));
        size *= base;
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    out.dedup();
    out
}

/// The floatingpoint algorithm's tokens for `f`: the value rounded to `precision` significant
/// digits, then a range for its decimal exponent at every power-of-two alignment (`u = e + 323`
/// over 1024 slots), and for every mantissa digit the ranges of 1, 2 and 4 digit values around it.
/// Printed in the order of their encoding (a varint of the exponent, then the mantissa).
fn floating_point(f: f64, precision: u32) -> String {
    let mut out = vec![format!("=={}", fmt_g(f))];
    if f.is_nan() {
        return DOUBLE_WARNING.into();
    }
    if f.is_infinite() {
        let s = if f > 0.0 { "+inf" } else { "-inf" };
        out.push(format!("[{s}, {s}]"));
        out.push(DOUBLE_WARNING.into());
        return out.join(", ");
    }
    let neg = f.is_sign_negative() && f != 0.0;
    let p = precision as usize;
    let sci = format!("{:.*e}", p - 1, f.abs());
    let (m, x) = sci.split_once('e').unwrap_or(("0", "0"));
    let mut digits: Vec<u8> = m
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    let mut e: i64 = x.parse().unwrap_or(0);
    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }
    if f == 0.0 || e < -323 {
        digits = vec![0];
        e = -323;
    }
    let code = |n: i64| -> u64 {
        n.unsigned_abs() * 4 + if n > 0 { 2 } else { 0 } + if neg { 0 } else { 1 }
    };
    let mut toks: Vec<(Vec<u8>, String)> = Vec::new();
    // Exponent ranges.
    let u = e + 323;
    for k in 0..=10 {
        let size = 1i64 << k;
        let lo = u - u % size;
        let mut raw = Vec::new();
        tokens::put_varint(&mut raw, code(lo));
        raw.extend_from_slice(&[0; 8]);
        if size > 1 {
            tokens::put_varint(&mut raw, (size - 1) as u64);
        }
        let (a, b) = (lo - 323, lo + size - 323);
        let printed = if neg {
            format!("[-1e{b}, -1e{a})")
        } else {
            format!("[1e{a}, 1e{b})")
        };
        toks.push((raw, printed));
    }
    // Mantissa ranges: (level, low digit, high digit).
    let n_all = digits.len();
    let mut blocks: Vec<(usize, u8, u8)> = Vec::new();
    for (j, &d) in digits.iter().enumerate() {
        let n = j + 1;
        if n < n_all {
            for s in [1, 2, 4] {
                let lo = d - d % s;
                if lo + s <= 10 {
                    blocks.push((n, lo, lo + s));
                }
            }
        } else {
            blocks.push((n, d, d));
            for s in [1, 2, 4] {
                if d % s == 0 {
                    if d >= s {
                        blocks.push((n, d - s, d));
                    }
                    if d + s <= 10 {
                        blocks.push((n, d, d + s));
                    }
                } else if d - d % s + s <= 10 {
                    blocks.push((n, d - d % s, d - d % s + s));
                }
            }
        }
    }
    let prefix = |n: usize| digits[..n - 1].iter().fold(0u64, |a, &d| a * 10 + d as u64);
    for (n, lo, hi) in blocks {
        let lo_digits = prefix(n) * 10 + lo as u64;
        let hi_digits = prefix(n) * 10 + hi as u64;
        let v = ((lo_digits * 10u64.pow(16 - n as u32)) << 8) | n as u64;
        let mut raw = Vec::new();
        tokens::put_varint(&mut raw, code(e));
        raw.extend_from_slice(&v.to_be_bytes());
        if hi > lo {
            tokens::put_varint(&mut raw, (hi - lo) as u64);
        }
        let lo_s = if lo_digits == 0 {
            "0".to_string()
        } else {
            let s = format!("{lo_digits:0n$}");
            let (a, b) = s.split_at(1);
            if b.is_empty() {
                format!("{a}e{e}")
            } else {
                format!("{a}.{b}e{e}")
            }
        };
        let h = format!("{:0p$}", hi_digits * 10u64.pow((p - n) as u32) + 1);
        let (a, b) = h.split_at(h.len() - (p - 1));
        let hi_s = if b.is_empty() {
            format!("{a}e{e}")
        } else {
            format!("{a}.{b}e{e}")
        };
        let printed = if neg {
            format!("[-{hi_s}, -{lo_s})")
        } else {
            format!("[{lo_s}, {hi_s})")
        };
        toks.push((raw, printed));
    }
    toks.sort();
    out.extend(toks.into_iter().map(|(_, s)| s));
    out.push(DOUBLE_WARNING.into());
    out.join(", ")
}

/// The ranges of the log tree that hold `v` (clamped to `[min, max]`), sorted. Buckets are
/// `granularity` wide around `min + i * granularity`; the tree has a level for every power of
/// `base` that is at most the number of buckets and fits in 64 bits.
fn log_tree(base: u128, min: i128, max: i128, g: i128, v: i128) -> Vec<(i128, i128)> {
    let bucket = |x: i128| (x - min + g / 2) / g;
    let i = bucket(v.clamp(min, max)) as u128;
    let buckets = bucket(max) as u128 + 1;
    let mut out = Vec::new();
    let mut size: u128 = 1;
    while size <= buckets && size <= u64::MAX as u128 {
        let lo_i = (i - i % size) as i128;
        let hi_i = lo_i + size as i128 - 1;
        let lo = (min + lo_i * g - g / 2).max(min);
        let hi = min + (hi_i + 1) * g - g / 2 - 1;
        out.push((lo, hi));
        size *= base;
    }
    out.sort();
    out.dedup();
    out
}

/// TOKENIZE_JSON: a token per node, its path from the root encoded as type tags (`\x0c` object,
/// `\x10` array), key lengths and keys, and for a scalar its encoded value.
fn json(v: &[u8]) -> Result<String> {
    let doc: serde_json::Value =
        serde_json::from_slice(v).map_err(|_| Error::internal("malformed JSON list"))?;
    let mut out = Vec::new();
    json_tokens(Vec::new(), &doc, &mut out)?;
    Ok(out
        .iter()
        .map(|t| fmt_token(t))
        .collect::<Vec<_>>()
        .join(", "))
}

fn json_tokens(mut path: Vec<u8>, v: &serde_json::Value, out: &mut Vec<Vec<u8>>) -> Result<()> {
    use serde_json::Value as J;
    match v {
        J::Null => path.push(0x00),
        J::Bool(true) => path.push(0x04),
        J::Bool(false) => path.push(0x08),
        J::Number(n) => {
            let int = n.as_i64().or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && *f >= -(2f64.powi(63)) && *f < 2f64.powi(63))
                    .map(|f| f as i64)
            });
            match int {
                Some(i @ 0..=15) => path.push(((i as u8) << 4) | 0x02),
                Some(i) => {
                    let m = i.unsigned_abs();
                    let bytes = m.to_le_bytes();
                    let n = 8 - (m.leading_zeros() as usize / 8);
                    path.push(0x0a | (((n - 1) as u8) << 5) | if i < 0 { 0x10 } else { 0 });
                    path.extend_from_slice(&bytes[..n]);
                }
                None if n.is_u64() => {
                    let m = n.as_u64().unwrap_or(0);
                    let k = 8 - (m.leading_zeros() as usize / 8);
                    path.push(0x0a | (((k - 1) as u8) << 5));
                    path.extend_from_slice(&m.to_le_bytes()[..k]);
                }
                None => {
                    path.push(0x14);
                    path.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_le_bytes());
                }
            }
        }
        J::String(s) => {
            tokens::put_varint(&mut path, ((s.len() as u64) << 2) | 1);
            path.extend_from_slice(s.as_bytes());
        }
        J::Array(a) => {
            path.push(0x10);
            out.push(path.clone());
            for e in a {
                json_tokens(path.clone(), e, out)?;
            }
            return Ok(());
        }
        J::Object(o) => {
            path.push(0x0c);
            out.push(path.clone());
            for (k, e) in o {
                let mut p = path.clone();
                tokens::put_len_prefixed(&mut p, k.as_bytes());
                out.push(p.clone());
                json_tokens(p, e, out)?;
            }
            return Ok(());
        }
    }
    out.push(path);
    Ok(())
}

/// The items of a TOKENIZE_FULLTEXT, TOKENIZE_SUBSTRING or TOKENIZE_NGRAMS list, or of a
/// TOKENLIST_CONCAT of them: one part per signature. None when every part is NULL.
fn text(toks: &[&[u8]]) -> Result<Option<Vec<Item>>> {
    let mut items: Vec<Item> = Vec::new();
    let mut any = false;
    let mut i = 0;
    while i < toks.len() {
        let sig: Vec<&[u8]> = toks[i].split(|&c| c == b'-').collect();
        let end = toks[i + 1..]
            .iter()
            .position(|t| tokens::is_signature(t))
            .map_or(toks.len(), |p| i + 1 + p);
        let body = &toks[i + 1..end];
        i = end;
        // `fulltext-<null>`, `ngrams-<max>-<min>-<null>`, `substring-<max>-<min>-<null>-<types>`.
        let null_at = if sig[0] == FULLTEXT.as_bytes() { 1 } else { 3 };
        if sig.get(null_at) == Some(&&b"1"[..]) {
            continue; // a NULL value
        }
        let num = |k: usize| -> i64 {
            sig.get(k)
                .and_then(|p| std::str::from_utf8(p).ok())
                .and_then(|p| p.parse().ok())
                .unwrap_or(0)
        };
        let part = match sig[0] {
            k if k == FULLTEXT.as_bytes() => fulltext(body),
            k if k == SUBSTRING.as_bytes() => match num(4) {
                0 => substring(body, num(1), num(2)),
                types => relative_substring(body, num(1), num(2), types),
            },
            k if k == NGRAMS.as_bytes() => ngrams(body, num(1)),
            _ => return Err(Error::internal("malformed TOKENLIST")),
        };
        if any && !items.is_empty() {
            items.push(Item::Gap(VALUE_GAP));
        }
        any = true;
        items.extend(part);
    }
    Ok(any.then_some(items))
}

/// The values of a list: array elements (and the trailing TOKENLIST_CONCAT gap) split at GAP.
fn values<'a>(body: &'a [&'a [u8]]) -> impl Iterator<Item = &'a [&'a [u8]]> {
    body.split(|t| *t == GAP)
}

/// A `text/html` list's positions carry their attributes (`tokens::ATTRS`) and may have gaps
/// (`tokens::FILLER`) between them.
fn fulltext(body: &[&[u8]]) -> Vec<Item> {
    let mut out = Vec::new();
    for v in values(body) {
        // Each position: gap before it, attributes, tokens.
        let mut ps: Vec<(u32, Option<u8>, Vec<Vec<u8>>)> = Vec::new();
        let (mut gap, mut attrs) = (0u32, None);
        for t in v {
            if *t == FILLER {
                gap += 1;
                continue;
            }
            if tokens::is_attrs(t) {
                attrs = t.get(1).copied();
                continue;
            }
            match (t.strip_prefix(&[ALT][..]), ps.last_mut()) {
                (Some(a), Some(last)) => last.2.push(a.to_vec()),
                _ => ps.push((std::mem::take(&mut gap), attrs.take(), vec![t.to_vec()])),
            }
        }
        if ps.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Item::Gap(VALUE_GAP));
        }
        let n = ps.len();
        for (j, (gap, a, p)) in ps.into_iter().enumerate() {
            if gap > 0 && j > 0 {
                out.push(Item::Gap(gap));
            }
            let mut attrs: Vec<String> = Vec::new();
            if let Some(a) = a {
                if a & tokens::ATTR_TITLE != 0 {
                    attrs.push("title".into());
                }
                if a & 7 != 0 {
                    attrs.push(format!("font_size={}", a & 7));
                }
                if a & tokens::ATTR_OUTLINK != 0 {
                    attrs.push("outlink".into());
                }
            }
            if j == 0 {
                attrs.push("boundary".into());
            }
            if j == n - 1 {
                attrs.push("end_boundary".into());
            }
            out.push(Item::Pos(p, attrs));
        }
    }
    out
}

/// Character n-grams of `s` of `n` characters.
fn grams(chars: &[(usize, char)], s: &str, n: usize) -> Vec<Vec<u8>> {
    if n == 0 || n > chars.len() {
        return Vec::new();
    }
    (0..=chars.len() - n)
        .map(|i| {
            let end = chars.get(i + n).map_or(s.len(), |c| c.0);
            s.as_bytes()[chars[i].0..end].to_vec()
        })
        .collect()
}

fn substring(body: &[&[u8]], max: i64, min: i64) -> Vec<Item> {
    let mut short: Vec<Vec<u8>> = Vec::new();
    let mut values_out: Vec<Vec<Item>> = Vec::new();
    for v in values(body) {
        let mut words_out: Vec<Vec<Vec<u8>>> = Vec::new();
        for t in v {
            for w in tokens::substring_words(tokens::unescape(t), false) {
                let Ok(w) = std::str::from_utf8(w) else {
                    continue;
                };
                let chars: Vec<(usize, char)> = w.char_indices().collect();
                let k = (max.max(1) as usize).min(chars.len());
                for n in (min.max(1) as usize)..k {
                    short.extend(grams(&chars, w, n));
                }
                words_out.push(grams(&chars, w, k));
            }
        }
        if words_out.is_empty() {
            continue;
        }
        let mut items = Vec::new();
        for (j, w) in words_out.into_iter().enumerate() {
            if j > 0 {
                items.push(Item::Gap(1));
            }
            items.extend(w.into_iter().map(pos));
        }
        values_out.push(items);
    }
    // Prod leaves out the short n-grams that are also tokens at a position (`foo` of `foo_bar`
    // when the text has the word `foo`).
    let long: std::collections::HashSet<&[u8]> = values_out
        .iter()
        .flatten()
        .filter_map(|i| match i {
            Item::Pos(ts, _) => Some(ts.iter().map(Vec::as_slice)),
            _ => None,
        })
        .flatten()
        .collect();
    short.retain(|g| !long.contains(g.as_slice()));
    short_then_values(short, values_out)
}

/// A TOKENIZE_SUBSTRING list's items: the sorted set of short n-grams, then each value's, all
/// `<gap(25)>` apart. Since the 2026-W50 re-record Cloud Spanner puts that gap after the short
/// n-grams too (`[a, al, h, ...], <gap(25)>, alph, lpha`); before, the first value followed them
/// directly.
fn short_then_values(short: Vec<Vec<u8>>, values: Vec<Vec<Item>>) -> Vec<Item> {
    let mut out = Vec::new();
    if !short.is_empty() {
        out.push(Item::Pos(short, Vec::new()));
    }
    for v in values {
        if !out.is_empty() {
            out.push(Item::Gap(VALUE_GAP));
        }
        out.extend(v);
    }
    out
}

/// TOKENIZE_SUBSTRING with relative search types. Each value's words are "cores" (with `phrase`,
/// one core of the words joined by the unit `^`). A core shorter than `ngram_size_max` is one
/// token; a longer one gives its `max`-grams with the core's left and right edge markers (`^^` at
/// a value edge for `value_prefix`/`value_suffix`, else `^` for `word_prefix`/`word_suffix`, two
/// characters and one character long). The sorted set before them holds every shorter piece: the
/// n-grams without `^` from `ngram_size_min` up to `max - 1`, those with `^` up to `max`, and the
/// pieces at a core's edge with each of its edge markers (as one unit), up to `max`. Tokens that
/// are also at a position are left out of the set.
fn relative_substring(body: &[&[u8]], max: i64, min: i64, types: i64) -> Vec<Item> {
    const W: &str = "^";
    let has = |t: i64| types & t != 0;
    let (max, min) = (max.max(1) as usize, min.max(1) as usize);
    let mut short: Vec<Vec<u8>> = Vec::new();
    let mut values_out: Vec<Vec<Item>> = Vec::new();
    for v in values(body) {
        let words: Vec<Vec<&str>> = v
            .iter()
            .flat_map(|t| tokens::substring_words(tokens::unescape(t), false))
            .filter_map(|w| std::str::from_utf8(w).ok())
            .map(|w| {
                w.char_indices()
                    .map(|(i, c)| &w[i..i + c.len_utf8()])
                    .collect()
            })
            .collect();
        if words.is_empty() {
            continue;
        }
        let cores = if has(PHRASE) {
            vec![words.join(&[W][..])]
        } else {
            words
        };
        let n = cores.len();
        let mut items = Vec::new();
        for (j, core) in cores.iter().enumerate() {
            let (first, last) = (j == 0, j == n - 1);
            let mut left: Vec<&str> = Vec::new();
            let mut right: Vec<&str> = Vec::new();
            if has(VALUE_PREFIX) && first {
                left.push("^^");
            }
            if has(WORD_PREFIX) {
                left.push(W);
            }
            if has(VALUE_SUFFIX) && last {
                right.push("^^");
            }
            if has(WORD_SUFFIX) {
                right.push(W);
            }
            if j > 0 {
                items.push(Item::Gap(1));
            }
            if core.len() < max {
                items.push(pos(core.concat().into_bytes()));
            } else {
                let mut units: Vec<&str> = vec![W; left.first().map_or(0, |m| m.len())];
                units.extend(core.iter().copied());
                units.extend(std::iter::repeat_n(W, right.first().map_or(0, |m| m.len())));
                for g in units.windows(max) {
                    items.push(pos(g.concat().into_bytes()));
                }
            }
            let len = core.len();
            for i in 0..len {
                for e in i + 1..=len {
                    let piece = &core[i..e];
                    let size = e - i;
                    if size < min {
                        continue;
                    }
                    let text = piece.concat();
                    let joined = piece.contains(&W);
                    if size < max || (joined && size == max) {
                        short.push(text.clone().into_bytes());
                    }
                    if size < max {
                        if i == 0 {
                            short.extend(left.iter().map(|m| format!("{m}{text}").into_bytes()));
                        }
                        if e == len {
                            short.extend(right.iter().map(|m| format!("{text}{m}").into_bytes()));
                        }
                    }
                }
            }
        }
        values_out.push(items);
    }
    let long: std::collections::HashSet<Vec<u8>> = values_out
        .iter()
        .flatten()
        .filter_map(|i| match i {
            Item::Pos(ts, _) => Some(ts.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect();
    short.retain(|g| !long.contains(g));
    short_then_values(short, values_out)
}

fn ngrams(body: &[&[u8]], max: i64) -> Vec<Item> {
    let mut short: Vec<Vec<u8>> = Vec::new();
    let mut out: Vec<Item> = Vec::new();
    for v in values(body) {
        // Production's text of a value too short for any n-gram isn't a token.
        let v: Vec<&[u8]> = v
            .iter()
            .copied()
            .filter(|t| t.first() != Some(&VALUE))
            .collect();
        if v.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Item::Gap(VALUE_GAP));
        }
        for t in v {
            let t = tokens::unescape(t);
            let n = std::str::from_utf8(t).map_or(t.len(), |s| s.chars().count());
            if n as i64 >= max {
                out.push(pos(t.to_vec()));
            } else {
                short.push(t.to_vec());
            }
        }
    }
    if !short.is_empty() {
        match out.first_mut() {
            Some(Item::Pos(first, _)) => first.extend(short),
            _ => out.insert(0, Item::Pos(short, Vec::new())),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn s(v: &str) -> Value {
        Value::string(v)
    }

    fn arr(vs: &[&str]) -> Value {
        Value::Array(vs.iter().map(|v| s(v)).collect::<Vec<_>>().into())
    }

    fn debug(v: Result<Value>) -> Option<String> {
        match debug_tokenlist(&[v.expect("tokenize")]).expect("debug") {
            Value::String(s) => Some(s.to_string()),
            Value::Null => None,
            v => panic!("{v:?}"),
        }
    }

    fn named(args: &[(usize, Value)], n: usize) -> Vec<Value> {
        let mut out = vec![Value::Null; n];
        for (i, v) in args {
            out[*i] = v.clone();
        }
        out
    }

    /// From `conformance/cases/sql/debug_tokenlist*.case` (Cloud Spanner).
    #[test]
    fn text_lists_match_recordings() {
        let ft = |v: Value| debug(tokens::tokenize_fulltext(&[v], false));
        assert_eq!(
            ft(s("alpha beta gamma")).unwrap(),
            "alpha(boundary), beta, gamma(end_boundary)"
        );
        assert_eq!(
            ft(s("foo@bar")).unwrap(),
            "[foo, foo@bar](boundary), bar(end_boundary)"
        );
        assert_eq!(
            ft(arr(&["a", "!!", "b"])).unwrap(),
            "a(boundary, end_boundary), <gap(25)>, b(boundary, end_boundary)"
        );
        assert_eq!(ft(s("")).unwrap(), "");
        assert_eq!(ft(Value::Null), None);

        let sub = |v: Value, max: i64, min: i64| {
            debug(tokens::tokenize_substring(
                &named(&[(0, v), (1, Value::Int64(max)), (2, Value::Int64(min))], 6),
                false,
            ))
            .unwrap()
        };
        assert_eq!(
            sub(s("alpha beta"), 4, 1),
            "[a, al, alp, b, be, bet, e, et, eta, h, ha, l, lp, lph, p, ph, pha, t, ta], <gap(25)>, alph, lpha, <gap(1)>, beta"
        );
        assert_eq!(
            sub(s("a bc def"), 3, 2),
            "[de, ef], <gap(25)>, a, <gap(1)>, bc, <gap(1)>, def"
        );
        assert_eq!(sub(s("aaaaaa"), 2, 1), "a, <gap(25)>, aa, aa, aa, aa, aa");
        assert_eq!(
            sub(arr(&["ab", "cdefg"]), 4, 1),
            "[a, b, c, cd, cde, d, de, def, e, ef, efg, f, fg, g], <gap(25)>, ab, <gap(25)>, cdef, defg"
        );

        let ng = |v: Value| debug(tokens::tokenize_ngrams(&[v], false)).unwrap();
        assert_eq!(
            ng(s("alpha")),
            "[a, al, alp, alph, h, ha, l, lp, lph, p, ph, pha], lpha"
        );
        assert_eq!(ng(arr(&["ab", "cd"])), "[a, ab, b, c, cd, d]");
        assert_eq!(
            ng(arr(&["abcde", "fg", "hijkl"])),
            "[a, ab, abc, abcd, b, bc, bcd, c, cd, cde, d, de, e, f, fg, g, h, hi, hij, i, ij, ijk, j, jk, jkl, k, kl, l], bcde, <gap(50)>, hijk, ijkl"
        );
        assert_eq!(
            ng(s("abc  def")),
            r#"["  ", "  d", " ", " d", " de", "abc ", "bc ", "c  ", "c ", a, ab, abc, b, bc, c, d, de, def, e, ef, f], "bc  ", "c  d", "  de", " def""#
        );
    }

    /// From `conformance/cases/sql/debug_tokenlist_formats.case` and
    /// `debug_tokenlist_ranges.case` (Cloud Spanner).
    #[test]
    fn relative_substring_matches_recordings() {
        let sub = |v: &str, types: &[&str]| {
            debug(tokens::tokenize_substring(
                &named(&[(0, s(v)), (5, arr(types))], 7),
                false,
            ))
            .unwrap()
        };
        assert_eq!(
            sub("alpha beta", &["all"]),
            "[^, ^^a, ^^alp, ^a, ^al, ^b, ^be, a, a^, a^^, a^b, al, alp, b, be, bet, e, et, eta, eta^^, h, ha, ha^, l, lp, lph, p, ph, pha, t, ta, ta^], <gap(25)>, ^^al, ^alp, alph, lpha, pha^, ha^b, a^be, ^bet, beta, eta^, ta^^"
        );
        assert_eq!(
            sub("alpha beta", &["word_prefix"]),
            "[^a, ^al, ^b, ^be, a, al, alp, b, be, bet, e, et, eta, h, ha, l, lp, lph, p, ph, pha, t, ta], <gap(25)>, ^alp, alph, lpha, <gap(1)>, ^bet, beta"
        );
        assert_eq!(
            sub("alpha beta", &["value_suffix"]),
            "[a, a^^, al, alp, b, be, bet, e, et, eta, eta^^, h, ha, l, lp, lph, p, ph, pha, t, ta], <gap(25)>, alph, lpha, <gap(1)>, beta, eta^, ta^^"
        );
        assert_eq!(
            sub("a bc def", &["word_prefix", "value_suffix"]),
            "[^a, ^b, ^bc, ^d, ^de, ^def, b, c, d, de, def^^, e, ef, ef^^, f, f^^], <gap(25)>, a, <gap(1)>, bc, <gap(1)>, def"
        );
        assert_eq!(sub("x", &["all"]), "[^^x, ^x, x^, x^^], <gap(25)>, x");
    }

    #[test]
    fn concat_leaves_gaps_like_spanner() {
        let ft = |v: Value| tokens::tokenize_fulltext(&[v], false).unwrap();
        let cat =
            |vs: Vec<Value>| debug(tokens::tokenlist_concat(&[Value::Array(vs.into())], false));
        assert_eq!(
            cat(vec![ft(s("ab")), ft(arr(&[]))]).unwrap(),
            "ab(boundary, end_boundary), <gap(25)>"
        );
        assert_eq!(
            cat(vec![ft(s("")), ft(s("a"))]).unwrap(),
            "a(boundary, end_boundary)"
        );
        assert_eq!(
            cat(vec![ft(Value::Null), ft(s("a"))]).unwrap(),
            "a(boundary, end_boundary)"
        );
        assert_eq!(cat(vec![ft(Value::Null)]), None);
        assert_eq!(cat(vec![]), None);
    }

    #[test]
    fn value_lists_match_recordings() {
        let tok = |v: Value| debug(tokens::token(&[v]));
        assert_eq!(tok(arr(&["b", "a", "b"])).unwrap(), "a, b");
        assert_eq!(tok(arr(&["a", "b c"])).unwrap(), "a, \"b c\"");
        assert_eq!(
            tok(Value::Bytes(Arc::from(&b"\x00\x01ab\xff"[..]))).unwrap(),
            "\\x00\\x01\\x61\\x62?"
        );
        assert_eq!(tok(s("")).unwrap(), "");
        assert_eq!(tok(Value::Null), None);

        assert_eq!(
            debug(tokens::tokenize_bool(&[Value::Bool(true)])).unwrap(),
            "y"
        );
        assert_eq!(debug(tokens::tokenize_bool(&[Value::Null])), None);

        let num =
            |args: &[(usize, Value)]| debug(tokens::tokenize_number(&named(args, 8), false, false));
        assert_eq!(
            num(&[
                (0, Value::Int64(-3)),
                (3, Value::Int64(-10)),
                (4, Value::Int64(10))
            ])
            .unwrap(),
            "==-3, [-10, -3], [-10, 5], [-6, -3], [-4, -3], [-3, -3]"
        );
        assert_eq!(
            num(&[
                (0, Value::Int64(42)),
                (3, Value::Int64(0)),
                (4, Value::Int64(1000)),
                (5, Value::Int64(10))
            ])
            .unwrap(),
            "==42, [0, 74], [0, 154], [0, 314], [0, 634], [35, 44], [35, 54], [35, 74]"
        );
        let eq = |v: Value| num(&[(0, v), (1, s("equality"))]).unwrap();
        assert_eq!(
            eq(Value::Array(
                vec![
                    Value::Int64(3),
                    Value::Int64(1),
                    Value::Null,
                    Value::Int64(3)
                ]
                .into()
            )),
            "==1, ==3"
        );
        let pt = |v: i64| {
            num(&[
                (0, Value::Int64(v)),
                (2, s("prefixtree")),
                (3, Value::Int64(10)),
                (4, Value::Int64(100)),
            ])
            .unwrap()
        };
        assert_eq!(
            pt(42),
            "==42, [12, 9223372036854775807], [14, 9223372036854775807], [18, 9223372036854775807], [26, 9223372036854775807], [42, 9223372036854775807], [42, 42], [42, 43], [42, 45], [42, 49], [42, 57], [42, 73]"
        );
        assert_eq!(pt(5), "==5, [10, 10]");

        let float = |v: f64, opts: &[(usize, Value)]| {
            let mut a = named(opts, 8);
            a[0] = Value::Float64(v);
            debug(tokens::tokenize_number(&a, false, true)).unwrap()
        };
        const W: &str = "<warning(printed values for DOUBLE tokens are approximate)>";
        assert_eq!(
            float(1.5, &[]),
            format!(
                "==1.5, [1e-323, 1e189), [1e-323, 1e701), [0, 2.00000000000001e0), [0, 4.00000000000001e0), [1e0, 2.00000000000001e0), [1.4e0, 1.50000000000001e0), [1.4e0, 1.60000000000001e0), [1.4e0, 1.80000000000001e0), [1.5e0, 1.50000000000001e0), [1.5e0, 1.60000000000001e0), [1e-67, 1e61), [1e-67, 1e189), [1e-3, 1e1), [1e-3, 1e5), [1e-3, 1e13), [1e-3, 1e29), [1e-3, 1e61), [1e-1, 1e1), [1e0, 1e1), {W}"
            )
        );
        assert_eq!(
            float(-2.75, &[(7, Value::Int64(2))]),
            format!(
                "==-2.75, [-1e189, -1e-323), [-1e701, -1e-323), [-4.1e0, -0), [-3.1e0, -2e0), [-4.1e0, -2e0), [-2.9e0, -2.4e0), [-2.9e0, -2.6e0), [-2.9e0, -2.7e0), [-2.9e0, -2.8e0), [-3.0e0, -2.8e0), [-3.1e0, -2.8e0), [-1e61, -1e-67), [-1e189, -1e-67), [-1e1, -1e-3), [-1e5, -1e-3), [-1e13, -1e-3), [-1e29, -1e-3), [-1e61, -1e-3), [-1e1, -1e-1), [-1e1, -1e0), {W}"
            )
        );
        assert_eq!(
            float(0.0, &[(7, Value::Int64(5))]),
            format!(
                "==0, [1e-323, 1e-322), [1e-323, 1e-321), [1e-323, 1e-319), [1e-323, 1e-315), [1e-323, 1e-307), [1e-323, 1e-291), [1e-323, 1e-259), [1e-323, 1e-195), [1e-323, 1e-67), [1e-323, 1e189), [1e-323, 1e701), [0, 0.0001e-323), [0, 1.0001e-323), [0, 2.0001e-323), [0, 4.0001e-323), {W}"
            )
        );
        assert_eq!(
            float(f64::NEG_INFINITY, &[]),
            format!("==-inf, [-inf, -inf], {W}")
        );
        assert_eq!(float(f64::NAN, &[]), W);
        let feq = |v: f64| float(v, &[(1, s("equality"))]);
        assert_eq!(feq(1.5), format!("==1.5, {W}"));
        assert_eq!(feq(f64::NAN), W);
        let tree = |alg: &str, v: f64| {
            float(
                v,
                &[
                    (2, s(alg)),
                    (3, Value::Float64(0.0)),
                    (4, Value::Float64(100.0)),
                    (5, Value::Float64(2.5)),
                ],
            )
        };
        assert_eq!(
            tree("logtree", 42.5),
            format!(
                "==42.5, [0, 78.75], [38.75, 43.75], [38.75, 48.75], [38.75, 58.75], [38.75, 78.75], [41.25, 43.75], {W}"
            )
        );
        assert_eq!(
            tree("prefixtree", 42.5),
            format!(
                "==42.5, [3.75, 4.61169e+19], [8.75, 4.61169e+19], [18.75, 4.61169e+19], [38.75, 4.61169e+19], [38.75, 43.75], [38.75, 48.75], [38.75, 58.75], [38.75, 78.75], [41.25, 43.75], {W}"
            )
        );
        assert_eq!(tree("prefixtree", -5.0), format!("==-5, [0, 1.25], {W}"));
        assert_eq!(tree("logtree", f64::NAN), W);
        let feqs = |vs: Vec<Value>| {
            let mut a = named(&[(1, s("equality"))], 8);
            a[0] = Value::Array(vs.into());
            debug(tokens::tokenize_number(&a, false, true)).unwrap()
        };
        assert_eq!(
            feqs(vec![
                Value::Float64(2.5),
                Value::Float64(f64::NAN),
                Value::Null,
                Value::Float64(-0.0),
                Value::Float64(1e300),
                Value::Float64(2.5)
            ]),
            format!("==-0, ==2.5, ==1e+300, {W}")
        );
        assert_eq!(feqs(vec![]), W);
        assert_eq!(fmt_g(-123456.789), "-123457");
        assert_eq!(fmt_g(1e300), "1e+300");
        assert_eq!(fmt_g(0.001234), "0.001234");
        assert_eq!(fmt_g(5e-324), "4.94066e-324");
        assert_eq!(fmt_g(100000.0), "100000");

        let js = |j: &str| debug(tokens::tokenize_json(&[Value::Json(Arc::from(j))])).unwrap();
        assert_eq!(
            js(r#"{"a":{"b":"x y"},"c":[1,2]}"#),
            "\\x0c, \\x0c\\x01\\x61, \\x0c\\x01\\x61\\x0c, \\x0c\\x01\\x61\\x0c\\x01\\x62, \"\\x0c\\x01\\x61\\x0c\\x01\\x62\\rx y\", \\x0c\\x01\\x63, \\x0c\\x01\\x63\\x10, \\x0c\\x01\\x63\\x10\\x12, \\x0c\\x01\\x63\\x10\\\""
        );
        assert_eq!(
            js("[9223372036854775808,18446744073709551615]"),
            "\\x10, \\x10?\\x00\\x00\\x00\\x00\\x00\\x00\\x00?, \\x10?????????"
        );
        assert_eq!(
            js("[0,16,1000,-1,1.5]"),
            "\\x10, \\x10\\x02, \\x10\\n\\x10, \\x10*?\\x03, \\x10\\x1a\\x01, \\x10\\x14\\x00\\x00\\x00\\x00\\x00\\x00??"
        );
    }

    #[test]
    fn escapes_and_quotes_like_spanner() {
        assert_eq!(fmt_token(b"a\"b"), "a\\\"b");
        assert_eq!(fmt_token(b"(x)"), "\"(x)\"");
        assert_eq!(fmt_token(b"\x00\x01ab\xff"), "\\x00\\x01\\x61\\x62?");
        assert_eq!(fmt_token(b"\x0c\x01k\ra,b"), "\"\\x0c\\x01k\\ra,b\"");
        assert_eq!(fmt_token("Ærø".as_bytes()), "Ærø");
        assert_eq!(fmt_token(b"\x10J\xa0\x86\x01"), "\\x10J??\\x01");
    }

    #[test]
    fn log_tree_matches_recordings() {
        let r = log_tree(2, 0, 100, 1, 42);
        assert_eq!(
            r,
            vec![
                (0, 63),
                (32, 47),
                (32, 63),
                (40, 43),
                (40, 47),
                (42, 42),
                (42, 43)
            ]
        );
        let r = log_tree(2, -100, 100, 5, -7);
        assert_eq!(
            r,
            vec![
                (-100, 57),
                (-22, -3),
                (-22, 17),
                (-22, 57),
                (-12, -3),
                (-7, -3)
            ]
        );
        assert_eq!(
            log_tree(2, i64::MIN as i128, i64::MAX as i128, 1, 0).len(),
            64
        );
        assert_eq!(
            log_tree(10, i64::MIN as i128, i64::MAX as i128, 1, 42).len(),
            20
        );
    }
}
