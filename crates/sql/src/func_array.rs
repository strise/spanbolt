//! array functions.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use chrono::Datelike;
use spanbolt_storage::{Date, Numeric, Result, Value};

use crate::cast::numeric_string;
use crate::exec::{Cx, Env, Eval};
use crate::func::{NUMERIC_MAX, ScalarFn, Sig, strict};
use crate::time::{MAX_DAYS, MIN_DAYS, from_naive_date, naive_date};
use crate::types::Type;
use crate::value_ops::{Key, order_cmp, out_of_range, sql_eq, truthy};

/// The emulator's limit on the elements of a generated array.
const MAX_ELEMENTS: i128 = 16_000;

/// Cloud Spanner has no element limit: GENERATE_ARRAY runs out of the query's memory instead.
/// Measured on Cloud Spanner over INT64: 50 million elements fit, 60 million don't.
const PROD_MAX_ELEMENTS: i128 = 50_000_000;
/// The soft limit and the capacity Cloud Spanner's out-of-memory message names.
const PROD_SOFT_LIMIT_BYTES: i128 = 68_157_440;
const PROD_MEMORY_BYTES: i128 = 270_532_608;

/// Cloud Spanner's RESOURCE_EXHAUSTED message for a GENERATE_ARRAY that ran out of memory. Its
/// byte counts don't vary between runs or with the array's size, only with the element type: the
/// evaluator holds `held` bytes (269889661 for INT64, 269816904 for FLOAT64) and its buffer, with
/// a segment of 266241 bytes, can't get the next one of 532481. Cloud Spanner cuts the message at
/// 1021 characters followed by `...`.
fn out_of_memory(held: i128) -> String {
    let (limit, cap) = (PROD_SOFT_LIMIT_BYTES, PROD_MEMORY_BYTES);
    let (segment, requested) = (266_241, 532_481);
    let total = held + segment;
    let runtime = || {
        format!(
            "Query runtime: Total reserved memory: {total} bytes (required memory: {total} bytes, \
             optional memory: 0 bytes); soft limit: {limit} bytes; max capacity: {cap} bytes; \
             max overage: 0 bytes."
        )
    };
    let reservation = |requested: i128, reserved: i128| {
        format!(
            "Requested: {requested} byte(s). Already reserved: {reserved} byte(s). Limit: \
             {limit} byte(s). Memory reservation type: REQUIRED. {}",
            runtime()
        )
    };
    let msg = format!(
        "GenerateArrayEvaluator ran out of memory during buffering one value (original error \
         message 'GenerateArrayEvaluator ran out of memory. {} Details: ColumnValueBuffer cannot \
         reserve {requested} bytes to create a new segment The operation GenerateArrayEvaluator \
         (operator type : REQUIRED) is reserving the most memory ({held} bytes). Max Memory \
         Operator Pool: Total reserved memory: 0 bytes (required memory: 0 bytes, optional \
         memory: 0 bytes); max capacity: {limit} bytes; overage: 0 bytes; max overage: 0 \
         bytes.'). {}",
        reservation(requested, segment),
        reservation(0, held),
    );
    if msg.len() > 1024 {
        format!("{}...", &msg[..1021])
    } else {
        msg
    }
}

fn arr(v: &Value) -> &[Value] {
    match v {
        Value::Array(xs) => xs,
        _ => &[],
    }
}

fn array(v: Vec<Value>) -> Value {
    Value::Array(Arc::from(v))
}

/// GENERATE_ARRAY or GENERATE_DATE_ARRAY, with the limits and messages of the emulator
/// (`--emulator-compat`) or of Cloud Spanner.
#[derive(Clone, Copy)]
struct Gen {
    name: &'static str,
    emulator: bool,
    /// The bytes Cloud Spanner's evaluator holds when an array of this element type runs out of
    /// memory.
    held: i128,
}

impl Gen {
    fn max_elements(self) -> i128 {
        if self.emulator {
            MAX_ELEMENTS
        } else {
            PROD_MAX_ELEMENTS
        }
    }

    fn too_many(self) -> spanbolt_storage::Error {
        if self.emulator {
            out_of_range("Cannot generate arrays with more than 16000 elements.")
        } else {
            spanbolt_storage::Error::new(
                spanbolt_storage::Code::ResourceExhausted,
                out_of_memory(self.held),
            )
        }
    }

    fn step_zero(self) -> spanbolt_storage::Error {
        if self.emulator {
            out_of_range("Sequence step cannot be 0.")
        } else {
            out_of_range(format!("{} step cannot be 0.", self.name))
        }
    }

    fn nan(self) -> spanbolt_storage::Error {
        if self.emulator {
            out_of_range("Sequence start, end, and step cannot be NaN.")
        } else {
            out_of_range(format!("{} start, end, and step cannot be NaN.", self.name))
        }
    }

    /// Element count of `start..=end` by `step` (all scaled to integers).
    fn count(self, start: i128, end: i128, step: i128) -> Result<i128> {
        if step == 0 {
            return Err(self.step_zero());
        }
        let n = if (step > 0 && start > end) || (step < 0 && start < end) {
            0
        } else {
            (end - start) / step + 1
        };
        if n > self.max_elements() {
            return Err(self.too_many());
        }
        Ok(n)
    }
}

fn generate_array(g: Gen, a: &[Value]) -> Result<Value> {
    Ok(match (&a[0], &a[1], a.get(2)) {
        (Value::Int64(s), Value::Int64(e), st) => {
            let step = st.map_or(1, |v| match v {
                Value::Int64(x) => *x,
                _ => 1,
            });
            let n = g.count(*s as i128, *e as i128, step as i128)?;
            array(
                (0..n)
                    .map(|k| Value::Int64((*s as i128 + k * step as i128) as i64))
                    .collect(),
            )
        }
        (Value::Numeric(s), Value::Numeric(e), st) => {
            let step = st.map_or(1_000_000_000, |v| match v {
                Value::Numeric(x) => x.0,
                _ => 1_000_000_000,
            });
            if !g.emulator
                && step != 0
                && ((step > 0 && s.0 <= e.0) || (step < 0 && s.0 >= e.0))
                && (e.0 - s.0) / step + 1 > PROD_MAX_ELEMENTS
            {
                // Over NUMERIC Cloud Spanner counts the elements first, naming the call.
                return Err(out_of_range(format!(
                    "GENERATE_ARRAY({}, {}, {}) would produce too many elements.",
                    numeric_string(*s),
                    numeric_string(*e),
                    numeric_string(Numeric(step))
                )));
            }
            let n = g.count(s.0, e.0, step)?;
            let mut out = Vec::with_capacity(n as usize);
            for k in 0..n {
                let v = s.0 + k * step;
                if v.abs() > NUMERIC_MAX {
                    break;
                }
                out.push(Value::Numeric(Numeric(v)));
            }
            array(out)
        }
        (Value::Float64(s), Value::Float64(e), st) => {
            let step = st.map_or(1.0, |v| match v {
                Value::Float64(x) => *x,
                _ => 1.0,
            });
            if s.is_nan() || e.is_nan() || step.is_nan() {
                return Err(g.nan());
            }
            if step == 0.0 {
                return Err(g.step_zero());
            }
            if (step > 0.0 && s > e) || (step < 0.0 && s < e) {
                return Ok(array(Vec::new()));
            }
            let span = ((e - s) / step).floor();
            if !span.is_finite() && !g.emulator {
                // Cloud Spanner names the call, with the step it defaulted.
                return Err(out_of_range(format!(
                    "GENERATE_ARRAY({}, {}, {}) would produce too many elements.",
                    format_g(*s),
                    format_g(*e),
                    format_g(step)
                )));
            }
            let max = g.max_elements();
            if !span.is_finite() || span + 1.0 > max as f64 {
                return Err(g.too_many());
            }
            let mut out = Vec::new();
            let mut k = 0.0f64;
            loop {
                let v = s + k * step;
                if (step > 0.0 && v > *e) || (step < 0.0 && v < *e) {
                    break;
                }
                out.push(Value::Float64(v));
                if out.len() as i128 > max {
                    return Err(g.too_many());
                }
                k += 1.0;
            }
            array(out)
        }
        _ => return Err(crate::types::unimplemented("GENERATE_ARRAY of this type")),
    })
}

fn add_months(d: Date, months: i64) -> Option<i64> {
    let nd = naive_date(d);
    let total = nd.year() as i64 * 12 + nd.month0() as i64 + months;
    let y = i32::try_from(total.div_euclid(12)).ok()?;
    let m = total.rem_euclid(12) as u32 + 1;
    let last = (28..=31)
        .rev()
        .find(|&dd| chrono::NaiveDate::from_ymd_opt(y, m, dd).is_some())?;
    let r = chrono::NaiveDate::from_ymd_opt(y, m, nd.day().min(last))?;
    Some(from_naive_date(r).0 as i64)
}

fn generate_date_array(g: Gen, a: &[Value]) -> Result<Value> {
    let (Value::Date(s), Value::Date(e)) = (&a[0], &a[1]) else {
        return Ok(Value::Null);
    };
    let (step, part) = match (a.get(2), a.get(3)) {
        (Some(Value::Int64(n)), Some(Value::Int64(p))) => (*n, *p),
        _ => (1, 3),
    };
    if step == 0 {
        return Err(g.step_zero());
    }
    let (days, months) = match part {
        3 => (Some(step as i128), None),
        14 => (Some(step as i128 * 7), None),
        2 => (None, Some(step as i128)),
        6 => (None, Some(step as i128 * 3)),
        1 => (None, Some(step as i128 * 12)),
        _ => {
            return Err(crate::types::unimplemented(
                "GENERATE_DATE_ARRAY of this date part",
            ));
        }
    };
    if let Some(d) = days {
        let n = g.count(s.0 as i128, e.0 as i128, d)?;
        let mut out = Vec::with_capacity(n as usize);
        for k in 0..n {
            let v = s.0 as i128 + k * d;
            if v < MIN_DAYS as i128 || v > MAX_DAYS as i128 {
                break;
            }
            out.push(Value::Date(Date(v as i32)));
        }
        return Ok(array(out));
    }
    let m = i64::try_from(months.unwrap_or(1)).map_err(|_| g.too_many())?;
    let ascending = m > 0;
    let mut out = Vec::new();
    let mut cur = s.0 as i64;
    loop {
        if (ascending && cur > e.0 as i64) || (!ascending && cur < e.0 as i64) {
            break;
        }
        out.push(Value::Date(Date(cur as i32)));
        if out.len() as i128 > g.max_elements() {
            return Err(g.too_many());
        }
        match add_months(Date(cur as i32), m) {
            Some(next) if (MIN_DAYS as i64..=MAX_DAYS as i64).contains(&next) => cur = next,
            _ => break,
        }
    }
    Ok(array(out))
}

/// ARRAY_MIN / ARRAY_MAX: NULL elements are skipped; NULL when nothing is left.
/// A NaN element makes the result NaN for both.
fn array_extreme(xs: &[Value], want: Ordering) -> Value {
    if let Some(nan) = xs.iter().find(|x| match x {
        Value::Float64(f) => f.is_nan(),
        Value::Float32(f) => f.is_nan(),
        _ => false,
    }) {
        return nan.clone();
    }
    let mut best: Option<&Value> = None;
    for x in xs.iter().filter(|x| !x.is_null()) {
        if best.is_none_or(|b| order_cmp(x, b) == want) {
            best = Some(x);
        }
    }
    best.cloned().unwrap_or(Value::Null)
}

/// ARRAY_FIRST / ARRAY_LAST.
fn end(xs: &[Value], fname: &str, last: bool) -> Result<Value> {
    let v = if last { xs.last() } else { xs.first() };
    v.cloned().ok_or_else(|| {
        out_of_range(format!(
            "{fname} cannot get the {} element of an empty array",
            if last { "last" } else { "first" }
        ))
    })
}

/// ARRAY_SLICE: inclusive offsets, negative ones count from the end, clamped to the array.
fn slice(xs: &[Value], start: i64, end: i64) -> &[Value] {
    let n = xs.len() as i128;
    let norm = |i: i64| {
        let i = i as i128;
        if i < 0 { n + i } else { i }
    };
    let s = norm(start).max(0);
    let e = norm(end).min(n - 1);
    if n == 0 || s > e {
        return &[];
    }
    &xs[s as usize..=e as usize]
}

fn includes(xs: &[Value], target: &Value) -> Value {
    Value::Bool(xs.iter().any(|x| sql_eq(x, target) == Some(true)))
}

fn includes_any(xs: &[Value], targets: &[Value]) -> Value {
    Value::Bool(
        targets
            .iter()
            .any(|t| matches!(includes(xs, t), Value::Bool(true))),
    )
}

fn includes_all(xs: &[Value], targets: &[Value]) -> Value {
    Value::Bool(
        targets
            .iter()
            .all(|t| matches!(includes(xs, t), Value::Bool(true))),
    )
}

/// Checked double arithmetic for the distance functions: an infinite result from finite operands
/// is an overflow, as in GoogleSQL's `Multiply`/`Add`/`Subtract`.
fn checked(x: f64, y: f64, op: char) -> Result<f64> {
    let r = match op {
        '*' => x * y,
        '+' => x + y,
        _ => x - y,
    };
    if r.is_infinite() && x.is_finite() && y.is_finite() {
        return Err(out_of_range(format!(
            "double overflow: {} {op} {}",
            format_g(x),
            format_g(y)
        )));
    }
    Ok(r)
}

/// C's `%g` (six significant digits, trailing zeros dropped), as the distance functions print
/// overflowing operands.
pub(crate) fn format_g(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    let sci = format!("{f:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if (-4..6).contains(&exp) {
        trim(&format!("{f:.*}", (5 - exp) as usize))
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mant), exp.abs())
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Float64(f) => Some(*f),
        Value::Float32(f) => Some(*f as f64),
        Value::Int64(i) => Some(*i as f64),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Distance {
    Cosine,
    Euclidean,
    Dot,
}

impl Distance {
    fn name(self) -> &'static str {
        match self {
            Distance::Cosine => "COSINE_DISTANCE",
            Distance::Euclidean => "EUCLIDEAN_DISTANCE",
            Distance::Dot => "DOT_PRODUCT",
        }
    }
}

fn zero_vector() -> spanbolt_storage::Error {
    spanbolt_storage::Error::invalid_argument("Cannot compute cosine distance against zero vector.")
}

/// The finished distance from the sums: the dot product (or squared distance) and the squared
/// norms. None when a cosine distance has a zero vector.
fn finish(kind: Distance, acc: f64, na: f64, nb: f64) -> Option<f64> {
    Some(match kind {
        Distance::Dot => acc,
        Distance::Euclidean => acc.sqrt(),
        Distance::Cosine => {
            if na == 0.0 || nb == 0.0 {
                return None;
            }
            1.0 - acc / (na.sqrt() * nb.sqrt())
        }
    })
}

/// Cloud Spanner's sums over two FLOAT32 arrays, in single precision (the square root and the
/// cosine's division are then done in double). None when a sum overflows FLOAT32: Cloud Spanner
/// then gives the double-precision answer (`ARRAY<FLOAT32>[3e38, 3e38]` against
/// `[3e38, -3e38]`).
fn sums_f32(kind: Distance, a: &[Value], b: &[Value]) -> Option<(f64, f64, f64)> {
    let (mut acc, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (p, q) in a.iter().zip(b) {
        let (Value::Float32(x), Value::Float32(y)) = (p, q) else {
            return None;
        };
        match kind {
            Distance::Dot => acc += x * y,
            Distance::Euclidean => {
                let d = x - y;
                acc += d * d;
            }
            Distance::Cosine => {
                acc += x * y;
                na += x * x;
                nb += y * y;
            }
        }
    }
    [acc, na, nb]
        .iter()
        .all(|v| v.is_finite())
        .then_some((acc as f64, na as f64, nb as f64))
}

/// COSINE_DISTANCE, EUCLIDEAN_DISTANCE and DOT_PRODUCT as Cloud Spanner computes them: a NULL
/// element anywhere is refused before the lengths are compared, a cosine distance checks for a
/// zero vector before summing, and argument errors are INVALID_ARGUMENT.
fn distance_prod(kind: Distance, a: &[Value], b: &[Value]) -> Result<Value> {
    let name = kind.name();
    if a.iter().chain(b).any(Value::is_null) {
        return Err(spanbolt_storage::Error::invalid_argument(format!(
            "{name}: Unable to read Array value. Null array elements are not supported."
        )));
    }
    if a.len() != b.len() {
        return Err(spanbolt_storage::Error::invalid_argument(format!(
            "{name}: Array length mismatch: {} and {}.",
            a.len(),
            b.len()
        )));
    }
    let zero = |xs: &[Value]| xs.iter().all(|x| as_f64(x) == Some(0.0));
    if let Distance::Cosine = kind
        && (zero(a) || zero(b))
    {
        return Err(zero_vector());
    }
    let (acc, na, nb) = match sums_f32(kind, a, b) {
        Some(sums) => sums,
        None => {
            let overflow = |_| out_of_range(format!("{name}: floating point overflow."));
            let (mut acc, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for (p, q) in a.iter().zip(b) {
                let (x, y) = (as_f64(p).unwrap_or(0.0), as_f64(q).unwrap_or(0.0));
                match kind {
                    Distance::Dot => {
                        let xy = checked(x, y, '*').map_err(overflow)?;
                        acc = checked(acc, xy, '+').map_err(overflow)?
                    }
                    Distance::Euclidean => {
                        let d = checked(x, y, '-').map_err(overflow)?;
                        acc = checked(acc, checked(d, d, '*').map_err(overflow)?, '+')
                            .map_err(overflow)?;
                    }
                    Distance::Cosine => {
                        let xy = checked(x, y, '*').map_err(overflow)?;
                        let xx = checked(x, x, '*').map_err(overflow)?;
                        let yy = checked(y, y, '*').map_err(overflow)?;
                        acc = checked(acc, xy, '+').map_err(overflow)?;
                        na = checked(na, xx, '+').map_err(overflow)?;
                        nb = checked(nb, yy, '+').map_err(overflow)?;
                    }
                }
            }
            (acc, na, nb)
        }
    };
    // Squares can still underflow to zero.
    finish(kind, acc, na, nb)
        .map(Value::Float64)
        .ok_or_else(zero_vector)
}

/// COSINE_DISTANCE, EUCLIDEAN_DISTANCE and DOT_PRODUCT over two non-NULL arrays as the emulator
/// computes them, in double precision (FLOAT32 and INT64 elements are widened first).
fn distance(kind: Distance, a: &[Value], b: &[Value]) -> Result<Value> {
    if a.len() != b.len() {
        return Err(out_of_range(match kind {
            Distance::Dot => format!(
                "Array arguments to DOT_PRODUCT must have equal length. The given arrays have lengths of {} and {}",
                a.len(),
                b.len()
            ),
            _ => format!("Array length mismatch: {} and {}", a.len(), b.len()),
        }));
    }
    // DOT_PRODUCT checks the whole first array for NULLs before the second; the distances check
    // both arrays at each offset.
    if let Distance::Dot = kind {
        for (which, xs) in [("first", a), ("second", b)] {
            if let Some(i) = xs.iter().position(Value::is_null) {
                return Err(out_of_range(format!(
                    "Cannot compute DOT_PRODUCT with a NULL element, since it is unclear if NULLs should be ignored, counted as a zero value, or another interpretation. The NULL element was found in the {which} array argument at OFFSET {i}"
                )));
            }
        }
    }
    let (mut acc, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (p, q) in a.iter().zip(b) {
        let (x, y) = match (as_f64(p), as_f64(q)) {
            (Some(x), Some(y)) => (x, y),
            (x, _) => {
                let which = if x.is_none() { "first" } else { "second" };
                return Err(out_of_range(format!(
                    "NULL array element in {which} argument"
                )));
            }
        };
        match kind {
            // DOT_PRODUCT's sum overflow carries no operands.
            Distance::Dot => {
                acc = checked(acc, checked(x, y, '*')?, '+')
                    .map_err(|_| out_of_range("double overflow"))?
            }
            Distance::Euclidean => {
                let d = checked(x, y, '-')?;
                acc = checked(acc, checked(d, d, '*')?, '+')?;
            }
            Distance::Cosine => {
                acc = checked(acc, checked(x, y, '*')?, '+')?;
                na = checked(na, checked(x, x, '*')?, '+')?;
                nb = checked(nb, checked(y, y, '*')?, '+')?;
            }
        }
    }
    finish(kind, acc, na, nb)
        .map(Value::Float64)
        .ok_or_else(|| out_of_range("Cannot compute cosine distance against zero vector"))
}

fn vector(sig: &Sig) -> Option<ScalarFn> {
    let kind = match sig.name {
        "cosine_distance" => Distance::Cosine,
        "euclidean_distance" => Distance::Euclidean,
        _ => Distance::Dot,
    };
    if sig.args.len() != 2 {
        return None;
    }
    Some(if sig.emulator_compat {
        strict(move |a| distance(kind, arr(&a[0]), arr(&a[1])))
    } else {
        strict(move |a| distance_prod(kind, arr(&a[0]), arr(&a[1])))
    })
}

/// A compiled inline lambda, called with an element and its offset.
pub type Lambda = Arc<dyn Fn(&Cx, &Env, &Value, usize) -> Result<Value> + Send + Sync>;

/// ARRAY_FILTER, ARRAY_TRANSFORM and ARRAY_INCLUDES with a lambda argument.
pub fn with_lambda(name: &str, arr_ev: Eval, lambda: Lambda) -> Option<Eval> {
    let kind = match name {
        "array_filter" => 0,
        "array_transform" => 1,
        "array_includes" => 2,
        _ => return None,
    };
    Some(Arc::new(move |cx: &Cx, env: &Env| {
        let Value::Array(xs) = arr_ev(cx, env)? else {
            return Ok(Value::Null);
        };
        match kind {
            0 => {
                let mut out = Vec::new();
                for (i, x) in xs.iter().enumerate() {
                    if truthy(&lambda(cx, env, x, i)?) {
                        out.push(x.clone());
                    }
                }
                Ok(array(out))
            }
            1 => {
                let mut out = Vec::with_capacity(xs.len());
                for (i, x) in xs.iter().enumerate() {
                    out.push(lambda(cx, env, x, i)?);
                }
                Ok(array(out))
            }
            _ => {
                for (i, x) in xs.iter().enumerate() {
                    if truthy(&lambda(cx, env, x, i)?) {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(Value::Bool(false))
            }
        }
    }))
}

pub fn lookup(sig: &Sig) -> Option<ScalarFn> {
    Some(match sig.name {
        "array_min" => strict(|a| Ok(array_extreme(arr(&a[0]), Ordering::Less))),
        "array_max" => strict(|a| Ok(array_extreme(arr(&a[0]), Ordering::Greater))),
        "array_first" => strict(|a| end(arr(&a[0]), "ARRAY_FIRST", false)),
        "array_last" => strict(|a| end(arr(&a[0]), "ARRAY_LAST", true)),
        "array_slice" => strict(|a| match (&a[1], &a[2]) {
            (Value::Int64(s), Value::Int64(e)) => Ok(array(slice(arr(&a[0]), *s, *e).to_vec())),
            _ => Ok(Value::Null),
        }),
        "array_includes" => strict(|a| Ok(includes(arr(&a[0]), &a[1]))),
        "array_includes_any" => strict(|a| Ok(includes_any(arr(&a[0]), arr(&a[1])))),
        "array_includes_all" => strict(|a| Ok(includes_all(arr(&a[0]), arr(&a[1])))),
        "cosine_distance" | "euclidean_distance" | "dot_product" => vector(sig)?,
        "array_length" => strict(|a| Ok(Value::Int64(arr(&a[0]).len() as i64))),
        "array_to_string" => strict(|a| {
            let bytes_kind = matches!(a[1], Value::Bytes(_));
            let raw = |v: &Value| -> Vec<u8> {
                match v {
                    Value::String(x) => x.as_bytes().to_vec(),
                    Value::Bytes(x) => x.to_vec(),
                    _ => Vec::new(),
                }
            };
            let delim = raw(&a[1]);
            let null_text = a.get(2).map(raw);
            let mut out: Vec<u8> = Vec::new();
            let mut first = true;
            for x in arr(&a[0]) {
                let piece = match (x, &null_text) {
                    (Value::Null, None) => continue,
                    (Value::Null, Some(t)) => t.clone(),
                    (v, _) => raw(v),
                };
                if !first {
                    out.extend_from_slice(&delim);
                }
                first = false;
                out.extend(piece);
            }
            Ok(if bytes_kind {
                Value::Bytes(Arc::from(out))
            } else {
                Value::String(Arc::from(String::from_utf8_lossy(&out).into_owned()))
            })
        }),
        "array_concat" => strict(|a| {
            let mut out = Vec::new();
            for x in a {
                out.extend_from_slice(arr(x));
            }
            Ok(array(out))
        }),
        "array_reverse" => strict(|a| Ok(array(arr(&a[0]).iter().rev().cloned().collect()))),
        "array_is_distinct" => strict(|a| {
            let mut seen = HashSet::new();
            for x in arr(&a[0]) {
                if !seen.insert(Key(vec![x.clone()])) {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }),
        "generate_array" => match sig.args.first()? {
            t @ (Type::Int64 | Type::Float64 | Type::Numeric) => {
                let g = Gen {
                    name: "GENERATE_ARRAY",
                    emulator: sig.emulator_compat,
                    held: if *t == Type::Float64 {
                        269_816_904
                    } else {
                        269_889_661
                    },
                };
                strict(move |a| generate_array(g, a))
            }
            _ => return None,
        },
        "generate_date_array" => {
            // Never runs out of memory: there are fewer than 4 million dates.
            let g = Gen {
                name: "GENERATE_DATE_ARRAY",
                emulator: sig.emulator_compat,
                held: 269_889_661,
            };
            strict(move |a| generate_date_array(g, a))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMU: Gen = Gen {
        name: "GENERATE_ARRAY",
        emulator: true,
        held: 269_889_661,
    };
    const PROD: Gen = Gen {
        name: "GENERATE_ARRAY",
        emulator: false,
        held: 269_889_661,
    };

    #[test]
    fn float_steps_multiply() {
        let v = generate_array(
            EMU,
            &[
                Value::Float64(0.0),
                Value::Float64(1.0),
                Value::Float64(0.1),
            ],
        );
        let Ok(Value::Array(xs)) = v else {
            panic!("expected an array");
        };
        assert_eq!(xs.len(), 11);
        assert_eq!(xs[3], Value::Float64(0.30000000000000004));
        assert_eq!(xs[6], Value::Float64(0.6000000000000001));
    }

    #[test]
    fn int_edges() {
        let v = generate_array(
            EMU,
            &[
                Value::Int64(i64::MIN),
                Value::Int64(i64::MAX),
                Value::Int64(i64::MAX),
            ],
        );
        let Ok(Value::Array(xs)) = v else {
            panic!("expected an array");
        };
        assert_eq!(xs.len(), 3);
        assert!(generate_array(EMU, &[Value::Int64(1), Value::Int64(16001)]).is_err());
        let Ok(Value::Array(xs)) = generate_array(PROD, &[Value::Int64(1), Value::Int64(16001)])
        else {
            panic!("expected an array");
        };
        assert_eq!(xs.len(), 16001);
        let e = generate_array(PROD, &[Value::Int64(1), Value::Int64(100_000_000)]).unwrap_err();
        assert_eq!(e.code, spanbolt_storage::Code::ResourceExhausted);
    }

    #[test]
    fn out_of_memory_is_cloud_spanners() {
        // conformance/cases/sql/functions.case, arrays_056.
        let int64 = concat!(
            "GenerateArrayEvaluator ran out of memory during buffering one value (original",
            " error message 'GenerateArrayEvaluator ran out of memory. Requested: 532481",
            " byte(s). Already reserved: 266241 byte(s). Limit: 68157440 byte(s). Memory",
            " reservation type: REQUIRED. Query runtime: Total reserved memory: 270155902",
            " bytes (required memory: 270155902 bytes, optional memory: 0 bytes); soft limit:",
            " 68157440 bytes; max capacity: 270532608 bytes; max overage: 0 bytes. Details:",
            " ColumnValueBuffer cannot reserve 532481 bytes to create a new segment The",
            " operation GenerateArrayEvaluator (operator type : REQUIRED) is reserving the",
            " most memory (269889661 bytes). Max Memory Operator Pool: Total reserved memory:",
            " 0 bytes (required memory: 0 bytes, optional memory: 0 bytes); max capacity:",
            " 68157440 bytes; overage: 0 bytes; max overage: 0 bytes.'). Requested: 0",
            " byte(s). Already reserved: 269889661 byte(s). Limit: 68157440 byte(s). Memory",
            " reservation type: REQUIRED. Query runtime: Total reserved memory: 270155902",
            " bytes (required memory: 27...",
        );
        let e = generate_array(PROD, &[Value::Int64(1), Value::Int64(100_000_000)]).unwrap_err();
        assert_eq!(e.code, spanbolt_storage::Code::ResourceExhausted);
        assert_eq!(e.message, int64);
        assert!(out_of_memory(269_816_904).contains("Already reserved: 269816904 byte(s)"));
    }

    #[test]
    fn production_names_the_function() {
        let inf = generate_array(PROD, &[Value::Float64(1.0), Value::Float64(f64::INFINITY)]);
        assert_eq!(
            err(inf),
            "GENERATE_ARRAY(1, inf, 1) would produce too many elements."
        );
        let zero = [Value::Int64(1), Value::Int64(5), Value::Int64(0)];
        assert_eq!(
            err(generate_array(PROD, &zero)),
            "GENERATE_ARRAY step cannot be 0."
        );
        assert_eq!(
            err(generate_array(EMU, &zero)),
            "Sequence step cannot be 0."
        );
    }

    fn f64s(xs: &[Option<f64>]) -> Vec<Value> {
        xs.iter()
            .map(|x| x.map_or(Value::Null, Value::Float64))
            .collect()
    }

    fn err(r: Result<Value>) -> String {
        match r {
            Err(e) => e.message,
            Ok(v) => panic!("expected an error, got {v:?}"),
        }
    }

    #[test]
    fn dot_product_checks_first_array_for_nulls_first() {
        let a = f64s(&[Some(1.0), None]);
        let b = f64s(&[None, Some(4.0)]);
        assert!(err(distance(Distance::Dot, &a, &b)).ends_with("first array argument at OFFSET 1"));
        assert_eq!(
            err(distance(Distance::Cosine, &a, &b)),
            "NULL array element in second argument"
        );
    }

    #[test]
    fn overflow_operands_print_like_printf_g() {
        assert_eq!(format_g(1e308), "1e+308");
        assert_eq!(format_g(1.6899999999999998e308), "1.69e+308");
        assert_eq!(format_g(-1e308), "-1e+308");
        assert_eq!(format_g(123456.7), "123457");
        assert_eq!(format_g(1234567.0), "1.23457e+06");
        assert_eq!(format_g(0.0001), "0.0001");
        assert_eq!(format_g(0.00001234), "1.234e-05");
        assert_eq!(format_g(2.5), "2.5");
    }

    #[test]
    fn production_refuses_nulls_before_comparing_lengths() {
        let a = f64s(&[None]);
        let b = f64s(&[Some(1.0), Some(2.0)]);
        let e = distance_prod(Distance::Dot, &a, &b).unwrap_err();
        assert_eq!(e.code, spanbolt_storage::Code::InvalidArgument);
        assert_eq!(
            e.message,
            "DOT_PRODUCT: Unable to read Array value. Null array elements are not supported."
        );
    }

    #[test]
    fn production_checks_for_a_zero_vector_before_summing() {
        let a = f64s(&[Some(1.3e154), Some(1.3e154)]);
        let b = f64s(&[Some(0.0), Some(0.0)]);
        assert_eq!(
            err(distance_prod(Distance::Cosine, &a, &b)),
            "Cannot compute cosine distance against zero vector."
        );
        assert_eq!(
            err(distance_prod(Distance::Euclidean, &a, &b)),
            "EUCLIDEAN_DISTANCE: floating point overflow."
        );
    }

    #[test]
    fn production_sums_float32_in_single_precision() {
        let f32s = |xs: &[f32]| xs.iter().map(|x| Value::Float32(*x)).collect::<Vec<_>>();
        let (a, b) = (f32s(&[0.1, 0.2]), f32s(&[0.3, 0.7]));
        let got = |k| match distance_prod(k, &a, &b) {
            Ok(Value::Float64(f)) => f,
            r => panic!("{r:?}"),
        };
        assert_eq!(got(Distance::Euclidean), 0.5385165006363984);
        assert_eq!(got(Distance::Dot), 0.17000000178813934);
        assert_eq!(got(Distance::Cosine), 0.00172564658852703);
        // An overflowing FLOAT32 sum falls back to double precision.
        let (a, b) = (f32s(&[3e38, 3e38]), f32s(&[3e38, -3e38]));
        assert_eq!(
            distance_prod(Distance::Euclidean, &a, &b).unwrap(),
            Value::Float64(6.0000000109955115e38)
        );
    }

    #[test]
    fn dot_product_sum_overflow_has_no_operands() {
        let a = f64s(&[Some(1e308), Some(1e308)]);
        let b = f64s(&[Some(1.0), Some(1.0)]);
        assert_eq!(err(distance(Distance::Dot, &a, &b)), "double overflow");
    }
}
