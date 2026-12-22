//! Linux/WSL: cargo test -p axon-vfsd --test ext4_image -- --ignored
#![cfg(target_os = "linux")]

use axon_vfsd::{BlockDevice, BlockError, Ext4Error, Ext4Fs, ROOT_INODE, SECTOR_SIZE};
use std::fs::{self, File};
use std::ops::ControlFlow;
use std::os::unix::fs::{FileExt, symlink};
use std::path::PathBuf;
use std::process::Command;

struct Disk(File);

impl BlockDevice for Disk {
    fn sector_count(&self) -> u64 {
        self.0.metadata().unwrap().len() / SECTOR_SIZE as u64
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        assert!(out.len().is_multiple_of(SECTOR_SIZE));
        assert!(out.len() <= 4096);
        assert!(sector + (out.len() / SECTOR_SIZE) as u64 <= self.sector_count());
        self.0
            .read_exact_at(out, sector * SECTOR_SIZE as u64)
            .map_err(|_| BlockError::Io)
    }
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires Linux e2fsprogs (mke2fs, e2fsck, dumpe2fs)"]
fn reads_mke2fs_images_with_real_sector_io() {
    let path = std::env::temp_dir().join(format!("axon-ext4-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let temp = Temp(path);
    let source = temp.0.join("source");
    let image = temp.0.join("disk.img");
    fs::create_dir_all(source.join("etc/sub")).unwrap();
    fs::create_dir(source.join("many")).unwrap();
    let data: Vec<_> = (0..16389).map(|i| (i % 251) as u8).collect();
    fs::write(source.join("etc/data"), &data).unwrap();
    let mtime = std::time::Duration::from_secs(1_700_000_123);
    File::open(source.join("etc/data"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + mtime)
        .unwrap();
    fs::write(source.join("empty"), []).unwrap();
    symlink("../data", source.join("etc/sub/relative")).unwrap();
    symlink("/etc/sub", source.join("absolute")).unwrap();
    let long = format!("/etc/{}data", "sub/../".repeat(12));
    symlink(&long, source.join("long")).unwrap();
    for n in 0..320 {
        fs::write(source.join(format!("many/item-{n:03}")), n.to_string()).unwrap();
    }
    // More than four isolated extents force an external extent node.
    let sparse = File::create(source.join("sparse")).unwrap();
    let mut expected = vec![0; 8192 * 10 + 3];
    for n in 0..=10 {
        let pos = 8192 * n;
        sparse.write_all_at(b"abc", pos as u64).unwrap();
        expected[pos..pos + 3].copy_from_slice(b"abc");
    }
    drop(sparse);

    for size in [1024, 2048, 4096] {
        File::create(&image)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        let mut mk = Command::new("mke2fs");
        mk.args([
            "-q",
            "-F",
            "-t",
            "ext4",
            "-b",
            &size.to_string(),
            "-g",
            "1024",
            "-N",
            "1024",
        ]);
        if size == 2048 {
            mk.args(["-O", "^64bit,^metadata_csum"]);
        }
        assert!(
            mk.arg("-d")
                .arg(&source)
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        // Reorganize the large directory into an HTree before opening read-only.
        let check = Command::new("e2fsck")
            .arg("-fyD")
            .arg(&image)
            .output()
            .unwrap();
        assert!(matches!(check.status.code(), Some(0 | 1)), "{check:?}");
        let mut disk = Disk(File::open(&image).unwrap());
        // Exercise the root mount's bounded LRU across all ext4 block sizes.
        let mut fs = Ext4Fs::mount_cached(&mut disk, 5).unwrap();
        assert_eq!(fs.superblock().block_size, size);
        let stats = fs.statfs();
        assert_eq!(stats.block_size, size);
        assert_eq!(stats.blocks * u64::from(size), 32 * 1024 * 1024);
        let dump = Command::new("dumpe2fs")
            .env("LC_ALL", "C")
            .arg("-h")
            .arg(&image)
            .output()
            .unwrap();
        assert!(dump.status.success());
        let header = String::from_utf8(dump.stdout).unwrap();
        let free = header
            .lines()
            .find_map(|s| s.strip_prefix("Free blocks:"))
            .unwrap();
        assert_eq!(stats.free_blocks, free.trim().parse::<u64>().unwrap());
        let file = fs.resolve_path("/absolute/relative").unwrap();
        assert_eq!(file.modified_ns, mtime.as_nanos() as u64);
        assert_eq!(fs.inode(file.number).unwrap().modified_ns, file.modified_ns);
        let many = fs.lookup(ROOT_INODE, "many").unwrap();
        let mut names = Vec::new();
        fs.read_dir(many.number, |entry| {
            names.push(entry.name.to_vec());
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
        assert_eq!(names.len(), 322);
        assert!(names.iter().any(|name| name == b"item-319"));
        let mut cookie = 0;
        for expected in &names {
            let next = fs
                .read_dir_from(many.number, cookie, |entry, next| {
                    assert_eq!(entry.name, expected);
                    ControlFlow::Break(next)
                })
                .unwrap()
                .unwrap();
            assert!(next > cookie);
            cookie = next;
        }
        assert_eq!(
            fs.read_dir_from(many.number, cookie, |_, _| ControlFlow::Break(())),
            Ok(None)
        );
        let mut out = vec![0; expected.len()];
        assert_eq!(fs.read_file("/many/item-319", 0, &mut out), Ok(3));
        assert_eq!(&out[..3], b"319");
        assert_eq!(fs.read_file("/empty", 0, &mut out), Ok(0));
        assert_eq!(fs.read_file("/sparse", 0, &mut out), Ok(expected.len()));
        assert_eq!(out, expected);
        assert_eq!(
            fs.read_file("/absolute/relative", 0, &mut out),
            Ok(data.len())
        );
        assert_eq!(&out[..data.len()], data);
        let start = size as usize - 3;
        assert_eq!(
            fs.read_file("/long", start as u64, &mut out),
            Ok(data.len() - start)
        );
        assert_eq!(&out[..data.len() - start], &data[start..]);
        assert_eq!(fs.resolve_path("/many/missing"), Err(Ext4Error::NotFound));
    }
}
