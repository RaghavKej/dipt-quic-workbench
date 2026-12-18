//! Arithmetic in GF(2^8) with the primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d).

use std::sync::OnceLock;

struct Tables {
    exp: [u8; 512],
    log: [u8; 256],
    /// Full 256x256 multiplication table, `mul[a * 256 + b] == a * b`
    mul: Vec<u8>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for (i, e) in exp.iter_mut().enumerate().take(255) {
            *e = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }

        let mut mul = vec![0u8; 256 * 256];
        for a in 1..256usize {
            for b in 1..256usize {
                mul[a * 256 + b] = exp[log[a] as usize + log[b] as usize];
            }
        }

        Tables { exp, log, mul }
    })
}

#[inline]
pub fn mul(a: u8, b: u8) -> u8 {
    tables().mul[a as usize * 256 + b as usize]
}

/// Multiplicative inverse. Panics on zero.
#[inline]
pub fn inv(a: u8) -> u8 {
    assert_ne!(a, 0, "zero has no multiplicative inverse");
    let t = tables();
    t.exp[255 - t.log[a as usize] as usize]
}

/// `dst[i] ^= c * src[i]` for every byte
pub fn mul_add_slice(dst: &mut [u8], src: &[u8], c: u8) {
    debug_assert_eq!(dst.len(), src.len());
    match c {
        0 => {}
        1 => dst.iter_mut().zip(src).for_each(|(d, s)| *d ^= *s),
        _ => {
            let row = &tables().mul[c as usize * 256..(c as usize + 1) * 256];
            dst.iter_mut()
                .zip(src)
                .for_each(|(d, s)| *d ^= row[*s as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_roundtrip() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1, "a = {a}");
        }
    }

    #[test]
    fn mul_is_commutative_and_distributive() {
        for a in [0u8, 1, 2, 29, 77, 200, 255] {
            for b in [0u8, 1, 3, 91, 128, 254] {
                assert_eq!(mul(a, b), mul(b, a));
                for c in [0u8, 5, 17, 255] {
                    assert_eq!(mul(a, b ^ c), mul(a, b) ^ mul(a, c));
                }
            }
        }
    }
}
