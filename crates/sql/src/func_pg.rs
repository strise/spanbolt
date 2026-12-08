//! The `pg.*` functions the PostgreSQL translator emits. Comparisons, ordering and the simple
//! casts between PostgreSQL's own types (numeric, jsonb, oid) and the plain ones are here in Rust.
//! Everything else runs the emulator's own evaluator in the shim (`googlesql_sys::pg::Function`):
//! numeric arithmetic, to_char and friends, regular expressions, jsonb and date/time functions,
//! which spanner_pg evaluates with PostgreSQL's C code. The handle is made when the call is
//! planned, so a query that calls no such function never crosses the FFI.

use googlesql_sys::proto::TypeKind;
use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::value_proto::Value as V;
use googlesql_sys::proto::{AnyResolvedExprProto, ResolvedFunctionCallBaseProto};
use spanbolt_storage::pg_jsonb;
use spanbolt_storage::pg_numeric::{self, ParseError};
use spanbolt_storage::value::PgNumeric;
use spanbolt_storage::{Code, Error, Result, Value};

use crate::func::{ScalarFn, Sig, strict};
use crate::types::{Type, gsql_name};

pub fn lookup(sig: &Sig) -> Option<ScalarFn> {
    match sig.name {
        // spanner_pg wraps both sides of a double comparison, and double GROUP BY, DISTINCT and
        // ORDER BY keys, so they follow PostgreSQL: NaN equals NaN and sorts above every number,
        // -0 equals 0.
        "pg.map_double_to_int" | "pg.map_float_to_int" => Some(strict(|a| {
            Ok(match a[0] {
                Value::Float64(x) => Value::Int64(map_double_to_int(x)),
                Value::Float32(x) => Value::Int64(map_double_to_int(f64::from(x))),
                _ => Value::Null,
            })
        })),
        "pg.cast_to_numeric" if (1..=3).contains(&sig.args.len()) => {
            let emulator = sig.emulator_compat;
            Some(crate::func::f(move |_, a| cast_to_numeric(a, emulator)))
        }
        "pg.cast_to_double" | "pg.cast_to_float" | "pg.cast_to_int64" | "pg.cast_to_string"
            if matches!(sig.args, [Type::PgNumeric]) =>
        {
            let to = match sig.name {
                "pg.cast_to_double" => Type::Float64,
                "pg.cast_to_float" => Type::Float32,
                "pg.cast_to_int64" => Type::Int64,
                _ => Type::String(None),
            };
            let emulator = sig.emulator_compat;
            Some(strict(move |a| match cast(&a[0], &Type::PgNumeric, &to) {
                Some(Err(e)) if !emulator => Err(prod_numeric_cast_error(e, &a[0], &to)),
                Some(r) => r,
                None => Err(Error::internal("bad pg.cast_to_* input")),
            }))
        }
        // Cloud Spanner takes numerics here; the emulator's evaluator refuses them.
        "pg.greatest" | "pg.least"
            if !sig.emulator_compat && sig.args.iter().all(|t| *t == Type::PgNumeric) =>
        {
            let greatest = sig.name == "pg.greatest";
            Some(crate::func::f(move |_, a| Ok(numeric_extreme(a, greatest))))
        }
        // Cloud Spanner quotes only where PostgreSQL must; the emulator always quotes.
        "pg.quote_ident" if !sig.emulator_compat && matches!(sig.args, [Type::String(_)]) => {
            Some(strict(|a| match &a[0] {
                Value::String(s) => Ok(Value::String(quote_identifier(s).into())),
                _ => Err(Error::internal("bad pg.quote_ident input")),
            }))
        }
        // Cloud Spanner normalises the object like any jsonb: keys sorted, the last of duplicates
        // kept. The emulator's evaluator keeps them as written.
        "pg.jsonb_build_object" if !sig.emulator_compat => {
            let build = evaluator(sig)?;
            Some(crate::func::f(move |cx, a| match build(cx, a)? {
                Value::PgJsonb(j) => pg_jsonb::normalize(&j)
                    .map(|n| Value::PgJsonb(n.into()))
                    .map_err(|_| Error::internal("jsonb_build_object built invalid jsonb")),
                v => Ok(v),
            }))
        }
        // The emulator puts a non-array right operand's array first (`3 || [4]` is `[4, 3]`).
        "pg.jsonb_concat" if !sig.emulator_compat => Some(strict(|a| match a {
            [Value::PgJsonb(l), Value::PgJsonb(r)] => pg_jsonb::concat(l, r)
                .map(|j| Value::PgJsonb(j.into()))
                .map_err(|_| Error::internal("bad pg.jsonb_concat input")),
            _ => Err(Error::internal("bad pg.jsonb_concat input")),
        })),
        // `#>` and `#>>`: Cloud Spanner's functions, which the emulator lacks (its translator only
        // emits them in a production translation). A NULL step anywhere in the path is NULL.
        "pg.jsonb_extract_path" | "pg.jsonb_extract_path_text" => {
            let as_text = sig.name == "pg.jsonb_extract_path_text";
            Some(strict(move |a| match a {
                [Value::PgJsonb(doc), Value::Array(path)] => {
                    let steps: Option<Vec<&str>> = path
                        .iter()
                        .map(|v| match v {
                            Value::String(s) => Some(&**s),
                            _ => None,
                        })
                        .collect();
                    Ok(
                        match steps.and_then(|s| pg_jsonb::extract_path(doc, &s, as_text)) {
                            Some(v) if as_text => Value::String(v.into()),
                            Some(v) => Value::PgJsonb(v.into()),
                            None => Value::Null,
                        },
                    )
                }
                _ => Err(Error::internal("bad pg.jsonb_extract_path input")),
            }))
        }
        // Cloud Spanner folds case per character (Unicode simple case folding); the emulator's
        // evaluator matches bytes and folds ASCII only.
        "pg.ilike" | "pg.not_ilike" if !sig.emulator_compat => {
            let negate = sig.name == "pg.not_ilike";
            // A pattern ending in the escape character is PostgreSQL's error.
            let emulator = evaluator(sig)?;
            Some(crate::func::f(move |cx, a| match a {
                [Value::String(t), Value::String(p)] => match ilike(t, p) {
                    Some(m) => Ok(Value::Bool(m != negate)),
                    None => emulator(cx, a),
                },
                _ => emulator(cx, a),
            }))
        }
        // `L` is the currency symbol of spanner_pg's en_US.UTF-8 locale, which the shim only has
        // where the host has that locale: `$` in Cloud Spanner, a space in the emulator's image.
        "pg.to_char"
            if matches!(
                sig.args.first(),
                Some(Type::Int64 | Type::Float64 | Type::Float32 | Type::PgNumeric)
            ) =>
        {
            let to_char = evaluator(sig)?;
            let symbol = if sig.emulator_compat { " " } else { "$" };
            Some(crate::func::f(move |cx, a| match a {
                [n, Value::String(f)] if f.contains(['L', 'l']) => {
                    let f = Value::string(&currency_format(f, symbol));
                    to_char(cx, &[n.clone(), f])
                }
                _ => to_char(cx, a),
            }))
        }
        name if name.starts_with("pg.") => evaluator(sig),
        _ => None,
    }
}

/// formatting.c's number format keywords in its table order; the first that matches wins.
const NUM_KEYWORDS: &[&str] = &[
    ",", ".", "0", "9", "B", "C", "D", "EEEE", "FM", "G", "L", "MI", "PL", "PR", "RN", "SG", "SP",
    "S", "TH", "V", "b", "c", "d", "eeee", "fm", "g", "l", "mi", "pl", "pr", "rn", "sg", "sp", "s",
    "th", "v",
];

/// A number format with each `L` (currency symbol) keyword replaced by `symbol` as a quoted
/// literal, which to_char copies to the output as it would the symbol. Tokenised as
/// formatting.c's `parse_format` does, so `PL`, `"L"` and a backslash-quoted `"` keep their
/// meaning.
fn currency_format(format: &str, symbol: &str) -> String {
    let mut out = String::with_capacity(format.len() + 4);
    let mut rest = format;
    while let Some(c) = rest.chars().next() {
        if let Some(k) = NUM_KEYWORDS.iter().find(|k| rest.starts_with(**k)) {
            if *k == "L" || *k == "l" {
                out.push('"');
                out.push_str(symbol);
                out.push('"');
            } else {
                out.push_str(k);
            }
            rest = &rest[k.len()..];
            continue;
        }
        let len = match c {
            // A quoted literal runs to the next unescaped quote.
            '"' => {
                let mut chars = rest.char_indices().skip(1);
                let mut end = rest.len();
                while let Some((i, c)) = chars.next() {
                    match c {
                        '"' => {
                            end = i + 1;
                            break;
                        }
                        '\\' => {
                            chars.next();
                        }
                        _ => {}
                    }
                }
                end
            }
            '\\' if rest[1..].starts_with('"') => 2,
            c => c.len_utf8(),
        };
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    out
}

/// Cloud Spanner's ILIKE: `%` any run, `_` one character, a backslash escapes the next, compared under
/// simple case folding. `None` when the pattern ends with the escape character.
fn ilike(text: &str, pattern: &str) -> Option<bool> {
    enum P {
        Any,
        One,
        Char(char),
    }
    let mut pat = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        pat.push(match c {
            '%' => P::Any,
            '_' => P::One,
            '\\' => P::Char(fold_case(chars.next()?)),
            c => P::Char(fold_case(c)),
        });
    }
    let text: Vec<char> = text.chars().map(fold_case).collect();
    // Wildcard matching, backtracking to the last `%`.
    let (mut t, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pat.get(p) {
            Some(P::Any) => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            Some(P::One) => {
                t += 1;
                p += 1;
                continue;
            }
            Some(P::Char(c)) if *c == text[t] => {
                t += 1;
                p += 1;
                continue;
            }
            _ => {}
        }
        let Some((sp, st)) = star else {
            return Some(false);
        };
        star = Some((sp, st + 1));
        p = sp + 1;
        t = st + 1;
    }
    Some(pat[p..].iter().all(|x| matches!(x, P::Any)))
}

/// Unicode simple case folding (CaseFolding.txt, statuses C and S): the lowercase letter, except
/// where folding differs from lowercasing (Cherokee folds to capitals; `ſ`, `ς`, `ϐ`, ... fold to
/// their ordinary forms).
fn fold_case(c: char) -> char {
    let cp = u32::from(c);
    let folded = match cp {
        0x13A0..=0x13F5 => cp,
        0x13F8..=0x13FD => cp - 8,
        0xAB70..=0xABBF => cp - 0xAB70 + 0x13A0,
        0x00B5 => 0x03BC,
        0x017F => 0x0073,
        0x0345 | 0x1FBE => 0x03B9,
        0x03C2 => 0x03C3,
        0x03D0 => 0x03B2,
        0x03D1 => 0x03B8,
        0x03D5 => 0x03C6,
        0x03D6 => 0x03C0,
        0x03F0 => 0x03BA,
        0x03F1 => 0x03C1,
        0x03F5 => 0x03B5,
        0x1C80 => 0x0432,
        0x1C81 => 0x0434,
        0x1C82 => 0x043E,
        0x1C83 => 0x0441,
        0x1C84 | 0x1C85 => 0x0442,
        0x1C86 => 0x044A,
        0x1C87 => 0x0463,
        0x1C88 => 0xA64B,
        0x1E9B => 0x1E61,
        _ => {
            let mut lower = c.to_lowercase();
            return match (lower.next(), lower.next()) {
                (Some(l), None) => l,
                _ => c,
            };
        }
    };
    char::from_u32(folded).unwrap_or(c)
}

/// PostgreSQL's GREATEST/LEAST over numerics: NULLs are skipped, NaN is above every number.
fn numeric_extreme(a: &[Value], greatest: bool) -> Value {
    let mut best: Option<&PgNumeric> = None;
    for v in a {
        let Value::PgNumeric(n) = v else { continue };
        let better = best.is_none_or(|b| {
            let ord = n.cmp_value(b);
            if greatest { ord.is_gt() } else { ord.is_lt() }
        });
        if better {
            best = Some(n);
        }
    }
    best.map_or(Value::Null, |n| Value::PgNumeric(n.clone()))
}

/// PostgreSQL's keywords that are not UNRESERVED_KEYWORD (spanner_pg's `parser/kwlist.h`), which
/// `quote_identifier` must quote.
const QUOTED_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "json_array",
    "json_arrayagg",
    "json_object",
    "json_objectagg",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "ssd_to_hdd_spill_timespan",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

/// PostgreSQL's `quote_identifier` (`utils/adt/ruleutils.c`): unchanged when it is a lower-case
/// identifier and no keyword that needs quoting, else in double quotes with `"` doubled.
fn quote_identifier(s: &str) -> String {
    let safe = s
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !QUOTED_KEYWORDS.contains(&s);
    if safe {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
}

/// GoogleSQL functions the translator calls over PostgreSQL's types, with spanner_pg's
/// evaluators in the emulator.
const OVER_PG_TYPES: &[&str] = &[
    "$add",
    "$subtract",
    "$multiply",
    "$divide",
    "$unary_minus",
    "abs",
    "ceil",
    "floor",
    "trunc",
    "mod",
    "div",
    "$subscript",
    "json_query_array",
    "json_type",
    "bool_array",
    "float32_array",
    "float64_array",
    "int64_array",
    "string_array",
    "span_jsonb_set",
];

fn is_pg_type(t: &Type) -> bool {
    match t {
        Type::PgNumeric | Type::PgJsonb | Type::PgOid => true,
        Type::Array(e) => is_pg_type(e),
        _ => false,
    }
}

/// A GoogleSQL function called over PostgreSQL's types (`$add` of two numerics, `$subscript`
/// of a jsonb), which spanner_pg evaluates.
pub fn over_pg_types(sig: &Sig) -> Option<ScalarFn> {
    (OVER_PG_TYPES.contains(&sig.name) && sig.args.iter().any(is_pg_type))
        .then(|| evaluator(sig))
        .flatten()
}

/// absl status codes share gRPC's numbering.
fn status_code(code: i32) -> Code {
    match code {
        4 => Code::DeadlineExceeded,
        5 => Code::NotFound,
        6 => Code::AlreadyExists,
        8 => Code::ResourceExhausted,
        9 => Code::FailedPrecondition,
        10 => Code::Aborted,
        11 => Code::OutOfRange,
        12 => Code::Unimplemented,
        13 => Code::Internal,
        14 => Code::Unavailable,
        _ => Code::InvalidArgument,
    }
}

fn shim_error(e: googlesql_sys::AnalyzeError) -> Error {
    // RET_CHECK messages name the source file; ours sits in Bazel's external repository.
    let message = e
        .message
        .replace("external/+http_archive+spanner_emulator/", "");
    Error::new(status_code(e.code), message)
}

/// The emulator's evaluator for this call, in the shim. None when spanner_pg has none (the
/// planner reports the function as unsupported); an error from making it (a signature its
/// evaluator factory refuses) comes back from every call, as the emulator fails the query.
fn evaluator(sig: &Sig) -> Option<ScalarFn> {
    let args: Vec<String> = sig.args.iter().map(gsql_name).collect();
    let ret = sig.ret.clone();
    // The emulator's to_timestamp reads America/Los_Angeles whatever the database's time zone;
    // Cloud Spanner reads the database's.
    let time_zone = if sig.emulator_compat && sig.name == "pg.to_timestamp" {
        crate::time::DEFAULT_TZ.name()
    } else {
        sig.time_zone
    };
    let function =
        match googlesql_sys::pg::Function::new(sig.name, &args, &gsql_name(&ret), time_zone) {
            Ok(f) => f,
            Err(e) if e.code == 12 => return None,
            Err(e) => {
                let e = shim_error(e);
                return Some(crate::func::f(move |_, _| Err(e.clone())));
            }
        };
    let name = sig.name.to_string();
    let compat = sig.emulator_compat;
    Some(crate::func::f(move |_, a| {
        let args = a
            .iter()
            .map(crate::literal::to_proto)
            .collect::<Result<Vec<_>>>()?;
        let out = match function.call(args) {
            Ok(out) => out,
            Err(e) if compat => return Err(shim_error(e)),
            Err(e) => {
                let e = shim_error(e);
                return match production_outcome(&name, e.code, &e.message) {
                    Production::Error(code, message) => Err(Error::new(code, message)),
                    Production::Null => Ok(Value::Null),
                };
            }
        };
        crate::literal::value(Some(&out), &ret)
    }))
}

/// What Cloud Spanner answers where the emulator's evaluator fails.
#[derive(Debug, PartialEq)]
enum Production {
    Error(Code, String),
    Null,
}

/// Cloud Spanner's answer for a call the emulator's evaluator `name` fails with `code` and
/// `message`, recorded against production (`conformance/cases/pg/jsonb_errors.case`,
/// `numeric_*`, `to_timestamp*`). Every production difference of an evaluator error is here:
/// - numeric arithmetic reports Spanner's own errors, without PostgreSQL's `[ERROR]` prefix;
/// - jsonb_build_object says JSON, not JSONB, of a NULL key;
/// - jsonb_object_keys of an array or scalar is OUT_OF_RANGE, not INVALID_ARGUMENT;
/// - `jsonb -> n` with `n` beyond int32 is NULL, like any index past the end, not an error;
/// - a multi-line ereport (with a detail or hint) comes back C-escaped.
fn production_outcome(name: &str, code: Code, message: &str) -> Production {
    let arithmetic = matches!(
        name,
        "$add" | "$subtract" | "$multiply" | "$divide" | "$unary_minus" | "mod"
    );
    let error = |code, m: &str| Production::Error(code, m.to_string());
    match message {
        "[ERROR] division by zero" if name == "mod" => error(code, "Attempting to mod by 0."),
        "[ERROR] division by zero" if arithmetic => error(code, "Attempting to divide by 0."),
        m if arithmetic && m.starts_with("[ERROR] ") => error(code, &m["[ERROR] ".len()..]),
        "JSONB key must not be null" if name == "pg.jsonb_build_object" => {
            error(code, "JSON key must not be null")
        }
        m if m.starts_with("cannot call jsonb_object_keys on ") => error(Code::OutOfRange, m),
        m if name == "$subscript" && m.starts_with("element overflow, it must be within ") => {
            Production::Null
        }
        m => error(code, &crate::pg_query::prod_multiline(m)),
    }
}

/// Production's error for a numeric cast to a plain type that fails (`e` is the emulator's):
/// NaN and integers that don't fit are worded by Spanner's own cast, not PostgreSQL's.
fn prod_numeric_cast_error(e: Error, v: &Value, to: &Type) -> Error {
    let Value::PgNumeric(n) = v else {
        return e;
    };
    match to {
        Type::Int64 if n.is_nan() => Error::new(Code::OutOfRange, "Cannot cast from NaN"),
        Type::Int64 if e.code == Code::OutOfRange => Error::new(
            Code::OutOfRange,
            format!("Cannot cast to INT64 from {}", n.as_str()),
        ),
        _ => e,
    }
}

/// `pg.cast_to_numeric(value [, precision [, scale]])`, the emulator's `EvalCastToNumeric`.
/// Production takes the precision PostgreSQL takes but a scale only from 0 to the precision, and
/// words its range errors itself.
fn cast_to_numeric(a: &[Value], emulator: bool) -> Result<Value> {
    if a[1..].iter().any(Value::is_null) {
        return Err(Error::invalid_argument(
            "type modifiers must be simple constants or identifiers",
        ));
    }
    let int = |v: &Value| match v {
        Value::Int64(i) => Ok(*i),
        _ => Err(Error::internal("bad pg.cast_to_numeric type modifier")),
    };
    let typmod = match a {
        [_] => None,
        [_, p] => Some((int(p)?, 0)),
        [_, p, s] => Some((int(p)?, int(s)?)),
        _ => return Err(Error::internal("bad pg.cast_to_numeric arguments")),
    };
    if let Some((p, s)) = typmod
        && !emulator
        && (1..=1000).contains(&p)
        && !(0..=p).contains(&s)
    {
        return Err(Error::new(
            Code::OutOfRange,
            format!("NUMERIC scale {s} must be between 0 and precision {p}"),
        ));
    }
    let typmod = typmod
        .map(|(p, s)| pg_numeric::check_typmod(p, s))
        .transpose()
        .map_err(|m| Error::invalid_argument(format!("[ERROR] {m}")))?;
    let n = match &a[0] {
        Value::Null => return Ok(Value::Null),
        Value::Int64(i) => PgNumeric::from_i128(i128::from(*i)),
        Value::Float64(x) => float_to_numeric(*x, 15, emulator)?,
        Value::Float32(x) => float_to_numeric(f64::from(*x), 6, emulator)?,
        Value::String(s) => match pg_numeric::prod_parse_error(s) {
            // Production parses text with its own parser first (no surrounding spaces).
            Some(m) if !emulator => return Err(Error::new(Code::OutOfRange, m)),
            _ => parse_numeric(s)?,
        },
        Value::PgNumeric(n) => n.clone(),
        v => {
            return Err(Error::internal(format!(
                "bad pg.cast_to_numeric input {v:?}"
            )));
        }
    };
    Ok(Value::PgNumeric(match typmod {
        None => n,
        Some((p, s)) => n.apply_typmod(p, s).map_err(|e| match e {
            ParseError::FieldOverflow => {
                let max = i64::from(p) - i64::from(s);
                let bound = if max == 0 {
                    "1".to_string()
                } else {
                    format!("10^{max}")
                };
                if !emulator {
                    return Error::new(
                        Code::OutOfRange,
                        format!(
                            "A field with precision {p}, scale {s} must round to an absolute \
                             value less than {bound}"
                        ),
                    );
                }
                Error::new(
                    Code::OutOfRange,
                    format!(
                        "[ERROR] numeric field overflow Detail: A field with precision {p}, \
                         scale {s} must round to an absolute value less than {bound}."
                    ),
                )
            }
            e => numeric_error(e, n.as_str()),
        })?,
    }))
}

fn unreachable_field_overflow() -> Error {
    Error::internal("numeric field overflow outside a type modifier")
}

fn float_to_numeric(x: f64, digits10: usize, emulator: bool) -> Result<PgNumeric> {
    if x.is_infinite() {
        let code = match emulator {
            true => Code::InvalidArgument,
            false => Code::OutOfRange,
        };
        return Err(Error::new(code, "Cannot cast infinity to PG.NUMERIC"));
    }
    PgNumeric::from_float(x, digits10)
        .ok_or_else(|| Error::internal(format!("cannot convert {x} to PG.NUMERIC")))
}

/// Text to numeric inside a statement (`numeric_in`), with PostgreSQL's errors.
fn parse_numeric(s: &str) -> Result<PgNumeric> {
    PgNumeric::parse(s).map_err(|e| numeric_error(e, s))
}

fn numeric_error(e: ParseError, text: &str) -> Error {
    match e {
        ParseError::Syntax => Error::invalid_argument(format!(
            "[ERROR] invalid input syntax for type numeric: \"{text}\""
        )),
        ParseError::Overflow => {
            Error::new(Code::OutOfRange, "[ERROR] value overflows numeric format")
        }
        ParseError::FieldOverflow => unreachable_field_overflow(),
        ParseError::Infinity => Error::invalid_argument(format!("Invalid NUMERIC value: {text}.")),
    }
}

/// A cast to or from one of PostgreSQL's types (`ResolvedCast` with one of spanner_pg's
/// conversion functions, or a `pg.cast_to_*` call on a numeric). `None` if neither side is one.
/// Oid values are INT64s.
pub fn cast(v: &Value, from: &Type, to: &Type) -> Option<Result<Value>> {
    let r = match (v, from, to) {
        (Value::PgNumeric(n), _, Type::Float64) => {
            numeric_to_float(n, "double").map(Value::Float64)
        }
        (Value::PgNumeric(n), _, Type::Float32) => {
            numeric_to_float(n, "float").map(|x| Value::Float32(x as f32))
        }
        (Value::PgNumeric(n), _, Type::Int64) => numeric_to_int8(n.as_str()).map(Value::Int64),
        (Value::PgNumeric(n), _, Type::String(_)) => Ok(Value::string(n.as_str())),
        (Value::PgJsonb(j), _, Type::PgNumeric) => {
            if !j.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
                Err(jsonb_cast_error(j, "numeric"))
            } else {
                parse_numeric(j).map(Value::PgNumeric)
            }
        }
        (_, _, Type::PgNumeric) => cast_to_numeric(std::slice::from_ref(v), true),
        (Value::String(s), _, Type::PgJsonb) => jsonb(s).map(|j| Value::PgJsonb(j.into())),
        (Value::PgJsonb(j), _, Type::String(_)) => Ok(Value::string(j)),
        (Value::PgJsonb(j), _, Type::Bool) => match &**j {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(jsonb_cast_error(j, "boolean")),
        },
        (Value::PgJsonb(j), _, Type::Int64) => jsonb_to_int64(j).map(Value::Int64),
        (Value::PgJsonb(j), _, Type::Float64) => {
            jsonb_to_float(j, 326, "double precision").map(Value::Float64)
        }
        (Value::PgJsonb(j), _, Type::Float32) => {
            jsonb_to_float(j, 47, "real").map(|x| Value::Float32(x as f32))
        }
        (Value::Int64(i), Type::PgOid, Type::Int64 | Type::PgOid) => Ok(Value::Int64(*i)),
        (Value::Int64(i), Type::PgOid, Type::String(_)) => Ok(Value::string(&i.to_string())),
        (Value::Int64(i), _, Type::PgOid) => {
            if (0..=i64::from(u32::MAX)).contains(i) {
                Ok(Value::Int64(*i))
            } else {
                Err(Error::new(Code::OutOfRange, "bigint out of range"))
            }
        }
        (Value::String(s), _, Type::PgOid) => match s.parse::<i64>() {
            Err(_) => Err(Error::invalid_argument("invalid varchar")),
            // -2147483648..-1 wrap to 2147483648..4294967295.
            Ok(i) if (i64::from(i32::MIN)..0).contains(&i) => Ok(Value::Int64(i + (1 << 32))),
            Ok(i) if (0..=i64::from(u32::MAX)).contains(&i) => Ok(Value::Int64(i)),
            Ok(_) => Err(Error::new(Code::OutOfRange, "varchar out of range")),
        },
        _ => return None,
    };
    Some(r)
}

/// `EvalCastNumericToDouble` / `...ToFloat`: `SimpleAtod` of the text; infinities fail.
fn numeric_to_float(n: &PgNumeric, kind: &str) -> Result<f64> {
    let text = n.as_str();
    let x = if kind == "float" {
        text.parse::<f32>().map(f64::from)
    } else {
        text.parse::<f64>()
    };
    match x {
        Ok(x) if !x.is_infinite() => Ok(x),
        _ => Err(Error::new(
            Code::OutOfRange,
            format!("Cannot cast to {kind} from {text}"),
        )),
    }
}

/// `string_to_pg_jsonb_conv`. Invalid JSON gets nlohmann's message, which both oracles report.
fn jsonb(s: &str) -> Result<String> {
    pg_jsonb::normalize(s).map_err(|e| match e {
        pg_jsonb::ParseError::NulCharacter => Error::invalid_argument(
            "unsupported Unicode escape sequence \n DETAIL: \\u0000 cannot be converted to text.",
        ),
        pg_jsonb::ParseError::NumberOverflow(n) => {
            Error::invalid_argument(spanner_message(format!(
                "Error parsing user input JSON : [json.exception.out_of_range.406] number \
                 overflow parsing '{n}'"
            )))
        }
        pg_jsonb::ParseError::NumberTooLarge(n) => Error::invalid_argument(spanner_message(
            format!("Invalid NUMERIC value: whole component of NUMERIC {n} too large"),
        )),
        pg_jsonb::ParseError::Syntax => Error::invalid_argument(format!(
            "Error parsing user input JSON : {}",
            crate::nlohmann::parse_error(s)
                .unwrap_or_else(|| format!("syntax error while parsing value: {s}"))
        )),
    })
}

/// Spanner cuts an error message longer than 1024 bytes to its first 1021 and `...`.
pub(crate) fn spanner_message(mut m: String) -> String {
    if m.len() > 1024 {
        let mut end = 1021;
        while !m.is_char_boundary(end) {
            end -= 1;
        }
        m.truncate(end);
        m.push_str("...");
    }
    m
}

/// `GetPgJsonbCastErrorMessage`.
fn jsonb_cast_error(j: &str, ty: &str) -> Error {
    let kind = match j.as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        _ => "numeric",
    };
    Error::invalid_argument(format!("cannot cast jsonb {kind} to type {ty}"))
}

/// `GetInt64FromPgJsonb`: the whole part, rounded half away from zero on the first fraction
/// digit.
fn jsonb_to_int64(j: &str) -> Result<i64> {
    if !j.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        return Err(jsonb_cast_error(j, "bigint"));
    }
    let out_of_range = || Error::new(Code::OutOfRange, "bigint out of range");
    let head = &j[..j.len().min(22)];
    let (whole, frac) = head.split_once('.').unwrap_or((head, ""));
    let n: i64 = whole.parse().map_err(|_| out_of_range())?;
    if frac.as_bytes().first().is_some_and(|&d| d > b'4') {
        if n == i64::MAX || n == i64::MIN {
            return Err(out_of_range());
        }
        return Ok(if j.starts_with('-') { n - 1 } else { n + 1 });
    }
    Ok(n)
}

/// `GetFloatingPointFromPgJsonb`: the first `max_len` characters parsed; NaN and infinities fail.
fn jsonb_to_float(j: &str, max_len: usize, ty: &str) -> Result<f64> {
    if !j.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        return Err(jsonb_cast_error(j, ty));
    }
    let input = &j[..j.len().min(max_len)];
    let x = if ty == "real" {
        input.parse::<f32>().map(f64::from)
    } else {
        input.parse::<f64>()
    };
    match x {
        Ok(x) if x.is_finite() => Ok(x),
        _ => Err(float_out_of_range(input, ty)),
    }
}

fn float_out_of_range(input: &str, ty: &str) -> Error {
    let (shown, more) = if input.len() > 1000 {
        (&input[..1000], "...")
    } else {
        (input, "")
    };
    Error::new(
        Code::OutOfRange,
        format!("\"{shown}{more}\" is out of range for type {ty}"),
    )
}

/// Cloud Spanner's error for a CAST of `v` to `to` that failed with the emulator's `e`, recorded
/// against production (`conformance/cases/pg/cast_errors.case`): a jsonb number beyond the float
/// type is quoted whole, where the emulator quotes the characters it parsed, and a jsonb number
/// with too many digits before the point is OUT_OF_RANGE, not INVALID_ARGUMENT.
pub fn production_cast_error(e: Error, v: &Value, to: &Type) -> Error {
    match (v, to) {
        (Value::String(_), Type::PgJsonb)
            if e.message
                .starts_with("Invalid NUMERIC value: whole component of NUMERIC ") =>
        {
            Error::new(Code::OutOfRange, e.message)
        }
        (Value::PgJsonb(j), Type::Float64) if e.code == Code::OutOfRange => {
            float_out_of_range(j, "double precision")
        }
        (Value::PgJsonb(j), Type::Float32) if e.code == Code::OutOfRange => {
            float_out_of_range(j, "real")
        }
        _ => e,
    }
}

/// The text of a PG.NUMERIC literal (the shim serializes its normalized form), `None` for NULL.
/// `Err` if `e` is not one.
fn numeric_literal(e: &AnyResolvedExprProto) -> std::result::Result<Option<&str>, ()> {
    let Some(E::ResolvedLiteralNode(l)) = e.node.as_ref() else {
        return Err(());
    };
    let v = l.value.as_ref().ok_or(())?;
    let t = v.r#type.as_ref().ok_or(())?;
    if t.type_kind != Some(TypeKind::TypeExtended as i32)
        || t.extended_type_name.as_deref() != Some("PG.NUMERIC")
    {
        return Err(());
    }
    match v.value.as_ref().and_then(|x| x.value.as_ref()) {
        None => Ok(None),
        Some(V::StringValue(s)) => Ok(Some(s)),
        Some(_) => Err(()),
    }
}

/// A cast of a PG.NUMERIC literal to a plain type, as the emulator evaluates it: in PostgreSQL
/// `1.5` is NUMERIC, so `double_column > 1.5` and `VALUES (1.5)` into a double column cast one.
/// The value (or the cast's error) is computed when the statement is planned, as the emulator
/// folds it. An integer that doesn't fit is worded as production words it, or as the emulator does
/// when `emulator`.
pub fn numeric_literal_cast(
    name: &str,
    b: &ResolvedFunctionCallBaseProto,
    emulator: bool,
) -> Option<Result<Value>> {
    let [arg] = b.argument_list.as_slice() else {
        return None;
    };
    if !matches!(
        name,
        "pg.cast_to_double" | "pg.cast_to_float" | "pg.cast_to_int64" | "pg.cast_to_string"
    ) {
        return None;
    }
    let text = numeric_literal(arg).ok()?;
    let Some(text) = text else {
        return Some(Ok(Value::Null));
    };
    let to = match name {
        "pg.cast_to_double" => Type::Float64,
        "pg.cast_to_float" => Type::Float32,
        "pg.cast_to_int64" => Type::Int64,
        _ => Type::String(None),
    };
    let n = Value::PgNumeric(PgNumeric::from_normalized(text.into()));
    let r = cast(&n, &Type::PgNumeric, &to)?;
    Some(r.map_err(|e| match emulator {
        true => e,
        false => prod_numeric_cast_error(e, &n, &to),
    }))
}

/// PostgreSQL's `numeric_int8`: rounds half away from zero.
fn numeric_to_int8(text: &str) -> Result<i64> {
    if text.eq_ignore_ascii_case("nan") {
        return Err(Error::new(
            Code::OutOfRange,
            "[ERROR] cannot convert NaN to bigint",
        ));
    }
    let out_of_range = || Error::new(Code::OutOfRange, "[ERROR] bigint out of range");
    let (neg, digits) = match text.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if int.is_empty() && frac.is_empty()
        || !int.bytes().chain(frac.bytes()).all(|c| c.is_ascii_digit())
    {
        return Err(Error::invalid_argument(format!(
            "invalid input syntax for type numeric: \"{text}\""
        )));
    }
    let mut n: i128 = 0;
    for c in int.bytes() {
        n = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(i128::from(c - b'0')))
            .ok_or_else(out_of_range)?;
    }
    if frac.bytes().next().is_some_and(|c| c >= b'5') {
        n += 1;
    }
    let n = if neg { -n } else { n };
    i64::try_from(n).map_err(|_| out_of_range())
}

/// googlesql's checked `Add` on doubles and reals, as the emulator's `pg.sum` uses it: a sum of
/// finite inputs that overflows fails.
pub fn add(a: &Value, b: &Value) -> Result<Value> {
    Ok(match (a, b) {
        (Value::Float64(x), Value::Float64(y)) => {
            let r = x + y;
            if r.is_infinite() && x.is_finite() && y.is_finite() {
                return Err(Error::new(
                    Code::OutOfRange,
                    format!(
                        "double overflow: {} + {}",
                        crate::cast::format_f64(*x),
                        crate::cast::format_f64(*y)
                    ),
                ));
            }
            Value::Float64(r)
        }
        (Value::Float32(x), Value::Float32(y)) => {
            let r = x + y;
            if r.is_infinite() && x.is_finite() && y.is_finite() {
                return Err(Error::new(Code::OutOfRange, "float overflow"));
            }
            Value::Float32(r)
        }
        (Value::PgNumeric(x), Value::PgNumeric(y)) => {
            Value::PgNumeric(x.add(y).map_err(|e| numeric_error(e, ""))?)
        }
        _ => return Err(Error::internal("bad pg.sum input")),
    })
}

/// The emulator's `EvalMapFloatingPointToInt`: an order-preserving map of a double onto INT64.
pub fn map_double_to_int(x: f64) -> i64 {
    if x.is_nan() {
        return i64::MAX;
    }
    // -0.0 (sign bit only) maps to 0, like +0.0.
    let enc = x.to_bits() as i64;
    if enc < 0 { i64::MIN - enc } else { enc }
}

#[cfg(test)]
mod tests {
    use super::{map_double_to_int, numeric_to_int8};

    #[test]
    fn numeric_to_int8_rounds_half_away_from_zero() {
        assert_eq!(numeric_to_int8("2.5").ok(), Some(3));
        assert_eq!(numeric_to_int8("-2.5").ok(), Some(-3));
        assert_eq!(numeric_to_int8("2.49").ok(), Some(2));
        assert_eq!(numeric_to_int8("-9223372036854775808").ok(), Some(i64::MIN));
        assert!(numeric_to_int8("9223372036854775807.5").is_err());
        assert!(numeric_to_int8("NaN").is_err());
    }

    #[test]
    fn map_double_to_int_preserves_postgresql_order() {
        let xs = [
            f64::NEG_INFINITY,
            -1e300,
            -1.5,
            -f64::MIN_POSITIVE,
            0.0,
            f64::MIN_POSITIVE,
            2.0,
            f64::INFINITY,
            f64::NAN,
        ];
        for w in xs.windows(2) {
            assert!(map_double_to_int(w[0]) < map_double_to_int(w[1]), "{w:?}");
        }
        assert_eq!(map_double_to_int(-0.0), map_double_to_int(0.0));
        assert_eq!(map_double_to_int(f64::NAN), map_double_to_int(-f64::NAN));
    }
}

#[cfg(test)]
mod production_tests {
    use super::{Code, Production, production_outcome, quote_identifier};

    fn production_message(name: &str, message: &str) -> String {
        match production_outcome(name, Code::InvalidArgument, message) {
            Production::Error(_, m) => m,
            Production::Null => panic!("{name}: {message} is NULL in production"),
        }
    }

    #[test]
    fn production_jsonb_outcomes() {
        assert_eq!(
            production_outcome(
                "pg.jsonb_build_object",
                Code::InvalidArgument,
                "JSONB key must not be null"
            ),
            Production::Error(Code::InvalidArgument, "JSON key must not be null".into())
        );
        assert_eq!(
            production_outcome(
                "pg.jsonb_object_keys",
                Code::InvalidArgument,
                "cannot call jsonb_object_keys on an array"
            ),
            Production::Error(
                Code::OutOfRange,
                "cannot call jsonb_object_keys on an array".into()
            )
        );
        assert_eq!(
            production_outcome(
                "$subscript",
                Code::InvalidArgument,
                "element overflow, it must be within -2147483648 and 2147483647"
            ),
            Production::Null
        );
    }

    #[test]
    fn production_wording() {
        let to_timestamp = |m| production_message("pg.to_timestamp", m);
        assert_eq!(
            to_timestamp("[ERROR] invalid value \"x\"\nDetail: Must be an integer."),
            "[ERROR] invalid value \\\"x\\\"\\nDetail: Must be an integer."
        );
        assert_eq!(
            to_timestamp("[ERROR] invalid input syntax"),
            "[ERROR] invalid input syntax"
        );
        assert_eq!(
            production_message("mod", "[ERROR] division by zero"),
            "Attempting to mod by 0."
        );
        assert_eq!(
            production_message("$divide", "[ERROR] division by zero"),
            "Attempting to divide by 0."
        );
        assert_eq!(
            production_message("$multiply", "[ERROR] value overflows numeric format"),
            "value overflows numeric format"
        );
    }

    #[test]
    fn quote_identifier_follows_postgresql() {
        assert_eq!(quote_identifier("simple"), "simple");
        assert_eq!(quote_identifier("Mixed Case"), "\"Mixed Case\"");
        assert_eq!(quote_identifier("with\"quote"), "\"with\"\"quote\"");
        assert_eq!(quote_identifier("select"), "\"select\"");
        assert_eq!(quote_identifier("abort"), "abort");
        assert_eq!(quote_identifier(""), "\"\"");
    }
}

#[cfg(test)]
mod function_fidelity_tests {
    use super::{currency_format, fold_case, ilike};

    #[test]
    fn replaces_only_the_currency_keyword() {
        for (format, want) in [
            ("L9G999D99", "\"$\"9G999D99"),
            ("l9D9", "\"$\"9D9"),
            ("99PL", "99PL"),
            ("S99L", "S99\"$\""),
            ("\"L\"9L", "\"L\"9\"$\""),
            ("\\\"L9", "\\\"\"$\"9"),
            ("\"a\\\"L\"L", "\"a\\\"L\"\"$\""),
            ("FMæL", "FMæ\"$\""),
            ("SPL", "SP\"$\""),
        ] {
            assert_eq!(currency_format(format, "$"), want, "{format}");
        }
    }

    /// Recorded from production (`conformance/cases/pg/function_fidelity.case`).
    #[test]
    fn ilike_folds_case_simply() {
        for (text, pattern, want) in [
            ("ÆØÅ", "æøå", Some(true)),
            ("ΣΑΣ", "σας", Some(true)),
            ("Straße", "STRASSE", Some(false)),
            ("\u{212A}", "k", Some(true)),
            ("ı", "I", Some(false)),
            ("ſ", "S", Some(true)),
            ("İ", "i", Some(false)),
            ("ϐ", "Β", Some(true)),
            ("ﬀ", "FF", Some(false)),
            ("ᲀ", "В", Some(true)),
            ("A_B", "a\\_b", Some(true)),
            ("AxB", "a\\_b", Some(false)),
            ("ÅÄ%", "åä\\%", Some(true)),
            ("Ø", "_", Some(true)),
            ("ØØ", "_", Some(false)),
            ("", "%", Some(true)),
            ("ÅSE Øvre", "_se ø%", Some(true)),
            ("ÅSE Øvre", "%ØVRE", Some(true)),
            ("abcabd", "%ab_", Some(true)),
            ("abc", "abc\\", None),
        ] {
            assert_eq!(ilike(text, pattern), want, "{text} ILIKE {pattern}");
        }
        assert_eq!(fold_case('Ꭰ'), 'Ꭰ');
        assert_eq!(fold_case('ꭰ'), 'Ꭰ');
    }
}
