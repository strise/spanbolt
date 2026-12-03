//! GoogleSQL `ValueProto` literals to runtime values, and back for the shim's function
//! evaluators.

use std::sync::Arc;

use googlesql_sys::proto::ValueProto;
use googlesql_sys::proto::value_proto::Value as V;
use spanbolt_storage::{Date, Error, Numeric, Result, Timestamp, Value};

use crate::types::{Type, unimplemented};

/// GoogleSQL serialises NUMERIC as minimal little-endian two's complement of the scaled value.
fn numeric(bytes: &[u8]) -> Result<Numeric> {
    if bytes.len() > 16 {
        return Err(Error::internal("NUMERIC literal too wide"));
    }
    let mut buf = if bytes.last().is_some_and(|b| b & 0x80 != 0) {
        [0xFFu8; 16]
    } else {
        [0u8; 16]
    };
    buf[..bytes.len()].copy_from_slice(bytes);
    Ok(Numeric(i128::from_le_bytes(buf)))
}

/// GoogleSQL interval bytes: micros (i64 LE), days (i32 LE), then a u32 holding the month count
/// (sign in bit 31, magnitude from bit 13) and the sub-microsecond nanos (low 10 bits). The nanos
/// are `micros * 1000 + fraction`, the fraction never negative (googlesql's `IntervalValue`).
fn interval(b: &[u8]) -> Result<spanbolt_storage::Interval> {
    let bad = || Error::internal("bad INTERVAL literal");
    let micros = i64::from_le_bytes(b.get(0..8).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
    let days = i32::from_le_bytes(
        b.get(8..12)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    let mn = u32::from_le_bytes(
        b.get(12..16)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    let months = ((mn & 0x7FFF_FFFF) >> 13) as i32;
    let months = if mn & 0x8000_0000 != 0 {
        -months
    } else {
        months
    };
    let frac = (mn & 0x3FF) as i128;
    Ok(spanbolt_storage::Interval {
        months,
        days,
        nanos: micros as i128 * 1000 + frac,
    })
}

fn interval_bytes(i: &spanbolt_storage::Interval) -> Vec<u8> {
    let micros = i.nanos.div_euclid(1000) as i64;
    let frac = i.nanos.rem_euclid(1000) as u32;
    let mut mn = (i.months.unsigned_abs() << 13) | frac;
    if i.months < 0 {
        mn |= 0x8000_0000;
    }
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&micros.to_le_bytes());
    out.extend_from_slice(&i.days.to_le_bytes());
    out.extend_from_slice(&mn.to_le_bytes());
    out
}

/// Minimal little-endian two's complement, as GoogleSQL serialises NUMERIC.
fn numeric_bytes(n: Numeric) -> Vec<u8> {
    let mut b = n.0.to_le_bytes().to_vec();
    while b.len() > 1 {
        let (last, prev) = (b[b.len() - 1], b[b.len() - 2]);
        if (last == 0 && prev & 0x80 == 0) || (last == 0xFF && prev & 0x80 != 0) {
            b.pop();
        } else {
            break;
        }
    }
    b
}

/// A runtime value as the shim's function evaluators take it: GoogleSQL's `ValueProto`, with
/// PostgreSQL's numeric and jsonb as their normalized text and an oid as its `int64_value`.
/// NULL is the empty proto.
pub fn to_proto(v: &Value) -> Result<ValueProto> {
    let value = match v {
        Value::Null => None,
        Value::Bool(b) => Some(V::BoolValue(*b)),
        Value::Int64(i) => Some(V::Int64Value(*i)),
        Value::Float32(f) => Some(V::FloatValue(*f)),
        Value::Float64(f) => Some(V::DoubleValue(*f)),
        Value::Numeric(n) => Some(V::NumericValue(numeric_bytes(*n))),
        Value::String(s) => Some(V::StringValue(s.to_string())),
        Value::Bytes(b) => Some(V::BytesValue(b.to_vec())),
        Value::Date(d) => Some(V::DateValue(d.0)),
        Value::Timestamp(t) => Some(V::TimestampValue(prost_types::Timestamp {
            seconds: t.secs,
            nanos: t.nanos as i32,
        })),
        Value::Json(s) => Some(V::JsonValue(s.to_string())),
        Value::Interval(i) => Some(V::IntervalValue(interval_bytes(i))),
        Value::Uuid(u) => Some(V::UuidValue(u.to_be_bytes().to_vec())),
        Value::PgNumeric(n) => Some(V::StringValue(n.as_str().to_string())),
        Value::PgJsonb(s) => Some(V::StringValue(s.to_string())),
        Value::Array(a) => Some(V::ArrayValue(googlesql_sys::proto::value_proto::Array {
            element: a.iter().map(to_proto).collect::<Result<_>>()?,
        })),
        Value::Struct(f) => Some(V::StructValue(googlesql_sys::proto::value_proto::Struct {
            field: f.iter().map(to_proto).collect::<Result<_>>()?,
        })),
        Value::TokenList(_) => return Err(unimplemented("A TOKENLIST argument")),
    };
    Ok(ValueProto { value })
}

pub fn value(v: Option<&ValueProto>, ty: &Type) -> Result<Value> {
    let Some(inner) = v.and_then(|v| v.value.as_ref()) else {
        return Ok(Value::Null);
    };
    Ok(match (inner, ty) {
        (V::BoolValue(b), _) => Value::Bool(*b),
        (V::Int64Value(i), _) => Value::Int64(*i),
        (V::Int32Value(i), _) => Value::Int64(*i as i64),
        // Enum arguments (date parts, etc.) are passed as their numbers.
        (V::EnumValue(i), _) => Value::Int64(*i as i64),
        (V::DoubleValue(f), _) => Value::Float64(*f),
        (V::FloatValue(f), _) => Value::Float32(*f),
        // The shim serializes PostgreSQL's numeric and jsonb literals as their normalized text.
        (V::StringValue(s), Type::PgNumeric) => Value::PgNumeric(
            spanbolt_storage::value::PgNumeric::from_normalized(Arc::from(s.as_str())),
        ),
        (V::StringValue(s), Type::PgJsonb) => Value::PgJsonb(Arc::from(s.as_str())),
        (V::StringValue(s), _) => Value::String(Arc::from(s.as_str())),
        (V::BytesValue(b), _) => Value::Bytes(Arc::from(b.as_slice())),
        (V::ProtoValue(b), _) => Value::Bytes(Arc::from(b.as_slice())),
        (V::DateValue(d), _) => Value::Date(Date(*d)),
        (V::TimestampValue(t), _) => Value::Timestamp(Timestamp {
            secs: t.seconds,
            nanos: t.nanos.max(0) as u32,
        }),
        (V::TimestampPicosValue(t), _) => Value::Timestamp(Timestamp {
            secs: t.seconds.unwrap_or(0),
            nanos: (t.picos.unwrap_or(0) / 1000) as u32,
        }),
        (V::NumericValue(b), _) => Value::Numeric(numeric(b)?),
        (V::JsonValue(s), _) => Value::Json(Arc::from(
            spanbolt_storage::value::normalize_json(s).unwrap_or_else(|| s.clone()),
        )),
        (V::UuidValue(b), _) => {
            let arr: [u8; 16] = b
                .as_slice()
                .try_into()
                .map_err(|_| Error::internal("bad UUID literal"))?;
            Value::Uuid(u128::from_be_bytes(arr))
        }
        (V::IntervalValue(b), _) => Value::Interval(interval(b)?),
        (V::TokenlistValue(b), _) => Value::TokenList(Arc::from(b.as_slice())),
        (V::ArrayValue(a), Type::Array(et)) => {
            let mut out = Vec::with_capacity(a.element.len());
            for e in &a.element {
                out.push(value(Some(e), et)?);
            }
            Value::Array(Arc::from(out))
        }
        (V::StructValue(s), Type::Struct(fields)) => {
            let mut out = Vec::with_capacity(s.field.len());
            for (e, (_, t)) in s.field.iter().zip(fields) {
                out.push(value(Some(e), t)?);
            }
            Value::Struct(Arc::from(out))
        }
        _ => return Err(unimplemented("This literal type")),
    })
}

#[cfg(test)]
mod tests {
    use spanbolt_storage::{Interval, Numeric, Value};

    use super::{to_proto, value};
    use crate::types::Type;

    #[test]
    fn values_round_trip_through_value_proto() {
        let cases = [
            (
                Value::Interval(Interval {
                    months: -14,
                    days: 3,
                    nanos: -1_500,
                }),
                Type::Interval,
            ),
            (
                Value::Interval(Interval {
                    months: 7,
                    days: -2,
                    nanos: 86_400_000_000_123,
                }),
                Type::Interval,
            ),
            (Value::Numeric(Numeric(-1_000_000_000)), Type::Numeric),
            (Value::Numeric(Numeric(128)), Type::Numeric),
            (Value::Numeric(Numeric(-129)), Type::Numeric),
            (
                Value::Uuid(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10),
                Type::Uuid,
            ),
        ];
        for (v, t) in cases {
            let p = to_proto(&v).unwrap();
            assert_eq!(value(Some(&p), &t).unwrap(), v, "{v:?}");
        }
    }
}
