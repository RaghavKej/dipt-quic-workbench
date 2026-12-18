//! Forward error correction for QUIC datagrams.
//!
//! This module is transport agnostic: it holds the erasure codes, the block / interleaving layout
//! and the wire formats. The QUIC-specific sender and receiver live in `quic::fec_transfer`.

pub mod codec;
pub mod gf256;
pub mod layout;
pub mod wire;

use serde::Deserialize;

/// The tunable FEC parameters (the decision variables of the optimisation problem), plus a couple
/// of protocol knobs
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct FecConfig {
    /// Which erasure code to use (defaults to `reed_solomon`)
    #[serde(default)]
    pub codec: codec::CodecKind,
    /// Source symbols (packets) per block
    pub k: usize,
    /// Repair symbols (packets) per block
    pub r: usize,
    /// Number of consecutive blocks whose packets are interleaved on the wire (defaults to 1,
    /// meaning no interleaving)
    #[serde(default = "default_depth")]
    pub interleave_depth: usize,
    /// Payload bytes per symbol. Together with the 10 byte symbol header this must fit in a QUIC
    /// datagram. When omitted, the largest symbol that fits in the connection's maximum datagram
    /// size is used, which makes the best use of every packet.
    #[serde(default)]
    pub symbol_size: Option<usize>,
    /// How long the receiver waits without any datagram arriving, after the sender signalled that
    /// it is done sending, before it asks for the unrecoverable symbols to be retransmitted over
    /// the reliable stream (defaults to 100 ms)
    #[serde(default = "default_nack_idle_ms")]
    pub nack_idle_ms: u64,
}

fn default_depth() -> usize {
    1
}
fn default_nack_idle_ms() -> u64 {
    100
}

impl FecConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.interleave_depth == 0 {
            return Err("interleave_depth must be at least 1".into());
        }
        if self.symbol_size == Some(0) {
            return Err("symbol_size must be at least 1".into());
        }
        if self.k > u16::MAX as usize || self.r > u16::MAX as usize {
            return Err("k and r must fit in 16 bits".into());
        }
        self.codec.build().validate(self.k, self.r)
    }
}

/// Deterministic file contents (the same "Lorem ipsum" pattern the plain request/response server
/// uses), so the receiver can verify every recovered byte without the sender storing the file
pub fn expected_byte(offset: u64) -> u8 {
    const PATTERN: &[u8] = b"Lorem ipsum ";
    PATTERN[(offset % PATTERN.len() as u64) as usize]
}

/// Fills `out` with the file bytes starting at `offset`
pub fn fill_expected(offset: u64, out: &mut [u8]) {
    for (i, b) in out.iter_mut().enumerate() {
        *b = expected_byte(offset + i as u64);
    }
}
