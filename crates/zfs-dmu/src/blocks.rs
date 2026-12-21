//! Block pointers and block-tree traversal.
//!
//! Everything in a pool hangs off a tree of 128-byte block pointers
//! (`blkptr_t`): each one says where a block lives (up to three DVAs), how
//! big it is before and after compression, which checksum protects it, and
//! in which txg it was born. [`crate::Objset::traverse`] walks that tree with
//! `traverse_dataset`, the same machinery `zfs send`, `zfs diff`, scrub and
//! dataset destruction use.

use std::os::raw::{c_int, c_void};

use zfs_dmu_sys as sys;

use crate::types::ObjectType;

/// Where one copy of a block lives: a Data Virtual Address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dva {
    /// Top-level vdev index.
    pub vdev: u64,
    /// Byte offset inside that vdev (after the front labels).
    pub offset: u64,
    /// Allocated size on that vdev, including parity / padding.
    pub asize: u64,
    /// The block is a gang block: stored as several smaller blocks because
    /// no contiguous space was available.
    pub gang: bool,
}

/// Position of a block in the pool: `zbookmark_phys_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bookmark {
    /// Objset id (the dataset's object number in the MOS).
    pub objset: u64,
    /// Object number. 0 is the meta-dnode (the array of dnodes); the objset
    /// block itself is reported with `object == 0, level == -1`.
    pub object: u64,
    /// Level in the object's block tree: 0 for data blocks, 1+ for indirect
    /// blocks, -1 for the objset root, -2 for ZIL blocks.
    pub level: i64,
    /// Block number at that level.
    pub blkid: u64,
}

impl Bookmark {
    /// Is this the objset's root block (`objset_phys_t`)?
    pub fn is_objset_root(&self) -> bool {
        self.object == 0 && self.level == -1
    }

    /// Is this a block of the meta-dnode (i.e. a block of dnodes)?
    pub fn is_dnode_block(&self) -> bool {
        self.object == 0 && self.level >= 0
    }

    /// `traverse_dataset` also calls back once per *dnode* (level
    /// `ZB_DNODE_LEVEL` = -3), passing the block pointer of the dnode block
    /// that contains it. Those calls repeat blocks already reported.
    pub fn is_dnode_visit(&self) -> bool {
        self.level == -3
    }

    /// Objects past the 48-bit object space are the special space
    /// accounting objects (`DMU_USERUSED_OBJECT` = -1, `DMU_GROUPUSED_OBJECT`
    /// = -2, `DMU_PROJECTUSED_OBJECT` = -3), stored in the objset header.
    pub fn is_accounting_object(&self) -> bool {
        self.object >= crate::tx::MAX_OBJECT
    }
}

/// A decoded block pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockPointer {
    /// Where the block sits in the tree.
    pub bookmark: Bookmark,
    /// Type of the object the block belongs to (`DMU_OT_DNODE` for dnode
    /// blocks, `DMU_OT_OBJSET` for the root...).
    pub object_type: ObjectType,
    /// Level recorded in the block pointer itself.
    pub level: u8,
    /// Logical (uncompressed) size.
    pub lsize: u64,
    /// Physical (compressed) size, 0 for embedded blocks.
    pub psize: u64,
    /// Copies of the block; empty for holes and embedded blocks.
    pub dvas: Vec<Dva>,
    /// The txg in which the block was logically written.
    pub birth_txg: u64,
    /// The txg in which it was physically written (differs for dedup and
    /// block cloning).
    pub physical_birth_txg: u64,
    /// For an indirect block: number of non-hole level-0 blocks below it.
    /// For a dnode block: number of allocated dnodes in it.
    pub fill: u64,
    /// Checksum algorithm.
    pub checksum: Checksum,
    /// Compression algorithm.
    pub compression: Compression,
    /// The 256-bit checksum of the block's contents (in the parent: this is
    /// what makes the pool a Merkle tree).
    pub cksum: [u64; 4],
    /// A hole: no data, reads as zeroes.
    pub hole: bool,
    /// An embedded block: the (tiny, compressed) data is stored inside the
    /// block pointer itself instead of in a separate block.
    pub embedded: bool,
    /// Deduplicated.
    pub dedup: bool,
    /// Encrypted (`BP_IS_ENCRYPTED`): a level-0 block of an encrypting type
    /// in an encrypted objset. The last two words of [`cksum`](Self::cksum)
    /// are then the MAC, and the third DVA slot holds the salt and IV.
    pub encrypted: bool,
    /// Authenticated only (`BP_IS_AUTHENTICATED`): a level-0 block of a
    /// non-encrypting type in an encrypted objset, stored in plaintext with
    /// a MAC.
    pub authenticated: bool,
    /// Big-endian when 0, little-endian when 1.
    pub little_endian: bool,
}

impl BlockPointer {
    /// Total space allocated for the block, over all its copies.
    pub fn allocated(&self) -> u64 {
        self.dvas.iter().map(|d| d.asize).sum()
    }
}

/// A checksum algorithm (`enum zio_checksum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Checksum(pub u8);

impl Checksum {
    /// Inherit the objset's `checksum` property (the default for objects).
    pub const INHERIT: Checksum = Checksum(sys::ZIO_CHECKSUM_INHERIT as u8);
    /// `fletcher4`, the default `checksum=on`.
    pub const FLETCHER4: Checksum = Checksum(sys::ZIO_CHECKSUM_FLETCHER_4 as u8);
    /// `sha256`.
    pub const SHA256: Checksum = Checksum(sys::ZIO_CHECKSUM_SHA256 as u8);
    /// No checksum at all.
    pub const OFF: Checksum = Checksum(sys::ZIO_CHECKSUM_OFF as u8);

    /// The algorithm `zfs get checksum` calls `name`, if any.
    pub fn from_name(name: &str) -> Option<Checksum> {
        (0..=u8::MAX)
            .map(Checksum)
            .take_while(|c| c.name() != "unknown")
            .find(|c| c.name() == name)
    }

    /// The name `zfs get checksum` would print.
    pub fn name(self) -> &'static str {
        const NAMES: &[&str] = &[
            "inherit",
            "on",
            "off",
            "label",
            "gang_header",
            "zilog",
            "fletcher2",
            "fletcher4",
            "sha256",
            "zilog2",
            "noparity",
            "sha512",
            "skein",
            "edonr",
            "blake3",
        ];
        NAMES.get(self.0 as usize).copied().unwrap_or("unknown")
    }
}

/// A compression algorithm (`enum zio_compress`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Compression(pub u8);

impl Compression {
    /// Inherit the objset's `compression` property (the default for objects).
    pub const INHERIT: Compression = Compression(sys::ZIO_COMPRESS_INHERIT as u8);
    /// No compression.
    pub const OFF: Compression = Compression(sys::ZIO_COMPRESS_OFF as u8);

    /// The algorithm `zfs get compression` calls `name`, if any.
    pub fn from_name(name: &str) -> Option<Compression> {
        (0..=u8::MAX)
            .map(Compression)
            .take_while(|c| c.name() != "unknown")
            .find(|c| c.name() == name)
    }

    /// The name `zfs get compression` would print.
    pub fn name(self) -> &'static str {
        const NAMES: &[&str] = &[
            "inherit", "on", "off", "lzjb", "empty", "gzip-1", "gzip-2", "gzip-3", "gzip-4",
            "gzip-5", "gzip-6", "gzip-7", "gzip-8", "gzip-9", "zle", "lz4", "zstd",
        ];
        NAMES.get(self.0 as usize).copied().unwrap_or("unknown")
    }
}

/// `BF64_GET`
fn bits(x: u64, low: u32, len: u32) -> u64 {
    (x >> low) & ((1u64 << len) - 1)
}

impl BlockPointer {
    /// Decode a raw `blkptr_t`, following the macros of `sys/spa.h`.
    pub(crate) fn decode(bp: &sys::blkptr_t, zb: &sys::zbookmark_phys_t) -> Self {
        let prop = bp.blk_prop;
        let embedded = bits(prop, 39, 1) == 1;
        let dva_empty = |i: usize| bp.blk_dva[i].dva_word == [0, 0];
        let hole = !embedded && dva_empty(0);
        let (lsize, psize) = if embedded {
            let etype = bits(prop, 40, 8);
            let lsize = if etype == sys::BP_EMBEDDED_TYPE_DATA as u64 {
                bits(prop, 0, 25) + 1
            } else {
                0
            };
            (lsize, 0)
        } else {
            ((bits(prop, 0, 16) + 1) << 9, (bits(prop, 16, 16) + 1) << 9)
        };
        // BP_USES_CRYPT, then BP_IS_ENCRYPTED / BP_IS_AUTHENTICATED: only
        // level-0 blocks are encrypted or authenticated, depending on
        // their type; indirect blocks of an encrypted objset carry a MAC
        // of their children instead.
        let object_type = ObjectType(bits(prop, 48, 8) as u32);
        let level = bits(prop, 56, 5) as u8;
        let uses_crypt = !embedded && bits(prop, 61, 1) == 1;
        let encrypted = uses_crypt && level == 0 && object_type.is_encrypted();
        let authenticated = uses_crypt && level == 0 && !object_type.is_encrypted();
        let dvas = if embedded {
            Vec::new()
        } else {
            // An encrypted block pointer has at most two DVAs: the third
            // slot holds the salt and part of the IV.
            let n = if encrypted { 2 } else { 3 };
            bp.blk_dva[..n]
                .iter()
                .filter(|d| d.dva_word != [0, 0])
                .map(|d| Dva {
                    vdev: bits(d.dva_word[0], 32, 24),
                    offset: bits(d.dva_word[1], 0, 63) << 9,
                    asize: bits(d.dva_word[0], 0, 24) << 9,
                    gang: bits(d.dva_word[1], 63, 1) == 1,
                })
                .collect()
        };
        let birth = bp.blk_birth_word[1];
        let physical = if embedded {
            0
        } else if bp.blk_birth_word[0] != 0 {
            bp.blk_birth_word[0]
        } else {
            birth
        };
        BlockPointer {
            bookmark: Bookmark {
                objset: zb.zb_objset,
                object: zb.zb_object,
                level: zb.zb_level,
                blkid: zb.zb_blkid,
            },
            object_type,
            level,
            lsize,
            psize,
            dvas,
            birth_txg: birth,
            physical_birth_txg: physical,
            // The upper half of blk_fill holds the rest of the IV.
            fill: if encrypted {
                bp.blk_fill & 0xffff_ffff
            } else {
                bp.blk_fill
            },
            checksum: Checksum(if embedded {
                sys::ZIO_CHECKSUM_OFF as u8
            } else {
                bits(prop, 40, 8) as u8
            }),
            compression: Compression(bits(prop, 32, 7) as u8),
            cksum: bp.blk_cksum.zc_word,
            hole,
            embedded,
            dedup: bits(prop, 62, 1) == 1,
            encrypted,
            authenticated,
            little_endian: bits(prop, 63, 1) == 1,
        }
    }
}

/// What to do after visiting a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visit {
    /// Keep going, including below this block.
    Continue,
    /// Do not descend below this (indirect or dnode) block.
    SkipChildren,
    /// Stop the traversal.
    Stop,
}

pub(crate) struct TraverseState<'f> {
    pub f: &'f mut dyn FnMut(&BlockPointer) -> Visit,
    pub stopped: bool,
    pub panicked: Option<Box<dyn std::any::Any + Send>>,
}

/// Returned to `traverse_dataset` to stop: any non-zero, non-(-1) value.
pub(crate) const STOP: c_int = 125; // ECANCELED

pub(crate) unsafe extern "C" fn visit_trampoline(
    _spa: *mut sys::spa_t,
    _zilog: *mut sys::zilog_t,
    bp: *const sys::blkptr_t,
    zb: *const sys::zbookmark_phys_t,
    _dnp: *const sys::dnode_phys,
    arg: *mut c_void,
) -> c_int {
    // traverse_dataset also calls back with a NULL bp (e.g. for dnodes of
    // freed objects); there is nothing to report then.
    if bp.is_null() || zb.is_null() {
        return 0;
    }
    let state = &mut *(arg as *mut TraverseState);
    let info = BlockPointer::decode(&*bp, &*zb);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.f)(&info))) {
        Ok(Visit::Continue) => 0,
        // traverse_dataset takes TRAVERSE_VISIT_NO_CHILDREN for an error when
        // the block is a hole, which has no children anyway.
        Ok(Visit::SkipChildren) if info.hole => 0,
        Ok(Visit::SkipChildren) => sys::TRAVERSE_VISIT_NO_CHILDREN,
        Ok(Visit::Stop) => {
            state.stopped = true;
            STOP
        }
        Err(p) => {
            state.panicked = Some(p);
            STOP
        }
    }
}
