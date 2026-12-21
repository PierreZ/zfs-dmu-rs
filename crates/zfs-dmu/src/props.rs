//! Dataset properties (`compression`, `checksum`, `recordsize`, `copies`,
//! ...), the knobs `zfs set` turns.
//!
//! A property is stored by the DSL in the dataset's properties ZAP. An open
//! objset subscribes to the ones that affect it (`dsl_prop_register`), so a
//! change applies to the next blocks written, without reopening anything.
//! Blocks already on disk keep the compression, checksum and number of
//! copies they were written with: every block pointer records its own.

use std::ffi::{CStr, CString};
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::pool::{NvList, Pool};

/// The properties [`Pool::set_property`] accepts. They are the ones that
/// change how the DMU writes blocks; the rest only matter to the ZPL,
/// zvols, or administration (quotas, mountpoints, ...).
pub const SETTABLE_PROPERTIES: &[&str] = &[
    "compression",
    "checksum",
    "recordsize",
    "copies",
    "dedup",
    "redundant_metadata",
    "primarycache",
    "secondarycache",
    "dnodesize",
    "special_small_blocks",
    "sync",
];

fn prop(op: &'static str, name: &str) -> Result<(sys::zfs_prop_t, CString)> {
    let c = CString::new(name).map_err(|_| Error::invalid(op, "NUL in property name"))?;
    let p = unsafe { sys::zfs_name_to_prop(c.as_ptr()) };
    if p == sys::ZPROP_INVAL {
        return Err(Error::invalid(op, format!("unknown property {name:?}")));
    }
    // Normalize aliases (`compress` → `compression`, `recsize` → `recordsize`).
    let canonical = unsafe { CStr::from_ptr(sys::zfs_prop_to_name(p)) }.to_owned();
    Ok((p, canonical))
}

/// Parse `"131072"`, `"128K"`, `"1M"`, ... (powers of 1024, like zfs(8)).
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (digits, shift) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        None => (s, 0),
        Some((i, _)) => {
            let shift = match s[i..].to_ascii_uppercase().as_str() {
                "B" => 0,
                "K" | "KB" | "KIB" => 10,
                "M" | "MB" | "MIB" => 20,
                "G" | "GB" | "GIB" => 30,
                _ => return None,
            };
            (&s[..i], shift)
        }
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// Read one integer property reported by `dsl_dataset_crypt_stats`, or its
/// default when the dataset does not report it (unencrypted datasets).
///
/// # Safety
/// `ds` must be held and the pool configuration lock held.
pub(crate) unsafe fn crypt_stat(ds: *mut sys::dsl_dataset, p: sys::zfs_prop_t) -> u64 {
    unsafe {
        let nv = sys::fnvlist_alloc();
        sys::dsl_dataset_crypt_stats(ds, nv);
        let mut entry = ptr::null_mut();
        let mut v = sys::zfs_prop_default_numeric(p);
        if sys::nvlist_lookup_nvlist(nv, sys::zfs_prop_to_name(p), &mut entry) == 0 {
            sys::nvlist_lookup_uint64(entry, c"value".as_ptr(), &mut v);
        }
        sys::fnvlist_free(nv);
        v
    }
}

/// Properties that `dsl_dataset_crypt_stats` reports (the integer ones).
const CRYPTO_PROPS: [sys::zfs_prop_t; 4] = [
    sys::ZFS_PROP_ENCRYPTION,
    sys::ZFS_PROP_KEYSTATUS,
    sys::ZFS_PROP_KEYFORMAT,
    sys::ZFS_PROP_PBKDF2_ITERS,
];

impl Pool {
    /// Set a property on the dataset `<pool>/<dataset>` (`""` for the
    /// pool's root dataset), like `zfs set name=value`. Children inherit it.
    ///
    /// Only the [`SETTABLE_PROPERTIES`] are accepted, and values are checked
    /// here (libzpool trusts its caller): index properties take the names
    /// zfs(8) uses (`compression=zstd-3`, `checksum=sha256`,
    /// `dedup=on`, ...), `recordsize` a power of two from 512 B to 16 MiB
    /// (`"128K"`), `copies` 1 to 3.
    pub fn set_property(&self, dataset: &str, name: &str, value: &str) -> Result<()> {
        const OP: &str = "dsl_props_set";
        let ds = self.filesystem_name(OP, dataset)?;
        let (p, cname) = prop(OP, name)?;
        let name = cname.to_str().unwrap();
        if !SETTABLE_PROPERTIES.contains(&name) {
            return Err(Error::invalid(
                OP,
                format!("{name} is not one of the supported properties {SETTABLE_PROPERTIES:?}"),
            ));
        }
        let bad = || Error::invalid(OP, format!("invalid value {value:?} for {name}"));
        let nvl = NvList::new();
        if unsafe { sys::zfs_prop_get_type(p) } == sys::PROP_TYPE_INDEX {
            let cval = CString::new(value).map_err(|_| bad())?;
            let mut index = 0u64;
            if unsafe { sys::zfs_prop_string_to_index(p, cval.as_ptr(), &mut index) } != 0 {
                return Err(bad());
            }
            unsafe { sys::fnvlist_add_uint64(nvl.0, cname.as_ptr(), index) };
        } else {
            let n = parse_size(value).ok_or_else(bad)?;
            let ok = match name {
                "recordsize" => {
                    n.is_power_of_two()
                        && (sys::SPA_MINBLOCKSIZE as u64..=sys::SPA_MAXBLOCKSIZE as u64)
                            .contains(&n)
                }
                "copies" => (1..=3).contains(&n),
                // Blocks up to this size go to the special class.
                "special_small_blocks" => {
                    n == 0
                        || (n.is_power_of_two()
                            && (sys::SPA_MINBLOCKSIZE as u64..=sys::SPA_MAXBLOCKSIZE as u64)
                                .contains(&n))
                }
                _ => false,
            };
            if !ok {
                return Err(bad());
            }
            unsafe { sys::fnvlist_add_uint64(nvl.0, cname.as_ptr(), n) };
        }
        check(OP, unsafe {
            sys::dsl_props_set(ds.as_ptr(), sys::ZPROP_SRC_LOCAL, nvl.0)
        })
    }

    /// The effective value of a property of `<pool>/<dataset>` (set
    /// locally, inherited, or the default), formatted like `zfs get`
    /// (`"lz4"`, `"131072"`).
    ///
    /// The encryption properties (`encryption`, `keystatus`, `keyformat`,
    /// `pbkdf2iters`) are read from the dataset's crypto key object.
    pub fn property(&self, dataset: &str, name: &str) -> Result<String> {
        const OP: &str = "dsl_prop_get_integer";
        let ds = self.dataset_name(OP, dataset)?;
        let (p, cname) = prop(OP, name)?;
        let ty = unsafe { sys::zfs_prop_get_type(p) };
        if ty == sys::PROP_TYPE_STRING {
            return Err(Error::invalid(
                OP,
                format!("{name} is a string property, not supported"),
            ));
        }
        let mut v = 0u64;
        if CRYPTO_PROPS.contains(&p) {
            // Not stored as properties: they live in the dataset's crypto
            // key object, and `zfs get` reads them through
            // dsl_dataset_crypt_stats. Unencrypted datasets report nothing,
            // which means the default (`off`, `none`).
            const OP: &str = "dsl_dataset_crypt_stats";
            v = self
                .with_dataset_hold(&ds, |dsp| unsafe { crypt_stat(dsp, p) })
                .map_err(|rc| Error::from_errno(OP, rc))?;
        } else {
            check(OP, unsafe {
                sys::dsl_prop_get_integer(ds.as_ptr(), cname.as_ptr(), &mut v, ptr::null_mut())
            })?;
        }
        if ty == sys::PROP_TYPE_INDEX {
            let mut s: *const std::os::raw::c_char = ptr::null();
            if unsafe { sys::zfs_prop_index_to_string(p, v, &mut s) } == 0 && !s.is_null() {
                return Ok(unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned());
            }
        }
        Ok(v.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_size;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("128K"), Some(128 << 10));
        assert_eq!(parse_size("1m"), Some(1 << 20));
        assert_eq!(parse_size("16MiB"), Some(16 << 20));
        assert_eq!(parse_size("1x"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("K"), None);
    }
}
