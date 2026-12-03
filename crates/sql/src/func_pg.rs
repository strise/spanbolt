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
        name if name.starts_with("pg.") => evaluator(sig),
        _ => None,
    }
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
        let out = function.call(args).map_err(|mut e| {
            if !compat {
                e.message = production_message(&name, &e.message);
            }
            shim_error(e)
        })?;
        crate::literal::value(Some(&out), &ret)
    }))
}

/// Cloud Spanner's wording of a PostgreSQL error where it differs from the emulator's: numeric
/// arithmetic reports its own errors, and a multi-line ereport (with a detail or hint) comes back
/// C-escaped.
fn production_message(name: &str, message: &str) -> String {
    let arithmetic = matches!(
        name,
        "$add" | "$subtract" | "$multiply" | "$divide" | "$unary_minus" | "mod"
    );
    match message {
        "[ERROR] division by zero" if name == "mod" => "Attempting to mod by 0.".to_string(),
        "[ERROR] division by zero" if arithmetic => "Attempting to divide by 0.".to_string(),
        m if arithmetic && m.starts_with("[ERROR] ") => m["[ERROR] ".len()..].to_string(),
        m => crate::pg_query::prod_multiline(m),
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
        Value::String(s) => parse_numeric(s)?,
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

/// `string_to_pg_jsonb_conv`. The emulator's message for invalid JSON is nlohmann's, which this
/// parser doesn't reproduce word for word.
fn jsonb(s: &str) -> Result<String> {
    pg_jsonb::normalize(s).map_err(|e| match e {
        pg_jsonb::ParseError::NulCharacter => Error::invalid_argument(
            "unsupported Unicode escape sequence \n DETAIL: \\u0000 cannot be converted to text.",
        ),
        pg_jsonb::ParseError::NumberTooLarge => Error::invalid_argument(format!(
            "Error parsing user input JSON : number out of range: {s}"
        )),
        pg_jsonb::ParseError::Syntax => Error::invalid_argument(format!(
            "Error parsing user input JSON : syntax error while parsing value: {s}"
        )),
    })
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
        _ => {
            let (shown, more) = if input.len() > 1000 {
                (&input[..1000], "...")
            } else {
                (input, "")
            };
            Err(Error::new(
                Code::OutOfRange,
                format!("\"{shown}{more}\" is out of range for type {ty}"),
            ))
        }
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
    use super::{production_message, quote_identifier};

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
