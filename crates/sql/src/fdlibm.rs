//! ATANH as glibc computes it on x86-64, the digits the emulator and Cloud Spanner give (#320,
//! #369, `sql/functions/math_134`, `sql/atanh_glibc_log1p`).
//!
//! glibc's atanh is fdlibm's formula over glibc's log1p. glibc's log1p keeps fdlibm's reduction and
//! coefficients but sums the polynomial in four pieces, and x86-64 glibc builds it twice: a baseline
//! build and one for CPUs with FMA, where some multiply-adds round once. The two differ on about 1
//! input in 5,000. Cloud Spanner gives the baseline digits ([`atanh`]); the emulator, on an FMA CPU,
//! the FMA digits ([`atanh_fma`]). spanbolt computes both itself on every build, so the digits don't
//! depend on the platform's libm or CPU.
//!
//! The polynomial order and the fused operations come from a two-party clean room (dec_c6b24e6b):
//! one party read glibc and wrote a prose specification, and this code was written from that
//! specification alone, then checked against glibc's outputs as a black box. The reduction and the
//! atanh formula are from fdlibm 5.3's `e_atanh.c` and `s_log1p.c` (https://netlib.org/fdlibm/),
//! whose notice follows:
//!
//! ====================================================
//! Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
//!
//! Developed at SunSoft, a Sun Microsystems, Inc. business.
//! Permission to use, copy, modify, and distribute this
//! software is freely granted, provided that this notice
//! is preserved.
//! ====================================================

/// The high 32 bits of a double, as a signed word (fdlibm's `__HI`).
fn hi(x: f64) -> i32 {
    (x.to_bits() >> 32) as u32 as i32
}

/// `x` with its high word replaced.
fn with_hi(x: f64, h: i32) -> f64 {
    f64::from_bits((u64::from(h as u32) << 32) | (x.to_bits() & 0xffff_ffff))
}

/// `a·b + c`, rounded once in the FMA build and twice in the baseline build.
fn madd<const FMA: bool>(a: f64, b: f64, c: f64) -> f64 {
    if FMA { a.mul_add(b, c) } else { a * b + c }
}

/// ATANH with glibc's baseline (non-FMA) digits, as Cloud Spanner answers.
pub(crate) fn atanh(x: f64) -> f64 {
    atanh_with::<false>(x)
}

/// ATANH with the digits of glibc's FMA build, as the emulator answers on an FMA CPU.
pub(crate) fn atanh_fma(x: f64) -> f64 {
    atanh_with::<true>(x)
}

/// fdlibm's `__ieee754_atanh`: atanh(x) = 0.5·log1p(2x + 2x·x/(1 − x)) below 0.5, and
/// 0.5·log1p(2x/(1 − x)) above.
fn atanh_with<const FMA: bool>(x: f64) -> f64 {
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
        0.5 * log1p::<FMA>(t + t * xa / (1.0 - xa))
    } else {
        0.5 * log1p::<FMA>((xa + xa) / (1.0 - xa))
    };
    if x.is_sign_negative() { -t } else { t }
}

/// log1p: 1 + x = 2^k·(1 + f) with √2/2 < 1 + f < √2, then
/// log(1 + f) = f − (f²/2 − s·(f²/2 + R(s²))) with s = f/(2 + f), and a correction c/u for the
/// rounding of u = 1 + x. R(z) = z·P1 + z²·(P2 + z·P3) + z⁴·(P4 + z·P5) + z⁶·(P6 + z·P7).
fn log1p<const FMA: bool>(x: f64) -> f64 {
    const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000);
    const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76);
    const TWO_THIRDS: f64 = f64::from_bits(0x3fe5_5555_5555_5555);
    const P: [f64; 7] = [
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
            // |x| < 2^-29: x·x·0.5 is exact scaling, so fusing changes nothing.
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
            // k can come back to 0 here (1 + x just below √2/2): the k == 0 returns below then
            // run with this f and without c.
            k += 1;
            u = with_hi(u, hu | 0x3fe0_0000);
            hu = (0x0010_0000 - hu) >> 2;
        }
        f = u - 1.0;
    }
    let hfsq = 0.5 * f * f;
    let kf = f64::from(k);
    // k·LN2_HI is exact, so `kf * LN2_HI - d` rounds once with or without fusing.
    let lo = |c: f64| madd::<FMA>(kf, LN2_LO, c);
    if hu == 0 {
        // |f| < 2^-20
        if f == 0.0 {
            if k == 0 {
                return 0.0;
            }
            return kf * LN2_HI + lo(c);
        }
        let r = hfsq * madd::<FMA>(-f, TWO_THIRDS, 1.0);
        return if k == 0 {
            f - r
        } else {
            kf * LN2_HI - ((r - lo(c)) - f)
        };
    }
    let s = f / (2.0 + f);
    let z = s * s;
    let z2 = z * z;
    let z4 = z2 * z2;
    let z6 = z4 * z2;
    let r2 = madd::<FMA>(z, P[2], P[1]);
    let r3 = madd::<FMA>(z, P[4], P[3]);
    let r4 = madd::<FMA>(z, P[6], P[5]);
    let r = madd::<FMA>(z6, r4, madd::<FMA>(z4, r3, madd::<FMA>(z, P[0], z2 * r2)));
    let q = s * (hfsq + r);
    if k == 0 {
        f - (hfsq - q)
    } else {
        kf * LN2_HI - ((hfsq - (q + lo(c))) - f)
    }
}

#[cfg(test)]
mod tests {
    use super::{atanh, atanh_fma};

    #[test]
    fn glibc_digits() {
        // glibc 2.39 (x86-64) answers; 0.5 is sql/functions/math_134.
        for g in [atanh, atanh_fma] {
            assert_eq!(g(0.5), 0.5493061443340548);
            assert_eq!(g(0.25), 0.25541281188299536);
            assert_eq!(g(-0.9), -1.4722194895832204);
            assert_eq!(g(0.999999), 7.254328619247669);
            assert_eq!(g(1e-5), 1.0000000000333335e-5);
        }
    }

    #[test]
    fn baseline_and_fma_builds() {
        // (x, glibc 2.41 x86-64 baseline build, its FMA build), from sql/atanh_glibc_log1p: the
        // first two differ from fdlibm in both, the rest in one.
        let cases = [
            (
                0.019694593319001807,
                0.01969714027173439,
                0.01969714027173439,
            ),
            (
                -0.10872578940039301,
                -0.10915728065833405,
                -0.10915728065833405,
            ),
            (
                -0.025313924832509604,
                -0.02531933392271802,
                -0.025319333922718023,
            ),
            (0.11027303111601783, 0.1107232994561741, 0.11072329945617408),
            (
                -0.06383483368231357,
                -0.06392175284941348,
                -0.06392175284941347,
            ),
            (
                -0.11613743477760252,
                -0.11666385172783066,
                -0.11666385172783064,
            ),
        ];
        for (x, base, fma) in cases {
            assert_eq!(atanh(x), base, "baseline {x}");
            assert_eq!(atanh_fma(x), fma, "fma {x}");
        }
    }

    #[test]
    fn special_values() {
        for g in [atanh, atanh_fma] {
            assert_eq!(g(-0.0).to_bits(), (-0.0f64).to_bits());
            assert_eq!(g(1e-300), 1e-300);
            assert_eq!(g(5e-324), 5e-324);
            assert_eq!(g(1.0), f64::INFINITY);
            assert_eq!(g(-1.0), f64::NEG_INFINITY);
            assert!(g(1.5).is_nan() && g(f64::NAN).is_nan());
        }
    }
}
