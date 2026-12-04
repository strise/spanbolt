//! SIN, COS, TAN, ASIN, ACOS, ATAN and ATAN2, correctly rounded.
//!
//! Cloud Spanner and the emulator agree on every recorded digit (`sql/trig_digits.case`,
//! `pg/trig_digits.case`), and their answers are the correctly rounded ones. The platform libm
//! is not: Apple's differs in the last digit of `tan(1)` and `acos(0.5)`, and musl's on a few
//! percent of inputs. So these evaluate in double-double (about 106 bits) and round once.
//!
//! sin, cos and tan reduce the argument modulo π/2 exactly (Payne–Hanek with a 1280-bit 2/π)
//! and sum the Taylor series. The inverse functions take the platform's answer θ₀, which is
//! within an ulp or two, and correct it by the angle between (cos θ₀, sin θ₀) and the point:
//! θ = θ₀ + atan(ε) with ε = (y·cos θ₀ − x·sin θ₀) / (x·cos θ₀ + y·sin θ₀), where ε is so small
//! that atan(ε) = ε to well past double precision.

#[derive(Clone, Copy, Debug)]
struct Dd(f64, f64);

fn two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    let bb = s - a;
    Dd(s, (a - (s - bb)) + (b - bb))
}

fn quick_two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    Dd(s, b - (s - a))
}

fn two_prod(a: f64, b: f64) -> Dd {
    let p = a * b;
    Dd(p, a.mul_add(b, -p))
}

impl Dd {
    fn from(x: f64) -> Dd {
        Dd(x, 0.0)
    }

    fn neg(self) -> Dd {
        Dd(-self.0, -self.1)
    }

    fn add(self, o: Dd) -> Dd {
        let s = two_sum(self.0, o.0);
        let t = two_sum(self.1, o.1);
        let s = quick_two_sum(s.0, s.1 + t.0);
        quick_two_sum(s.0, s.1 + t.1)
    }

    fn sub(self, o: Dd) -> Dd {
        self.add(o.neg())
    }

    fn mul(self, o: Dd) -> Dd {
        let p = two_prod(self.0, o.0);
        quick_two_sum(p.0, p.1 + (self.0 * o.1 + self.1 * o.0))
    }

    fn div(self, o: Dd) -> Dd {
        let q1 = self.0 / o.0;
        let r = self.sub(o.mul(Dd::from(q1)));
        let q2 = r.0 / o.0;
        let r = r.sub(o.mul(Dd::from(q2)));
        let q3 = r.0 / o.0;
        quick_two_sum(q1, q2).add(Dd::from(q3))
    }

    fn sqrt(self) -> Dd {
        let s = self.0.sqrt();
        let p = two_prod(s, s);
        quick_two_sum(s, ((self.0 - p.0) - p.1 + self.1) / (2.0 * s))
    }

    /// The double nearest to the value.
    fn round(self) -> f64 {
        self.0 + self.1
    }
}

/// π/2 as a double-double.
const FRAC_PI_2: Dd = Dd(std::f64::consts::FRAC_PI_2, 6.123_233_995_736_766e-17);

/// The bits of 2/π after the binary point, 64 at a time: enough for the largest finite double.
const TWO_OVER_PI: [u64; 20] = [
    0xA2F9836E4E441529,
    0xFC2757D1F534DDC0,
    0xDB6295993C439041,
    0xFE5163ABDEBBC561,
    0xB7246E3A424DD2E0,
    0x06492EEA09D1921C,
    0xFE1DEB1CB129A73E,
    0xE88235F52EBB4484,
    0xE99C7026B45F7E41,
    0x3991D639835339F4,
    0x9C845F8BBDF9283B,
    0x1FF897FFDE05980F,
    0xEF2F118B5A0A6D1F,
    0x6D367ECF27CB09B7,
    0x4F463F669E5FEA2D,
    0x7527BAC7EBE5F17B,
    0x3D0739F78A5292EA,
    0x6BFB5FB11F8D5D08,
    0x56033046FC7B6BAB,
    0xF0CFBC209AF4361D,
];

/// `x = n·π/2 + r` with |r| ≤ π/4: returns `n mod 4` and `r`. `x` is finite.
fn reduce(x: f64) -> (u32, Dd) {
    if x.abs() <= std::f64::consts::FRAC_PI_4 {
        return (0, Dd::from(x));
    }
    let bits = x.abs().to_bits();
    let m = (bits & ((1 << 52) - 1)) | (1 << 52);
    let e = ((bits >> 52) & 0x7ff) as i64 - 1075; // |x| = m·2^e, normal since |x| > π/4
    // Chunks of 2/π before j0 give multiples of 4 in x·2/π and drop out.
    let j0 = if e > 2 { ((e - 2) / 64) as usize } else { 0 };
    let mut p = [0u64; 6]; // m·TWO_OVER_PI[j0..j0 + 5], most significant limb first
    let mut carry = 0u128;
    for i in (0..5).rev() {
        let t = m as u128 * TWO_OVER_PI[j0 + i] as u128 + carry;
        p[i + 1] = t as u64;
        carry = t >> 64;
    }
    p[0] = carry as u64;
    // x·2/π = p·2^(e − 64(j0 + 5)): the binary point sits `point` bits up from the bottom,
    // between 254 and 373.
    let point = (64 * (j0 as i64 + 5) - e) as usize;
    let at = |lo: usize| -> u64 {
        let limb = |i: usize| if i < 6 { p[5 - i] } else { 0 };
        let (k, s) = (lo / 64, lo % 64);
        if s == 0 {
            limb(k)
        } else {
            (limb(k) >> s) | (limb(k + 1) << (64 - s))
        }
    };
    let mut n = (at(point) & 3) as u32;
    let mut f = [at(point - 64), at(point - 128), at(point - 192)]; // the fraction, 192 bits
    let mut sign = 1.0;
    if f[0] >> 63 == 1 {
        // Round to the nearest multiple: r = (f − 1)·π/2.
        n += 1;
        sign = -1.0;
        let mut borrow = true;
        for limb in f.iter_mut().rev() {
            *limb = !*limb;
            if borrow {
                let (v, o) = limb.overflowing_add(1);
                *limb = v;
                borrow = o;
            }
        }
    }
    let mut frac = Dd::from(0.0);
    for (i, limb) in f.iter().enumerate().rev() {
        for (j, half) in [*limb & 0xffff_ffff, *limb >> 32].into_iter().enumerate() {
            let scale = -(64 * (i as i32 + 1)) + 32 * j as i32;
            frac = frac.add(Dd::from(half as f64 * 2f64.powi(scale)));
        }
    }
    let r = frac.mul(FRAC_PI_2);
    let r = if (x < 0.0) == (sign > 0.0) {
        r.neg()
    } else {
        r
    };
    let n = if x < 0.0 { n.wrapping_neg() } else { n };
    (n & 3, r)
}

/// sin r for |r| ≤ π/4: r·(1 − r²/(2·3)·(1 − r²/(4·5)·(…))) to r²⁹/29!.
fn sin_kernel(r: Dd) -> Dd {
    let r2 = r.mul(r);
    let mut t = Dd::from(1.0);
    for k in (2..=28).rev().step_by(2) {
        t = Dd::from(1.0).sub(r2.mul(t).div(Dd::from((k * (k + 1)) as f64)));
    }
    r.mul(t)
}

/// cos r for |r| ≤ π/4: 1 − r²/(1·2)·(1 − r²/(3·4)·(…)) to r³⁰/30!.
fn cos_kernel(r: Dd) -> Dd {
    let r2 = r.mul(r);
    let mut t = Dd::from(1.0);
    for k in (1..=29).rev().step_by(2) {
        t = Dd::from(1.0).sub(r2.mul(t).div(Dd::from((k * (k + 1)) as f64)));
    }
    t
}

/// (sin x, cos x) in double-double; `x` is finite.
fn sin_cos(x: f64) -> (Dd, Dd) {
    let (n, r) = reduce(x);
    let (s, c) = (sin_kernel(r), cos_kernel(r));
    match n {
        0 => (s, c),
        1 => (c, s.neg()),
        2 => (s.neg(), c.neg()),
        _ => (c.neg(), s),
    }
}

pub(crate) fn sin(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x.sin();
    }
    sin_cos(x).0.round()
}

pub(crate) fn cos(x: f64) -> f64 {
    if !x.is_finite() {
        return x.cos();
    }
    sin_cos(x).1.round()
}

pub(crate) fn tan(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x.tan();
    }
    let (s, c) = sin_cos(x);
    s.div(c).round()
}

/// atan2(y, x) from an approximation `t0` within a few ulps. `y` and `x` are of moderate size.
fn refine(y: Dd, x: Dd, t0: f64) -> f64 {
    let (s, c) = sin_cos(t0);
    let num = y.mul(c).sub(x.mul(s));
    let den = x.mul(c).add(y.mul(s));
    Dd::from(t0).add(num.div(den)).round()
}

/// Inputs this far from 1 in magnitude go to the platform: the products in `refine` would
/// lose bits to underflow, and the answers there (x, ±π/2, 0, ±π) are easy to get right.
const TINY: f64 = 1.0 / (1u128 << 100) as f64 / (1u128 << 100) as f64 / (1u128 << 100) as f64;

pub(crate) fn atan(x: f64) -> f64 {
    if !(TINY..=1.0 / TINY).contains(&x.abs()) {
        return x.atan();
    }
    refine(Dd::from(x), Dd::from(1.0), x.atan())
}

pub(crate) fn atan2(y: f64, x: f64) -> f64 {
    let t0 = y.atan2(x);
    if y == 0.0 || x == 0.0 || !y.is_finite() || !x.is_finite() {
        return t0;
    }
    // Scale both so the larger is in [1, 2); the angle doesn't change.
    let big = y.abs().max(x.abs());
    let e = ((big.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    let half = 2f64.powi(-e / 2);
    let rest = 2f64.powi(-e - (-e / 2));
    let (ys, xs) = (y * half * rest, x * half * rest);
    if ys.abs().min(xs.abs()) < TINY || big < f64::MIN_POSITIVE {
        return t0;
    }
    refine(Dd::from(ys), Dd::from(xs), t0)
}

/// √(1 − x²) for |x| < 1, in double-double.
fn cofactor(x: f64) -> Dd {
    let p = two_prod(x, x);
    Dd::from(1.0).sub(p).sqrt()
}

pub(crate) fn asin(x: f64) -> f64 {
    if x.abs() >= 1.0 || x.abs() < TINY || x.is_nan() {
        return x.asin();
    }
    refine(Dd::from(x), cofactor(x), x.asin())
}

pub(crate) fn acos(x: f64) -> f64 {
    if x.abs() >= 1.0 || x.is_nan() {
        return x.acos();
    }
    if x.abs() < TINY {
        return std::f64::consts::FRAC_PI_2;
    }
    refine(cofactor(x), Dd::from(x), x.acos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_digits() {
        // Cloud Spanner's answers, from sql/trig_digits.case and sql/functions.case.
        assert_eq!(tan(1.0), 1.5574077246549023);
        assert_eq!(acos(0.5), std::f64::consts::FRAC_PI_3); // 1.0471975511965979
        assert_eq!(asin(0.5), std::f64::consts::FRAC_PI_6); // 0.5235987755982989
        assert_eq!(atan(0.5), 0.4636476090008061);
        assert_eq!(tan(0.5), 0.5463024898437905);
        assert_eq!(sin(1.0), 0.8414709848078965);
        assert_eq!(cos(2.0), -0.4161468365471424);
    }

    #[test]
    fn special_values() {
        assert!(sin(f64::INFINITY).is_nan());
        assert!(acos(1.5).is_nan());
        assert_eq!(sin(-0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(atan(-0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(cos(0.0), 1.0);
        assert_eq!(acos(-1.0), std::f64::consts::PI);
        assert_eq!(atan2(1.0, -1.0), 3.0 * std::f64::consts::FRAC_PI_4);
        assert_eq!(atan(1e300), std::f64::consts::FRAC_PI_2);
        assert_eq!(sin(1e-300), 1e-300);
    }

    #[test]
    fn large_arguments() {
        // Against mpmath at 4000 bits.
        assert_eq!(sin(1e22), -0.8522008497671888);
        assert_eq!(cos(1e22), 0.523214785395139);
        assert_eq!(sin(f64::MAX), 0.004961954789184062);
        assert_eq!(cos(f64::MAX), -0.9999876894265599);
        assert_eq!(sin(1e300), -0.8178819121159085);
        assert_eq!(tan(1e300), 1.4214488238747245);
    }
}
