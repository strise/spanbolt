//! The `pg.*` functions the PostgreSQL translator emits for plain-type comparisons and ordering.
//! The rest (#230) stay UNIMPLEMENTED.

use googlesql_sys::proto::TypeKind;
use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::value_proto::Value as V;
use googlesql_sys::proto::{AnyResolvedExprProto, ResolvedFunctionCallBaseProto};
use spanbolt_storage::{Code, Error, Result, Value};

use crate::func::{ScalarFn, Sig, strict};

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
        _ => None,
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
/// The value (or the cast's error) is computed when the statement is planned. Other uses of
/// NUMERIC values wait for the type (#229). An integer that doesn't fit is worded as production
/// words it, or as the emulator does when `emulator`.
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
    Some(match name {
        "pg.cast_to_double" => match text.parse::<f64>() {
            Ok(x) if !x.is_infinite() => Ok(Value::Float64(x)),
            _ => Err(Error::new(
                Code::OutOfRange,
                format!("Cannot cast to double from {text}"),
            )),
        },
        "pg.cast_to_float" => match text.parse::<f32>() {
            Ok(x) if !x.is_infinite() => Ok(Value::Float32(x)),
            _ => Err(Error::new(
                Code::OutOfRange,
                format!("Cannot cast to float from {text}"),
            )),
        },
        "pg.cast_to_int64" => numeric_to_int8(text).map(Value::Int64).map_err(|e| {
            if emulator || e.code != Code::OutOfRange {
                e
            } else {
                Error::new(
                    Code::OutOfRange,
                    format!("Cannot cast to INT64 from {text}"),
                )
            }
        }),
        _ => Ok(Value::string(text)),
    })
}

/// PostgreSQL's `numeric_int8`: rounds half away from zero.
fn numeric_to_int8(text: &str) -> Result<i64> {
    if text.eq_ignore_ascii_case("nan") {
        return Err(Error::invalid_argument("cannot convert NaN to bigint"));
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
