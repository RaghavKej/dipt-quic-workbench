//! How a file is cut into blocks and symbols, and in which order the symbols are transmitted.

/// Static description of a transfer's block structure
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub total_len: u64,
    pub symbol_size: usize,
    /// Source symbols per block (the last block may have fewer)
    pub k: usize,
    /// Repair symbols per block
    pub r: usize,
}

impl Layout {
    pub fn total_source_symbols(&self) -> u64 {
        self.total_len.div_ceil(self.symbol_size as u64)
    }

    pub fn block_count(&self) -> u32 {
        self.total_source_symbols().div_ceil(self.k as u64) as u32
    }

    /// Number of source symbols in `block`
    pub fn block_k(&self, block: u32) -> usize {
        let first = block as u64 * self.k as u64;
        (self.total_source_symbols() - first).min(self.k as u64) as usize
    }

    /// Byte range (within the file) covered by source symbol `index` of `block`, excluding padding
    pub fn symbol_range(&self, block: u32, index: usize) -> std::ops::Range<u64> {
        let symbol_number = block as u64 * self.k as u64 + index as u64;
        let start = symbol_number * self.symbol_size as u64;
        let end = (start + self.symbol_size as u64).min(self.total_len);
        start..end
    }

    pub fn validate(&self) -> Result<(), String> {
        let blocks = self.total_source_symbols().div_ceil(self.k as u64);
        if blocks > u32::MAX as u64 {
            return Err(format!(
                "file too large: {blocks} blocks do not fit in 32 bits; increase k or symbol_size"
            ));
        }
        Ok(())
    }
}

/// The order in which `(block, symbol index)` pairs are put on the wire.
///
/// Blocks are processed in groups of `depth`. Within a group, symbols are sent column by column:
/// symbol 0 of every block in the group, then symbol 1 of every block, and so on. A burst of `L`
/// consecutive lost datagrams therefore removes at most `ceil(L / depth)` symbols from any single
/// block, so bursts up to `depth * r` datagrams long remain correctable.
pub fn transmission_order(layout: &Layout, depth: usize) -> impl Iterator<Item = (u32, u16)> {
    let depth = depth.max(1);
    let layout = *layout;
    let blocks = layout.block_count();
    let group_starts = (0..blocks).step_by(depth);
    group_starts.flat_map(move |first| {
        let last = first.saturating_add(depth as u32).min(blocks);
        let width = layout.k + layout.r;
        (0..width).flat_map(move |idx| {
            (first..last).filter_map(move |block| {
                let n = layout.block_k(block) + layout.r;
                // Symbol indices are relative to the block: `0..block_k` are source symbols and
                // `block_k..n` repair symbols, so a short final block simply has fewer columns
                (idx < n).then_some((block, idx as u16))
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn layout(total_len: u64, symbol_size: usize, k: usize, r: usize) -> Layout {
        Layout {
            total_len,
            symbol_size,
            k,
            r,
        }
    }

    #[test]
    fn block_math() {
        let l = layout(10_500, 1000, 4, 2);
        assert_eq!(l.total_source_symbols(), 11);
        assert_eq!(l.block_count(), 3);
        assert_eq!(l.block_k(0), 4);
        assert_eq!(l.block_k(1), 4);
        assert_eq!(l.block_k(2), 3);
        assert_eq!(l.symbol_range(2, 2), 10_000..10_500);
        assert_eq!(l.symbol_range(0, 1), 1000..2000);
    }

    #[test]
    fn order_visits_every_symbol_exactly_once() {
        for depth in [1, 2, 3, 5, 100] {
            let l = layout(10_500, 1000, 4, 2);
            let order: Vec<_> = transmission_order(&l, depth).collect();
            let unique: HashSet<_> = order.iter().copied().collect();
            assert_eq!(order.len(), unique.len());
            let expected: usize = (0..l.block_count()).map(|b| l.block_k(b) + l.r).sum();
            assert_eq!(order.len(), expected, "depth {depth}");
        }
    }

    #[test]
    fn depth_one_is_sequential() {
        let l = layout(8_000, 1000, 4, 1);
        let order: Vec<_> = transmission_order(&l, 1).collect();
        let expected: Vec<_> = (0..2u32)
            .flat_map(|b| (0..5u16).map(move |i| (b, i)))
            .collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn interleaving_spreads_bursts_across_blocks() {
        let (k, r, depth) = (8, 2, 4);
        let l = layout(16 * 8 * 1000, 1000, k, r); // 16 blocks
        let order: Vec<_> = transmission_order(&l, depth).collect();

        // Any burst of depth * r consecutive datagrams hits each block at most r times
        let burst = depth * r;
        for window in order.windows(burst) {
            let mut per_block = std::collections::HashMap::new();
            for (block, _) in window {
                *per_block.entry(*block).or_insert(0usize) += 1;
            }
            assert!(per_block.values().all(|&c| c <= r), "window {window:?}");
        }
    }

    #[test]
    fn empty_file_has_no_blocks() {
        let l = layout(0, 1000, 4, 2);
        assert_eq!(l.block_count(), 0);
        assert_eq!(transmission_order(&l, 3).count(), 0);
    }

    #[test]
    fn validate_rejects_too_many_blocks() {
        let too_big = layout(u32::MAX as u64 + 1, 1, 1, 0);
        assert!(too_big.validate().is_err());
        assert!(layout(10_500, 1000, 4, 2).validate().is_ok());
    }
}
