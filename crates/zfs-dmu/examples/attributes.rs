//! System attributes (SA): the format the ZPL keeps every file's metadata
//! in (mode, size, times, symlink target, small xattrs...).
//!
//! Attributes are registered once per objset, then each object stores any
//! subset of them in its bonus buffer, behind a header naming a *layout*.
//! What does not fit in the bonus buffer spills into a spill block. This
//! example creates a few "inodes", grows one into a spill block and back,
//! and decodes the registry and layout ZAPs that libzpool maintains.
//!
//! ```text
//! zfs-dmu-attributes
//! ```

use zfs_dmu::{ObjectType, Objset, Pool, Result, SaAttr, SaAttrDef, SaByteswap, ROOT_ZAP};

fn show(os: &Objset, label: &str, obj: u64, attrs: &[SaAttr], names: &[&str]) -> Result<()> {
    let info = os.object_info(obj)?;
    println!(
        "  {label:<34} bonus buffer: {:>3} bytes used",
        info.bonus_size
    );
    for (a, v) in os.sa_attrs(obj)? {
        let name = names[attrs.iter().position(|x| *x == a).unwrap()];
        let shown = match v.len() {
            8 => format!("{:#o}", u64::from_le_bytes(v[..8].try_into().unwrap())),
            16 => format!(
                "{}s {}ns",
                u64::from_le_bytes(v[..8].try_into().unwrap()),
                u64::from_le_bytes(v[8..].try_into().unwrap())
            ),
            n if n <= 40 => format!("{:?}", String::from_utf8_lossy(&v)),
            n => format!("<{n} bytes>"),
        };
        println!("      {name:<8} = {shown}");
    }
    Ok(())
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = Pool::create_file_vdev(dir.path().join("sa.img"), 256 << 20)?;
    let pool = Pool::create("sa", &[vdev])?;
    pool.create_objset("fs")?;
    let os = pool.open_objset("fs")?;

    // A cut-down version of the ZPL's attribute table (zfs_attr_table in
    // zfs_sa.c): fixed-size integers, and variable-size byte strings.
    let names = ["mode", "size", "mtime", "name", "symlink", "comment"];
    let attrs = os.sa_setup(&[
        SaAttrDef::fixed("mode", 8, SaByteswap::U64),
        SaAttrDef::fixed("size", 8, SaByteswap::U64),
        SaAttrDef::fixed("mtime", 16, SaByteswap::U64),
        SaAttrDef::variable("name", SaByteswap::U8),
        SaAttrDef::variable("symlink", SaByteswap::U8),
        SaAttrDef::variable("comment", SaByteswap::U8),
    ])?;
    let [mode, size, mtime, name, symlink, comment] = attrs[..] else {
        unreachable!()
    };
    println!(
        "registered {} attributes; the SA master node is object {}",
        attrs.len(),
        os.zap_lookup_u64(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY)?
    );

    // Three objects, three different subsets of attributes, so three
    // layouts. Creation writes the bonus buffer in one go
    // (sa_replace_all_by_template), in the same transaction as the
    // allocation.
    let now = [1_798_200_000u64.to_le_bytes(), 0u64.to_le_bytes()].concat();
    let mut b = os.tx();
    b.hold_new_sa_object()
        .hold_new_sa_object()
        .hold_new_sa_object();
    let mut tx = b.assign()?;
    let file = tx.create_sa_object(
        ObjectType::PLAIN_FILE_CONTENTS,
        4096,
        &[
            (mode, &0o100644u64.to_le_bytes()),
            (size, &0u64.to_le_bytes()),
            (mtime, &now),
            (name, b"notes.txt"),
        ],
    )?;
    let link = tx.create_sa_object(
        ObjectType::PLAIN_FILE_CONTENTS,
        512,
        &[
            (mode, &0o120777u64.to_le_bytes()),
            (name, b"latest"),
            (symlink, b"../releases/2026-12-21/notes.txt"),
        ],
    )?;
    let empty = tx.create_sa_object(
        ObjectType::PLAIN_FILE_CONTENTS,
        4096,
        &[(mode, &0o100600u64.to_le_bytes())],
    )?;
    tx.commit_sync();
    println!("\nthree objects, attributes packed in their 320-byte bonus buffers:");
    show(&os, "file", file, &attrs, &names)?;
    show(&os, "symlink (target stored inline)", link, &attrs, &names)?;
    show(&os, "file with only a mode", empty, &attrs, &names)?;

    // Fixed-size attributes are rewritten in place. A variable-size one
    // that changes length makes libzpool repack the whole buffer.
    let mut b = os.tx();
    b.hold_sa(file);
    let mut tx = b.assign()?;
    tx.sa_update(file, size, &4096u64.to_le_bytes())?;
    tx.sa_update(file, name, b"meeting-notes-2026-12-21.txt")?;
    tx.commit_sync();
    println!("\nafter a size change and a rename:");
    show(&os, "file", file, &attrs, &names)?;

    // 8 KiB of attributes does not fit in the bonus buffer: the bonus
    // buffer gives up room for a block pointer, and the rest goes to a
    // spill block (one more block on disk).
    let long = "lorem ipsum ".repeat(700);
    let mut b = os.tx();
    b.hold_sa(file);
    let mut tx = b.assign()?;
    tx.sa_update(file, comment, long.as_bytes())?;
    tx.commit_sync();
    println!(
        "\nwith an 8 KiB comment (spills out of the dnode: the bonus buffer keeps \
         320 - 128 bytes,\nthe last 128 being the spill block pointer):"
    );
    show(&os, "file", file, &attrs, &names)?;

    let mut b = os.tx();
    b.hold_sa(file);
    let mut tx = b.assign()?;
    tx.sa_remove(file, comment)?;
    tx.commit_sync();
    println!("\ncomment removed (back in the bonus buffer, spill block freed):");
    show(&os, "file", file, &attrs, &names)?;

    // libzpool's bookkeeping: the registry maps each attribute name to its
    // number, length and byteswap; the layout table maps layout numbers to
    // attribute lists. Layouts 0 and 1 are the empty placeholders that
    // libzpool expects (it maps a zeroed header to layout 1). A spilled
    // object has two layouts: one for the bonus buffer, one for the spill
    // block.
    let master = os.zap_lookup_u64(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY)?;
    let registry = os.zap_lookup_u64(master, "REGISTRY")?;
    let layouts = os.zap_lookup_u64(master, "LAYOUTS")?;
    println!("\nregistry (object {registry}):");
    let mut reg: Vec<_> = os.zap_entries(registry).collect::<Result<_>>()?;
    reg.sort_by_key(|e| e.first_integer & 0xffff);
    for e in reg {
        let v = e.first_integer;
        println!(
            "  attr {:>2}  {:<8} length {:>2} {}",
            v & 0xffff,
            e.name,
            (v >> 24) & 0xffff,
            if (v >> 24) & 0xffff == 0 {
                "(variable)"
            } else {
                ""
            }
        );
    }
    println!("layouts (object {layouts}):");
    let mut lay: Vec<_> = os.zap_entries(layouts).collect::<Result<_>>()?;
    lay.sort_by_key(|e| e.name.parse::<u32>().unwrap_or(0));
    for e in lay {
        println!(
            "  layout {:>2}: {} attributes",
            e.name, e.value.num_integers
        );
    }

    // The safe API keeps the SA format consistent.
    let mut b = os.tx();
    b.hold_sa(file).hold_sa(empty).hold_bonus(file);
    let mut tx = b.assign()?;
    println!("\nguards:");
    println!(
        "  7-byte mode      -> {}",
        tx.sa_update(file, mode, &[0; 7]).unwrap_err()
    );
    println!(
        "  raw bonus write  -> {}",
        tx.write_bonus(file, b"garbage").unwrap_err()
    );
    println!(
        "  remove absent    -> {}",
        tx.sa_remove(empty, symlink).unwrap_err()
    );
    drop(tx);

    drop(os);
    pool.destroy()
}
