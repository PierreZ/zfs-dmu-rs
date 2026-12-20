//! A tiny filesystem-like namespace: directories are ZAPs mapping names to
//! object numbers, files are plain objects. This is, in miniature, what the
//! ZPL does (and what Lustre's OSD does for its indexes).
//!
//! Each directory entry stores the child's object number in the low 48 bits
//! and its kind in the top bits, the same trick ZPL uses
//! (`ZFS_DIRENT_OBJ` / `ZFS_DIRENT_TYPE`).
//!
//! ```text
//! zfs-dmu-tree
//! ```

use zfs_dmu::{ObjectType, Objset, Pool, Result, OBJECT_END, ROOT_ZAP};

const DIR: u64 = 1 << 60;
const FILE: u64 = 2 << 60;
const OBJ_MASK: u64 = (1 << 48) - 1;

struct Fs<'a> {
    os: Objset<'a>,
}

impl Fs<'_> {
    /// Walk `path` ("/a/b/c") from the root ZAP, returning the dirent value.
    fn lookup(&self, path: &str) -> Result<u64> {
        let mut cur = ROOT_ZAP | DIR;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            cur = self.os.zap_lookup_u64(cur & OBJ_MASK, part)?;
        }
        Ok(cur)
    }

    fn split(path: &str) -> (&str, &str) {
        let path = path.trim_end_matches('/');
        let i = path.rfind('/').unwrap();
        (&path[..i.max(1)], &path[i + 1..])
    }

    fn mkdir(&self, path: &str) -> Result<u64> {
        let (parent, name) = Self::split(path);
        let parent = self.lookup(parent)? & OBJ_MASK;
        let mut tx = self.os.tx();
        tx.hold_new_zap().hold_zap(parent, true, Some(name));
        let mut tx = tx.assign()?;
        let dir = tx.create_zap(ObjectType::DIRECTORY_CONTENTS)?;
        tx.zap_add_u64(parent, name, dir | DIR)?;
        tx.commit();
        Ok(dir)
    }

    fn write_file(&self, path: &str, data: &[u8]) -> Result<u64> {
        let (parent, name) = Self::split(path);
        let parent = self.lookup(parent)? & OBJ_MASK;
        let mut tx = self.os.tx();
        tx.hold_new_object()
            .hold_new_object_write(0, data.len() as u64)
            .hold_zap(parent, true, Some(name));
        let mut tx = tx.assign()?;
        let file = tx.create_object_with(ObjectType::PLAIN_FILE_CONTENTS, 128 * 1024, 8)?;
        tx.write(file, 0, data)?;
        // File size in the bonus buffer, like (a very small) znode.
        tx.write_bonus(file, &(data.len() as u64).to_le_bytes())?;
        tx.zap_add_u64(parent, name, file | FILE)?;
        tx.commit();
        Ok(file)
    }

    fn cat(&self, path: &str) -> Result<Vec<u8>> {
        let obj = self.lookup(path)? & OBJ_MASK;
        let size = u64::from_le_bytes(self.os.read_bonus(obj)?[..8].try_into().unwrap());
        self.os.read_vec(obj, 0, size as usize)
    }

    /// `rm` (files) / `rmdir` (empty directories): unlink + free in one tx.
    /// Returns `false` for a non-empty directory.
    fn remove(&self, path: &str) -> Result<bool> {
        let (parent, name) = Self::split(path);
        let parent = self.lookup(parent)? & OBJ_MASK;
        let child = self.lookup(path)?;
        if child & DIR != 0 && self.os.zap_count(child & OBJ_MASK)? != 0 {
            return Ok(false);
        }
        let mut tx = self.os.tx();
        tx.hold_zap(parent, false, Some(name))
            .hold_free(child & OBJ_MASK, 0, OBJECT_END);
        let mut tx = tx.assign()?;
        tx.zap_remove(parent, name)?;
        tx.free_object(child & OBJ_MASK)?;
        tx.commit();
        Ok(true)
    }

    fn print_tree(&self, dir: u64, prefix: &str) -> Result<()> {
        let mut entries: Vec<_> = self.os.zap_entries(dir).collect::<Result<_>>()?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for e in entries {
            let obj = e.first_integer & OBJ_MASK;
            if e.first_integer & DIR != 0 {
                println!("{prefix}{}/  (zap object {obj})", e.name);
                self.print_tree(obj, &format!("{prefix}    "))?;
            } else {
                let info = self.os.object_info(obj)?;
                let size = u64::from_le_bytes(self.os.read_bonus(obj)?[..8].try_into().unwrap());
                println!(
                    "{prefix}{}  (object {obj}, {size} bytes, {} B on disk)",
                    e.name, info.physical_bytes
                );
            }
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
    let pool = Pool::create("tree", &[vdev])?;
    pool.create_objset("fs")?;
    let fs = Fs {
        os: pool.open_objset("fs")?,
    };

    fs.mkdir("/etc")?;
    fs.mkdir("/home")?;
    fs.mkdir("/home/pierre")?;
    fs.write_file(
        "/etc/motd",
        b"Welcome to a filesystem made of DMU objects.\n",
    )?;
    fs.write_file("/home/pierre/notes.txt", b"dnodes, dbufs, txgs, zaps\n")?;
    fs.write_file("/home/pierre/big.bin", &vec![7u8; 300_000])?;
    fs.mkdir("/tmp")?;
    fs.write_file("/tmp/scratch", b"temporary")?;

    // On-disk sizes are only known once the txg has been written out.
    fs.os.sync();
    println!("/");
    fs.print_tree(ROOT_ZAP, "    ")?;
    print!(
        "\ncat /etc/motd: {}",
        String::from_utf8_lossy(&fs.cat("/etc/motd")?)
    );

    assert!(
        !fs.remove("/tmp")?,
        "rmdir of a non-empty directory must fail"
    );
    fs.remove("/tmp/scratch")?;
    fs.remove("/tmp")?;
    fs.os.sync();
    println!("\nafter rm /tmp/scratch && rmdir /tmp:");
    fs.print_tree(ROOT_ZAP, "    ")?;
    println!(
        "\nall objects in the objset: {:?}",
        fs.os.objects().collect::<Result<Vec<_>>>()?
    );

    drop(fs);
    pool.destroy()
}
