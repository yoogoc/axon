extern crate alloc;

#[path = "../src/directory_cursor.rs"]
mod directory_cursor;

#[test]
fn directory_cursor_accepts_fragmented_slots_but_rejects_replays() {
    use directory_cursor::{DirectoryCursor, PAGE_LIMIT};
    let entry = |next_cookie| root_stream::root::Entry {
        name: format!("file-{next_cookie}"),
        inode: 1,
        next_cookie,
    };
    let mut cursor = DirectoryCursor::default();
    assert_eq!(cursor.cookie(), 0);
    cursor.advance(&[entry(90), entry(25)]).unwrap();
    assert_eq!(cursor.cookie(), 25);
    cursor.advance(&[entry(31)]).unwrap();
    assert!(cursor.advance(&[entry(90)]).is_err());
    for invalid in [
        vec![entry(0)],
        vec![entry(12), entry(12)],
        (1..=u64::from(PAGE_LIMIT) + 1).map(entry).collect(),
    ] {
        assert!(DirectoryCursor::default().advance(&invalid).is_err());
    }
}

#[allow(dead_code)]
#[path = "../src/files.rs"]
mod files;

#[path = "../src/root_backend.rs"]
mod root_backend;
#[allow(dead_code)]
#[path = "../src/root_stream.rs"]
mod root_stream;

use axon_vfsd::{BlockDevice, BlockError, FilesystemProvider};
use root_stream::root::{ReaddirRequest, RootError};
use std::cell::RefCell;

struct Image<'a> {
    bytes: Vec<u8>,
    reads: &'a RefCell<Vec<u64>>,
}

impl BlockDevice for Image<'_> {
    fn sector_count(&self) -> u64 {
        (self.bytes.len() / 512) as u64
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        assert!(out.len() <= 4096);
        self.reads.borrow_mut().push(sector);
        let start = sector as usize * 512;
        out.copy_from_slice(&self.bytes[start..start + out.len()]);
        Ok(())
    }
}

fn mount(reads: &RefCell<Vec<u64>>) -> FilesystemProvider<Image<'_>> {
    let mut bytes = vec![0; 4120 * 512];
    for (field, value) in [(11, 512u16), (14, 1), (17, 16), (19, 4120), (22, 32)] {
        bytes[field..field + 2].copy_from_slice(&value.to_le_bytes());
    }
    bytes[13] = 1;
    bytes[16] = 1;
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    for (index, value) in [0xfff8u16, 0xffff, 4, 0xffff, 0xffff].iter().enumerate() {
        let start = 512 + index * 2;
        bytes[start..start + 2].copy_from_slice(&value.to_le_bytes());
    }
    let root = 33 * 512;
    bytes[root + 32] = 0xe5;
    for (start, name, kind, cluster, size) in [
        (root, b"ETC        ", 0x10, 3u16, 0u32),
        (root + 64, b"EMPTY   TXT", 0x20, 0, 0),
        (35 * 512, b"MOTD       ", 0x20, 2, 513),
    ] {
        bytes[start..start + 11].copy_from_slice(name);
        bytes[start + 11] = kind;
        bytes[start + 26..start + 28].copy_from_slice(&cluster.to_le_bytes());
        bytes[start + 28..start + 32].copy_from_slice(&size.to_le_bytes());
    }
    bytes[35 * 512 - 1] = b'A';
    bytes[36 * 512] = b'B';
    FilesystemProvider::mount_cached(Image { bytes, reads }, 4).unwrap()
}

#[test]
fn fat_root_switches_namespace_and_serves_resolved_file_ids() {
    use axon_vfsd::mounts::{MountConfig, MountPlan, MountSpec};
    use axon_vfsd::{FilesystemKind, ReadOnlyFilesystem};
    use core::ops::ControlFlow;
    let reads = RefCell::default();
    let plan = MountPlan::try_from(&MountConfig {
        mounts: vec![MountSpec {
            path: "/".into(),
            fs: "fat16".into(),
            dev: Some("dev.blk.0".into()),
            read_only: true,
        }],
    })
    .unwrap();
    assert!(plan.validate_device_kind(FilesystemKind::Ext4).is_err());
    let mut server = files::EarlyRoot::new(b"boot")
        .unwrap()
        .switch(mount(&reads), plan)
        .unwrap();
    let mut listing = String::new();
    server.command("mount", "", &mut listing).unwrap();
    assert_eq!(listing, "dev.blk.0 on / type fat16 (ro)\r\n");
    let namespace = server.namespace.clone();
    let (file, path) = server.open_regular(&namespace, "/etc/motd").unwrap();
    assert_eq!(path, "/etc/motd");
    assert_eq!((file.number, file.size), (35 * 16, 513));
    assert!(file.is_file());
    reads.borrow_mut().clear();
    assert_eq!(
        server.open_regular(&namespace, "/ETC/MOTD"),
        Ok((file, "/ETC/MOTD".into()))
    );
    assert!(reads.borrow().is_empty());
    let mut out = [0; 2];
    assert_eq!(server.read_root_file("/etc/motd", 511, &mut out), Ok(2));
    assert_eq!(&out, b"AB");
    let mut slots = Vec::new();
    server
        .root
        .read_dir_from(0, 33 * 16, |entry, next| {
            slots.push((entry.inode, next));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(slots, [(33 * 16 + 2, 33 * 16 + 2)]);
    reads.borrow_mut().clear();
    let stats = server.root.statfs().unwrap();
    assert_eq!((stats.blocks, stats.free_blocks), (4086, 4083));
    assert_eq!(*reads.borrow(), [1, 9]);
    reads.borrow_mut().clear();
    server
        .root
        .read_dir_from(0, 33 * 16, |_, _| ControlFlow::Continue(()))
        .unwrap();
    assert!(reads.borrow().is_empty());
}

#[test]
fn stream_reads_fragmented_file_without_rewalking_directories() {
    let reads = RefCell::default();
    let mut fs = mount(&reads);
    let file = root_backend::open(&mut fs, "/etc/motd").unwrap();
    reads.borrow_mut().clear();
    let mut out = [0; 3];
    assert_eq!(root_backend::read(&mut fs, &file, 511, &mut out), Ok(2));
    assert_eq!(&out, b"AB\0");
    assert_eq!(root_backend::read(&mut fs, &file, 513, &mut out), Ok(0));
    assert_eq!(*reads.borrow(), [34, 1, 36]);
    assert_eq!(
        root_backend::read_path(&mut fs, "/EMPTY.TXT", 0, &mut out),
        Ok(0)
    );
    assert!(matches!(
        root_backend::open(&mut fs, "/etc"),
        Err(RootError::NotFile)
    ));
    assert!(matches!(
        root_backend::open(&mut fs, "/../etc"),
        Err(RootError::InvalidPath)
    ));
}

#[test]
fn pages_resume_at_visible_slots_in_the_same_directory_only() {
    let reads = RefCell::default();
    let mut fs = mount(&reads);
    let mut page = |path: &str, cookie| {
        root_backend::list(
            &mut fs,
            ReaddirRequest {
                path: path.into(),
                cookie,
                limit: 1,
            },
        )
    };
    let first = page("/", 0).unwrap();
    assert_eq!(first[0].name, "ETC");
    let second = page("/", first[0].next_cookie).unwrap();
    assert_eq!(second[0].name, "EMPTY.TXT");
    assert_eq!(second[0].inode, 33 * 16 + 2);
    assert!(page("/", second[0].next_cookie).unwrap().is_empty());
    assert_eq!(page("/etc", 0).unwrap()[0].name, "MOTD");
    assert_eq!(
        page("/etc", first[0].next_cookie),
        Err(RootError::InvalidRange)
    );
    assert_eq!(page("/", 33 * 16 + 1), Err(RootError::InvalidRange));
    assert_eq!(page("/EMPTY.TXT", 0), Err(RootError::NotDirectory));
}
