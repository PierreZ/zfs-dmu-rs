//! Native encryption: encrypted objsets and their wrapping keys.
//!
//! ZFS encrypts at the DMU level, block by block, below the dbufs: the
//! objects you read and write through an owned [`Objset`](crate::Objset) are
//! plaintext, and what reaches the disk is ciphertext. Each encrypted
//! dataset has a random *master key*, stored on disk wrapped (encrypted) by
//! the *wrapping key* the user provides. Loading the wrapping key unwraps the
//! master key into the in-memory keystore (`spa_keystore`); until then the
//! objset cannot be opened (`EACCES`).

use std::ffi::CString;
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, libc_errno, Error, Result};
use crate::Pool;

/// Length of a raw wrapping key (`WRAPPING_KEY_LEN`).
pub const WRAPPING_KEY_LEN: usize = sys::WRAPPING_KEY_LEN as usize;

/// Encryption suite of a dataset (`encryption` property).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encryption {
    /// AES-128 in CCM mode.
    Aes128Ccm,
    /// AES-192 in CCM mode.
    Aes192Ccm,
    /// AES-256 in CCM mode.
    Aes256Ccm,
    /// AES-128 in GCM mode.
    Aes128Gcm,
    /// AES-192 in GCM mode.
    Aes192Gcm,
    /// AES-256 in GCM mode (what `encryption=on` means).
    #[default]
    Aes256Gcm,
}

impl Encryption {
    fn raw(self) -> u64 {
        (match self {
            Encryption::Aes128Ccm => sys::ZIO_CRYPT_AES_128_CCM,
            Encryption::Aes192Ccm => sys::ZIO_CRYPT_AES_192_CCM,
            Encryption::Aes256Ccm => sys::ZIO_CRYPT_AES_256_CCM,
            Encryption::Aes128Gcm => sys::ZIO_CRYPT_AES_128_GCM,
            Encryption::Aes192Gcm => sys::ZIO_CRYPT_AES_192_GCM,
            Encryption::Aes256Gcm => sys::ZIO_CRYPT_AES_256_GCM,
        }) as u64
    }
}

/// Owns a `dsl_crypto_params_t`. Whether the wrapping key inside it must be
/// freed with it depends on whether a consumer took it, see `free`.
struct CryptoParams(*mut sys::dsl_crypto_params_t);

impl CryptoParams {
    /// Build crypto params around a raw wrapping key, plus the creation
    /// properties when `encryption` is given.
    fn new(
        op: &'static str,
        key: &[u8; WRAPPING_KEY_LEN],
        encryption: Option<Encryption>,
    ) -> Result<Self> {
        unsafe {
            let args = sys::fnvlist_alloc();
            sys::fnvlist_add_uint8_array(
                args,
                c"wkeydata".as_ptr(),
                key.as_ptr() as *mut u8,
                key.len() as u32,
            );
            let props = match encryption {
                None => ptr::null_mut(),
                Some(e) => {
                    let props = sys::fnvlist_alloc();
                    let name = |p| sys::zfs_prop_to_name(p);
                    sys::fnvlist_add_uint64(props, name(sys::ZFS_PROP_ENCRYPTION), e.raw());
                    // keyformat and keylocation are only stored for userspace
                    // (`zfs load-key`) to know how to get the key again.
                    sys::fnvlist_add_uint64(
                        props,
                        name(sys::ZFS_PROP_KEYFORMAT),
                        sys::ZFS_KEYFORMAT_RAW as u64,
                    );
                    sys::fnvlist_add_string(
                        props,
                        name(sys::ZFS_PROP_KEYLOCATION),
                        c"prompt".as_ptr(),
                    );
                    sys::fnvlist_add_uint64(props, name(sys::ZFS_PROP_PBKDF2_SALT), 0);
                    sys::fnvlist_add_uint64(props, name(sys::ZFS_PROP_PBKDF2_ITERS), 0);
                    props
                }
            };
            let mut dcp = ptr::null_mut();
            let rc = sys::dsl_crypto_params_create_nvlist(sys::DCP_CMD_NONE, props, args, &mut dcp);
            sys::fnvlist_free(args);
            if !props.is_null() {
                sys::fnvlist_free(props);
            }
            check(op, rc)?;
            Ok(CryptoParams(dcp))
        }
    }

    /// Free the params. `consumed` tells whether the callee took ownership
    /// of the wrapping key (it does on success, not on failure).
    fn free(self, consumed: bool) {
        unsafe { sys::dsl_crypto_params_free(self.0, (!consumed) as sys::boolean_t) };
    }
}

impl Pool {
    /// Create an encrypted objset `<pool>/<name>`, its own encryption root,
    /// with `key` as its raw wrapping key. Like [`Pool::create_objset`], it
    /// gets a ZAP at [`ROOT_ZAP`](crate::ROOT_ZAP).
    ///
    /// The key is loaded for as long as the pool is imported, or until
    /// [`Pool::unload_key`].
    pub fn create_encrypted_objset(
        &self,
        name: &str,
        encryption: Encryption,
        key: &[u8; WRAPPING_KEY_LEN],
    ) -> Result<()> {
        let op = "dmu_objset_create";
        if name.is_empty() {
            return Err(Error::invalid(op, "the root dataset already exists"));
        }
        let full = self.filesystem_name(op, name)?;
        let dcp = CryptoParams::new(op, key, Some(encryption))?;
        let rc = unsafe {
            sys::dmu_objset_create(
                full.as_ptr(),
                sys::DMU_OST_OTHER,
                0,
                dcp.0,
                Some(crate::pool::create_root_zap),
                // Any non-null pointer: "encrypted", for the root ZAP type.
                ptr::NonNull::<u8>::dangling().as_ptr().cast(),
            )
        };
        dcp.free(rc == 0);
        check(op, rc)
    }

    /// Load the wrapping key of the encrypted objset `<pool>/<name>`, which
    /// makes it possible to open it. A wrong key fails with `EACCES`, an
    /// already loaded key with `EEXIST`.
    pub fn load_key(&self, name: &str, key: &[u8; WRAPPING_KEY_LEN]) -> Result<()> {
        let op = "spa_keystore_load_wkey";
        let full = self.filesystem_name(op, name)?;
        let dcp = CryptoParams::new(op, key, None)?;
        let rc = unsafe { sys::spa_keystore_load_wkey(full.as_ptr(), dcp.0, 0) };
        dcp.free(rc == 0);
        match rc {
            libc_errno::EACCES => Err(Error::from_errno(op, rc).with_detail("wrong key")),
            _ => check(op, rc),
        }
    }

    /// Unload the wrapping key of `<pool>/<name>` (and the master key with
    /// it): the objset cannot be opened again until [`Pool::load_key`]. Fails
    /// with `EBUSY` while it is open.
    pub fn unload_key(&self, name: &str) -> Result<()> {
        let op = "spa_keystore_unload_wkey";
        let full: CString = self.filesystem_name(op, name)?;
        let rc = unsafe { sys::spa_keystore_unload_wkey(full.as_ptr()) };
        match rc {
            libc_errno::EBUSY => Err(Error::from_errno(op, rc).with_detail("the objset is open")),
            _ => check(op, rc),
        }
    }
}
