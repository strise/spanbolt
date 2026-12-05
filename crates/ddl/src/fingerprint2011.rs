//! Fingerprint2011, the 64-bit fingerprint Cloud Spanner uses for generated schema object names.
//!
//! A port of Guava's `com/google/common/hash/Fingerprint2011.java`
//! (<https://github.com/google/guava>, Copyright (C) 2012 The Guava Authors, Apache License 2.0),
//! rewritten in Rust. See NOTICE.

const K0: u64 = 0xa5b8_5c5e_198e_d849;
const K1: u64 = 0x8d58_ac26_afe1_2e47;
const K2: u64 = 0xc47b_6e9e_3a97_0ed3;
const K3: u64 = 0xc6a4_a793_5bd1_e995;

fn load64(s: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(s[i..i + 8].try_into().expect("8 bytes"))
}

fn shift_mix(v: u64) -> u64 {
    v ^ (v >> 47)
}

fn hash128_to_64(high: u64, low: u64) -> u64 {
    let a = shift_mix((low ^ high).wrapping_mul(K3));
    let b = shift_mix((high ^ a).wrapping_mul(K3));
    b.wrapping_mul(K3)
}

/// `murmurHash64WithSeed`, for inputs of up to 32 bytes.
fn murmur_hash64_with_seed(s: &[u8], seed: u64) -> u64 {
    let len = s.len();
    let mut h = seed ^ (len as u64).wrapping_mul(K3);
    let aligned = len & !7;
    for i in (0..aligned).step_by(8) {
        h ^= shift_mix(load64(s, i).wrapping_mul(K3)).wrapping_mul(K3);
        h = h.wrapping_mul(K3);
    }
    if len & 7 != 0 {
        let mut tail = [0u8; 8];
        tail[..len - aligned].copy_from_slice(&s[aligned..]);
        h ^= u64::from_le_bytes(tail);
        h = h.wrapping_mul(K3);
    }
    shift_mix(shift_mix(h).wrapping_mul(K3))
}

/// `hashLength33To64`.
fn hash_length_33_to_64(s: &[u8]) -> u64 {
    let len = s.len();
    let mut z = load64(s, 24);
    let mut a = load64(s, 0).wrapping_add(
        (len as u64)
            .wrapping_add(load64(s, len - 16))
            .wrapping_mul(K0),
    );
    let mut b = a.wrapping_add(z).rotate_right(52);
    let mut c = a.rotate_right(37);
    a = a.wrapping_add(load64(s, 8));
    c = c.wrapping_add(a.rotate_right(7));
    a = a.wrapping_add(load64(s, 16));
    let vf = a.wrapping_add(z);
    let vs = b.wrapping_add(a.rotate_right(31)).wrapping_add(c);
    a = load64(s, 16).wrapping_add(load64(s, len - 32));
    z = load64(s, len - 8);
    b = a.wrapping_add(z).rotate_right(52);
    c = a.rotate_right(37);
    a = a.wrapping_add(load64(s, len - 24));
    c = c.wrapping_add(a.rotate_right(7));
    a = a.wrapping_add(load64(s, len - 16));
    let wf = a.wrapping_add(z);
    let ws = b.wrapping_add(a.rotate_right(31)).wrapping_add(c);
    let r = shift_mix(
        vf.wrapping_add(ws)
            .wrapping_mul(K2)
            .wrapping_add(wf.wrapping_add(vs).wrapping_mul(K0)),
    );
    shift_mix(r.wrapping_mul(K0).wrapping_add(vs)).wrapping_mul(K2)
}

/// `weakHashLength32WithSeeds`.
fn weak_hash_32(s: &[u8], at: usize, seed_a: u64, seed_b: u64) -> (u64, u64) {
    let (p1, p2, p3, p4) = (
        load64(s, at),
        load64(s, at + 8),
        load64(s, at + 16),
        load64(s, at + 24),
    );
    let mut a = seed_a.wrapping_add(p1);
    let mut b = seed_b.wrapping_add(a).wrapping_add(p4).rotate_right(51);
    let c = a;
    a = a.wrapping_add(p2).wrapping_add(p3);
    b = b.wrapping_add(a.rotate_right(23));
    (a.wrapping_add(p4), b.wrapping_add(c))
}

/// `fullFingerprint`, for inputs of more than 64 bytes.
fn full_fingerprint(s: &[u8]) -> u64 {
    let len = s.len();
    let mut x = load64(s, 0);
    let mut y = load64(s, len - 16) ^ K1;
    let mut z = load64(s, len - 56) ^ K0;
    let mut v = weak_hash_32(s, len - 64, len as u64, y);
    let mut w = weak_hash_32(s, len - 32, (len as u64).wrapping_mul(K1), K0);
    z = z.wrapping_add(shift_mix(v.1).wrapping_mul(K1));
    x = z.wrapping_add(x).rotate_right(39).wrapping_mul(K1);
    y = y.rotate_right(33).wrapping_mul(K1);
    let mut remaining = (len - 1) & !63;
    let mut at = 0;
    loop {
        x = x
            .wrapping_add(y)
            .wrapping_add(v.0)
            .wrapping_add(load64(s, at + 16))
            .rotate_right(37)
            .wrapping_mul(K1);
        y = y
            .wrapping_add(v.1)
            .wrapping_add(load64(s, at + 48))
            .rotate_right(42)
            .wrapping_mul(K1);
        x ^= w.1;
        y ^= v.0;
        z = (z ^ w.0).rotate_right(33);
        v = weak_hash_32(s, at, v.1.wrapping_mul(K1), x.wrapping_add(w.0));
        w = weak_hash_32(s, at + 32, z.wrapping_add(w.1), y);
        std::mem::swap(&mut z, &mut x);
        at += 64;
        remaining -= 64;
        if remaining == 0 {
            break;
        }
    }
    hash128_to_64(
        hash128_to_64(v.0, w.0)
            .wrapping_add(shift_mix(y).wrapping_mul(K1))
            .wrapping_add(z),
        hash128_to_64(v.1, w.1).wrapping_add(x),
    )
}

/// Guava's `Fingerprint2011.fingerprint`.
pub fn fingerprint2011(s: &[u8]) -> u64 {
    let len = s.len();
    let r = if len <= 32 {
        murmur_hash64_with_seed(s, K0 ^ K1 ^ K2)
    } else if len <= 64 {
        hash_length_33_to_64(s)
    } else {
        full_fingerprint(s)
    };
    let u = if len >= 8 { load64(s, 0) } else { K0 };
    let v = if len >= 9 { load64(s, len - 8) } else { K0 };
    let r = hash128_to_64(r.wrapping_add(v), u);
    if r == 0 || r == 1 {
        r.wrapping_add(!1)
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::fingerprint2011;

    // Guava 33.5.0's Hashing.fingerprint2011() of each input: every code path and its edges.
    const CASES: &[(&str, u64)] = &[
        ("", 0x23ad7c904aa665e3),
        ("a", 0x947947a2d71fb634),
        ("spanbolt", 0xd217565b159e2de3),
        ("spanbolt!", 0x03e9b95dde85dd61),
        ("abcdefghijklmnopqrstuvwxyz01234", 0x2f435f7e8fe8ad35),
        ("abcdefghijklmnopqrstuvwxyz012345", 0xb45dd1339b13bc90),
        ("abcdefghijklmnopqrstuvwxyz0123456", 0x08ba931429bb9d04),
        (
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0",
            0xc4993acd3f163ee8,
        ),
        (
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz01",
            0x02ff915a9fb359c8,
        ),
        (
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz012",
            0x8eea80feb62b9da7,
        ),
    ];

    #[test]
    fn matches_guava() {
        let al = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(6);
        let long = [
            (&al[..128], 0x6e9c5b36b758370c),
            (&al[..129], 0xc72f81409171f831),
            (&al[..200], 0x24e8ee0fee092804),
        ];
        for (input, want) in CASES.iter().copied().chain(long) {
            assert_eq!(fingerprint2011(input.as_bytes()), want, "{input}");
        }
    }
}
