use super::*;

#[test]
fn validates_every_resident_leaf_including_remote_branches() {
    let mut table = user_tables();
    table
        .map(0x4000, 0x1000_0000, 4096, MapFlags::USER_RX)
        .unwrap();
    table
        .map(0x7fff_ffff_f000, 0x2000_0000, 4096, MapFlags::USER_RW)
        .unwrap();
    let mut found = Vec::new();
    table
        .validate_user_pages(|va, pa| {
            found.push((va, pa));
            true
        })
        .unwrap();
    assert_eq!(
        found,
        [(0x4000, 0x1000_0000), (0x7fff_ffff_f000, 0x2000_0000)]
    );
    assert_eq!(
        table.validate_user_pages(|va, _| va == 0x4000),
        Err(UserRunError::InvalidBacking)
    );
    table.unmap(0x4000, 4096).unwrap();
    assert_eq!(
        table.validate_user_pages(|_, _| false),
        Err(UserRunError::InvalidBacking)
    );
    table.unmap(0x7fff_ffff_f000, 4096).unwrap();
    table
        .validate_user_pages(|_, _| panic!("empty root has no leaves"))
        .unwrap();
}

#[test]
fn rejects_foreign_roots_children_cycles_and_noncanonical_descriptors() {
    let mut table = user_tables();
    table
        .map(0x4000, 0x1000_0000, 4096, MapFlags::USER_RO)
        .unwrap();
    let root = table.root();
    let saved = table.memory().read(root, 0);
    for corrupt in [0xdead_0003, root | 3, saved | (1 << 59), 2] {
        table.memory_mut().write(root, 0, corrupt);
        let result = table.validate_user_pages(|_, _| true);
        table.memory_mut().write(root, 0, saved);
        assert_eq!(result, Err(UserRunError::Table(MapError::CorruptTable)));
    }
    let removed = table.memory_mut().pages.remove(&root).unwrap();
    let result = table.validate_user_pages(|_, _| true);
    table.memory_mut().pages.insert(root, removed);
    assert_eq!(result, Err(UserRunError::Table(MapError::CorruptTable)));
    let mut leaf = root;
    for _ in 0..3 {
        leaf = table.memory().read(leaf, 0) & 0x0000_ffff_ffff_f000;
    }
    let saved = table.memory().read(leaf, 4);
    for corrupt in [
        saved | (1 << 52),
        saved & !(1 << 6),
        saved & !(1 << 10),
        saved | (7 << 2),
        saved & !1,
    ] {
        table.memory_mut().write(leaf, 4, corrupt);
        let result = table.validate_user_pages(|_, _| true);
        table.memory_mut().write(leaf, 4, saved);
        assert_eq!(result, Err(UserRunError::Table(MapError::CorruptTable)));
    }
}

#[test]
fn driver_authorization_never_substitutes_for_ram_ownership() {
    let mut table = user_tables();
    let flags = MapFlags {
        memory: MemoryType::Device,
        ..MapFlags::USER_RW
    };
    table.map(0x4000, 0x0a00_0000, 4096, flags).unwrap();
    let grant = |va, pa| va == 0x4000 && pa == 0x0a00_0000;
    table.validate_driver_pages(|_, _| false, grant).unwrap();
    assert!(
        table
            .validate_driver_pages(|_, _| true, |_, _| false)
            .is_err()
    );
    table
        .map(0x5000, 0x4000_0000, 4096, MapFlags::USER_RW)
        .unwrap();
    assert_eq!(
        table.validate_driver_pages(|_, _| false, |_, _| true),
        Err(UserRunError::InvalidBacking)
    );
    table
        .validate_driver_pages(|va, pa| va == 0x5000 && pa == 0x4000_0000, grant)
        .unwrap();
}

#[test]
fn rejects_device_uncached_blocks_and_kernel_tables() {
    for flags in [
        MapFlags {
            memory: MemoryType::Device,
            ..MapFlags::USER_RW
        },
        MapFlags {
            memory: MemoryType::Uncached,
            ..MapFlags::USER_RW
        },
    ] {
        let mut table = user_tables();
        table.map(0x4000, 0x1000_0000, 4096, flags).unwrap();
        assert_eq!(
            table.validate_user_pages(|_, _| true),
            Err(UserRunError::Table(MapError::CorruptTable))
        );
    }
    let mut table = user_tables();
    table
        .map(0x2000_0000, 0x4000_0000, 1 << 21, MapFlags::USER_RW)
        .unwrap();
    assert_eq!(
        table.validate_user_pages(|_, _| true),
        Err(UserRunError::Table(MapError::CorruptTable))
    );
    assert_eq!(
        tables().validate_user_pages(|_, _| true),
        Err(UserRunError::Table(MapError::InvalidFlags))
    );
}
