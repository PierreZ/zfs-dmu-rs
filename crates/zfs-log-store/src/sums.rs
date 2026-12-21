//! Compare two copies of a chunk without reading them.
//!
//! ZFS keeps the checksum of each block in the block above it. Two stores
//! that hold the same bytes, written with the same settings, have the same
//! checksums there: 512 of them for a 64 MiB chunk.

use std::ops::Range;

use zfs_dmu::{BlockPointer, Checksum, Compression, Objset, Visit};

use crate::{ChunkId, Error, Result};

/// Size of a slot of the dnode array (`DNODE_MIN_SIZE`).
const DNODE_SIZE: u64 = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Sum {
    /// No block: it reads as zeroes.
    Hole,
    /// What the block pointer says. The checksum is that of the compressed
    /// block, so the compression has to match too.
    Zfs {
        checksum: Checksum,
        compression: Compression,
        lsize: u64,
        psize: u64,
        value: [u64; 4],
    },
    /// The block is so small once compressed that it is stored inside its
    /// block pointer, in place of the checksum. This is the CRC of its data.
    Embedded(u32),
}

/// The checksums of the blocks of a chunk, see
/// [`ChunkStore::block_sums`](crate::ChunkStore::block_sums).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockSums {
    id: ChunkId,
    len: u64,
    block_size: u64,
    sums: Vec<Sum>,
}

impl BlockSums {
    /// Length of the chunk, in bytes.
    pub fn chunk_len(&self) -> u64 {
        self.len
    }

    /// Number of blocks.
    pub fn blocks(&self) -> usize {
        self.sums.len()
    }

    /// The ranges of the chunk where the two copies may differ, in whole
    /// blocks (the last one stops at the end of the longer copy). None means
    /// that the copies are the same.
    ///
    /// A block that differs in its compression only is reported too: compare
    /// the bytes of these ranges to be sure. The copies must be of the same
    /// chunk id, and have the same block size.
    pub fn diff(&self, other: &BlockSums) -> Result<Vec<Range<u64>>> {
        if self.id != other.id || self.block_size != other.block_size {
            return Err(Error::Invalid("not two copies of a chunk"));
        }
        let end = self.len.max(other.len);
        let mut ranges: Vec<Range<u64>> = Vec::new();
        for i in 0..self.sums.len().max(other.sums.len()) {
            let start = i as u64 * self.block_size;
            let stop = (start + self.block_size).min(end);
            // Copies of different lengths differ where the shorter one ends,
            // even if what follows there is zeroes.
            let short = self.len.min(other.len);
            let same_len = self.len == other.len || stop <= short;
            if same_len && self.sums.get(i) == other.sums.get(i) {
                continue;
            }
            match ranges.last_mut() {
                Some(r) if r.end == start => r.end = stop,
                _ => ranges.push(start..stop),
            }
        }
        Ok(ranges)
    }
}

/// Collect the checksums of the first `len` bytes of `object`, as they are on
/// disk: nothing may change the object meanwhile, and it must be synced.
pub(crate) fn collect(
    os: &Objset<'_>,
    id: ChunkId,
    object: u64,
    len: u64,
    block_size: u64,
) -> Result<BlockSums> {
    let blocks = len.div_ceil(block_size) as usize;
    let mut sums = vec![Sum::Hole; blocks];
    let mut embedded = Vec::new();
    os.traverse(0, |bp| visit(bp, object, &mut sums, &mut embedded))?;
    for i in embedded {
        let mut block = vec![0; block_size as usize];
        os.read(object, i as u64 * block_size, &mut block)?;
        sums[i] = Sum::Embedded(crc32fast::hash(&block));
    }
    Ok(BlockSums {
        id,
        len,
        block_size,
        sums,
    })
}

fn visit(bp: &BlockPointer, object: u64, sums: &mut [Sum], embedded: &mut Vec<usize>) -> Visit {
    let b = &bp.bookmark;
    if b.object == 0 {
        // The root of the objset, then the array of dnodes: only the block
        // with ours matters.
        let first = b.blkid * (bp.lsize / DNODE_SIZE);
        let ours = first..first + bp.lsize / DNODE_SIZE;
        return if b.level != 0 || ours.contains(&object) {
            Visit::Continue
        } else {
            Visit::SkipChildren
        };
    }
    if b.object != object {
        return Visit::SkipChildren;
    }
    if b.level == 0 && !bp.hole {
        if let Some(sum) = sums.get_mut(b.blkid as usize) {
            if bp.embedded {
                embedded.push(b.blkid as usize);
            } else {
                *sum = Sum::Zfs {
                    checksum: bp.checksum,
                    compression: bp.compression,
                    lsize: bp.lsize,
                    psize: bp.psize,
                    value: bp.cksum,
                };
            }
        }
    }
    Visit::Continue
}
