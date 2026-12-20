//! ZAP: the ZFS Attribute Processor, a persistent hash table stored in a DMU
//! object. Directories, dataset properties, the snapshot list... every
//! name-to-something mapping in ZFS is a ZAP.
//!
//! Reads are on [`crate::Objset`] (`zap_lookup_*`, [`crate::Objset::zap_entries`]),
//! writes are on [`crate::Tx`] (`zap_add_*`, `zap_update_*`, `zap_remove`).

use std::ffi::CStr;
use std::marker::PhantomData;

use zfs_dmu_sys as sys;

use crate::error::{Error, Result};

/// Shape of a ZAP value: an array of `num_integers` integers of
/// `integer_size` bytes (1, 2, 4 or 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZapValueInfo {
    /// Size of each integer, in bytes.
    pub integer_size: u8,
    /// Number of integers.
    pub num_integers: u64,
}

/// One entry of a ZAP, as returned by [`ZapEntries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZapEntry {
    /// The key.
    pub name: String,
    /// Shape of the value.
    pub value: ZapValueInfo,
    /// The first integer of the value: the whole value for the common
    /// "name -> u64" case (directories map names to object numbers).
    pub first_integer: u64,
}

/// Iterator over the entries of a ZAP (`zap_cursor_*`).
pub struct ZapEntries<'os> {
    // Boxed: the cursor must not move while it is initialised.
    cursor: Box<sys::zap_cursor_t>,
    attr: *mut sys::zap_attribute_t,
    done: bool,
    _os: PhantomData<&'os ()>,
}

impl ZapEntries<'_> {
    pub(crate) fn new(os: *mut sys::objset_t, zap: u64) -> Self {
        let mut cursor = Box::new(sys::zap_cursor_t::default());
        unsafe { sys::zap_cursor_init(&mut *cursor, os, zap) };
        ZapEntries {
            cursor,
            attr: unsafe { sys::zap_attribute_long_alloc() },
            done: false,
            _os: PhantomData,
        }
    }
}

impl Iterator for ZapEntries<'_> {
    type Item = Result<ZapEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let rc = unsafe { sys::zap_cursor_retrieve(&mut *self.cursor, self.attr) };
        if rc != 0 {
            self.done = true;
            return if rc == crate::error::libc_errno::ENOENT {
                None
            } else {
                Some(Err(Error::from_errno("zap_cursor_retrieve", rc)))
            };
        }
        let entry = unsafe {
            let a = &*self.attr;
            let name = CStr::from_ptr(a.za_name.as_ptr())
                .to_string_lossy()
                .into_owned();
            ZapEntry {
                name,
                value: ZapValueInfo {
                    integer_size: a.za_integer_length as u8,
                    num_integers: a.za_num_integers,
                },
                first_integer: a.za_first_integer,
            }
        };
        unsafe { sys::zap_cursor_advance(&mut *self.cursor) };
        Some(Ok(entry))
    }
}

impl Drop for ZapEntries<'_> {
    fn drop(&mut self) {
        unsafe {
            sys::zap_cursor_fini(&mut *self.cursor);
            sys::zap_attribute_free(self.attr);
        }
    }
}
