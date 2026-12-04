//! ATANH as glibc computes it, for builds without glibc (#320, `sql/functions/math_134`).
//!
//! The emulator and Cloud Spanner both answer `ATANH(0.5)` with glibc's `0.5493061443340548`.
//! The correctly rounded value is `…549`, and that's what Apple's libm returns. glibc's atanh and
//! log1p descend from Sun's fdlibm. This is a port of fdlibm 5.3's `e_atanh.c` and `s_log1p.c`
//! (https://netlib.org/fdlibm/), which agrees with glibc 2.39's on all but about 1 in 2,000
//! inputs. glibc builds call glibc's own atanh instead.
//!
//! Ported from fdlibm, whose notice follows:
//!
//! ====================================================
//! Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
//!
//! Developed at SunSoft, a Sun Microsystems, Inc. business.
//! Permission to use, copy, modify, and distribute this
//! software is freely granted, provided that this notice
//! is preserved.
//! ====================================================

// glibc builds call glibc's atanh; the tests keep this checked there too.
#![cfg_attr(all(target_os = "linux", target_env = "gnu"), allow(dead_code))]

/// The high 32 bits of a double, as a signed word (fdlibm's `__HI`).
fn hi(x: f64) -> i32 {
    (x.to_bits() >> 32) as u32 as i32
}

/// `x` with its high word replaced.
fn with_hi(x: f64, h: i32) -> f64 {
    f64::from_bits((u64::from(h as u32) << 32) | (x.to_bits() & 0xffff_ffff))
}

/// fdlibm's `__ieee754_atanh`: atanh(x) = 0.5·log1p(2x + 2x·x/(1 − x)) below 0.5, and
/// 0.5·log1p(2x/(1 − x)) above.
pub(crate) fn atanh(x: f64) -> f64 {
    let xa = x.abs();
    if xa.is_nan() || xa > 1.0 {
        return f64::NAN;
    }
    if xa == 1.0 {
        return x / 0.0;
    }
    if hi(xa) < 0x3e30_0000 {
        // |x| < 2^-28
        return x;
    }
    let t = if xa < 0.5 {
        let t = xa + xa;
        0.5 * log1p(t + t * xa / (1.0 - xa))
    } else {
        0.5 * log1p((xa + xa) / (1.0 - xa))
    };
    if x.is_sign_negative() { -t } else { t }
}

/// fdlibm's `log1p`: 1 + x = 2^k·(1 + f) with √2/2 < 1 + f < √2, then
/// log(1 + f) = f − (f²/2 − s·(f²/2 + R(s²))) with s = f/(2 + f), and a correction c/u for the
/// rounding of u = 1 + x.
fn log1p(x: f64) -> f64 {
    const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000);
    const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76);
    const LP: [f64; 7] = [
        f64::from_bits(0x3fe5_5555_5555_5593),
        f64::from_bits(0x3fd9_9999_9997_fa04),
        f64::from_bits(0x3fd2_4924_9422_9359),
        f64::from_bits(0x3fcc_71c5_1d8e_78af),
        f64::from_bits(0x3fc7_4664_96cb_03de),
        f64::from_bits(0x3fc3_9a09_d078_c69f),
        f64::from_bits(0x3fc2_f112_df3e_5244),
    ];
    let hx = hi(x);
    let ax = hx & 0x7fff_ffff;
    let mut k = 1i32;
    let mut f = 0.0;
    let mut c = 0.0;
    let mut hu = 0i32;
    if hx < 0x3fda_827a {
        // x < 0.41422
        if ax >= 0x3ff0_0000 {
            // x <= -1
            return if x == -1.0 {
                f64::NEG_INFINITY
            } else {
                f64::NAN
            };
        }
        if ax < 0x3e20_0000 {
            // |x| < 2^-29
            return if ax < 0x3c90_0000 { x } else { x - x * x * 0.5 };
        }
        if hx > 0 || hx <= 0xbfd2_bec3_u32 as i32 {
            // -0.2929 < x < 0.41422
            k = 0;
            f = x;
            hu = 1;
        }
    }
    if hx >= 0x7ff0_0000 {
        return x + x;
    }
    if k != 0 {
        let mut u;
        if hx < 0x4340_0000 {
            u = 1.0 + x;
            hu = hi(u);
            k = (hu >> 20) - 1023;
            c = if k > 0 { 1.0 - (u - x) } else { x - (u - 1.0) };
            c /= u;
        } else {
            u = x;
            hu = hi(u);
            k = (hu >> 20) - 1023;
        }
        hu &= 0x000f_ffff;
        if hu < 0x6a09e {
            u = with_hi(u, hu | 0x3ff0_0000);
        } else {
            k += 1;
            u = with_hi(u, hu | 0x3fe0_0000);
            hu = (0x0010_0000 - hu) >> 2;
        }
        f = u - 1.0;
    }
    let hfsq = 0.5 * f * f;
    let kf = f64::from(k);
    if hu == 0 {
        // |f| < 2^-20
        if f == 0.0 {
            if k == 0 {
                return 0.0;
            }
            c += kf * LN2_LO;
            return kf * LN2_HI + c;
        }
        let r = hfsq * (1.0 - 0.666_666_666_666_666_6 * f);
        return if k == 0 {
            f - r
        } else {
            kf * LN2_HI - ((r - (kf * LN2_LO + c)) - f)
        };
    }
    let s = f / (2.0 + f);
    let z = s * s;
    let r = z
        * (LP[0] + z * (LP[1] + z * (LP[2] + z * (LP[3] + z * (LP[4] + z * (LP[5] + z * LP[6]))))));
    if k == 0 {
        f - (hfsq - s * (hfsq + r))
    } else {
        kf * LN2_HI - ((hfsq - (s * (hfsq + r) + (kf * LN2_LO + c))) - f)
    }
}

#[cfg(test)]
mod tests {
    use super::atanh;

    #[test]
    fn glibc_digits() {
        // glibc 2.39 (x86-64) answers; 0.5 is sql/functions/math_134.
        assert_eq!(atanh(0.5), 0.5493061443340548);
        assert_eq!(atanh(0.25), 0.25541281188299536);
        assert_eq!(atanh(-0.9), -1.4722194895832204);
        assert_eq!(atanh(0.999999), 7.254328619247669);
        assert_eq!(atanh(1e-5), 1.0000000000333335e-5);
    }

    #[test]
    fn special_values() {
        assert_eq!(atanh(-0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(atanh(1e-300), 1e-300);
        assert_eq!(atanh(1.0), f64::INFINITY);
        assert_eq!(atanh(-1.0), f64::NEG_INFINITY);
        assert!(atanh(1.5).is_nan() && atanh(f64::NAN).is_nan());
    }
}
