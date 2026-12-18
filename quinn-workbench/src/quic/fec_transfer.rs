//! A file transfer that uses QUIC datagrams for the bulk data, protected by forward error
//! correction, and a reliable stream as a fallback.
//!
//! The *server* (typically the spacecraft) sends a file of `file_size_bytes` to the *client*:
//!
//! 1. The client opens a bidirectional stream and sends a one byte request.
//! 2. The server answers with a [`TransferHeader`] and then sends every block's `k` source symbols
//!    and `r` repair symbols as unreliable QUIC datagrams, in interleaved order.
//! 3. The server marks the end of the transmission on the stream.
//! 4. The client decodes each block as soon as any `k` of its symbols have arrived. If, once the
//!    sender is done and the datagrams have stopped arriving, some blocks are still undecodable,
//!    the client sends a single NACK listing the source symbols it needs, and the server resends
//!    exactly those over the reliable stream.
//! 5. When every block is decoded (and verified against the expected file contents) the client
//!    closes the connection. That moment is the transfer completion time.

use crate::config::traffic::QuicFecTransferTraffic;
use crate::fec::codec::{DecodeError, FecCodec};
use crate::fec::layout::{Layout, transmission_order};
use crate::fec::wire::{
    MissingSymbols, SymbolHeader, TAG_END_OF_SEND, TAG_NACK, TAG_REQUEST, TAG_RESEND,
    TransferHeader, encode_nack,
};
use crate::fec::{self, FecConfig};
use anyhow::{Context, bail};
use bytes::Bytes;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::{FutureExt, StreamExt, select_biased};
use in_memory_network::async_rt;
use in_memory_network::async_rt::time::Instant;
use parking_lot::Mutex;
use quinn::{Connection, Endpoint, RecvStream, SendDatagramError, SendStream};
use quinn_proto::{ConnectionError, VarInt};
use std::collections::{HashMap, hash_map::Entry};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

const MAX_EARLY_DATAGRAM_BYTES: usize = 64 * 1024 * 1024;

fn source_symbol(layout: &Layout, block: u32, index: usize) -> Vec<u8> {
    let range = layout.symbol_range(block, index);
    let mut symbol = vec![0u8; layout.symbol_size];
    fec::fill_expected(
        range.start,
        &mut symbol[..(range.end - range.start) as usize],
    );
    symbol
}

async fn read_array<const N: usize>(rx: &mut RecvStream) -> anyhow::Result<[u8; N]> {
    let mut buf = [0u8; N];
    rx.read_exact(&mut buf).await?;
    Ok(buf)
}

// ---------------------------------------------------------------------------------------------
// Server (sender)
// ---------------------------------------------------------------------------------------------

/// Listens for connections and sends them the file. Mirrors `server::server_listen`.
pub fn server_listen(
    endpoint: Endpoint,
    file_size_bytes: u64,
    fec: FecConfig,
    connection_handled: UnboundedSender<async_rt::JoinHandle<anyhow::Result<()>>>,
) {
    async_rt::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let fec = fec.clone();
            let task = async_rt::spawn(async move {
                let conn = incoming.await?;

                let result = serve_connection(&conn, file_size_bytes, &fec).await;
                if let Err(e) = result {
                    // The client closing the connection once it has the whole file is the
                    // expected way for a transfer to end, and can interrupt us anywhere
                    if !matches!(
                        conn.close_reason(),
                        Some(ConnectionError::ApplicationClosed(_))
                    ) {
                        return Err(e);
                    }
                }

                let closed = conn.closed().await;
                let ConnectionError::ApplicationClosed(_) = closed else {
                    bail!("connection closed for the wrong reason: {closed:?}")
                };
                Ok(())
            });

            connection_handled.unbounded_send(task).unwrap();
        }
    });
}

async fn serve_connection(
    conn: &Connection,
    file_size_bytes: u64,
    fec: &FecConfig,
) -> anyhow::Result<()> {
    let (mut tx, mut rx) = conn.accept_bi().await?;
    let [tag] = read_array::<1>(&mut rx).await?;
    if tag != TAG_REQUEST {
        bail!("unexpected request tag {tag:#x}");
    }

    let max_datagram = conn
        .max_datagram_size()
        .context("the peer does not support QUIC datagrams")?;
    let max_symbol_size = max_datagram
        .checked_sub(SymbolHeader::LEN)
        .filter(|&n| n > 0)
        .context("the maximum QUIC datagram size is too small to carry any symbol")?;
    let symbol_size = fec.symbol_size.unwrap_or(max_symbol_size);
    if symbol_size > max_symbol_size {
        bail!(
            "symbol_size {symbol_size} + {} header bytes does not fit in a QUIC datagram (max payload is {max_datagram} bytes)",
            SymbolHeader::LEN
        );
    }

    let layout = Layout {
        total_len: file_size_bytes,
        symbol_size,
        k: fec.k,
        r: fec.r,
    };
    layout.validate().map_err(anyhow::Error::msg)?;
    let header = TransferHeader {
        total_len: file_size_bytes,
        symbol_size: symbol_size as u32,
        k: fec.k as u16,
        r: fec.r as u16,
        depth: fec.interleave_depth as u32,
        codec: fec.codec,
    };
    tx.write_all(&header.encode()).await?;

    let empty_queue_space = conn.datagram_send_buffer_space();

    if !send_symbols(conn, &layout, fec).await? {
        return Ok(()); // connection lost, nothing else to do
    }
    // wait until symbols have left the queue
    while conn.datagram_send_buffer_space() < empty_queue_space {
        if conn.close_reason().is_some() {
            return Ok(()); // client has the full file
        }
        async_rt::time::sleep(Duration::from_millis(10)).await;
    }
    tx.write_all(&[TAG_END_OF_SEND]).await?;

    // Answer NACKs until the client closes the connection
    loop {
        let Ok([tag]) = read_array::<1>(&mut rx).await else {
            return Ok(());
        };
        match tag {
            TAG_NACK => handle_nack(&mut tx, &mut rx, &layout).await?,
            other => bail!("unexpected message tag {other:#x}"),
        }
    }
}

struct LiveBlock {
    symbols: Vec<Vec<u8>>,
    remaining: usize,
}

/// Sends every source and repair symbol as a datagram. Returns false if the connection was lost.
async fn send_symbols(conn: &Connection, layout: &Layout, fec: &FecConfig) -> anyhow::Result<bool> {
    let codec = fec.codec.build();
    let mut live: HashMap<u32, LiveBlock> = HashMap::new();

    for (block, index) in transmission_order(layout, fec.interleave_depth) {
        // Source symbols are generated and repair symbols encoded the first time a block is
        // touched, and dropped after its last symbol was sent, so only about `depth` blocks are
        // in memory at any time
        let entry = match live.entry(block) {
            Entry::Occupied(occupied) => occupied.into_mut(),
            Entry::Vacant(vacant) => {
                let k = layout.block_k(block);
                let mut symbols: Vec<Vec<u8>> =
                    (0..k).map(|i| source_symbol(layout, block, i)).collect();
                let refs: Vec<&[u8]> = symbols.iter().map(|s| s.as_slice()).collect();
                let repair = codec.encode(&refs, layout.r).map_err(anyhow::Error::msg)?;
                symbols.extend(repair);
                vacant.insert(LiveBlock {
                    remaining: symbols.len(),
                    symbols,
                })
            }
        };
        let header = SymbolHeader {
            block,
            index,
            k: layout.block_k(block) as u16,
            r: layout.r as u16,
        };
        let mut datagram = Vec::with_capacity(SymbolHeader::LEN + layout.symbol_size);
        header.encode_into(&mut datagram);
        datagram.extend_from_slice(&entry.symbols[index as usize]);

        entry.remaining -= 1;
        if entry.remaining == 0 {
            live.remove(&block);
        }

        match conn.send_datagram_wait(Bytes::from(datagram)).await {
            Ok(()) => {}
            Err(SendDatagramError::ConnectionLost(_)) => return Ok(false),
            Err(e) => bail!("failed to send datagram: {e}"),
        }
    }

    Ok(true)
}

async fn handle_nack(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    layout: &Layout,
) -> anyhow::Result<()> {
    let block_count = u32::from_le_bytes(read_array::<4>(rx).await?);
    let mut requested = Vec::new();
    for _ in 0..block_count {
        let block = u32::from_le_bytes(read_array::<4>(rx).await?);
        let n = u16::from_le_bytes(read_array::<2>(rx).await?);
        if block >= layout.block_count() {
            bail!("NACK for nonexistent block {block}");
        }
        for _ in 0..n {
            let index = u16::from_le_bytes(read_array::<2>(rx).await?);
            if index as usize >= layout.block_k(block) {
                bail!("NACK for nonexistent source symbol {index} of block {block}");
            }
            requested.push((block, index));
        }
    }

    for (block, index) in requested {
        let symbol = source_symbol(layout, block, index as usize);
        let mut msg = Vec::with_capacity(7 + symbol.len());
        msg.push(TAG_RESEND);
        msg.extend_from_slice(&block.to_le_bytes());
        msg.extend_from_slice(&index.to_le_bytes());
        msg.extend_from_slice(&symbol);
        tx.write_all(&msg).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Client (receiver)
// ---------------------------------------------------------------------------------------------

enum StreamEvent {
    /// The transfer parameters. Always the first event, but it can be delayed behind datagrams
    /// because Quinn gives datagrams priority over stream data when filling packets.
    Header(TransferHeader),
    EndOfSend,
    Resend {
        block: u32,
        index: u16,
        payload: Vec<u8>,
    },
}

async fn read_stream_events(mut rx: RecvStream, events: UnboundedSender<StreamEvent>) {
    // Any error here means the stream or connection is gone, which the main loop notices on its own
    let Ok(header) = read_array::<{ TransferHeader::LEN }>(&mut rx).await else {
        return;
    };
    let Ok(header) = TransferHeader::decode(&header) else {
        return;
    };
    let symbol_size = header.symbol_size as usize;
    if events.unbounded_send(StreamEvent::Header(header)).is_err() {
        return;
    }

    while let Ok([tag]) = read_array::<1>(&mut rx).await {
        let event = match tag {
            TAG_END_OF_SEND => StreamEvent::EndOfSend,
            TAG_RESEND => {
                let Ok(block) = read_array::<4>(&mut rx).await else {
                    return;
                };
                let Ok(index) = read_array::<2>(&mut rx).await else {
                    return;
                };
                let mut payload = vec![0u8; symbol_size];
                if rx.read_exact(&mut payload).await.is_err() {
                    return;
                }
                StreamEvent::Resend {
                    block: u32::from_le_bytes(block),
                    index: u16::from_le_bytes(index),
                    payload,
                }
            }
            _ => return,
        };
        if events.unbounded_send(event).is_err() {
            return;
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct TransferStats {
    pub datagrams_received: u64,
    pub source_datagrams: u64,
    pub repair_datagrams: u64,
    pub duplicate_symbols: u64,
    pub malformed_symbols: u64,
    pub blocks_without_decoding: u64,
    pub blocks_recovered_by_fec: u64,
    pub blocks_needing_retransmission: u64,
    pub symbols_requested: u64,
    pub symbols_resent_received: u64,
}

struct BlockState {
    k: usize,
    symbols: Vec<Option<Vec<u8>>>,
    have: usize,
    sources: usize,
    used_resend: bool,
}

struct Receiver {
    layout: Layout,
    codec: Box<dyn FecCodec>,
    blocks: HashMap<u32, BlockState>,
    done: Vec<bool>,
    remaining: u32,
    stats: TransferStats,
    /// First block that is not yet usable, because it or an earlier block is incomplete
    next_in_order: u32,
    /// Sum over usable source symbols of the time (in seconds) at which they became usable
    delivery_time_sum: f64,
}

impl Receiver {
    fn new(layout: Layout, codec: Box<dyn FecCodec>) -> Self {
        let blocks = layout.block_count();
        Receiver {
            layout,
            codec,
            blocks: HashMap::new(),
            done: vec![false; blocks as usize],
            remaining: blocks,
            stats: TransferStats::default(),
            next_in_order: 0,
            delivery_time_sum: 0.0,
        }
    }

    /// Marks every block that is complete, and has no incomplete block before it, as usable at
    /// `now_s`
    fn deliver_in_order(&mut self, now_s: f64) {
        while self.next_in_order < self.layout.block_count()
            && self.done[self.next_in_order as usize]
        {
            self.delivery_time_sum += self.layout.block_k(self.next_in_order) as f64 * now_s;
            self.next_in_order += 1;
        }
    }

    /// Mean time at which the file's source symbols became usable in order. Only meaningful once
    /// the transfer is complete.
    fn mean_delivery_time_s(&self) -> f64 {
        self.delivery_time_sum / self.layout.total_source_symbols().max(1) as f64
    }

    fn on_datagram(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.stats.datagrams_received += 1;
        let Ok((header, payload)) = SymbolHeader::decode(data) else {
            self.stats.malformed_symbols += 1;
            return Ok(());
        };
        if header.index < header.k {
            self.stats.source_datagrams += 1;
        } else {
            self.stats.repair_datagrams += 1;
        }
        let (k, r) = (header.k as usize, header.r as usize);
        self.on_symbol(header.block, header.index as usize, k, r, payload, false)
    }

    fn on_resend(&mut self, block: u32, index: u16, payload: &[u8]) -> anyhow::Result<()> {
        self.stats.symbols_resent_received += 1;
        if block >= self.layout.block_count() {
            self.stats.malformed_symbols += 1;
            return Ok(());
        }
        let k = self.layout.block_k(block);
        let r = self.layout.r;
        self.on_symbol(block, index as usize, k, r, payload, true)
    }

    fn on_symbol(
        &mut self,
        block: u32,
        index: usize,
        k: usize,
        r: usize,
        payload: &[u8],
        from_resend: bool,
    ) -> anyhow::Result<()> {
        let valid = block < self.layout.block_count()
            && k == self.layout.block_k(block)
            && r == self.layout.r
            && index < k + r
            && payload.len() == self.layout.symbol_size;
        if !valid {
            self.stats.malformed_symbols += 1;
            return Ok(());
        }
        if self.done[block as usize] {
            self.stats.duplicate_symbols += 1;
            return Ok(());
        }

        let state = self.blocks.entry(block).or_insert_with(|| BlockState {
            k,
            symbols: vec![None; k + r],
            have: 0,
            sources: 0,
            used_resend: false,
        });
        if state.symbols[index].is_some() {
            self.stats.duplicate_symbols += 1;
            return Ok(());
        }
        state.symbols[index] = Some(payload.to_vec());
        state.have += 1;
        if index < k {
            state.sources += 1;
        }
        state.used_resend |= from_resend;

        if state.have < k {
            return Ok(());
        }

        let (sources, direct) = if state.sources == k {
            (None, true)
        } else {
            match self.codec.decode(k, r, &state.symbols) {
                Ok(sources) => (Some(sources), false),
                Err(DecodeError::NotEnoughSymbols { .. }) => return Ok(()),
            }
        };

        let state = self.blocks.remove(&block).unwrap();
        self.verify(block, &state, sources.as_deref())?;
        self.done[block as usize] = true;
        self.remaining -= 1;

        if state.used_resend {
            self.stats.blocks_needing_retransmission += 1;
        } else if direct {
            self.stats.blocks_without_decoding += 1;
        } else {
            self.stats.blocks_recovered_by_fec += 1;
        }
        Ok(())
    }

    /// Checks the block's recovered contents against the expected file
    fn verify(
        &self,
        block: u32,
        state: &BlockState,
        decoded: Option<&[Vec<u8>]>,
    ) -> anyhow::Result<()> {
        for i in 0..state.k {
            let symbol: &[u8] = match decoded {
                Some(d) => &d[i],
                None => state.symbols[i].as_ref().unwrap(),
            };
            let range = self.layout.symbol_range(block, i);
            let len = (range.end - range.start) as usize;
            for (offset, &byte) in symbol[..len].iter().enumerate() {
                if byte != fec::expected_byte(range.start + offset as u64) {
                    bail!(
                        "block {block} symbol {i} differs from the original file at byte {}",
                        range.start + offset as u64
                    );
                }
            }
        }
        Ok(())
    }

    /// The source symbols to request from the sender, grouped by block
    fn nack(&mut self) -> Vec<MissingSymbols> {
        let mut out = Vec::new();
        for block in 0..self.layout.block_count() {
            if self.done[block as usize] {
                continue;
            }
            let k = self.layout.block_k(block);
            let missing: Vec<u16> = match self.blocks.get(&block) {
                None => (0..k as u16).collect(),
                Some(state) => (0..k as u16)
                    .filter(|&i| state.symbols[i as usize].is_none())
                    .collect(),
            };

            // With an MDS code any `k - have` further symbols suffice, so ask for no more than
            // that. Other codes need every missing source symbol.
            let needed = match self.blocks.get(&block) {
                Some(state) if self.codec.is_mds() => k - state.have,
                _ => missing.len(),
            };
            let indices: Vec<u16> = missing.into_iter().take(needed).collect();
            self.stats.symbols_requested += indices.len() as u64;
            out.push(MissingSymbols { block, indices });
        }
        out
    }
}

pub async fn run_traffic_pattern(
    traffic: QuicFecTransferTraffic,
    simulation_start: Instant,
    client: Endpoint,
    log_writer: Arc<Mutex<dyn Write + Sync + Send>>,
) -> anyhow::Result<usize> {
    let time_until_start =
        Duration::from_millis(traffic.start_at_ms).saturating_sub(simulation_start.elapsed());
    if !time_until_start.is_zero() {
        async_rt::time::sleep(time_until_start).await;
    }

    let log = |msg: String| {
        _ = writeln!(
            log_writer.lock(),
            "{:.2}s {msg}",
            simulation_start.elapsed().as_secs_f64()
        );
    };

    log("CONNECT (FEC transfer)".into());
    let connect_time = simulation_start.elapsed();
    let conn = client
        .connect(traffic.server, "server-name")
        .context("failed to start connecting to server")?
        .await
        .context("client failed to connect to server")?;
    log("CONNECTED".into());

    let (mut tx, rx) = conn.open_bi().await?;
    tx.write_all(&[TAG_REQUEST]).await?;

    let (events_tx, mut events_rx) = unbounded();
    let stream_task = async_rt::spawn(read_stream_events(rx, events_tx));

    // Datagrams can overtake the transfer header (see `StreamEvent::Header`). We must keep reading
    // them regardless, or Quinn's bounded receive buffer would silently discard the oldest ones.
    let mut receiver: Option<Receiver> = None;
    let mut early_datagrams: Vec<Bytes> = Vec::new();
    let mut early_datagram_bytes = 0usize;

    let idle = Duration::from_millis(traffic.fec.nack_idle_ms);
    let mut events_open = true;
    let mut end_of_send_at: Option<Instant> = None;
    let mut last_datagram_at = Instant::now();
    let mut nack_sent = false;

    while receiver.as_ref().is_none_or(|r| r.remaining > 0) {
        // Once the sender is done and the datagrams have stopped arriving, ask for what is missing
        let nack_deadline = match end_of_send_at {
            Some(end) if !nack_sent => Some(end.max(last_datagram_at) + idle),
            _ => None,
        };

        let datagram = conn.read_datagram().fuse();
        let event = async {
            if events_open {
                events_rx.next().await
            } else {
                futures::future::pending().await
            }
        }
        .fuse();
        let nack_timer = async {
            match nack_deadline {
                Some(deadline) => async_rt::time::sleep_until(deadline).await,
                None => futures::future::pending().await,
            }
        }
        .fuse();
        futures::pin_mut!(datagram, event, nack_timer);

        select_biased! {
            data = datagram => {
                let data = data.context("connection lost before the transfer completed")?;
                last_datagram_at = Instant::now();
                match receiver.as_mut() {
                    Some(receiver) => receiver.on_datagram(&data)?,
                    None => {
                        early_datagram_bytes += data.len();
                        if early_datagram_bytes > MAX_EARLY_DATAGRAM_BYTES {
                            bail!("too many datagrams arrived before the transfer header");
                        }
                        early_datagrams.push(data);
                    }
                }
            }
            ev = event => match ev {
                Some(StreamEvent::Header(header)) => {
                    if header.depth == 0 {
                        bail!("server announced a zero interleaving depth");
                    }
                    let layout = Layout {
                        total_len: header.total_len,
                        symbol_size: header.symbol_size as usize,
                        k: header.k as usize,
                        r: header.r as usize,
                    };
                    let codec = header.codec.build();
                    codec.validate(layout.k, layout.r).map_err(anyhow::Error::msg)?;
                    if layout.symbol_size == 0 {
                        bail!("server announced a zero symbol size");
                    }
                    layout.validate().map_err(anyhow::Error::msg)?;
                    log(format!(
                        "FEC transfer started (bytes = {}, k = {}, r = {}, interleave depth = {}, symbol size = {}, blocks = {}, {} datagrams already buffered)",
                        layout.total_len,
                        layout.k,
                        layout.r,
                        header.depth,
                        layout.symbol_size,
                        layout.block_count(),
                        early_datagrams.len()
                    ));
                    let mut r = Receiver::new(layout, codec);
                    for data in early_datagrams.drain(..) {
                        r.on_datagram(&data)?;
                    }
                    receiver = Some(r);
                }
                Some(StreamEvent::EndOfSend) => end_of_send_at = Some(Instant::now()),
                Some(StreamEvent::Resend { block, index, payload }) => {
                    if let Some(receiver) = receiver.as_mut() {
                        receiver.on_resend(block, index, &payload)?;
                    }
                }
                None => {
                    if receiver.as_ref().is_none_or(|r| r.remaining > 0) {
                        bail!("control stream closed before the transfer completed");
                    }
                    events_open = false;
                }
            },
            _ = nack_timer => {
                let receiver = receiver.as_mut().expect("end of send implies the header arrived");
                let missing = receiver.nack();
                log(format!(
                    "NACK ({} blocks incomplete, {} symbols requested)",
                    missing.len(),
                    receiver.stats.symbols_requested
                ));
                tx.write_all(&encode_nack(&missing)).await?;
                nack_sent = true;
            }
        }

        if let Some(receiver) = receiver.as_mut() {
            receiver.deliver_in_order((simulation_start.elapsed() - connect_time).as_secs_f64());
        }
    }

    let completed_at = simulation_start.elapsed();
    stream_task.abort();
    let receiver = receiver.expect("the loop only ends once the receiver exists");
    let layout = receiver.layout;
    let stats = receiver.stats.clone();
    log(format!(
        "FEC transfer complete: all {} blocks recovered and verified",
        layout.block_count()
    ));
    log(format!(
        "  datagrams received: {} ({} source, {} repair, {} duplicate or late, {} malformed)",
        stats.datagrams_received,
        stats.source_datagrams,
        stats.repair_datagrams,
        stats.duplicate_symbols,
        stats.malformed_symbols
    ));
    log(format!(
        "  blocks: {} intact, {} recovered by FEC, {} needed retransmission ({} symbols requested, {} received over the stream)",
        stats.blocks_without_decoding,
        stats.blocks_recovered_by_fec,
        stats.blocks_needing_retransmission,
        stats.symbols_requested,
        stats.symbols_resent_received
    ));
    // Machine readable summary, for scripts driving the optimisation
    log(format!(
        "FEC_RESULT completion_time_s={:.3} transfer_time_s={:.3} mean_delivery_time_s={:.3} blocks={} fec_blocks={} retransmitted_blocks={} symbols_requested={} datagrams_received={}",
        completed_at.as_secs_f64(),
        (completed_at - connect_time).as_secs_f64(),
        receiver.mean_delivery_time_s(),
        layout.block_count(),
        stats.blocks_recovered_by_fec,
        stats.blocks_needing_retransmission,
        stats.symbols_requested,
        stats.datagrams_received
    ));

    conn.close(VarInt::from_u32(0), &[]);
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fec::codec::CodecKind;

    const SYMBOL_SIZE: usize = 64;

    /// All datagrams of the file, as the server would send them, in transmission order
    fn datagrams(layout: &Layout, kind: CodecKind, depth: usize) -> Vec<(u32, u16, Vec<u8>)> {
        let codec = kind.build();
        let mut per_block: HashMap<u32, Vec<Vec<u8>>> = HashMap::new();
        for block in 0..layout.block_count() {
            let mut symbols: Vec<Vec<u8>> = (0..layout.block_k(block))
                .map(|i| source_symbol(layout, block, i))
                .collect();
            let refs: Vec<&[u8]> = symbols.iter().map(|s| s.as_slice()).collect();
            let repair = codec.encode(&refs, layout.r).unwrap();
            symbols.extend(repair);
            per_block.insert(block, symbols);
        }

        transmission_order(layout, depth)
            .map(|(block, index)| {
                let header = SymbolHeader {
                    block,
                    index,
                    k: layout.block_k(block) as u16,
                    r: layout.r as u16,
                };
                let mut datagram = Vec::new();
                header.encode_into(&mut datagram);
                datagram.extend_from_slice(&per_block[&block][index as usize]);
                (block, index, datagram)
            })
            .collect()
    }

    fn layout(total_len: u64, k: usize, r: usize) -> Layout {
        Layout {
            total_len,
            symbol_size: SYMBOL_SIZE,
            k,
            r,
        }
    }

    /// Plays the NACK exchange: serves the requested source symbols like the server would
    fn serve_nack(receiver: &mut Receiver, layout: &Layout) {
        for MissingSymbols { block, indices } in receiver.nack() {
            for index in indices {
                let symbol = source_symbol(layout, block, index as usize);
                receiver.on_resend(block, index, &symbol).unwrap();
            }
        }
    }

    #[test]
    fn lossless_transfer_needs_no_decoding() {
        let l = layout(10_000, 8, 2);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        for (_, _, d) in datagrams(&l, CodecKind::ReedSolomon, 3) {
            rx.on_datagram(&d).unwrap();
        }
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.stats.blocks_recovered_by_fec, 0);
        assert_eq!(rx.stats.blocks_needing_retransmission, 0);
        assert_eq!(rx.stats.blocks_without_decoding, l.block_count() as u64);
    }

    #[test]
    fn losses_within_r_per_block_are_repaired_without_retransmission() {
        let l = layout(10_000, 8, 2); // 157 symbols, 20 blocks
        let all = datagrams(&l, CodecKind::ReedSolomon, 1);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        // Lose the first two source symbols of every block
        for (_, index, d) in &all {
            if *index >= 2 {
                rx.on_datagram(d).unwrap();
            }
        }
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.stats.blocks_recovered_by_fec, l.block_count() as u64);
        assert_eq!(rx.stats.symbols_requested, 0);
    }

    #[test]
    fn a_burst_longer_than_r_is_repaired_by_interleaving_but_not_without() {
        let l = layout(64 * 8 * 16, 8, 2); // 16 blocks
        let burst = 4 * 2; // depth * r datagrams in a row
        for (depth, expect_complete) in [(1usize, false), (4, true)] {
            let all = datagrams(&l, CodecKind::ReedSolomon, depth);
            let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
            for (i, (_, _, d)) in all.iter().enumerate() {
                if !(20..20 + burst).contains(&i) {
                    rx.on_datagram(d).unwrap();
                }
            }
            assert_eq!(rx.remaining == 0, expect_complete, "depth {depth}");
        }
    }

    #[test]
    fn nack_asks_for_the_minimum_with_an_mds_code_and_completes() {
        let l = layout(64 * 8 * 4, 8, 2); // 4 blocks
        let all = datagrams(&l, CodecKind::ReedSolomon, 1);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        for (block, index, d) in &all {
            match block {
                // Block 0: loses 5 of 10 symbols (3 source + 2 repair) -> needs 3 more
                0 if *index == 0 || *index == 1 || *index == 2 || *index >= 8 => {}
                // Block 1: nothing arrives at all -> needs all 8
                1 => {}
                _ => rx.on_datagram(d).unwrap(),
            }
        }
        assert_eq!(rx.remaining, 2);

        let nack = rx.nack();
        assert_eq!(nack.len(), 2);
        assert_eq!((nack[0].block, nack[0].indices.len()), (0, 3));
        assert_eq!((nack[1].block, nack[1].indices.len()), (1, 8));

        serve_nack(&mut rx, &l);
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.stats.blocks_needing_retransmission, 2);
    }

    #[test]
    fn xor_nack_requests_every_missing_source_symbol() {
        let l = layout(64 * 6 * 2, 6, 1); // 2 blocks
        let all = datagrams(&l, CodecKind::Xor, 1);
        let mut rx = Receiver::new(l, CodecKind::Xor.build());
        for (block, index, d) in &all {
            // Block 0 loses two source symbols and its parity: plain "k - have" would not do
            if *block == 0 && (*index == 1 || *index == 3 || *index == 6) {
                continue;
            }
            rx.on_datagram(d).unwrap();
        }
        assert_eq!(rx.remaining, 1);
        let nack = rx.nack();
        assert_eq!(nack[0].indices, vec![1, 3]);
        serve_nack(&mut rx, &l);
        assert_eq!(rx.remaining, 0);
    }

    #[test]
    fn corrupted_symbols_are_detected() {
        let l = layout(64 * 4, 4, 1);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        let mut all = datagrams(&l, CodecKind::ReedSolomon, 1);
        let last_payload_byte = all[0].2.len() - 1;
        all[0].2[last_payload_byte] ^= 0xff;
        let result: anyhow::Result<()> = all.iter().try_for_each(|(_, _, d)| rx.on_datagram(d));
        assert!(result.is_err());
    }

    #[test]
    fn duplicates_and_garbage_are_counted_not_fatal() {
        let l = layout(64 * 4, 4, 1);
        let all = datagrams(&l, CodecKind::ReedSolomon, 1);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        rx.on_datagram(&all[0].2).unwrap();
        rx.on_datagram(&all[0].2).unwrap();
        rx.on_datagram(&[1, 2, 3]).unwrap();
        // Wrong k for the block
        let mut bad = all[1].2.clone();
        bad[6] = 9;
        rx.on_datagram(&bad).unwrap();
        assert_eq!(rx.stats.duplicate_symbols, 1);
        assert_eq!(rx.stats.malformed_symbols, 2);
    }

    #[test]
    fn blocks_are_usable_only_after_all_earlier_blocks() {
        let l = layout(64 * 4 * 3, 4, 0); // 3 blocks
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        let all = datagrams(&l, CodecKind::ReedSolomon, 1);
        // Block 0 arrives at 1 s, block 2 at 2 s and block 1 at 5 s, which also releases block 2
        for (block, now_s) in [(0, 1.0), (2, 2.0), (1, 5.0)] {
            for (b, _, d) in &all {
                if *b == block {
                    rx.on_datagram(d).unwrap();
                }
            }
            rx.deliver_in_order(now_s);
        }
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.mean_delivery_time_s(), (1.0 + 5.0 + 5.0) / 3.0);
    }

    #[test]
    fn empty_file_has_nothing_to_receive() {
        let l = layout(0, 4, 1);
        let rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        assert_eq!(rx.remaining, 0);
    }

    #[test]
    fn partial_last_symbol_and_block_are_handled() {
        // 5000 bytes = 79 symbols of 64 bytes (the last holds only 8 bytes) = 10 blocks,
        // the last one with 7 source symbols
        let l = layout(5_000, 8, 2);
        assert_eq!(l.total_source_symbols(), 79);
        assert_eq!(l.block_count(), 10);
        assert_eq!(l.block_k(9), 7);

        let all = datagrams(&l, CodecKind::ReedSolomon, 3);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        for (_, index, d) in &all {
            if *index >= 2 {
                rx.on_datagram(d).unwrap();
            }
        }
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.stats.blocks_recovered_by_fec, 10);
    }

    #[test]
    fn without_repair_symbols_every_loss_goes_through_the_nack() {
        let l = layout(64 * 8 * 3, 8, 0); // 3 blocks, no repair symbols
        let all = datagrams(&l, CodecKind::ReedSolomon, 1);
        let mut rx = Receiver::new(l, CodecKind::ReedSolomon.build());
        for (_, index, d) in &all {
            if *index != 3 {
                rx.on_datagram(d).unwrap();
            }
        }
        assert_eq!(rx.remaining, 3);
        serve_nack(&mut rx, &l);
        assert_eq!(rx.remaining, 0);
        assert_eq!(rx.stats.symbols_requested, 3);
        assert_eq!(rx.stats.blocks_needing_retransmission, 3);
    }
}
