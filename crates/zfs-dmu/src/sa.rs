//! System attributes (SA): the self-describing, variable-layout metadata
//! format the ZPL keeps in the bonus buffer of every file (`module/zfs/sa.c`).
//!
//! An objset registers a set of named attributes once ([`Objset::sa_setup`]).
//! Each object whose bonus type is [`ObjectType::SA`] then stores any subset
//! of them, packed behind a small header that names a *layout* (the list
//! of attributes present, in order). Attributes that do not fit in the
//! bonus buffer overflow into a *spill block*. The registry and the layouts
//! are ZAPs that libzpool maintains under a master node, which this crate
//! links from the root ZAP under [`SA_MASTER_KEY`] (the same key the ZPL
//! uses in its master node).
//!
//! libzpool trusts its SA bookkeeping completely: an unregistered
//! attribute, a fixed-size attribute written with the wrong length, the
//! removal of an attribute that is not there, or a spill block that grows
//! past 128 KiB all trip `ASSERT`s or `VERIFY`s. Everything here is checked
//! on the Rust side first.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::objset::zap_key;
use crate::types::ObjectType;
use crate::{Objset, ROOT_ZAP};

/// Key of the root ZAP entry that points to the SA master node.
pub const SA_MASTER_KEY: &str = "SA_ATTRS";

/// Largest value of a single attribute (`SA_ATTR_MAX_LEN`).
pub const SA_MAX_ATTR_LEN: usize = sys::SA_ATTR_MAX_LEN as usize;

/// Largest total size of the attributes of one object accepted by the
/// safe API. libzpool fails with `EFBIG` past a 128 KiB spill block, but
/// only after it has started rewriting the bonus buffer (and it `VERIFY`s
/// a spill resize that it cannot do), so the limit is enforced up front,
/// with room for the headers.
pub const SA_MAX_TOTAL_LEN: usize = 120 * 1024;

/// Bonus buffer size of SA objects (the whole bonus area of a 512-byte
/// dnode, what the ZPL uses with `dnodesize=legacy`).
pub(crate) const SA_BONUS_LEN: c_int = crate::tx::MAX_BONUS_LEN as c_int;

/// How an attribute is byte-swapped when the pool is read on a machine of
/// the other endianness. It also constrains a fixed length: it must be a
/// multiple of the element size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SaByteswap {
    /// An array of `u64`.
    U64,
    /// An array of `u32`.
    U32,
    /// An array of `u16`.
    U16,
    /// Bytes, never swapped.
    U8,
}

impl SaByteswap {
    fn raw(self) -> sys::sa_bswap_type_t {
        match self {
            SaByteswap::U64 => sys::SA_UINT64_ARRAY,
            SaByteswap::U32 => sys::SA_UINT32_ARRAY,
            SaByteswap::U16 => sys::SA_UINT16_ARRAY,
            SaByteswap::U8 => sys::SA_UINT8_ARRAY,
        }
    }

    fn element_size(self) -> usize {
        match self {
            SaByteswap::U64 => 8,
            SaByteswap::U32 => 4,
            SaByteswap::U16 => 2,
            SaByteswap::U8 => 1,
        }
    }
}

/// The definition of one system attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SaAttrDef {
    /// Its name in the registry (a ZAP key).
    pub name: String,
    /// Its length in bytes, or 0 for a variable-length attribute.
    pub length: u16,
    /// How to byte-swap it.
    pub byteswap: SaByteswap,
}

impl SaAttrDef {
    /// An attribute that is always exactly `length` bytes long.
    pub fn fixed(name: &str, length: u16, byteswap: SaByteswap) -> Self {
        SaAttrDef {
            name: name.to_owned(),
            length,
            byteswap,
        }
    }

    /// An attribute whose length changes from object to object (up to
    /// [`SA_MAX_ATTR_LEN`]).
    pub fn variable(name: &str, byteswap: SaByteswap) -> Self {
        SaAttrDef {
            name: name.to_owned(),
            length: 0,
            byteswap,
        }
    }
}

/// A registered attribute: its position in the list given to
/// [`Objset::sa_setup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaAttr(pub(crate) u16);

impl SaAttr {
    /// Position of the attribute in the list given to `sa_setup`.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// The attributes registered on an open objset, and the numbers libzpool
/// gave them.
#[derive(Debug)]
pub(crate) struct SaTable {
    pub(crate) defs: Vec<SaAttrDef>,
    pub(crate) nums: Vec<sys::sa_attr_type_t>,
}

impl SaTable {
    pub(crate) fn get(&self, op: &'static str, attr: SaAttr) -> Result<(&SaAttrDef, u16)> {
        match (self.defs.get(attr.index()), self.nums.get(attr.index())) {
            (Some(d), Some(&n)) => Ok((d, n)),
            _ => Err(Error::invalid(
                op,
                format!("attribute #{} is not registered on this objset", attr.0),
            )),
        }
    }

    /// Check a value against its attribute's definition.
    pub(crate) fn check_value(&self, op: &'static str, attr: SaAttr, len: usize) -> Result<u16> {
        let (def, num) = self.get(op, attr)?;
        if def.length != 0 && len != def.length as usize {
            return Err(Error::invalid(
                op,
                format!(
                    "{} is a fixed {}-byte attribute, got {len} bytes",
                    def.name, def.length
                ),
            ));
        }
        if len > SA_MAX_ATTR_LEN {
            return Err(Error::invalid(
                op,
                format!(
                    "{}: an attribute is at most {SA_MAX_ATTR_LEN} bytes",
                    def.name
                ),
            ));
        }
        if len % def.byteswap.element_size() != 0 {
            return Err(Error::invalid(
                op,
                format!(
                    "{}: {len} bytes is not a whole number of {:?} elements",
                    def.name, def.byteswap
                ),
            ));
        }
        Ok(num)
    }
}

/// Conservative space needed by attributes of these sizes: an 8-byte
/// header plus 2 bytes per attribute (the variable lengths), and every
/// value rounded up to 8 bytes.
pub(crate) fn packed_size(sizes: impl Iterator<Item = usize>) -> usize {
    let (mut n, mut total) = (0usize, 0usize);
    for s in sizes {
        n += 1;
        total += s.div_ceil(8) * 8;
    }
    (8 + 2 * n).div_ceil(8) * 8 + total
}

pub(crate) fn check_total(op: &'static str, sizes: impl Iterator<Item = usize>) -> Result<()> {
    let total = packed_size(sizes);
    if total > SA_MAX_TOTAL_LEN {
        return Err(Error::invalid(
            op,
            format!("attributes would take {total} bytes, the limit is {SA_MAX_TOTAL_LEN}"),
        ));
    }
    Ok(())
}

// libzpool keeps one attribute table per objset_t, built by the first
// sa_setup and returned as-is by every later one, whatever list they pass,
// until the objset is evicted. Indexing that table with a longer list would
// read past its end. So the list registered on a dataset is fixed for the
// life of the process: (pool GUID, dataset GUID) -> definitions.
type Registered = Mutex<HashMap<(u64, u64), Vec<SaAttrDef>>>;

fn registered() -> &'static Registered {
    static REG: OnceLock<Registered> = OnceLock::new();
    REG.get_or_init(Default::default)
}

// Fields of a registry value (ATTR_NUM, ATTR_BSWAP, ATTR_LENGTH in
// sa_impl.h).
fn decode_registration(v: u64) -> (u16, u8, u16) {
    (v as u16, (v >> 16) as u8, (v >> 24) as u16)
}

// ATTR_ENCODE.
pub(crate) fn encode_registration(num: u16, def: &SaAttrDef) -> u64 {
    num as u64 | (def.byteswap.raw() as u64) << 16 | (def.length as u64) << 24
}

fn validate_defs(op: &'static str, defs: &[SaAttrDef]) -> Result<()> {
    if defs.is_empty() {
        return Err(Error::invalid(op, "register at least one attribute"));
    }
    for (i, d) in defs.iter().enumerate() {
        zap_key(op, &d.name)?;
        if defs[..i].iter().any(|o| o.name == d.name) {
            return Err(Error::invalid(op, format!("{} is listed twice", d.name)));
        }
        if d.length as usize % d.byteswap.element_size() != 0 {
            return Err(Error::invalid(
                op,
                format!(
                    "{}: a fixed length of {} is not a whole number of {:?} elements",
                    d.name, d.length, d.byteswap
                ),
            ));
        }
    }
    Ok(())
}

impl Objset<'_> {
    /// Register the system attributes used on this objset and return them,
    /// in order (`sa_setup`). The first call on a writable objset creates
    /// the SA master node and links it from the root ZAP under
    /// [`SA_MASTER_KEY`]; the registry itself is written the first time an
    /// attribute is used.
    ///
    /// The list is fixed: calling it again on the same dataset, in the same
    /// process, with a different list fails with `EINVAL` (libzpool keeps the
    /// first table until the objset is evicted). Attributes already in the
    /// on-disk registry must keep their length and byteswap. Attributes can
    /// be added to the list in a later process.
    pub fn sa_setup(&self, defs: &[SaAttrDef]) -> Result<Vec<SaAttr>> {
        const OP: &str = "sa_setup";
        validate_defs(OP, defs)?;
        let attrs = (0..defs.len() as u16).map(SaAttr).collect();
        let mut slot = self.sa.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = slot.as_ref() {
            return if t.defs == defs {
                Ok(attrs)
            } else {
                Err(Error::invalid(
                    OP,
                    "a different attribute list is already registered on this objset",
                ))
            };
        }
        let key = (
            unsafe { sys::spa_guid(sys::dmu_objset_spa(self.raw())) },
            self.dataset_info().guid,
        );
        let mut reg = registered().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = reg.get(&key) {
            if prev != defs {
                return Err(Error::invalid(
                    OP,
                    "this dataset was set up with a different attribute list earlier in this \
                     process: libzpool still has that table",
                ));
            }
        }

        let master = self.sa_master(OP, defs)?;
        self.check_registry(OP, master, defs)?;

        let names: Vec<CString> = defs
            .iter()
            .map(|d| CString::new(d.name.as_str()).expect("checked by zap_key"))
            .collect();
        let regs: Vec<sys::sa_attr_reg_t> = defs
            .iter()
            .zip(&names)
            .map(|(d, n)| sys::sa_attr_reg_t {
                sa_name: n.as_ptr(),
                sa_length: d.length,
                sa_byteswap: d.byteswap.raw(),
                sa_attr: 0,
            })
            .collect();
        let mut table: *mut sys::sa_attr_type_t = ptr::null_mut();
        check(OP, unsafe {
            sys::sa_setup(
                self.raw(),
                master,
                regs.as_ptr(),
                regs.len() as c_int,
                &mut table,
            )
        })?;
        // SAFETY: sa_setup returns a table of `count` entries, and the
        // registry above guarantees it was built from this very list.
        let nums = unsafe { std::slice::from_raw_parts(table, defs.len()) }.to_vec();
        reg.insert(key, defs.to_vec());
        *slot = Some(SaTable {
            defs: defs.to_vec(),
            nums,
        });
        Ok(attrs)
    }

    /// Find a registered attribute by name.
    pub fn sa_attr(&self, name: &str) -> Result<SaAttr> {
        self.with_sa_table("sa_attr", |t| {
            t.defs
                .iter()
                .position(|d| d.name == name)
                .map(|i| SaAttr(i as u16))
                .ok_or_else(|| Error::from_errno("sa_attr", 2 /* ENOENT */).with_detail(name))
        })
    }

    /// The value of `attr` on `object`. Fails with `ENOENT` if the object
    /// does not have it.
    pub fn sa_lookup(&self, object: u64, attr: SaAttr) -> Result<Vec<u8>> {
        const OP: &str = "sa_lookup";
        let num = self.with_sa_table(OP, |t| Ok(t.get(OP, attr)?.1))?;
        let _guard = self.buf_lock.read().unwrap_or_else(|e| e.into_inner());
        self.with_sa_handle(OP, object, |hdl| unsafe { lookup(hdl, num) })?
            .ok_or_else(|| Error::from_errno(OP, 2 /* ENOENT */))
    }

    /// Every registered attribute that `object` has, with its value.
    pub fn sa_attrs(&self, object: u64) -> Result<Vec<(SaAttr, Vec<u8>)>> {
        const OP: &str = "sa_lookup";
        let nums = self.with_sa_table(OP, |t| Ok(t.nums.clone()))?;
        let _guard = self.buf_lock.read().unwrap_or_else(|e| e.into_inner());
        self.with_sa_handle(OP, object, |hdl| {
            let mut out = Vec::new();
            for (i, &num) in nums.iter().enumerate() {
                if let Some(v) = unsafe { lookup(hdl, num)? } {
                    out.push((SaAttr(i as u16), v));
                }
            }
            Ok(out)
        })
    }

    pub(crate) fn with_sa_table<R>(
        &self,
        op: &'static str,
        f: impl FnOnce(&SaTable) -> Result<R>,
    ) -> Result<R> {
        let slot = self.sa.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(t) => f(t),
            None => Err(Error::invalid(
                op,
                "no attributes registered: call Objset::sa_setup",
            )),
        }
    }

    /// Run `f` with a private SA handle on `object`, after checking that SA
    /// is set up and that the object's bonus buffer is an SA one (otherwise
    /// libzpool would parse arbitrary bytes as an SA header).
    pub(crate) fn with_sa_handle<R>(
        &self,
        op: &'static str,
        object: u64,
        f: impl FnOnce(*mut sys::sa_handle_t) -> Result<R>,
    ) -> Result<R> {
        self.with_sa_table(op, |_| Ok(()))?;
        crate::tx::check_object(op, object)?;
        let info = self
            .object_info(object)
            .map_err(|e| e.with_detail(format!("object {object}")))?;
        if info.bonus_type != ObjectType::SA {
            return Err(Error::invalid(
                op,
                format!(
                    "object {object} has a {:?} bonus buffer, not system attributes",
                    info.bonus_type
                ),
            ));
        }
        let mut hdl = ptr::null_mut();
        check(op, unsafe {
            sys::sa_handle_get(
                self.raw(),
                object,
                ptr::null_mut(),
                sys::SA_HDL_PRIVATE,
                &mut hdl,
            )
        })?;
        let r = f(hdl);
        unsafe { sys::sa_handle_destroy(hdl) };
        r
    }

    /// Find the SA master node, creating it on a writable objset.
    fn sa_master(&self, op: &'static str, defs: &[SaAttrDef]) -> Result<u64> {
        match self.zap_lookup_u64(ROOT_ZAP, SA_MASTER_KEY) {
            Ok(m) => {
                let ty = self
                    .object_info(m)
                    .map_err(|e| e.with_detail("SA master node"))?
                    .object_type;
                if ty != ObjectType::SA_MASTER_NODE {
                    return Err(Error::invalid(
                        op,
                        format!("{SA_MASTER_KEY} points to object {m}, a {ty:?}"),
                    ));
                }
                Ok(m)
            }
            Err(e) if e.errno() == 2 && !self.is_readonly() => {
                let mut b = self.tx();
                b.hold_new_zap().hold_new_zap().hold_new_zap().hold_zap(
                    ROOT_ZAP,
                    true,
                    Some(SA_MASTER_KEY),
                );
                let mut tx = b.assign()?;
                let m = tx.sa_create_master(defs)?;
                tx.commit();
                Ok(m)
            }
            Err(e) if e.errno() == 2 => {
                Err(e.with_detail("no system attributes in this read-only objset"))
            }
            Err(e) => Err(e),
        }
    }

    /// Refuse definitions that contradict the on-disk registry: libzpool
    /// would silently use the registered length, and our length checks
    /// would no longer match what it enforces with ASSERTs.
    fn check_registry(&self, op: &'static str, master: u64, defs: &[SaAttrDef]) -> Result<()> {
        let registry = match self.zap_lookup_u64(master, "REGISTRY") {
            Ok(r) => r,
            Err(e) if e.errno() == 2 => return Ok(()),
            Err(e) => return Err(e),
        };
        for d in defs {
            let v = match self.zap_lookup_u64(registry, &d.name) {
                Ok(v) => v,
                Err(e) if e.errno() == 2 => continue,
                Err(e) => return Err(e),
            };
            let (_, bswap, len) = decode_registration(v);
            if len != d.length || bswap as sys::sa_bswap_type_t != d.byteswap.raw() {
                return Err(Error::invalid(
                    op,
                    format!(
                        "{} is registered on disk with length {len} and byteswap {bswap}",
                        d.name
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Read attribute `num` through `hdl`: `None` if the object lacks it.
///
/// # Safety
/// `hdl` must be a live SA handle.
pub(crate) unsafe fn lookup(hdl: *mut sys::sa_handle_t, num: u16) -> Result<Option<Vec<u8>>> {
    let mut size: c_int = 0;
    match sys::sa_size(hdl, num, &mut size) {
        0 => {}
        2 => return Ok(None),
        rc => return Err(Error::from_errno("sa_size", rc)),
    }
    let mut buf = vec![0u8; size as usize];
    check(
        "sa_lookup",
        sys::sa_lookup(hdl, num, buf.as_mut_ptr() as *mut c_void, size as u32),
    )?;
    Ok(Some(buf))
}

/// Sizes of the registered attributes `object` has (attribute number ->
/// size).
///
/// # Safety
/// `hdl` must be a live SA handle.
pub(crate) unsafe fn present_sizes(
    hdl: *mut sys::sa_handle_t,
    nums: &[u16],
) -> Result<Vec<(u16, usize)>> {
    let mut out = Vec::new();
    for &num in nums {
        let mut size: c_int = 0;
        match sys::sa_size(hdl, num, &mut size) {
            0 => out.push((num, size as usize)),
            2 => {}
            rc => return Err(Error::from_errno("sa_size", rc)),
        }
    }
    Ok(out)
}
