//! Wire formats of the FEC transfer protocol.
//!
//! * Source and repair symbols travel as unreliable QUIC datagrams ([`SymbolHeader`] + payload).
//! * Everything else (transfer parameters, end-of-send marker, NACKs and reliable resends)
//!   travels on one bidirectional QUIC stream opened by the receiver. The receiver signals
//!   completion by closing the connection.
//!
//! All integers are little endian.

use crate::fec::codec::CodecKind;
use anyhow::{Context, bail};

/// Header prepended to every symbol datagram. `k` and `r` are repeated in every datagram so that
/// a datagram can be interpreted even if it overtakes the stream header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolHeader {
    pub block: u32,
    /// Position of the symbol in the block: `0..k` are source symbols, `k..k + r` repair symbols
    pub index: u16,
    pub k: u16,
    pub r: u16,
}

impl SymbolHeader {
    pub const LEN: usize = 10;

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.block.to_le_bytes());
        out.extend_from_slice(&self.index.to_le_bytes());
        out.extend_from_slice(&self.k.to_le_bytes());
        out.extend_from_slice(&self.r.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<(Self, &[u8])> {
        if buf.len() < Self::LEN {
            bail!("datagram too short ({} bytes)", buf.len());
        }
        let header = SymbolHeader {
            block: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            index: u16::from_le_bytes(buf[4..6].try_into().unwrap()),
            k: u16::from_le_bytes(buf[6..8].try_into().unwrap()),
            r: u16::from_le_bytes(buf[8..10].try_into().unwrap()),
        };
        if u32::from(header.index) >= u32::from(header.k) + u32::from(header.r) {
            bail!("symbol index {} out of range", header.index);
        }
        Ok((header, &buf[Self::LEN..]))
    }
}

/// Sent by the server at the start of the stream
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferHeader {
    pub total_len: u64,
    pub symbol_size: u32,
    pub k: u16,
    pub r: u16,
    pub depth: u32,
    pub codec: CodecKind,
}

impl TransferHeader {
    pub const LEN: usize = 8 + 4 + 2 + 2 + 4 + 1;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::LEN);
        out.extend_from_slice(&self.total_len.to_le_bytes());
        out.extend_from_slice(&self.symbol_size.to_le_bytes());
        out.extend_from_slice(&self.k.to_le_bytes());
        out.extend_from_slice(&self.r.to_le_bytes());
        out.extend_from_slice(&self.depth.to_le_bytes());
        out.push(self.codec.wire_id());
        out
    }

    pub fn decode(buf: &[u8; Self::LEN]) -> anyhow::Result<Self> {
        Ok(TransferHeader {
            total_len: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            symbol_size: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            k: u16::from_le_bytes(buf[12..14].try_into().unwrap()),
            r: u16::from_le_bytes(buf[14..16].try_into().unwrap()),
            depth: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            codec: CodecKind::from_wire_id(buf[20]).context("unknown codec id")?,
        })
    }
}

// Receiver -> sender (on the receiver's side of the stream)
pub const TAG_REQUEST: u8 = 0x00;
pub const TAG_NACK: u8 = 0x10;

// Sender -> receiver (after the `TransferHeader`)
pub const TAG_END_OF_SEND: u8 = 0x01;
pub const TAG_RESEND: u8 = 0x02;

/// Missing source symbols of one block, as reported in a NACK
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingSymbols {
    pub block: u32,
    pub indices: Vec<u16>,
}

pub fn encode_nack(blocks: &[MissingSymbols]) -> Vec<u8> {
    let mut out = vec![TAG_NACK];
    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
    for b in blocks {
        out.extend_from_slice(&b.block.to_le_bytes());
        out.extend_from_slice(&(b.indices.len() as u16).to_le_bytes());
        for i in &b.indices {
            out.extend_from_slice(&i.to_le_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_header_roundtrip() {
        let h = SymbolHeader {
            block: 123_456,
            index: 9,
            k: 8,
            r: 4,
        };
        let mut buf = Vec::new();
        h.encode_into(&mut buf);
        buf.extend_from_slice(b"payload");
        let (decoded, payload) = SymbolHeader::decode(&buf).unwrap();
        assert_eq!(decoded, h);
        assert_eq!(payload, b"payload");
    }

    #[test]
    fn symbol_header_rejects_garbage() {
        assert!(SymbolHeader::decode(&[0; 5]).is_err());
        let mut buf = Vec::new();
        SymbolHeader {
            block: 0,
            index: 12,
            k: 8,
            r: 4,
        }
        .encode_into(&mut buf);
        assert!(SymbolHeader::decode(&buf).is_err());
    }

    #[test]
    fn transfer_header_roundtrip() {
        let h = TransferHeader {
            total_len: 10 * 1024 * 1024,
            symbol_size: 1000,
            k: 32,
            r: 6,
            depth: 4,
            codec: CodecKind::ReedSolomon,
        };
        let bytes = h.encode();
        assert_eq!(bytes.len(), TransferHeader::LEN);
        assert_eq!(
            TransferHeader::decode(&bytes.try_into().unwrap()).unwrap(),
            h
        );
    }

    #[test]
    fn symbol_header_accepts_maximum_u16_index() {
        let header = SymbolHeader {
            block: 0,
            index: u16::MAX,
            k: u16::MAX,
            r: 1,
        };
        let mut buf = Vec::new();
        header.encode_into(&mut buf);
        let (decoded, _) = SymbolHeader::decode(&buf).unwrap();
        assert_eq!(decoded, header);
    }
}
