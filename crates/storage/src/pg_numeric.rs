//! PostgreSQL's `numeric` (PostgreSQL-dialect databases): arbitrary precision with `NaN`.
//!
//! A value is the text PostgreSQL's `numeric_out` prints: no exponent, the input's scale kept
//! (`1.50` stays `1.50`), `NaN`. Parsing ports `numeric_in` (PostgreSQL 16: `0x`/`0o`/`0b`
//! integers and `_` digit separators included), which is what the emulator normalises every
//! value with. Spanner has no infinities. Values compare by number, not by text: `1.5 = 1.50`, and
//! `NaN` equals itself and sorts above every number.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Most digits before the decimal point (`NUMERIC_WEIGHT_MAX` base-10000 digits).
pub const MAX_WHOLE_DIGITS: usize = 131_072;
/// Most digits after it (`NUMERIC_DSCALE_MAX`).
pub const MAX_SCALE: usize = 16_383;

/// Why text is not a numeric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// `invalid input syntax for type numeric: "<text>"`.
    Syntax,
    /// `value overflows numeric format`.
    Overflow,
    /// `Infinity` / `-Infinity`: PostgreSQL has them, Spanner doesn't.
    Infinity,
    /// `numeric field overflow`: too many whole digits for a `numeric(precision, scale)`.
    FieldOverflow,
}

/// A PostgreSQL numeric as `numeric_out` prints it. Equality (`==`) is textual; use
/// [`PgNumeric::cmp_value`] for the number's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgNumeric(Arc<str>);

impl PgNumeric {
    /// `numeric_in` then `numeric_out`.
    pub fn parse(s: &str) -> Result<PgNumeric, ParseError> {
        let d = parse_decimal(s)?;
        Ok(match d {
            None => PgNumeric::nan(),
            Some(d) => d.into_numeric()?,
        })
    }

    pub fn nan() -> PgNumeric {
        PgNumeric(Arc::from("NaN"))
    }

    /// Text that is already `numeric_out`'s form (snapshots, the analyser's literals).
    pub fn from_normalized(s: Arc<str>) -> PgNumeric {
        PgNumeric(s)
    }

    pub fn from_i128(v: i128) -> PgNumeric {
        PgNumeric(Arc::from(v.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_nan(&self) -> bool {
        &*self.0 == "NaN"
    }

    /// Sign, integer digits without leading zeros, fraction digits without trailing zeros.
    fn parts(&self) -> (bool, &str, &str) {
        let s = &*self.0;
        let (neg, s) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (int, frac) = s.split_once('.').unwrap_or((s, ""));
        let int = int.trim_start_matches('0');
        let frac = frac.trim_end_matches('0');
        // Zero prints without a sign, but be safe for any input.
        let neg = neg && !(int.is_empty() && frac.is_empty());
        (neg, int, frac)
    }

    /// PostgreSQL's `cmp_numerics`: by value, `NaN` equal to itself and above every number.
    pub fn cmp_value(&self, other: &PgNumeric) -> Ordering {
        match (self.is_nan(), other.is_nan()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => {}
        }
        let (an, ai, af) = self.parts();
        let (bn, bi, bf) = other.parts();
        let mag = || {
            ai.len()
                .cmp(&bi.len())
                .then_with(|| ai.cmp(bi))
                .then_with(|| af.cmp(bf))
        };
        match (an, bn) {
            (false, false) => mag(),
            (true, true) => mag().reverse(),
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
        }
    }

    /// Hashes the number, consistently with [`PgNumeric::cmp_value`].
    pub fn hash_value<H: Hasher>(&self, h: &mut H) {
        if self.is_nan() {
            "NaN".hash(h);
        } else {
            self.parts().hash(h);
        }
    }

    /// Exact `numeric_add`: the larger scale of the two, `NaN` if either is.
    pub fn add(&self, other: &PgNumeric) -> Result<PgNumeric, ParseError> {
        if self.is_nan() || other.is_nan() {
            return Ok(PgNumeric::nan());
        }
        let a = Decimal::from_numeric(self);
        let b = Decimal::from_numeric(other);
        a.add(&b).into_numeric()
    }

    /// `numeric_div`: the quotient rounded half away from zero to `select_div_scale`'s scale
    /// (at least 16 significant digits, at least either input's scale, at most 1000). `NaN` if
    /// either is; `None` for division by zero.
    pub fn div(&self, other: &PgNumeric) -> Option<Result<PgNumeric, ParseError>> {
        if self.is_nan() || other.is_nan() {
            return Some(Ok(PgNumeric::nan()));
        }
        let a = Decimal::from_numeric(self);
        let b = Decimal::from_numeric(other);
        let (wb, fb) = b.pg_weight()?;
        let (wa, fa) = a.pg_weight().unwrap_or((0, 0));
        let mut qweight = wa - wb;
        if fa <= fb {
            qweight -= 1;
        }
        let rscale = (16 - qweight * 4)
            .max(a.scale as i64)
            .max(b.scale as i64)
            .clamp(0, 1000);
        // a / b * 10^rscale = A * 10^(rscale - sa + sb) / B.
        let k = rscale - a.scale as i64 + b.scale as i64;
        let (mut n, mut d) = (a.digits.clone(), b.digits.clone());
        if k >= 0 {
            n.extend(std::iter::repeat_n(0, k as usize));
        } else {
            d.extend(std::iter::repeat_n(0, (-k) as usize));
        }
        let (mut q, r) = divmod(&n, &d);
        if cmp_mag(&add_mag(&r, &r), &d) != Ordering::Less {
            q = add_mag(&q, &[1]);
        }
        Some(
            Decimal {
                neg: a.neg != b.neg,
                digits: q,
                scale: rscale as usize,
            }
            .into_numeric(),
        )
    }

    /// A double or real as the emulator converts it (`FloatingPointToNumeric`): `%.*g` with the
    /// type's `digits10` significant digits (15 for a double, 6 for a real), then `numeric_in`.
    /// `None` for an infinity.
    pub fn from_float(x: f64, digits10: usize) -> Option<PgNumeric> {
        if x.is_nan() {
            return Some(PgNumeric::nan());
        }
        if x.is_infinite() {
            return None;
        }
        // `%g` drops trailing zeros. `numeric_in` gives the scientific form the scale the fixed
        // form would have, so the exponent form is enough.
        let s = format!("{:.*e}", digits10.saturating_sub(1), x);
        let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
        let mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        PgNumeric::parse(&format!("{mantissa}e{exp}")).ok()
    }

    /// PostgreSQL's `apply_typmod` for `numeric(precision, scale)`, on a typmod that
    /// [`check_typmod`] accepted: rounds half away from zero to `scale` digits (a negative scale
    /// rounds left of the point), and fails if the result needs more than `precision - scale`
    /// whole digits. `NaN` passes.
    pub fn apply_typmod(&self, precision: i32, scale: i32) -> Result<PgNumeric, ParseError> {
        if self.is_nan() {
            return Ok(self.clone());
        }
        let d = Decimal::from_numeric(self).round(scale);
        let max_digits = i64::from(precision) - i64::from(scale);
        if let Some(first) = d.digits.iter().position(|&x| x != 0) {
            // 10^(e-1) <= |value| < 10^e.
            let e = (d.digits.len() - d.scale) as i64 - first as i64;
            if e > max_digits {
                return Err(ParseError::FieldOverflow);
            }
        }
        d.into_numeric()
    }
}

/// PostgreSQL's `numerictypmodin` checks (PostgreSQL 16 limits): `precision` in 1..=1000, `scale`
/// in -1000..=1000. The error is PostgreSQL's message.
pub fn check_typmod(precision: i64, scale: i64) -> Result<(i32, i32), String> {
    if !(1..=1000).contains(&precision) {
        return Err(format!(
            "NUMERIC precision {precision} must be between 1 and 1000"
        ));
    }
    if !(-1000..=1000).contains(&scale) {
        return Err(format!(
            "NUMERIC scale {scale} must be between -1000 and 1000"
        ));
    }
    Ok((precision as i32, scale as i32))
}

/// Largest exponent magnitude production Spanner's numeric parser takes (`1e131073` is too
/// large a number, `1e131074` too large an exponent).
const PROD_MAX_EXPONENT: i64 = 131_073;

/// Production Spanner's error for numeric text its parser rejects before PostgreSQL's
/// (`Invalid NUMERIC value: ...`), as recorded from it: `[+-]digits[.digits][(e|E)[+-]digits]`
/// or NaN in any case, scanned left to right, so the first bad character or second point is the
/// one reported. At most 131072 significant whole digits and 16383 fraction digits (trailing
/// zeros count) once the exponent is applied. `None` when that parser takes it (PostgreSQL's
/// then decides).
pub fn prod_parse_error(s: &str) -> Option<String> {
    prod_parse_detail(s).map(|d| format!("Invalid NUMERIC value: {d}"))
}

fn prod_parse_detail(s: &str) -> Option<String> {
    #[derive(Clone, Copy, PartialEq)]
    enum At {
        Whole,
        Fraction,
        ExponentSign,
        Exponent,
    }
    if s.is_empty() {
        return Some("NUMERIC string is empty".into());
    }
    if s.eq_ignore_ascii_case("nan") {
        return None;
    }
    let (mut whole, mut frac, mut exp) = (String::new(), String::new(), String::new());
    let mut exp_neg = false;
    let mut at = At::Whole;
    for (i, c) in s.char_indices() {
        match (at, c) {
            (At::Whole, '+' | '-') if i == 0 => {}
            (At::Whole, '0'..='9') => whole.push(c),
            (At::Fraction, '0'..='9') => frac.push(c),
            (At::Whole, '.') => at = At::Fraction,
            (At::Fraction, '.') => return Some(format!("{s} has more than one decimal point")),
            (At::Whole | At::Fraction, 'e' | 'E') => at = At::ExponentSign,
            (At::ExponentSign, '+' | '-') => {
                exp_neg = c == '-';
                at = At::Exponent;
            }
            (At::ExponentSign | At::Exponent, '0'..='9') => {
                exp.push(c);
                at = At::Exponent;
            }
            _ => return Some(format!("invalidCharacter {c} found in {s}")),
        }
    }
    if matches!(at, At::ExponentSign | At::Exponent) && exp.is_empty() {
        return Some(format!("{s} has empty exponent"));
    }
    let exp = exp.trim_start_matches('0');
    let exp = match exp.parse::<i64>() {
        _ if exp.is_empty() => 0,
        Ok(e) if e <= PROD_MAX_EXPONENT => {
            if exp_neg {
                -e
            } else {
                e
            }
        }
        _ => return Some(format!("{s} has exponent that is too large")),
    };
    if whole.is_empty() && frac.is_empty() {
        return Some(format!("{s} has no whole or fractional component"));
    }
    // Whole digits count from the first nonzero digit; fraction digits are the scale.
    let leading_zeros = whole.chars().chain(frac.chars()).take_while(|&c| c == '0');
    let leading_zeros = leading_zeros.count();
    let significant_whole = match leading_zeros == whole.len() + frac.len() {
        true => 0,
        false => whole.len() as i64 + exp - leading_zeros as i64,
    };
    if significant_whole > MAX_WHOLE_DIGITS as i64 {
        return Some(format!("whole component of NUMERIC {s} too large"));
    }
    if frac.len() as i64 - exp > MAX_SCALE as i64 {
        return Some(format!("fractional component of NUMERIC {s} too large"));
    }
    None
}

/// A finite decimal: `digits` (most significant first) times 10^-`scale`.
#[derive(Debug, Clone)]
struct Decimal {
    neg: bool,
    digits: Vec<u8>,
    scale: usize,
}

impl Decimal {
    fn from_numeric(n: &PgNumeric) -> Decimal {
        let s = n.as_str();
        let (neg, s) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (int, frac) = s.split_once('.').unwrap_or((s, ""));
        Decimal {
            neg,
            digits: int.bytes().chain(frac.bytes()).map(|b| b - b'0').collect(),
            scale: frac.len(),
        }
    }

    fn is_zero(&self) -> bool {
        self.digits.iter().all(|&d| d == 0)
    }

    /// PostgreSQL's base-10000 view: the weight of the most significant nonzero group (0 for the
    /// units group, -1 for the first four fraction digits) and that group's value. `None` for
    /// zero.
    fn pg_weight(&self) -> Option<(i64, u32)> {
        let first = self.digits.iter().position(|&d| d != 0)?;
        let whole = self.digits.len() as i64 - self.scale as i64;
        let power = |i: usize| whole - 1 - i as i64;
        let weight = power(first).div_euclid(4);
        let group = self.digits[first..]
            .iter()
            .enumerate()
            .take_while(|&(j, _)| power(first + j).div_euclid(4) == weight)
            .fold(0u32, |acc, (j, &d)| {
                acc + u32::from(d) * 10u32.pow((power(first + j) - 4 * weight) as u32)
            });
        Some((weight, group))
    }

    /// `numeric_out`, after `make_result`'s range check.
    fn into_numeric(mut self) -> Result<PgNumeric, ParseError> {
        let lead = self
            .digits
            .iter()
            .take(self.digits.len().saturating_sub(self.scale))
            .take_while(|&&d| d == 0)
            .count();
        self.digits.drain(..lead);
        let whole = self.digits.len() - self.scale.min(self.digits.len());
        if whole > MAX_WHOLE_DIGITS || self.scale > MAX_SCALE {
            return Err(ParseError::Overflow);
        }
        let mut out = String::with_capacity(self.digits.len() + 3);
        if self.neg && !self.is_zero() {
            out.push('-');
        }
        if whole == 0 {
            out.push('0');
        }
        // Fewer digits than the scale: pad the fraction with leading zeros.
        let pad = self.scale.saturating_sub(self.digits.len());
        for (i, d) in self.digits.iter().enumerate() {
            if i == whole {
                out.push('.');
                out.extend(std::iter::repeat_n('0', pad));
            }
            out.push((b'0' + d) as char);
        }
        if whole == self.digits.len() && self.scale > 0 {
            out.push('.');
            out.extend(std::iter::repeat_n('0', pad));
        }
        Ok(PgNumeric(Arc::from(out)))
    }

    /// `round_var`: half away from zero to `scale` fraction digits. The result's scale is
    /// `max(scale, 0)`.
    fn round(&self, scale: i32) -> Decimal {
        let target = scale.max(0) as usize;
        if scale >= 0 && target >= self.scale {
            return Decimal {
                neg: self.neg,
                digits: self.rescaled(target),
                scale: target,
            };
        }
        // Digits kept: everything left of position `scale`.
        let drop = self.scale as i64 - i64::from(scale);
        let keep = self.digits.len() as i64 - drop;
        let mut digits = if keep > 0 {
            self.digits[..keep as usize].to_vec()
        } else {
            Vec::new()
        };
        let round_up =
            keep >= 0 && (keep as usize) < self.digits.len() && self.digits[keep as usize] >= 5;
        if round_up {
            digits = add_mag(&digits, &[1]);
        }
        if scale < 0 {
            digits.extend(std::iter::repeat_n(0, (-scale) as usize));
        }
        if digits.is_empty() {
            digits.push(0);
        }
        Decimal {
            neg: self.neg,
            digits,
            scale: target,
        }
    }

    fn rescaled(&self, scale: usize) -> Vec<u8> {
        let mut d = self.digits.clone();
        d.extend(std::iter::repeat_n(0, scale - self.scale));
        d
    }

    fn add(&self, other: &Decimal) -> Decimal {
        let scale = self.scale.max(other.scale);
        let a = self.rescaled(scale);
        let b = other.rescaled(scale);
        if self.neg == other.neg {
            return Decimal {
                neg: self.neg,
                digits: add_mag(&a, &b),
                scale,
            };
        }
        match cmp_mag(&a, &b) {
            Ordering::Less => Decimal {
                neg: other.neg,
                digits: sub_mag(&b, &a),
                scale,
            },
            _ => Decimal {
                neg: self.neg,
                digits: sub_mag(&a, &b),
                scale,
            },
        }
    }
}

fn strip(d: &[u8]) -> &[u8] {
    let lead = d.iter().take_while(|&&x| x == 0).count();
    &d[lead..]
}

fn cmp_mag(a: &[u8], b: &[u8]) -> Ordering {
    let (a, b) = (strip(a), strip(b));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn add_mag(a: &[u8], b: &[u8]) -> Vec<u8> {
    let n = a.len().max(b.len()) + 1;
    let mut out = vec![0u8; n];
    let mut carry = 0u8;
    for i in 0..n {
        let x = if i < a.len() { a[a.len() - 1 - i] } else { 0 };
        let y = if i < b.len() { b[b.len() - 1 - i] } else { 0 };
        let s = x + y + carry;
        out[n - 1 - i] = s % 10;
        carry = s / 10;
    }
    out
}

/// `a - b` for `a >= b`.
fn sub_mag(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = a.to_vec();
    let mut borrow = 0i8;
    for i in 0..a.len() {
        let y = if i < b.len() {
            b[b.len() - 1 - i] as i8
        } else {
            0
        };
        let mut x = a[a.len() - 1 - i] as i8 - y - borrow;
        borrow = 0;
        if x < 0 {
            x += 10;
            borrow = 1;
        }
        out[a.len() - 1 - i] = x as u8;
    }
    out
}

/// Schoolbook long division of magnitudes: quotient and remainder. `d` is not zero.
fn divmod(n: &[u8], d: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let d = strip(d);
    let mut q = Vec::with_capacity(n.len());
    let mut r: Vec<u8> = Vec::with_capacity(d.len() + 1);
    for &digit in n {
        r.push(digit);
        let lead = r.iter().take_while(|&&x| x == 0).count();
        r.drain(..lead);
        let mut count = 0;
        while cmp_mag(&r, d) != Ordering::Less {
            r = sub_mag(&r, d);
            let lead = r.iter().take_while(|&&x| x == 0).count();
            r.drain(..lead);
            count += 1;
        }
        q.push(count);
    }
    (q, r)
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `numeric_in` up to `make_result`: `Ok(None)` is `NaN`.
fn parse_decimal(s: &str) -> Result<Option<Decimal>, ParseError> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && is_space(b[i]) {
        i += 1;
    }
    let numstart = i;
    let mut neg = false;
    match b.get(i) {
        Some(b'+') => i += 1,
        Some(b'-') => {
            neg = true;
            i += 1;
        }
        _ => {}
    }
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let trailing = |mut i: usize| -> Result<(), ParseError> {
        while i < b.len() {
            if !is_space(b[i]) {
                return Err(ParseError::Syntax);
            }
            i += 1;
        }
        Ok(())
    };
    if !at(i).is_ascii_digit() && at(i) != b'.' {
        let starts = |from: usize, word: &str| {
            b.len() >= from + word.len()
                && b[from..from + word.len()].eq_ignore_ascii_case(word.as_bytes())
        };
        if starts(numstart, "NaN") {
            trailing(numstart + 3)?;
            return Ok(None);
        }
        let end = if starts(i, "Infinity") {
            i + 8
        } else if starts(i, "inf") {
            i + 3
        } else {
            return Err(ParseError::Syntax);
        };
        trailing(end)?;
        return Err(ParseError::Infinity);
    }
    let base = match (at(i), at(i + 1)) {
        (b'0', b'x' | b'X') => 16,
        (b'0', b'o' | b'O') => 8,
        (b'0', b'b' | b'B') => 2,
        _ => 10,
    };
    let (d, end) = if base == 10 {
        decimal_digits(b, i, neg)?
    } else {
        non_decimal_digits(b, i + 2, neg, base)?
    };
    trailing(end)?;
    Ok(Some(d))
}

/// `set_var_from_str`: digits, `.`, `_` separators and an exponent.
fn decimal_digits(b: &[u8], mut i: usize, neg: bool) -> Result<(Decimal, usize), ParseError> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let mut have_dp = false;
    if at(i) == b'.' {
        have_dp = true;
        i += 1;
    }
    if !at(i).is_ascii_digit() {
        return Err(ParseError::Syntax);
    }
    let mut digits = Vec::with_capacity(b.len());
    // dweight: the power of ten of the first digit; dscale: digits after the point.
    let mut dweight: i64 = -1;
    let mut dscale: i64 = 0;
    loop {
        let c = at(i);
        if c.is_ascii_digit() {
            digits.push(c - b'0');
            if have_dp {
                dscale += 1;
            } else {
                dweight += 1;
            }
            i += 1;
        } else if c == b'.' {
            if have_dp {
                return Err(ParseError::Syntax);
            }
            have_dp = true;
            i += 1;
            if at(i) == b'_' {
                return Err(ParseError::Syntax);
            }
        } else if c == b'_' {
            i += 1;
            if !at(i).is_ascii_digit() {
                return Err(ParseError::Syntax);
            }
        } else {
            break;
        }
    }
    if matches!(at(i), b'e' | b'E') {
        i += 1;
        let mut eneg = false;
        match at(i) {
            b'+' => i += 1,
            b'-' => {
                eneg = true;
                i += 1;
            }
            _ => {}
        }
        if !at(i).is_ascii_digit() {
            return Err(ParseError::Syntax);
        }
        let mut exp: i64 = 0;
        loop {
            let c = at(i);
            if c.is_ascii_digit() {
                exp = exp * 10 + i64::from(c - b'0');
                if exp > i64::from(i32::MAX / 2) {
                    return Err(ParseError::Overflow);
                }
                i += 1;
            } else if c == b'_' {
                i += 1;
                if !at(i).is_ascii_digit() {
                    return Err(ParseError::Syntax);
                }
            } else {
                break;
            }
        }
        if eneg {
            exp = -exp;
        }
        dweight += exp;
        dscale = (dscale - exp).max(0);
    }
    // `make_result`'s range check, before laying out a value that could be huge.
    if dscale as usize > MAX_SCALE {
        return Err(ParseError::Overflow);
    }
    // The digits stand for digits[k] * 10^(dweight - k).
    let int_len = dweight + 1;
    let Some(first) = digits.iter().position(|&d| d != 0) else {
        return Ok((
            Decimal {
                neg,
                digits: vec![0; dscale as usize],
                scale: dscale as usize,
            },
            i,
        ));
    };
    if int_len - first as i64 > MAX_WHOLE_DIGITS as i64 {
        return Err(ParseError::Overflow);
    }
    // Lay them out from the first significant digit down to 10^-dscale.
    let top = int_len - first as i64; // digits before the point, from the first nonzero one
    let prefix = (-top).max(0) as usize; // fraction zeros before it
    let len = (top.max(0) + dscale) as usize;
    let mut out = Vec::with_capacity(len);
    out.extend(std::iter::repeat_n(0, prefix.min(len)));
    let mut k = first;
    while out.len() < len {
        out.push(digits.get(k).copied().unwrap_or(0));
        k += 1;
    }
    Ok((
        Decimal {
            neg,
            digits: out,
            scale: dscale as usize,
        },
        i,
    ))
}

/// `set_var_from_non_decimal_integer_str`: hex, octal or binary digits with `_` separators.
fn non_decimal_digits(
    b: &[u8],
    mut i: usize,
    neg: bool,
    base: u32,
) -> Result<(Decimal, usize), ParseError> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let digit = |c: u8| (c as char).to_digit(base);
    let first = i;
    // Little-endian base-1e9 limbs.
    let mut limbs: Vec<u64> = vec![0];
    loop {
        let c = at(i);
        if let Some(d) = digit(c) {
            let mut carry = u64::from(d);
            for l in &mut limbs {
                let v = *l * u64::from(base) + carry;
                *l = v % 1_000_000_000;
                carry = v / 1_000_000_000;
            }
            if carry > 0 {
                limbs.push(carry);
            }
            if limbs.len() * 9 > MAX_WHOLE_DIGITS + 9 {
                return Err(ParseError::Overflow);
            }
            i += 1;
        } else if c == b'_' {
            i += 1;
            if digit(at(i)).is_none() {
                return Err(ParseError::Syntax);
            }
        } else {
            break;
        }
    }
    if i == first {
        return Err(ParseError::Syntax);
    }
    let mut text = String::new();
    for (k, l) in limbs.iter().rev().enumerate() {
        if k == 0 {
            text.push_str(&l.to_string());
        } else {
            text.push_str(&format!("{l:09}"));
        }
    }
    Ok((
        Decimal {
            neg,
            digits: text.bytes().map(|c| c - b'0').collect(),
            scale: 0,
        },
        i,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> String {
        match PgNumeric::parse(s) {
            Ok(v) => v.as_str().to_string(),
            Err(e) => format!("{e:?}"),
        }
    }

    #[test]
    fn parses_like_numeric_in_and_prints_like_numeric_out() {
        for (input, want) in [
            ("1.5", "1.5"),
            ("1.50", "1.50"),
            ("  -1.50  ", "-1.50"),
            ("+3", "3"),
            ("007", "7"),
            ("0.000", "0.000"),
            ("-0", "0"),
            ("-0.00", "0.00"),
            (".5", "0.5"),
            ("5.", "5"),
            ("1e3", "1000"),
            ("1.5e3", "1500"),
            ("1.50e1", "15.0"),
            ("1.5E-3", "0.0015"),
            ("-12.345e-2", "-0.12345"),
            ("1_000.000_1", "1000.0001"),
            ("1e1_0", "10000000000"),
            ("0x1F", "31"),
            ("-0o17", "-15"),
            ("0b1_01", "5"),
            ("0xFFFFFFFFFFFFFFFFFFFF", "1208925819614629174706175"),
            ("nan", "NaN"),
            (" NaN ", "NaN"),
            (
                "123456789012345678901234567890.123456789012345678901234567890",
                "123456789012345678901234567890.123456789012345678901234567890",
            ),
        ] {
            assert_eq!(n(input), want, "{input}");
        }
        for bad in [
            "", " ", "abc", "1.2.3", "1e", "1_", "_1", "1._5", "1__0", "--1", "+-1", "-NaN", "1 2",
            "0x", "0xG", "e5", ".", "1e+",
        ] {
            assert_eq!(n(bad), "Syntax", "{bad:?}");
        }
        assert_eq!(n("Infinity"), "Infinity");
        assert_eq!(n("-inf"), "Infinity");
        assert_eq!(n("1e2000000000"), "Overflow");
        assert_eq!(n(&format!("1{}", "0".repeat(MAX_WHOLE_DIGITS))), "Overflow");
        assert_eq!(
            n(&"9".repeat(MAX_WHOLE_DIGITS)),
            "9".repeat(MAX_WHOLE_DIGITS)
        );
        assert_eq!(n(&format!("0.{}", "1".repeat(MAX_SCALE + 1))), "Overflow");
        assert_eq!(n("1e-16383").len(), 16385);
        assert_eq!(n("1e-16384"), "Overflow");
    }

    #[test]
    fn orders_by_value_with_nan_last() {
        let vals = ["-100", "-1.5", "-1", "0", "0.001", "1", "1.25", "10", "NaN"];
        for w in vals.windows(2) {
            let (a, b) = (
                PgNumeric::parse(w[0]).unwrap(),
                PgNumeric::parse(w[1]).unwrap(),
            );
            assert_eq!(a.cmp_value(&b), Ordering::Less, "{w:?}");
            assert_eq!(b.cmp_value(&a), Ordering::Greater, "{w:?}");
        }
        let a = PgNumeric::parse("1.5").unwrap();
        let b = PgNumeric::parse("1.500").unwrap();
        assert_eq!(a.cmp_value(&b), Ordering::Equal);
        assert_eq!(
            PgNumeric::nan().cmp_value(&PgNumeric::nan()),
            Ordering::Equal
        );
        let hash = |v: &PgNumeric| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            v.hash_value(&mut h);
            h.finish()
        };
        assert_eq!(hash(&a), hash(&b));
        assert_eq!(
            hash(&PgNumeric::parse("0").unwrap()),
            hash(&PgNumeric::parse("0.00").unwrap())
        );
    }

    #[test]
    fn adds_exactly() {
        let add = |a: &str, b: &str| {
            PgNumeric::parse(a)
                .unwrap()
                .add(&PgNumeric::parse(b).unwrap())
                .unwrap()
                .as_str()
                .to_string()
        };
        assert_eq!(add("1.5", "2.25"), "3.75");
        assert_eq!(add("1.50", "1"), "2.50");
        assert_eq!(add("-1.5", "1.5"), "0.0");
        assert_eq!(add("1", "-3.5"), "-2.5");
        assert_eq!(add("99999999999999999999", "1"), "100000000000000000000");
        assert_eq!(add("0.001", "-0.01"), "-0.009");
        assert_eq!(add("NaN", "1"), "NaN");
        assert_eq!(PgNumeric::from_i128(-42).as_str(), "-42");
    }

    #[test]
    fn applies_typmods_like_postgresql() {
        let t = |s: &str, p: i32, sc: i32| {
            PgNumeric::parse(s)
                .unwrap()
                .apply_typmod(p, sc)
                .map(|n| n.as_str().to_string())
        };
        assert_eq!(t("1.005", 5, 2).as_deref(), Ok("1.01"));
        assert_eq!(t("-1.005", 5, 2).as_deref(), Ok("-1.01"));
        assert_eq!(t("1.5", 5, 3).as_deref(), Ok("1.500"));
        assert_eq!(t("0.05", 3, 1).as_deref(), Ok("0.1"));
        assert_eq!(t("0.04", 3, 1).as_deref(), Ok("0.0"));
        assert_eq!(t("15", 3, -1).as_deref(), Ok("20"));
        assert_eq!(t("5", 3, -1).as_deref(), Ok("10"));
        assert_eq!(t("4", 3, -1).as_deref(), Ok("0"));
        assert_eq!(t("123.45", 5, 2).as_deref(), Ok("123.45"));
        assert_eq!(t("999.995", 5, 2), Err(ParseError::FieldOverflow));
        assert_eq!(t("1234", 5, 2), Err(ParseError::FieldOverflow));
        assert_eq!(t("0.001", 2, 3).as_deref(), Ok("0.001"));
        assert_eq!(t("0.01", 2, 3).as_deref(), Ok("0.010"));
        assert_eq!(t("0.1", 2, 3), Err(ParseError::FieldOverflow));
        assert_eq!(t("NaN", 2, 1).as_deref(), Ok("NaN"));
        assert!(check_typmod(0, 0).is_err());
        assert!(check_typmod(1001, 0).is_err());
        assert!(check_typmod(10, -1001).is_err());
        assert_eq!(check_typmod(10, -5), Ok((10, -5)));
    }

    #[test]
    fn divides_like_numeric_div() {
        let div = |a: &str, b: &str| {
            PgNumeric::parse(a)
                .unwrap()
                .div(&PgNumeric::parse(b).unwrap())
                .map(|r| r.unwrap().as_str().to_string())
        };
        // Results checked against PostgreSQL 16.
        assert_eq!(div("1", "3").as_deref(), Some("0.33333333333333333333"));
        assert_eq!(div("2", "3").as_deref(), Some("0.66666666666666666667"));
        assert_eq!(div("10", "4").as_deref(), Some("2.5000000000000000"));
        assert_eq!(div("6", "2").as_deref(), Some("3.0000000000000000"));
        assert_eq!(div("1", "8").as_deref(), Some("0.12500000000000000000"));
        assert_eq!(div("100000", "3").as_deref(), Some("33333.333333333333"));
        assert_eq!(div("-7", "2").as_deref(), Some("-3.5000000000000000"));
        assert_eq!(div("1.5", "1").as_deref(), Some("1.50000000000000000000"));
        assert_eq!(div("0", "5").as_deref(), Some("0.00000000000000000000"));
        assert_eq!(div("NaN", "0").as_deref(), Some("NaN"));
        assert_eq!(div("1", "0"), None);
    }

    #[test]
    fn converts_floats_like_printf_g() {
        let f = |x: f64, d: usize| PgNumeric::from_float(x, d).map(|n| n.as_str().to_string());
        assert_eq!(f(0.1, 15).as_deref(), Some("0.1"));
        assert_eq!(f(1.5, 15).as_deref(), Some("1.5"));
        assert_eq!(f(100.0, 15).as_deref(), Some("100"));
        assert_eq!(f(1e20, 15).as_deref(), Some("100000000000000000000"));
        assert_eq!(f(1.5e-5, 15).as_deref(), Some("0.000015"));
        assert_eq!(f(1.0 / 3.0, 15).as_deref(), Some("0.333333333333333"));
        assert_eq!(f(f64::from(0.1f32), 6).as_deref(), Some("0.1"));
        assert_eq!(f(-0.0, 15).as_deref(), Some("0"));
        assert_eq!(f(f64::NAN, 15).as_deref(), Some("NaN"));
        assert_eq!(f(f64::INFINITY, 15), None);
    }

    /// Recorded from production Spanner (`conformance/cases/pg/numeric_text_errors.case`).
    #[test]
    fn production_parser_errors() {
        let e = |s: &str| prod_parse_detail(s);
        let ok = [
            "1.5",
            "-.5",
            "1E5",
            "nan",
            "NaN",
            "1e-0",
            "1000e-3",
            "1e+131071",
        ];
        let ok = ok
            .into_iter()
            .chain(["01e131071", "0.1e131072", "000000e131072"]);
        let ok = ok.chain(["1.5e-16382", "1e-16383", "1e0000000000000000000005"]);
        for s in ok {
            assert_eq!(e(s), None, "{s}");
        }
        let cases = [
            ("", "NUMERIC string is empty"),
            (" ", "invalidCharacter   found in  "),
            ("abc", "invalidCharacter a found in abc"),
            ("--1", "invalidCharacter - found in --1"),
            ("1-", "invalidCharacter - found in 1-"),
            ("1e1.5", "invalidCharacter . found in 1e1.5"),
            ("1e5e5", "invalidCharacter e found in 1e5e5"),
            ("+NaN", "invalidCharacter N found in +NaN"),
            ("nan1", "invalidCharacter n found in nan1"),
            ("1.x.2", "invalidCharacter x found in 1.x.2"),
            ("1.2.x", "1.2.x has more than one decimal point"),
            ("1..2", "1..2 has more than one decimal point"),
            ("1.2.3e4", "1.2.3e4 has more than one decimal point"),
            ("e", "e has empty exponent"),
            ("1e+", "1e+ has empty exponent"),
            (".5e", ".5e has empty exponent"),
            ("e5", "e5 has no whole or fractional component"),
            (".", ". has no whole or fractional component"),
            ("+", "+ has no whole or fractional component"),
            ("1e131074", "1e131074 has exponent that is too large"),
            ("1e-131074", "1e-131074 has exponent that is too large"),
            (
                "1e99999999999",
                "1e99999999999 has exponent that is too large",
            ),
            ("1e131072", "whole component of NUMERIC 1e131072 too large"),
            (
                "1.e131072",
                "whole component of NUMERIC 1.e131072 too large",
            ),
            (
                "0.1e131073",
                "whole component of NUMERIC 0.1e131073 too large",
            ),
            (
                "1e-16384",
                "fractional component of NUMERIC 1e-16384 too large",
            ),
            (
                "1e-131073",
                "fractional component of NUMERIC 1e-131073 too large",
            ),
            (
                "1.50e-16382",
                "fractional component of NUMERIC 1.50e-16382 too large",
            ),
            (
                "100e-16385",
                "fractional component of NUMERIC 100e-16385 too large",
            ),
            (
                "0.000e-16381",
                "fractional component of NUMERIC 0.000e-16381 too large",
            ),
        ];
        for (s, want) in cases {
            assert_eq!(e(s).as_deref(), Some(want), "{s:?}");
        }
    }
}
