//! x87 extended precision (`long double` on x86-64 Linux) in software: a 64-bit significand,
//! rounded to nearest, ties to even. The emulator's GoogleSQL computes AVG in it (#263). Only
//! the operations AVG needs: from double, add, divide by a count, and back to double. Its 15-bit
//! exponent is wider than anything summing doubles reaches, so the exponent is kept unbounded.

/// A finite nonzero value is `(-1)^neg * mant * 2^exp`, with the top bit of `mant` set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum F80 {
    Nan,
    Inf(bool),
    Zero(bool),
    Fin { neg: bool, exp: i32, mant: u64 },
}

impl F80 {
    pub(crate) const ZERO: F80 = F80::Zero(false);

    pub(crate) fn from_f64(x: f64) -> F80 {
        if x.is_nan() {
            return F80::Nan;
        }
        let neg = x.is_sign_negative();
        if x.is_infinite() {
            return F80::Inf(neg);
        }
        if x == 0.0 {
            return F80::Zero(neg);
        }
        let bits = x.to_bits();
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let frac = bits & ((1 << 52) - 1);
        let (m, e) = if biased == 0 {
            (frac, -1074)
        } else {
            (frac | (1 << 52), biased - 1075)
        };
        let lz = m.leading_zeros();
        F80::Fin {
            neg,
            exp: e - lz as i32,
            mant: m << lz,
        }
    }

    pub(crate) fn add(self, b: F80) -> F80 {
        match (self, b) {
            (F80::Nan, _) | (_, F80::Nan) => F80::Nan,
            (F80::Inf(x), F80::Inf(y)) => {
                if x == y {
                    F80::Inf(x)
                } else {
                    F80::Nan
                }
            }
            (F80::Inf(x), _) | (_, F80::Inf(x)) => F80::Inf(x),
            (F80::Zero(x), F80::Zero(y)) => F80::Zero(x && y),
            (F80::Zero(_), v) | (v, F80::Zero(_)) => v,
            (
                F80::Fin {
                    neg: an,
                    exp: ae,
                    mant: am,
                },
                F80::Fin {
                    neg: bn,
                    exp: be,
                    mant: bm,
                },
            ) => {
                // Order by magnitude: both significands are normalised, so the exponent decides
                // unless they are equal.
                let ((an, ae, am), (bn, be, bm)) = if (ae, am) >= (be, bm) {
                    ((an, ae, am), (bn, be, bm))
                } else {
                    ((bn, be, bm), (an, ae, am))
                };
                // 62 guard bits below the larger significand, a carry bit above it.
                const G: u32 = 62;
                let a = (am as u128) << G;
                let d = (ae - be) as u32;
                let (b, sticky) = if d == 0 {
                    ((bm as u128) << G, false)
                } else if d <= G {
                    ((bm as u128) << (G - d), false)
                } else if d < G + 64 {
                    let s = d - G;
                    ((bm >> s) as u128, bm & ((1u64 << s) - 1) != 0)
                } else {
                    (0, true)
                };
                let exp = ae - G as i32;
                if an == bn {
                    round(an, a + b, exp, sticky)
                } else {
                    // A lost sticky remainder of b makes the difference a little smaller than
                    // a - b: borrow one unit and keep the sticky bit.
                    let diff = a - b - u128::from(sticky);
                    if diff == 0 && !sticky {
                        F80::ZERO
                    } else {
                        round(an, diff, exp, sticky)
                    }
                }
            }
        }
    }

    /// Division by a positive count, as `delta / count_` with the count converted to long double.
    pub(crate) fn div_count(self, n: u64) -> F80 {
        match self {
            F80::Fin { neg, exp, mant } => {
                let num = (mant as u128) << 64;
                let d = u128::from(n);
                round(neg, num / d, exp - 64, !num.is_multiple_of(d))
            }
            v => v,
        }
    }

    /// Rounds to double, as the cast of AVG's long double result.
    pub(crate) fn to_f64(self) -> f64 {
        match self {
            F80::Nan => f64::NAN,
            F80::Inf(n) => sign(n, f64::INFINITY),
            F80::Zero(n) => sign(n, 0.0),
            F80::Fin { neg, exp, mant } => {
                // Exponent of the top bit.
                let top = exp + 63;
                if top > 1023 {
                    return sign(neg, f64::INFINITY);
                }
                // Significand bits available: 53 when normal, fewer when subnormal.
                let bits = if top >= -1022 { 53 } else { 53 - (-1022 - top) };
                if bits <= 0 {
                    // Below half the smallest subnormal rounds to zero; above it (or exactly half
                    // with bits == 0 not reachable as even) to the smallest subnormal.
                    let half = bits == 0 && mant > 1 << 63;
                    return sign(neg, if half { f64::from_bits(1) } else { 0.0 });
                }
                let shift = 64 - bits as u32;
                let mut m = mant >> shift;
                let rem = mant & ((1u64 << shift) - 1);
                let halfway = 1u64 << (shift - 1);
                if rem > halfway || (rem == halfway && m & 1 == 1) {
                    m += 1;
                }
                let e = exp + shift as i32;
                // m * 2^e; m < 2^54, so ldexp by halves stays exact.
                let v = m as f64 * pow2(e);
                sign(neg, v)
            }
        }
    }
}

fn sign(neg: bool, v: f64) -> f64 {
    if neg { -v } else { v }
}

/// 2^e as a product that stays exact for the exponents `to_f64` produces.
fn pow2(e: i32) -> f64 {
    let mut e = e;
    let mut v = 1.0f64;
    while e > 1000 {
        v *= f64::from_bits(((1023 + 1000) as u64) << 52);
        e -= 1000;
    }
    while e < -1000 {
        v *= f64::from_bits(((1023 - 1000) as u64) << 52);
        e += 1000;
    }
    v * f64::from_bits(((1023 + e) as u64) << 52)
}

/// Rounds `sig * 2^exp` (plus a sticky fraction below its last bit) to 64 significant bits.
fn round(neg: bool, sig: u128, exp: i32, sticky: bool) -> F80 {
    let width = 128 - sig.leading_zeros();
    if width <= 64 {
        let s = 64 - width;
        // Never reached with a sticky bit set: callers keep at least 65 bits then.
        return F80::Fin {
            neg,
            exp: exp - s as i32,
            mant: (sig << s) as u64,
        };
    }
    let shift = width - 64;
    let mut m = (sig >> shift) as u64;
    let rem = sig & ((1u128 << shift) - 1);
    let halfway = 1u128 << (shift - 1);
    let mut exp = exp + shift as i32;
    if rem > halfway || (rem == halfway && (sticky || m & 1 == 1)) {
        let (r, carry) = m.overflowing_add(1);
        m = if carry {
            exp += 1;
            1 << 63
        } else {
            r
        };
    }
    F80::Fin { neg, exp, mant: m }
}

#[cfg(test)]
mod tests {
    use super::F80;

    fn rt(x: f64) -> f64 {
        F80::from_f64(x).to_f64()
    }

    #[test]
    fn round_trips_doubles() {
        for x in [
            1.0,
            -2.5,
            1.7e308,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            1e-310,
            0.1,
            -0.0,
        ] {
            assert_eq!(rt(x).to_bits(), x.to_bits(), "{x}");
        }
    }

    #[test]
    fn no_overflow_on_finite_sums() {
        let a = F80::from_f64(1.7e308);
        assert_eq!(a.add(a).div_count(2).to_f64(), 1.7e308);
        assert!(F80::Inf(false).add(F80::Inf(true)).to_f64().is_nan());
    }

    #[test]
    fn extended_precision_digits() {
        // 1/3 in 64 bits rounds to the double nearest 1/3.
        let third = F80::from_f64(1.0).div_count(3);
        assert_eq!(third.to_f64(), 1.0 / 3.0);
        // (2^64 + 1) is not representable: 1 + 2^-64 rounds to 1 (ties to even), 1 + 3*2^-65 up.
        let one = F80::from_f64(1.0);
        assert_eq!(one.add(F80::from_f64(2f64.powi(-64))), one);
        assert_eq!(
            one.add(F80::from_f64(3.0 * 2f64.powi(-65))),
            F80::Fin {
                neg: false,
                exp: -63,
                mant: (1 << 63) + 1
            }
        );
        // Cancellation is exact.
        assert_eq!(one.add(F80::from_f64(-1.0)), F80::ZERO);
        assert_eq!(
            F80::from_f64(1e8)
                .add(F80::from_f64(1.0))
                .add(F80::from_f64(-1e8))
                .to_f64(),
            1.0
        );
    }
}
