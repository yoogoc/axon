use crate::{BlockDevice, BlockError, Ext4Error as Error, Ext4Fs, ROOT_INODE};
use alloc::{vec, vec::Vec};

const B: usize = 1024;
const TABLE: usize = 4 * B;
const ROOT: usize = TABLE + 128;
const FILE: usize = TABLE + 11 * 128;

fn put16(bytes: &mut [u8], pos: usize, val: u16) {
    bytes[pos..pos + 2].copy_from_slice(&val.to_le_bytes());
}

fn put32(bytes: &mut [u8], pos: usize, val: u32) {
    bytes[pos..pos + 4].copy_from_slice(&val.to_le_bytes());
}

fn image() -> Vec<u8> {
    let mut disk = vec![0; 32 * B];
    let sb = &mut disk[B..2 * B];
    put32(sb, 0, 16);
    put32(sb, 4, 32);
    put32(sb, 20, 1);
    put32(sb, 32, 32);
    put32(sb, 40, 16);
    put16(sb, 56, 0xef53);
    put16(sb, 58, 1);
    put16(sb, 88, 128);
    put32(sb, 96, 0x42);
    put32(&mut disk, 2 * B + 8, 4);
    for (pos, mode) in [(ROOT, 0x41ed), (FILE, 0x81a4)] {
        put16(&mut disk, pos, mode);
        put16(&mut disk, pos + 26, 1);
        put32(&mut disk, pos + 32, 0x80000);
        put16(&mut disk, pos + 40, 0xf30a);
        put16(&mut disk, pos + 44, 4);
    }
    disk
}

#[test]
fn mounts_and_checks_inode_numbers_and_high_sizes() {
    let mut disk = image();
    put32(&mut disk, FILE + 108, 1);
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    assert_eq!(fs.superblock().block_size, B as u32);
    assert!(fs.inode(ROOT_INODE).unwrap().is_dir());
    assert_eq!(fs.inode(12).unwrap().size, 1 << 32);
    for n in [0, 1, 16, 17, u32::MAX] {
        assert_eq!(fs.inode(n), Err(Error::InvalidInode));
    }
}

#[test]
fn rejects_truncation_bad_geometry_and_dirty_or_unsupported_disks() {
    for end in [0, 2047, 32 * B - 1] {
        assert_eq!(
            Ext4Fs::mount(&image()[..end]).err(),
            Some(Error::InvalidSuperblock)
        );
    }
    for (off, val, err) in [
        (56, 0, Error::InvalidSuperblock),
        (24, u32::MAX, Error::UnsupportedFeature),
        (32, 0, Error::InvalidSuperblock),
        (40, 0, Error::InvalidSuperblock),
        (88, 64, Error::InvalidSuperblock),
        (96, 0x46, Error::NeedsRecovery),
        (96, 0x52, Error::UnsupportedFeature),
        (96, 0xc2, Error::InvalidSuperblock),
        (100, 0x200, Error::UnsupportedFeature),
        (B + 8, 31, Error::InvalidInode),
    ] {
        let mut disk = image();
        put32(&mut disk, B + off, val);
        assert_eq!(
            Ext4Fs::mount(disk.as_slice()).err(),
            Some(err),
            "offset {off}"
        );
    }
}

#[test]
fn propagates_device_failure() {
    struct Broken;
    impl BlockDevice for Broken {
        fn sector_count(&self) -> u64 {
            64
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            assert_eq!((sector, out.len()), (2, B));
            Err(BlockError::Io)
        }
    }
    assert_eq!(
        Ext4Fs::mount(Broken).err(),
        Some(Error::Device(BlockError::Io))
    );
}
