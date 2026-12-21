use std::fmt;

use zfs_dmu_sys as sys;

/// The type of a DMU object (`dmu_object_type_t`).
///
/// The DMU itself mostly does not care about the type: it decides whether
/// the object is metadata (cached and compressed differently), how to
/// byteswap it when the pool is imported on a host with another endianness,
/// and whether it gets encrypted. Higher layers (ZPL, zvol, ZAP) use it to
/// know what they are looking at.
///
/// Prefer the "new style" types (`UINT8_DATA`, `UINT64_DATA`, `ZAP_DATA`...):
/// they encode those three properties directly instead of pointing into the
/// legacy table of ZPL/DSL object types.
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct ObjectType(pub sys::dmu_object_type_t);

impl ObjectType {
    /// No type. Only valid as a bonus type, with a bonus length of 0.
    pub const NONE: Self = Self(sys::DMU_OT_NONE);
    /// Opaque bytes, user data.
    pub const UINT8_DATA: Self = Self(sys::DMU_OTN_UINT8_DATA);
    /// Opaque bytes, metadata (kept preferentially in the ARC metadata cache).
    pub const UINT8_METADATA: Self = Self(sys::DMU_OTN_UINT8_METADATA);
    /// Array of `u64`, user data. Byteswapped as `u64`s on foreign-endian imports.
    pub const UINT64_DATA: Self = Self(sys::DMU_OTN_UINT64_DATA);
    /// Array of `u64`, metadata.
    pub const UINT64_METADATA: Self = Self(sys::DMU_OTN_UINT64_METADATA);
    /// A ZAP (hash table) holding user data.
    pub const ZAP_DATA: Self = Self(sys::DMU_OTN_ZAP_DATA);
    /// A ZAP (hash table) holding metadata.
    pub const ZAP_METADATA: Self = Self(sys::DMU_OTN_ZAP_METADATA);
    /// Legacy "uint64 other", what `ztest` uses for its test objects.
    pub const UINT64_OTHER: Self = Self(sys::DMU_OT_UINT64_OTHER);
    /// Legacy ZPL file contents.
    pub const PLAIN_FILE_CONTENTS: Self = Self(sys::DMU_OT_PLAIN_FILE_CONTENTS);
    /// Legacy ZPL directory (a ZAP).
    pub const DIRECTORY_CONTENTS: Self = Self(sys::DMU_OT_DIRECTORY_CONTENTS);
    /// Legacy ZPL master node (a ZAP), always object 1 of a ZPL objset.
    pub const MASTER_NODE: Self = Self(sys::DMU_OT_MASTER_NODE);
    /// The type of the root ZAP that [`crate::Pool::create_objset`] creates.
    pub const ROOT_ZAP: Self = Self::ZAP_METADATA;
    /// Like [`ObjectType::UINT8_DATA`], encrypted in an encrypted objset.
    pub const UINT8_ENC_DATA: Self = Self(sys::DMU_OTN_UINT8_ENC_DATA);
    /// Like [`ObjectType::UINT8_METADATA`], encrypted in an encrypted objset.
    pub const UINT8_ENC_METADATA: Self = Self(sys::DMU_OTN_UINT8_ENC_METADATA);
    /// Like [`ObjectType::UINT64_DATA`], encrypted in an encrypted objset.
    pub const UINT64_ENC_DATA: Self = Self(sys::DMU_OTN_UINT64_ENC_DATA);
    /// Like [`ObjectType::UINT64_METADATA`], encrypted in an encrypted objset.
    pub const UINT64_ENC_METADATA: Self = Self(sys::DMU_OTN_UINT64_ENC_METADATA);
    /// Like [`ObjectType::ZAP_DATA`], encrypted in an encrypted objset.
    pub const ZAP_ENC_DATA: Self = Self(sys::DMU_OTN_ZAP_ENC_DATA);
    /// Like [`ObjectType::ZAP_METADATA`], encrypted in an encrypted objset.
    pub const ZAP_ENC_METADATA: Self = Self(sys::DMU_OTN_ZAP_ENC_METADATA);
    /// Type of the root ZAP of an encrypted objset.
    pub const ENC_ROOT_ZAP: Self = Self::ZAP_ENC_METADATA;
    /// Bonus type of objects whose bonus buffer holds system attributes
    /// (see [`Objset::sa_setup`](crate::Objset::sa_setup)).
    pub const SA: Self = Self(sys::DMU_OT_SA);
    /// The SA master node: a ZAP that points to the attribute registry and
    /// the layout table. Managed by libzpool.
    pub const SA_MASTER_NODE: Self = Self(sys::DMU_OT_SA_MASTER_NODE);
    /// The SA attribute registry (name -> number, length, byteswap).
    pub const SA_ATTR_REGISTRATION: Self = Self(sys::DMU_OT_SA_ATTR_REGISTRATION);
    /// The SA layout table (layout number -> list of attributes).
    pub const SA_ATTR_LAYOUTS: Self = Self(sys::DMU_OT_SA_ATTR_LAYOUTS);

    /// Is this one of the "new style" self-describing types?
    pub fn is_new_style(self) -> bool {
        self.0 & sys::DMU_OT_NEWTYPE != 0
    }

    /// Are blocks of this type encrypted in an encrypted objset
    /// (`DMU_OT_IS_ENCRYPTED`)? Blocks of other types, like
    /// [`ObjectType::UINT8_DATA`], are only authenticated: they are stored
    /// in plaintext, with a MAC.
    pub fn is_encrypted(self) -> bool {
        if self.is_new_style() {
            self.0 & sys::DMU_OT_ENCRYPTED != 0
        } else if self.0 < sys::DMU_OT_NUMTYPES {
            // SAFETY: a constant table, indexed within bounds.
            unsafe { (*std::ptr::addr_of!(sys::dmu_ot))[self.0 as usize].ot_encrypt != 0 }
        } else {
            false
        }
    }

    /// Is this a ZAP object (either legacy or new style)?
    pub fn is_zap(self) -> bool {
        if self.is_new_style() {
            self.0 & sys::DMU_OT_BYTESWAP_MASK == sys::DMU_BSWAP_ZAP
        } else {
            matches!(
                self.0,
                sys::DMU_OT_OBJECT_DIRECTORY
                    | sys::DMU_OT_DSL_DIR_CHILD_MAP
                    | sys::DMU_OT_DSL_DS_SNAP_MAP
                    | sys::DMU_OT_DSL_PROPS
                    | sys::DMU_OT_DIRECTORY_CONTENTS
                    | sys::DMU_OT_MASTER_NODE
                    | sys::DMU_OT_UNLINKED_SET
                    | sys::DMU_OT_ZVOL_PROP
                    | sys::DMU_OT_ZAP_OTHER
                    | sys::DMU_OT_ERROR_LOG
                    | sys::DMU_OT_POOL_PROPS
                    | sys::DMU_OT_SA_MASTER_NODE
                    | sys::DMU_OT_SA_ATTR_REGISTRATION
                    | sys::DMU_OT_SA_ATTR_LAYOUTS
            )
        }
    }

    /// Is this one of the ZAPs the SA code keeps for itself (master node,
    /// registry, layouts)? libzpool trusts their contents blindly (a bad
    /// layout name is a `VERIFY` failure), so the safe API never lets them
    /// be modified or freed directly.
    pub fn is_sa_internal(self) -> bool {
        matches!(
            self.0,
            sys::DMU_OT_SA_MASTER_NODE
                | sys::DMU_OT_SA_ATTR_REGISTRATION
                | sys::DMU_OT_SA_ATTR_LAYOUTS
        )
    }

    /// Is this a metadata type (as opposed to user data)?
    pub fn is_metadata(self) -> bool {
        if self.is_new_style() {
            self.0 & sys::DMU_OT_METADATA != 0
        } else {
            // Every legacy type but file contents, zvol data and ztest's
            // "uint64 other" is metadata (see dmu_ot[] in dmu.c).
            !matches!(
                self.0,
                sys::DMU_OT_PLAIN_FILE_CONTENTS | sys::DMU_OT_ZVOL | sys::DMU_OT_UINT64_OTHER
            )
        }
    }

    pub(crate) fn validate_alloc(self, op: &'static str) -> crate::Result<()> {
        // Mirrors DMU_OT_IS_VALID(): the type is stored in a u8 on disk.
        let legacy_ok = self.0 > sys::DMU_OT_NONE && self.0 < sys::DMU_OT_NUMTYPES;
        let new_ok = self.is_new_style()
            && self.0 <= 0xff
            && (self.0 & sys::DMU_OT_BYTESWAP_MASK) < sys::DMU_BSWAP_NUMFUNCS;
        if legacy_ok || new_ok {
            Ok(())
        } else {
            Err(crate::Error::invalid(
                op,
                format!("invalid object type {:?}", self),
            ))
        }
    }
}

impl fmt::Debug for ObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            Self::NONE => "NONE",
            Self::UINT8_DATA => "UINT8_DATA",
            Self::UINT8_METADATA => "UINT8_METADATA",
            Self::UINT64_DATA => "UINT64_DATA",
            Self::UINT64_METADATA => "UINT64_METADATA",
            Self::ZAP_DATA => "ZAP_DATA",
            Self::ZAP_METADATA => "ZAP_METADATA",
            Self::UINT64_OTHER => "UINT64_OTHER",
            Self::PLAIN_FILE_CONTENTS => "PLAIN_FILE_CONTENTS",
            Self::DIRECTORY_CONTENTS => "DIRECTORY_CONTENTS",
            Self::MASTER_NODE => "MASTER_NODE",
            Self::UINT8_ENC_DATA => "UINT8_ENC_DATA",
            Self::UINT8_ENC_METADATA => "UINT8_ENC_METADATA",
            Self::UINT64_ENC_DATA => "UINT64_ENC_DATA",
            Self::UINT64_ENC_METADATA => "UINT64_ENC_METADATA",
            Self::ZAP_ENC_DATA => "ZAP_ENC_DATA",
            Self::ZAP_ENC_METADATA => "ZAP_ENC_METADATA",
            Self(0x0a) => "DNODE",
            Self(0x0b) => "OBJSET",
            Self(0x0e) => "DSL_DATASET",
            Self(0x25) => "USERGROUP_USED",
            Self::SA => "SA",
            Self::SA_MASTER_NODE => "SA_MASTER_NODE",
            Self::SA_ATTR_REGISTRATION => "SA_ATTR_REGISTRATION",
            Self::SA_ATTR_LAYOUTS => "SA_ATTR_LAYOUTS",
            _ => return write!(f, "ObjectType({:#x})", self.0),
        };
        f.write_str(name)
    }
}

/// What `dmu_object_info()` knows about an object, i.e. the interesting
/// fields of its dnode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    /// Object type.
    pub object_type: ObjectType,
    /// Type of the bonus buffer.
    pub bonus_type: ObjectType,
    /// Size of the bonus buffer in bytes.
    pub bonus_size: u64,
    /// Size of the data blocks of this object.
    pub data_block_size: u32,
    /// Size of the indirect blocks of this object.
    pub metadata_block_size: u32,
    /// Number of levels of the block tree (1 = the dnode points at data blocks).
    pub indirection: u8,
    /// Number of block pointers embedded in the dnode.
    pub nblkptr: u8,
    /// Checksum algorithm id (`enum zio_checksum`).
    pub checksum: u8,
    /// Compression algorithm id (`enum zio_compress`).
    pub compress: u8,
    /// Size of the on-disk dnode (512 by default, up to 16K with large dnodes).
    pub dnode_size: u64,
    /// Space used on disk (data + indirect blocks), in bytes.
    pub physical_bytes: u64,
    /// Offset just past the last allocated data block.
    pub max_offset: u64,
    /// Number of non-hole data blocks.
    pub fill_count: u64,
}

impl From<&sys::dmu_object_info_t> for ObjectInfo {
    fn from(d: &sys::dmu_object_info_t) -> Self {
        ObjectInfo {
            object_type: ObjectType(d.doi_type),
            bonus_type: ObjectType(d.doi_bonus_type),
            bonus_size: d.doi_bonus_size,
            data_block_size: d.doi_data_block_size,
            metadata_block_size: d.doi_metadata_block_size,
            indirection: d.doi_indirection,
            nblkptr: d.doi_nblkptr,
            checksum: d.doi_checksum,
            compress: d.doi_compress,
            dnode_size: d.doi_dnodesize,
            physical_bytes: d.doi_physical_blocks_512 << 9,
            max_offset: d.doi_max_offset,
            fill_count: d.doi_fill_count,
        }
    }
}
