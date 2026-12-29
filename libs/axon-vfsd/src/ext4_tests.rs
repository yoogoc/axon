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
    put32(&mut disk, ROOT + 4, B as u32);
    put16(&mut disk, ROOT + 42, 1);
    extent(&mut disk, ROOT + 52, 0, 1, 6);
    disk
}

#[test]
fn statfs_validates_free_counts_and_decodes_64_bit_totals() {
    let mut disk = image();
    put32(&mut disk, B + 12, 21);
    put32(&mut disk, B + 344, 1); // ignored unless 64BIT is enabled
    let fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    assert_eq!(
        fs.statfs(),
        crate::Ext4StatFs {
            block_size: 1024,
            blocks: 32,
            free_blocks: 21
        }
    );
    put32(&mut disk, B + 12, 33);
    assert_eq!(
        Ext4Fs::mount(disk.as_slice()).err(),
        Some(Error::InvalidSuperblock)
    );

    // Only the first group is read during mount; emulate a large sparse device.
    struct Large<'a>(&'a [u8]);
    impl BlockDevice for Large<'_> {
        fn sector_count(&self) -> u64 {
            (1 << 33) + 64
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.0.read_sectors(sector, out)
        }
    }
    put32(&mut disk, B + 96, 0xc2);
    put16(&mut disk, B + 254, 64);
    put32(&mut disk, B + 336, 1);
    put32(&mut disk, B + 32, 8192);
    put32(&mut disk, B, ((1 << 19) + 1) * 16);
    assert_eq!(
        Ext4Fs::mount(Large(&disk)).err(),
        Some(Error::InvalidSuperblock)
    );
    put32(&mut disk, B + 12, 21);
    let stats = Ext4Fs::mount(Large(&disk)).unwrap().statfs();
    assert_eq!(stats.blocks, (1 << 32) + 32);
    assert_eq!(stats.free_blocks, (1 << 32) + 21);
}

fn extent(disk: &mut [u8], pos: usize, logical: u32, length: u16, physical: u32) {
    put32(disk, pos, logical);
    put16(disk, pos + 4, length);
    put32(disk, pos + 8, physical);
}

fn dirent(disk: &mut [u8], pos: usize, inode: u32, len: usize, name: &[u8]) {
    put32(disk, pos, inode);
    put16(disk, pos + 4, len as u16);
    disk[pos + 6] = name.len() as u8;
    disk[pos + 8..pos + 8 + name.len()].copy_from_slice(name);
}

fn directory() -> Vec<u8> {
    let mut disk = image();
    put32(&mut disk, ROOT + 4, 2 * B as u32);
    extent(&mut disk, ROOT + 52, 0, 2, 6);
    dirent(&mut disk, 6 * B, ROOT_INODE, 12, b".");
    dirent(&mut disk, 6 * B + 12, ROOT_INODE, B - 12, b"..");
    dirent(&mut disk, 7 * B, 0, 16, b"deleted");
    dirent(&mut disk, 7 * B + 16, 12, 12, b"\xff");
    dirent(&mut disk, 7 * B + 28, 12, B - 40, b"file");
    dirent(&mut disk, 8 * B - 12, 0, 12, b"");
    disk[8 * B - 5] = 0xde;
    disk
}

#[test]
fn namespace_follows_disk_links_from_the_realm_root_and_keeps_raw_names() {
    use crate::{Mount, Namespace, NodeKind, PathSource, Tree};

    let mut disk = directory();
    dirent(&mut disk, 7 * B, 13, 16, b"link");
    let link = FILE + 128;
    put16(&mut disk, link, 0xa1ff);
    put16(&mut disk, link + 26, 1);
    put32(&mut disk, link + 4, 5);
    disk[link + 40..link + 45].copy_from_slice(b"/file");
    let mut ext4 = Ext4Fs::mount(disk.as_slice()).unwrap();
    let mut tree = Tree::new();
    let r = tree.root().id;
    let file = tree.create(r, "file", NodeKind::File).unwrap();
    tree.symlink(r, "in", "disk").unwrap();
    let mut ns = Namespace::new();
    ns.mount(Mount {
        path: "/",
        filesystem: "mem",
        read_only: false,
    })
    .unwrap();
    ns.mount(Mount {
        path: "/disk",
        filesystem: "ext4",
        read_only: true,
    })
    .unwrap();
    let sources: &mut [(&str, &mut dyn PathSource)] =
        &mut [("mem", &mut tree), ("ext4", &mut ext4)];
    let raw = ns.resolve_path(b"/in/\xff", sources).unwrap();
    assert_eq!(raw.local_path, b"/\xff");
    assert_eq!(raw.id, 12);
    assert!(raw.mount.read_only);
    let back = ns.resolve_path("/in/link", sources).unwrap();
    assert_eq!(back.id, file.id);
    assert_eq!(back.mount.filesystem, "mem");
    assert!(!back.mount.read_only);
}

// Exercise the actual freestanding server adapter with the same in-memory disk.
#[path = "../../../user/src/files.rs"]
mod files;
use crate::{FilesystemKind, FilesystemProvider};

fn mounts(read_only: bool) -> crate::mounts::MountPlan {
    use crate::mounts::{MountConfig, MountPlan, MountSpec};
    MountPlan::try_from(&MountConfig {
        mounts: alloc::vec![
            MountSpec {
                path: "/".into(),
                fs: "ext4".into(),
                dev: Some("dev.blk.0".into()),
                read_only: true
            },
            MountSpec {
                path: "/tmp".into(),
                fs: "tmpfs".into(),
                dev: None,
                read_only
            },
        ],
    })
    .unwrap()
}

#[test]
fn early_profile_is_private_and_does_not_follow_the_root_switch() {
    assert!(matches!(
        files::EarlyRoot::new(&[0; 4097]),
        Err(crate::TmpfsError::Full)
    ));
    let mut early = files::EarlyRoot::new(b"profile=minimal\n").unwrap();
    assert_eq!(early.read("/./profile"), Ok(b"profile=minimal\n".to_vec()));
    assert!(early.read("/profile/..").is_err());
    assert!(files::mount_root(&[][..], FilesystemKind::Ext4).is_err());
    assert_eq!(early.read("/profile").unwrap(), b"profile=minimal\n");
    let disk = directory();
    let mut fs = early
        .switch(
            files::mount_root(disk.as_slice(), FilesystemKind::Ext4).unwrap(),
            mounts(true),
        )
        .unwrap();
    assert!(fs.namespace.resolve("/tmp").unwrap().read_only);
    assert!(fs.tmp.is_empty());
    for path in ["/profile", "/tmp/profile"] {
        assert_eq!(
            fs.read_file(path, 0, &mut [0; 16]),
            Err(crate::ResolveError::NotFound)
        );
    }
    let (inode, path) = fs
        .open_regular(&fs.namespace.clone(), "/tmp/../file")
        .unwrap();
    assert_eq!((inode.number, path.as_str()), (12, "/file"));
}

#[test]
fn server_root_reuses_metadata_and_file_blocks() {
    struct Disk<'a> {
        bytes: &'a [u8],
        reads: Vec<u64>,
    }
    impl BlockDevice for Disk<'_> {
        fn sector_count(&self) -> u64 {
            self.bytes.sector_count()
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.reads.push(sector);
            self.bytes.read_sectors(sector, out)
        }
    }

    let mut bytes = image();
    dirent(&mut bytes, 6 * B, 12, B, b"file");
    put32(&mut bytes, FILE + 4, 3);
    put16(&mut bytes, FILE + 42, 1);
    extent(&mut bytes, FILE + 52, 0, 1, 9);
    bytes[9 * B..9 * B + 3].copy_from_slice(b"abc");
    let disk = Disk {
        bytes: &bytes,
        reads: Vec::new(),
    };
    let mut root = files::mount_root(disk, FilesystemKind::Ext4).unwrap();
    // Match the boot-time verification followed by reads via the server adapter.
    let mut out = [0; 3];
    assert_eq!(
        crate::ReadOnlyFilesystem::read_file_at(&mut root, "/file", 0, &mut out),
        Ok(3)
    );
    let mut server = files::EarlyRoot::new(b"boot")
        .unwrap()
        .switch(root, mounts(false))
        .unwrap();
    for _ in 0..2 {
        out.fill(0);
        assert_eq!(server.read_file("/file", 0, &mut out), Ok(3));
        assert_eq!(&out, b"abc");
    }
    // Superblock, descriptor, root inode, directory, file inode, data: once each.
    let FilesystemProvider::Ext4(root) = server.root else {
        panic!("wrong backend");
    };
    assert_eq!(root.into_device().reads, [2, 4, 8, 12, 10, 18]);
}

#[test]
fn dentries_are_per_mount_raw_parent_scoped_and_lru_bounded() {
    use crate::DentryStats;
    let disk = directory();
    let mut fs = Ext4Fs::mount_cached(disk.as_slice(), 1).unwrap();
    let mut other = image();
    dirent(&mut other, 6 * B, 12, B, b"other");
    let mut second = Ext4Fs::mount_cached(other.as_slice(), 1).unwrap();
    let file = fs.lookup(ROOT_INODE, b"file").unwrap();
    assert_eq!(second.lookup(ROOT_INODE, b"file"), Err(Error::NotFound));
    assert_eq!(fs.lookup(file.number, b"file"), Err(Error::NotDirectory));
    assert_eq!(fs.lookup(ROOT_INODE, b"\xff"), Ok(file));
    for n in 1..=6 {
        assert_eq!(fs.lookup(ROOT_INODE, [n; 255]), Err(Error::NotFound));
    }
    assert_eq!(fs.dentry_stats(), DentryStats::default());
    assert_eq!(fs.lookup(ROOT_INODE, b"file"), Ok(file));
    assert_eq!(fs.lookup(ROOT_INODE, [1; 255]), Err(Error::NotFound));
    assert_eq!(fs.lookup(ROOT_INODE, [7; 255]), Err(Error::NotFound));
    assert_eq!(fs.lookup(ROOT_INODE, b"\xff"), Ok(file)); // evicted before file
    assert_eq!(fs.lookup(ROOT_INODE, b"file"), Ok(file));
    assert_eq!(
        fs.dentry_stats(),
        DentryStats {
            hits: 2,
            negative_hits: 1,
            evictions: 2
        }
    );
    assert_eq!(second.dentry_stats(), DentryStats::default());
}

#[test]
fn dentry_cache_never_turns_a_failed_scan_into_a_negative_result() {
    struct FailOnce<'a>(&'a [u8], bool);
    impl BlockDevice for FailOnce<'_> {
        fn sector_count(&self) -> u64 {
            self.0.sector_count()
        }
        fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            if sector == 14 && !self.1 {
                self.1 = true;
                return Err(BlockError::Io);
            }
            self.0.read_sectors(sector, buf)
        }
    }
    let disk = directory();
    let mut fs = Ext4Fs::mount_cached(FailOnce(&disk, false), 1).unwrap();
    assert_eq!(
        fs.lookup(ROOT_INODE, "file"),
        Err(Error::Device(BlockError::Io))
    );
    assert_eq!(fs.lookup(ROOT_INODE, "file").unwrap().number, 12);
    assert_eq!(fs.dentry_stats(), crate::DentryStats::default());
    assert_eq!(fs.lookup(ROOT_INODE, "file").unwrap().number, 12);
    assert_eq!(fs.dentry_stats().hits, 1);
}

#[test]
fn server_reader_only_receives_resolved_root_inodes() {
    #[derive(Default)]
    struct Reads(Vec<(u32, u64, usize)>);
    impl<D: BlockDevice> files::FileReader<D> for Reads {
        fn read(
            &mut self,
            root: &mut FilesystemProvider<D>,
            number: u32,
            offset: u64,
            out: &mut [u8],
        ) -> Result<usize, crate::ResolveError> {
            self.0.push((number, offset, out.len()));
            root.read_at(number, offset, out)
        }
    }
    let mut disk = directory();
    dirent(&mut disk, 7 * B, 13, 16, b"jump");
    let link = FILE + 128;
    put16(&mut disk, link, 0xa1ff);
    put16(&mut disk, link + 26, 1);
    put32(&mut disk, link + 4, 9);
    disk[link + 40..link + 49].copy_from_slice(b"/tmp/file");
    let root = files::mount_root(disk.as_slice(), FilesystemKind::Ext4).unwrap();
    let mut server = files::EarlyRoot::new(b"boot")
        .unwrap()
        .switch(root, mounts(false))
        .unwrap();
    // Deliberately collide with the disk's /file inode.
    for id in 2..12 {
        server.tmp.create(&alloc::format!("f{id}"), &[]).unwrap();
    }
    assert_eq!(server.tmp.insert("file", 0o600, b"local"), Ok(12));
    alloc::sync::Arc::make_mut(&mut server.namespace)
        .mount(crate::Mount {
            path: "/alias",
            filesystem: files::TMP_DEVICE,
            read_only: true,
        })
        .unwrap();
    let mut server = server.with_reader(Reads::default());
    let mut buf = [0; 8];
    for path in ["/jump", "/tmp/file", "/alias/file", "/tmp/../alias/file"] {
        assert_eq!(server.read_file(path, 0, &mut buf), Ok(5));
        assert_eq!(&buf[..5], b"local");
        assert!(server.read_root_file(path, 0, &mut buf).is_err());
        assert!(
            server
                .open_regular(&server.namespace.clone(), path)
                .is_err()
        );
    }
    let mut out = alloc::string::String::new();
    server.command("mount", "", &mut out).unwrap();
    assert!(out.contains("tmpfs on /tmp type tmpfs (rw)\r\n"));
    out.clear();
    server.command("cd", "/tmp", &mut out).unwrap();
    server.command("cat", "-o 2 file", &mut out).unwrap();
    server.command("ls", ".", &mut out).unwrap();
    server.command("cd", "..", &mut out).unwrap();
    server.command("pwd", "", &mut out).unwrap();
    assert!(out.starts_with("cal\r\n"));
    assert!(out.ends_with("      12  file\r\n/\r\n"));
    assert!(server.read_file("file/../file", 0, &mut buf).is_err());
    assert!(server.read_file("missing", 0, &mut buf).is_err());
    assert!(server.open_regular(&server.namespace.clone(), "/").is_err());
    assert!(
        server
            .open_regular(&server.namespace.clone(), "file/../file")
            .is_err()
    );
    let (inode, path) = server
        .open_regular(&server.namespace.clone(), "/./file")
        .unwrap();
    assert_eq!((inode.number, path.as_str()), (12, "/file"));
    assert!(server.reader.0.is_empty());
    assert_eq!(server.read_file("/./file", u64::MAX, &mut buf), Ok(0));
    assert_eq!(server.reader.0, [(12, u64::MAX, 8)]);
}

#[test]
fn server_walks_links_and_bind_mounts_before_applying_dotdot() {
    use crate::{Mount, ResolveError};
    use alloc::string::String;

    let mut disk = directory();
    dirent(&mut disk, 7 * B, 13, 16, b"jump");
    let link = FILE + 128;
    let target = b"/outer/inner";
    put16(&mut disk, link, 0xa1ff);
    put16(&mut disk, link + 26, 1);
    put32(&mut disk, link + 4, target.len() as u32);
    disk[link + 40..link + 40 + target.len()].copy_from_slice(target);
    put32(&mut disk, FILE + 4, 3);
    put16(&mut disk, FILE + 42, 1);
    extent(&mut disk, FILE + 52, 0, 1, 9);
    disk[9 * B..9 * B + 3].copy_from_slice(b"abc");
    put32(&mut disk, 7 * B + 16, 0);
    let mut files = files::EarlyRoot::new(b"boot")
        .unwrap()
        .switch(
            files::mount_root(disk.as_slice(), FilesystemKind::Ext4).unwrap(),
            mounts(false),
        )
        .unwrap();
    let mut out = String::new();
    files.command("mount", "", &mut out).unwrap();
    assert_eq!(
        out,
        "dev.blk.0 on / type ext4 (ro)\r\ntmpfs on /tmp type tmpfs (rw)\r\n"
    );
    // Cover /file, but not /outer/file. Lexical cancellation of jump/.. or
    // dropping the visible mount prefix from cwd would select the wrong node.
    for path in ["/outer", "/outer/inner", "/file"] {
        alloc::sync::Arc::make_mut(&mut files.namespace)
            .mount(Mount {
                path,
                filesystem: "dev.blk.0",
                read_only: true,
            })
            .unwrap();
    }
    out.clear();
    files.command("cat", "/jump/../file", &mut out).unwrap();
    files.command("cd", "jump", &mut out).unwrap();
    files.command("pwd", "", &mut out).unwrap();
    files.command("cd", "..", &mut out).unwrap();
    files.command("pwd", "", &mut out).unwrap();
    assert_eq!(out, "abc\r\n/outer/inner\r\n/outer\r\n");
    let mut buf = [0; 2];
    assert_eq!(files.read_file("./file", 1, &mut buf), Ok(2));
    assert_eq!(buf, *b"bc");
    out.clear();
    files.command("cat", "-o 1 ./file", &mut out).unwrap();
    files.command("cat", "-o 3 file", &mut out).unwrap();
    files
        .command("cat", "-o 18446744073709551615 file", &mut out)
        .unwrap();
    assert_eq!(out, "bc\r\n");
    for args in ["-o 1", "-o -1 file", "-o 18446744073709551616 file"] {
        out.clear();
        files.command("cat", args, &mut out).unwrap();
        assert_eq!(out, "cat: invalid arguments\r\n");
    }
    out.clear();
    files.command("ls", "", &mut out).unwrap();
    assert!(out.contains("12  file\r\n"));
    for path in ["file/", "file/.", "file/../file"] {
        assert_eq!(
            files.read_file(path, 0, &mut buf),
            Err(ResolveError::NotDirectory)
        );
    }
    out.clear();
    files.command("cd", "missing/..", &mut out).unwrap();
    files.command("pwd", "", &mut out).unwrap();
    assert_eq!(out, "cd: missing/..: NotFound\r\n/outer\r\n");

    alloc::sync::Arc::make_mut(&mut files.namespace)
        .mount(Mount {
            path: "/outer/file",
            filesystem: "other",
            read_only: true,
        })
        .unwrap();
    assert_eq!(
        files.read_file("file", 0, &mut buf),
        Err(ResolveError::MissingSource)
    );
}

#[test]
fn resolves_absolute_paths_and_limits_links_and_components() {
    let mut disk = directory();
    dirent(&mut disk, 7 * B, 13, 16, b"link");
    let link = FILE + 128;
    put16(&mut disk, link, 0xa1ff);
    put16(&mut disk, link + 26, 1);
    put32(&mut disk, link + 4, 4);
    disk[link + 40..link + 44].copy_from_slice(b"file");
    put32(&mut disk, FILE + 4, 3);
    put16(&mut disk, FILE + 42, 1);
    extent(&mut disk, FILE + 52, 0, 1, 9);
    disk[9 * B..9 * B + 3].copy_from_slice(b"abc");
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    assert!(fs.resolve_path("/").unwrap().is_dir());
    assert!(fs.lookup(2, "link").unwrap().is_symlink());
    let mut out = [0; 4];
    assert_eq!(fs.read_file("/.././..//link", 1, &mut out), Ok(2));
    assert_eq!(out, *b"bc\0\0");
    assert_eq!(fs.resolve_path(b"/\xff").unwrap().number, 12);
    for path in ["", "relative", "/bad\0name"] {
        assert_eq!(fs.resolve_path(path), Err(Error::InvalidPath));
    }
    for path in ["/file/", "/file/..", "/link/."] {
        assert_eq!(fs.resolve_path(path), Err(Error::NotDirectory));
    }
    let mut long = [b'a'; 257];
    long[0] = b'/';
    assert_eq!(fs.resolve_path(long), Err(Error::InvalidPath));
    assert_eq!(fs.resolve_path([b'/'; 4097]), Err(Error::InvalidPath));
    disk[link + 40..link + 44].copy_from_slice(b"link");
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    assert_eq!(fs.resolve_path("/link"), Err(Error::TooManySymlinks));
}

#[test]
fn generic_provider_reads_ext4_files_and_directory_stats() {
    let mut disk = directory();
    put32(&mut disk, FILE + 4, 3);
    put16(&mut disk, FILE + 42, 1);
    extent(&mut disk, FILE + 52, 0, 1, 9);
    disk[9 * B..9 * B + 3].copy_from_slice(b"abc");
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    let mut bytes = [0; 3];
    assert_eq!(fs.read_file("/file", 0, &mut bytes).unwrap(), 3);
    assert_eq!(bytes, *b"abc");
    let mut bounded = [0; 2];
    assert_eq!(
        <Ext4Fs<&[u8]> as crate::ReadOnlyFilesystem>::read_file_at(
            &mut fs,
            "/file",
            1,
            &mut bounded
        ),
        Ok(2)
    );
    assert_eq!(bounded, *b"bc");
    let entries = <Ext4Fs<&[u8]> as crate::ReadOnlyFilesystem>::read_dir(&mut fs, "/").unwrap();
    assert!(entries.iter().any(|entry| entry.name == "file"));
    assert!(fs.statfs().blocks > 0);
}

#[test]
fn looks_up_raw_names_and_lists_only_live_entries_across_blocks() {
    let disk = directory();
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    let mut names = Vec::new();
    fs.read_dir(ROOT_INODE, |e| {
        names.push(e.name.to_vec());
        core::ops::ControlFlow::<()>::Continue(())
    })
    .unwrap();
    assert_eq!(names, [b".".as_slice(), b"..", b"\xff", b"file"]);
    assert_eq!(fs.lookup(ROOT_INODE, b"\xff").unwrap().number, 12);
    assert_eq!(fs.lookup(ROOT_INODE, "deleted"), Err(Error::NotFound));
    assert_eq!(fs.lookup(ROOT_INODE, "a/b"), Err(Error::InvalidPath));
    assert_eq!(fs.lookup(12, "file"), Err(Error::NotDirectory));
}

#[test]
fn cached_provider_preserves_inode_reads_and_directory_offsets() {
    use crate::{FilesystemProvider, ReadOnlyFilesystem};
    use core::ops::ControlFlow;

    let mut disk = directory();
    put32(&mut disk, FILE + 4, 3);
    put16(&mut disk, FILE + 42, 1);
    extent(&mut disk, FILE + 52, 0, 1, 9);
    disk[9 * B..9 * B + 3].copy_from_slice(b"abc");
    let mut provider = FilesystemProvider::mount_cached(disk.as_slice(), 4).unwrap();
    let mut out = [0; 2];
    assert_eq!(provider.read_file_at("/file", 1, &mut out), Ok(2));
    assert_eq!(&out, b"bc");
    let FilesystemProvider::Ext4(mut fs) = provider else {
        panic!("wrong backend");
    };
    let inode = fs.lookup(ROOT_INODE, "file").unwrap();
    assert_eq!(fs.dentry_stats().hits, 1);
    assert_eq!(fs.read_at(inode.number, 0, &mut out), Ok(2));
    assert_eq!(&out, b"ab");
    assert_eq!(
        fs.read_dir_from(ROOT_INODE, B as u64 + 28, |entry, next| {
            ControlFlow::Break((entry.inode, next))
        }),
        Ok(Some((inode.number, 2 * B as u64 - 12)))
    );
}

#[test]
fn directory_cookies_resume_across_blocks_and_reject_interior_positions() {
    use core::ops::ControlFlow;
    let disk = directory();
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    let mut first = |cookie| {
        fs.read_dir_from(ROOT_INODE, cookie, |entry, next| {
            ControlFlow::Break((entry.name.to_vec(), next))
        })
    };
    let block = B as u64;
    let end = 2 * block;
    let mut cookie = 0;
    for (name, next) in [
        (b".".as_slice(), 12),
        (b"..", block),
        (b"\xff", block + 28),
        (b"file", end - 12),
    ] {
        assert_eq!(first(cookie), Ok(Some((name.to_vec(), next))));
        cookie = next;
    }
    assert_eq!(first(cookie), Ok(None));
    assert_eq!(first(end), Ok(None));
    for invalid in [1, 4, 16, block + 8, block + 24, end - 8, end + 4, u64::MAX] {
        assert_eq!(first(invalid), Err(Error::InvalidPath));
    }
}

#[test]
fn rejects_bad_directory_records_instead_of_looping_or_crossing_blocks() {
    for (offset, val) in [(0, 17), (4, 0), (4, 4), (4, 11), (4, 1028), (6, 5), (8, 47)] {
        let mut disk = directory();
        put16(&mut disk, 6 * B + offset, val);
        let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
        assert_eq!(fs.lookup(ROOT_INODE, "file"), Err(Error::CorruptDirectory));
    }
}

#[test]
fn reads_indexed_extents_holes_unwritten_blocks_and_eof() {
    let mut disk = image();
    put32(&mut disk, FILE + 4, 3 * B as u32 + 2);
    put16(&mut disk, FILE + 42, 2);
    put16(&mut disk, FILE + 46, 1);
    for (index, block, key) in [(0, 7, 0), (1, 8, 2)] {
        let pos = FILE + 52 + index * 12;
        put32(&mut disk, pos, key);
        put32(&mut disk, pos + 4, block as u32);
        put16(&mut disk, block * B, 0xf30a);
        put16(&mut disk, block * B + 2, 1 + index as u16);
        put16(&mut disk, block * B + 4, 84);
    }
    extent(&mut disk, 7 * B + 12, 0, 1, 9);
    extent(&mut disk, 8 * B + 12, 2, 0x8001, 10);
    extent(&mut disk, 8 * B + 24, 3, 1, 11);
    disk[9 * B..12 * B].fill(42);
    let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
    let mut out = [9; 2 * B + 5];
    assert_eq!(fs.read_at(12, B as u64 - 1, &mut out), Ok(2 * B + 3));
    assert_eq!(out[0], 42);
    assert_eq!(&out[1..1 + 2 * B], &[0; 2 * B]);
    assert_eq!(&out[1 + 2 * B..], &[42, 42, 9, 9]);
    assert_eq!(fs.read_at(12, u64::MAX, &mut out), Ok(0));
    assert_eq!(fs.read_at(ROOT_INODE, 0, &mut out), Err(Error::NotFile));
}

#[test]
fn rejects_empty_external_leaves_and_overlapping_extents() {
    let mut disk = image();
    put32(&mut disk, FILE + 4, 1);
    put16(&mut disk, FILE + 42, 1);
    put16(&mut disk, FILE + 46, 1);
    put32(&mut disk, FILE + 56, 7);
    put16(&mut disk, 7 * B, 0xf30a);
    put16(&mut disk, 7 * B + 4, 84);
    for count in [0, 2] {
        put16(&mut disk, 7 * B + 2, count);
        extent(&mut disk, 7 * B + 12, 0, 2, 9);
        extent(&mut disk, 7 * B + 24, 1, 1, 11);
        let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
        assert_eq!(fs.read_at(12, 0, &mut [0]), Err(Error::CorruptExtent));
    }
}

#[test]
fn rejects_invalid_extent_headers_ranges_and_depth() {
    for (off, val) in [
        (0, 0),
        (2, 5),
        (4, 0),
        (6, 6),
        (6, 1),
        (16, 0),
        (18, 1),
        (20, 32),
    ] {
        let mut disk = image();
        put32(&mut disk, FILE + 4, 1);
        put16(&mut disk, FILE + 42, 1);
        extent(&mut disk, FILE + 52, 0, 1, 9);
        put16(&mut disk, FILE + 40 + off, val);
        let mut fs = Ext4Fs::mount(disk.as_slice()).unwrap();
        assert_eq!(fs.read_at(12, 0, &mut [0]), Err(Error::CorruptExtent));
    }
}

#[test]
fn mount_rejects_unusable_root_and_overflowing_64_bit_tables() {
    for (offset, val, error) in [
        (0, 0x81a4, Error::NotDirectory),
        (4, 0, Error::CorruptDirectory),
        (4, 1, Error::CorruptDirectory),
        (40, 0, Error::CorruptExtent),
        (42, 0, Error::CorruptDirectory),
    ] {
        let mut disk = image();
        put16(&mut disk, ROOT + offset, val);
        assert_eq!(Ext4Fs::mount(disk.as_slice()).err(), Some(error));
    }
    let mut disk = image();
    put32(&mut disk, B + 96, 0xc2);
    put16(&mut disk, B + 254, 64);
    put32(&mut disk, 2 * B + 8, u32::MAX);
    put32(&mut disk, 2 * B + 40, u32::MAX);
    assert_eq!(
        Ext4Fs::mount(disk.as_slice()).err(),
        Some(Error::InvalidInode)
    );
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
