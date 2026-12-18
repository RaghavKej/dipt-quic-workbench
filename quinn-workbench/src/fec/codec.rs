//! Erasure codes operating on blocks of equally sized symbols.
//!
//! A block has `k` source symbols (indices `0..k`) and `r` repair symbols (indices `k..k + r`).
//! Both codecs are *systematic*: the source symbols are sent unmodified, so a receiver that gets
//! all of them needs no decoding at all.

use crate::fec::gf256;
use serde::Deserialize;

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CodecKind {
    /// Reed-Solomon (Cauchy construction over GF(256)): any `k` of the `k + r` symbols suffice
    #[default]
    ReedSolomon,
    /// A single XOR parity symbol (`r` must be 1): recovers at most one loss per block
    Xor,
}

impl CodecKind {
    pub fn build(self) -> Box<dyn FecCodec> {
        match self {
            CodecKind::ReedSolomon => Box::new(ReedSolomon),
            CodecKind::Xor => Box::new(Xor),
        }
    }

    pub fn wire_id(self) -> u8 {
        match self {
            CodecKind::ReedSolomon => 8,
            CodecKind::Xor => 11,
        }
    }

    pub fn from_wire_id(id: u8) -> Option<Self> {
        match id {
            8 => Some(CodecKind::ReedSolomon),
            11 => Some(CodecKind::Xor),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Not enough symbols have arrived yet
    NotEnoughSymbols { have: usize, need: usize },
}

pub trait FecCodec: Send + Sync {
    /// Whether *any* `k` of the `k + r` symbols of a block are enough to recover it (maximum
    /// distance separable). Receivers use this to request the minimum number of retransmissions.
    fn is_mds(&self) -> bool;

    /// Checks that `(k, r)` is supported by the codec
    fn validate(&self, k: usize, r: usize) -> Result<(), String>;

    /// Produces `r` repair symbols from `k` equally sized source symbols
    fn encode(&self, source: &[&[u8]], r: usize) -> Result<Vec<Vec<u8>>, String>;

    /// Recovers the `k` source symbols of a block.
    ///
    /// `received` has length `k + r`; entry `i` is `Some` if symbol `i` has been received.
    fn decode(
        &self,
        k: usize,
        r: usize,
        received: &[Option<Vec<u8>>],
    ) -> Result<Vec<Vec<u8>>, DecodeError>;
}

fn validate_source_lengths(source: &[&[u8]]) -> Result<usize, String> {
    let Some(first) = source.first() else {
        return Err("at least one source symbol is required".into());
    };
    let len = first.len();
    if source.iter().any(|s| s.len() != len) {
        return Err("all source symbols must have equal length".into());
    }
    Ok(len)
}

fn available(received: &[Option<Vec<u8>>]) -> usize {
    received.iter().filter(|s| s.is_some()).count()
}

fn all_sources_present(k: usize, received: &[Option<Vec<u8>>]) -> Option<Vec<Vec<u8>>> {
    if received[..k].iter().all(|s| s.is_some()) {
        Some(received[..k].iter().map(|s| s.clone().unwrap()).collect())
    } else {
        None
    }
}

pub struct ReedSolomon;

impl ReedSolomon {
    /// Coefficient of source symbol `j` in repair symbol `i`. Because the x-values (`k + i`) and
    /// y-values (`j`) are all distinct, this is a Cauchy matrix, every square submatrix of which
    /// is invertible. That makes the code MDS.
    #[inline]
    fn coeff(k: usize, i: usize, j: usize) -> u8 {
        gf256::inv(((k + i) as u8) ^ (j as u8))
    }
}

impl FecCodec for ReedSolomon {
    fn is_mds(&self) -> bool {
        true
    }

    fn validate(&self, k: usize, r: usize) -> Result<(), String> {
        if k == 0 {
            return Err("k must be at least 1".into());
        }
        if k + r > 256 {
            return Err(format!(
                "reed_solomon over GF(256) supports at most 256 symbols per block (k + r), but k + r = {}",
                k + r
            ));
        }
        Ok(())
    }

    fn encode(&self, source: &[&[u8]], r: usize) -> Result<Vec<Vec<u8>>, String> {
        let k = source.len();
        let len = validate_source_lengths(source)?;
        let repair_symbols = (0..r)
            .map(|i| {
                let mut repair = vec![0u8; len];
                for (j, s) in source.iter().enumerate() {
                    gf256::mul_add_slice(&mut repair, s, Self::coeff(k, i, j));
                }
                repair
            })
            .collect();
        Ok(repair_symbols)
    }

    fn decode(
        &self,
        k: usize,
        r: usize,
        received: &[Option<Vec<u8>>],
    ) -> Result<Vec<Vec<u8>>, DecodeError> {
        assert_eq!(received.len(), k + r);
        if let Some(sources) = all_sources_present(k, received) {
            return Ok(sources);
        }

        let have = available(received);
        if have < k {
            return Err(DecodeError::NotEnoughSymbols { have, need: k });
        }

        let missing: Vec<usize> = (0..k).filter(|&j| received[j].is_none()).collect();
        let m = missing.len();
        let parity_rows: Vec<usize> = (0..r)
            .filter(|&i| received[k + i].is_some())
            .take(m)
            .collect();
        debug_assert_eq!(parity_rows.len(), m); // guaranteed by have >= k

        let len = received
            .iter()
            .flatten()
            .next()
            .map(|s| s.len())
            .unwrap_or(0);

        // For each chosen parity row: rhs = parity - sum over present sources (coeff * source)
        //                                 = sum over missing sources (coeff * source)
        let mut rhs: Vec<Vec<u8>> = parity_rows
            .iter()
            .map(|&i| {
                let mut v = received[k + i].clone().unwrap();
                for j in (0..k).filter(|&j| received[j].is_some()) {
                    gf256::mul_add_slice(
                        &mut v,
                        received[j].as_ref().unwrap(),
                        Self::coeff(k, i, j),
                    );
                }
                v
            })
            .collect();

        // m x m system A * missing = rhs, solved with Gauss-Jordan elimination
        let mut a: Vec<Vec<u8>> = parity_rows
            .iter()
            .map(|&i| missing.iter().map(|&j| Self::coeff(k, i, j)).collect())
            .collect();

        for col in 0..m {
            let pivot = (col..m)
                .find(|&row| a[row][col] != 0)
                .expect("Cauchy submatrices are always invertible");
            a.swap(col, pivot);
            rhs.swap(col, pivot);

            let inv_pivot = gf256::inv(a[col][col]);
            for x in a[col].iter_mut() {
                *x = gf256::mul(*x, inv_pivot);
            }
            let scaled: Vec<u8> = rhs[col].iter().map(|&x| gf256::mul(x, inv_pivot)).collect();
            rhs[col] = scaled;

            for row in 0..m {
                if row == col || a[row][col] == 0 {
                    continue;
                }
                let factor = a[row][col];
                let a_col = a[col].clone();
                for (x, y) in a[row].iter_mut().zip(&a_col) {
                    *x ^= gf256::mul(factor, *y);
                }
                let rhs_col = rhs[col].clone();
                gf256::mul_add_slice(&mut rhs[row], &rhs_col, factor);
            }
        }

        let mut out = Vec::with_capacity(k);
        let mut recovered = rhs.into_iter();
        for source in &received[..k] {
            match source {
                Some(s) => out.push(s.clone()),
                None => out.push(recovered.next().unwrap()),
            }
        }
        debug_assert!(out.iter().all(|s| s.len() == len));
        Ok(out)
    }
}

pub struct Xor;

impl FecCodec for Xor {
    fn is_mds(&self) -> bool {
        false
    }

    fn validate(&self, k: usize, r: usize) -> Result<(), String> {
        if k == 0 {
            return Err("k must be at least 1".into());
        }
        if r > 1 {
            return Err(format!(
                "the xor codec supports at most one repair symbol, but r = {r}"
            ));
        }
        Ok(())
    }

    fn encode(&self, source: &[&[u8]], r: usize) -> Result<Vec<Vec<u8>>, String> {
        let len = validate_source_lengths(source)?;
        if r == 0 {
            return Ok(Vec::new());
        }
        let mut parity = vec![0u8; len];
        for s in source {
            gf256::mul_add_slice(&mut parity, s, 1);
        }
        Ok(vec![parity])
    }

    fn decode(
        &self,
        k: usize,
        r: usize,
        received: &[Option<Vec<u8>>],
    ) -> Result<Vec<Vec<u8>>, DecodeError> {
        assert_eq!(received.len(), k + r);
        if let Some(sources) = all_sources_present(k, received) {
            return Ok(sources);
        }

        let missing: Vec<usize> = (0..k).filter(|&j| received[j].is_none()).collect();
        if missing.len() > 1 || r == 0 || received[k].is_none() {
            return Err(DecodeError::NotEnoughSymbols {
                have: available(received),
                need: k,
            });
        }

        let mut recovered = received[k].clone().unwrap();
        for s in received[..k].iter().flatten() {
            gf256::mul_add_slice(&mut recovered, s, 1);
        }

        Ok((0..k)
            .map(|j| received[j].clone().unwrap_or_else(|| recovered.clone()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_source(k: usize, len: usize, seed: u8) -> Vec<Vec<u8>> {
        (0..k)
            .map(|j| {
                (0..len)
                    .map(|i| {
                        (i as u8)
                            .wrapping_mul(31)
                            .wrapping_add((j as u8).wrapping_mul(7).wrapping_add(seed))
                    })
                    .collect()
            })
            .collect()
    }

    fn encode_all(codec: &dyn FecCodec, source: &[Vec<u8>], r: usize) -> Vec<Option<Vec<u8>>> {
        let refs: Vec<&[u8]> = source.iter().map(|s| s.as_slice()).collect();
        let repair = codec.encode(&refs, r).unwrap();
        source
            .iter()
            .cloned()
            .chain(repair)
            .map(Some)
            .collect::<Vec<_>>()
    }

    #[test]
    fn rs_recovers_every_loss_pattern_up_to_r() {
        let (k, r) = (6, 3);
        let source = make_source(k, 37, 1);
        let full = encode_all(&ReedSolomon, &source, r);

        // Exhaustively try every subset of lost symbols of size <= r
        for mask in 0u32..(1 << (k + r)) {
            if mask.count_ones() as usize > r {
                continue;
            }
            let received: Vec<_> = full
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    if mask & (1 << i) != 0 {
                        None
                    } else {
                        s.clone()
                    }
                })
                .collect();
            let decoded = ReedSolomon.decode(k, r, &received).unwrap();
            assert_eq!(decoded, source, "loss mask {mask:b}");
        }
    }

    #[test]
    fn rs_fails_when_too_many_symbols_are_lost() {
        let (k, r) = (5, 2);
        let source = make_source(k, 16, 2);
        let mut received = encode_all(&ReedSolomon, &source, r);
        received[0] = None;
        received[2] = None;
        received[5] = None;
        assert_eq!(
            ReedSolomon.decode(k, r, &received),
            Err(DecodeError::NotEnoughSymbols { have: 4, need: 5 })
        );
    }

    #[test]
    fn rs_max_block_size() {
        let (k, r) = (200, 56);
        let source = make_source(k, 8, 3);
        let mut received = encode_all(&ReedSolomon, &source, r);
        // Lose 56 source symbols, spread out
        for j in 0..r {
            received[j * 3] = None;
        }
        assert_eq!(ReedSolomon.decode(k, r, &received).unwrap(), source);
    }

    #[test]
    fn rs_validation() {
        assert!(ReedSolomon.validate(0, 1).is_err());
        assert!(ReedSolomon.validate(200, 57).is_err());
        assert!(ReedSolomon.validate(200, 56).is_ok());
        assert!(ReedSolomon.validate(10, 0).is_ok());
    }

    #[test]
    fn rs_without_repair_symbols_is_passthrough() {
        let source = make_source(4, 10, 4);
        let received = encode_all(&ReedSolomon, &source, 0);
        assert_eq!(ReedSolomon.decode(4, 0, &received).unwrap(), source);
    }

    #[test]
    fn xor_recovers_single_loss_only() {
        let (k, r) = (5, 1);
        let source = make_source(k, 20, 5);
        let full = encode_all(&Xor, &source, r);

        for lost in 0..=k {
            let mut received = full.clone();
            received[lost] = None;
            assert_eq!(Xor.decode(k, r, &received).unwrap(), source, "lost {lost}");
        }

        let mut received = full.clone();
        received[0] = None;
        received[1] = None;
        assert!(Xor.decode(k, r, &received).is_err());
    }

    #[test]
    fn rs_rejects_unequal_source_lengths() {
        let source: [&[u8]; 2] = [b"abcd", b"ef"];
        assert!(ReedSolomon.encode(&source, 1).is_err());
    }

    #[test]
    fn xor_rejects_unequal_source_lengths() {
        let source: [&[u8]; 2] = [b"abcd", b"ef"];
        assert!(Xor.encode(&source, 1).is_err());
    }
}
