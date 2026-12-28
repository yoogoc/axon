extern crate alloc;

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
