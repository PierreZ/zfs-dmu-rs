//! Native encryption from the DMU's side: what gets encrypted (and what
//! does not), what the disk sees, and what loading a key means.
//!
//! ```text
//! zfs-dmu-encryption
//! ```

use zfs_dmu::{Encryption, ObjectType, Objset, Pool, Visit, ROOT_ZAP, WRAPPING_KEY_LEN};

const SECRET: &[u8] = b"the launch codes are 0000, do not tell anyone. ";

fn store(os: &Objset, ty: ObjectType) -> zfs_dmu::Result<u64> {
    let data: Vec<u8> = SECRET.iter().copied().cycle().take(64 * 1024).collect();
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64)
        .hold_zap(ROOT_ZAP, true, Some("codes"));
    let mut tx = tx.assign()?;
    let obj = tx.create_object(ty)?;
    tx.write(obj, 0, &data)?;
    tx.zap_add_u64(ROOT_ZAP, "codes", obj)?;
    tx.commit_sync();
    Ok(obj)
}

fn main() -> zfs_dmu::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
    let pool = Pool::create("crypt", std::slice::from_ref(&vdev))?;

    // A raw 256-bit wrapping key. `zfs` would derive it from a passphrase
    // with PBKDF2; the DMU only ever sees the derived key.
    let key: [u8; WRAPPING_KEY_LEN] = *b"0123456789abcdef0123456789abcdef";
    pool.create_encrypted_objset("vault", Encryption::Aes256Gcm, &key)?;
    pool.create_objset("open")?;
    // No compression, so that plaintext would be visible as-is on disk.
    for ds in ["vault", "open"] {
        pool.set_property(ds, "compression", "off")?;
    }
    println!(
        "vault: encryption={} keystatus={} keyformat={}",
        pool.property("vault", "encryption")?,
        pool.property("vault", "keystatus")?,
        pool.property("vault", "keyformat")?
    );
    println!(
        "open:  encryption={}\n",
        pool.property("open", "encryption")?
    );

    let (vault_obj, _open_obj) = {
        let vault = pool.open_objset("vault")?;
        let open = pool.open_objset("open")?;

        // Encryption is decided per block, by object type: dmu_ot[].ot_encrypt
        // for the legacy types, the DMU_OT_ENCRYPTED bit for the new ones.
        // UINT8_DATA does not have it: libzpool would store it in plaintext
        // (only authenticated) even here. The safe API refuses it.
        let err = store(&vault, ObjectType::UINT8_DATA).unwrap_err();
        println!("UINT8_DATA in the vault -> {err}\n");

        (
            store(&vault, ObjectType::UINT8_ENC_DATA)?,
            store(&open, ObjectType::UINT8_DATA)?,
        )
    };

    // The block pointers say how each block is protected.
    {
        let vault = pool.open_objset("vault")?;
        vault.sync();
        println!("vault blocks (encrypted: ciphertext + MAC; authenticated: plaintext + MAC):");
        vault.traverse(0, |bp| {
            if !bp.hole && bp.bookmark.level >= 0 {
                println!(
                    "  object {:>2} level {} {:<22} encrypted={:<5} authenticated={:<5} dvas={}",
                    bp.bookmark.object,
                    bp.level,
                    format!("{:?}", bp.object_type),
                    bp.encrypted,
                    bp.authenticated,
                    bp.dvas.len()
                );
            }
            Visit::Continue
        })?;
    }
    pool.export()?;

    // What the disk sees.
    let raw = std::fs::read(&vdev).unwrap();
    let hits = raw.windows(SECRET.len()).filter(|w| *w == SECRET).count();
    let copies = 64 * 1024 / SECRET.len();
    println!(
        "\nthe secret appears {hits} times in the vdev file: {} for 'open', {} for 'vault'",
        hits.min(copies),
        hits.saturating_sub(copies)
    );

    // Keys live in memory only (the keystore): after an import the vault
    // is locked until its wrapping key is loaded again.
    let pool = Pool::import("crypt", &[dir.path()])?;
    println!(
        "\nafter import: keystatus={}",
        pool.property("vault", "keystatus")?
    );
    println!(
        "open the vault -> {}",
        pool.open_objset("vault").unwrap_err()
    );
    println!(
        "load a wrong key -> {}",
        pool.load_key("vault", &[0u8; WRAPPING_KEY_LEN])
            .unwrap_err()
    );
    pool.load_key("vault", &key)?;
    {
        let vault = pool.open_objset("vault")?;
        let text = vault.read_vec(vault_obj, 0, SECRET.len())?;
        println!("right key: {:?}", String::from_utf8_lossy(&text));
        println!(
            "unload while open -> {}",
            pool.unload_key("vault").unwrap_err()
        );
    }
    pool.unload_key("vault")?;
    println!(
        "unloaded: keystatus={}",
        pool.property("vault", "keystatus")?
    );
    pool.destroy()
}
