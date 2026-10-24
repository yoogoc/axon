use axon_hal::{
    arm_page_table::{ArmPageTable, TableMemory},
    paging::*,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
#[path = "page_table/ownership.rs"]
mod ownership;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Allocate(u64),
    Retire(u64, TableKind),
    Invalidate,
    Free(u64),
}

#[derive(Default)]
struct Memory {
    pages: BTreeMap<u64, Box<[u64; 512]>>,
    next: u64,
    limit: usize,
    activated: Option<(u64, Asid, TableKind)>,
    events: Rc<RefCell<Vec<Event>>>,
    invalidations: RefCell<Vec<VRange>>,
    cached: RefCell<BTreeMap<u64, (u64, MapFlags)>>,
}
impl TableMemory for Memory {
    fn contains_table(&self, table: u64) -> bool {
        self.pages.contains_key(&table)
    }
    fn allocate(&mut self) -> Result<u64, MapError> {
        if self.pages.len() == self.limit {
            return Err(MapError::OutOfMemory);
        }
        self.next += 4096;
        self.pages.insert(self.next, Box::new([0; 512]));
        self.events.borrow_mut().push(Event::Allocate(self.next));
        Ok(self.next)
    }
    fn free(&mut self, table: u64) {
        assert!(self.pages.remove(&table).is_some());
        self.events.borrow_mut().push(Event::Free(table));
    }
    fn read(&self, table: u64, index: usize) -> u64 {
        self.pages[&table][index]
    }
    fn write(&mut self, table: u64, index: usize, value: u64) {
        self.pages.get_mut(&table).unwrap()[index] = value;
    }
    fn invalidate(&self, range: VRange, _: CpuSet) {
        self.events.borrow_mut().push(Event::Invalidate);
        self.cached
            .borrow_mut()
            .retain(|address, _| !range.contains(address));
        self.invalidations.borrow_mut().push(range);
    }
    fn retire(&mut self, root: u64, kind: TableKind) {
        self.events.borrow_mut().push(Event::Retire(root, kind));
    }
    unsafe fn activate(&mut self, root: u64, asid: Asid, kind: TableKind) {
        self.activated = Some((root, asid, kind));
    }
}
const VA: u64 = 0xffff_0000_4000_0000;
fn tables() -> ArmPageTable<Memory> {
    ArmPageTable::new_kernel(Memory {
        limit: 128,
        ..Memory::default()
    })
    .unwrap()
}
fn user_tables() -> ArmPageTable<Memory> {
    ArmPageTable::new_user(Memory {
        limit: 128,
        ..Memory::default()
    })
    .unwrap()
}
fn descriptor(pt: &ArmPageTable<Memory>, va: u64) -> u64 {
    let mut table = pt.root();
    for level in 0..4 {
        let entry = pt
            .memory()
            .read(table, ((va >> (39 - 9 * level)) & 511) as usize);
        assert_ne!(entry & 1, 0);
        if level == 3 || entry & 3 != 3 {
            return entry;
        }
        table = entry & 0x0000_ffff_ffff_f000;
    }
    unreachable!()
}

fn cached_translation(pt: &ArmPageTable<Memory>, va: u64) -> Option<(u64, MapFlags)> {
    assert_eq!(va & 4095, 0);
    if let Some(result) = pt.memory().cached.borrow().get(&va) {
        return Some(*result);
    }
    let result = pt.translate(va)?;
    pt.memory().cached.borrow_mut().insert(va, result);
    Some(result)
}

#[test]
fn whole_block_permission_changes_invalidate_cached_subpages_across_the_block() {
    for bytes in [1 << 21, 1 << 30] {
        let mut pt = user_tables();
        let base = 1 << 30;
        pt.map(base, 0, bytes, MapFlags::USER_RW).unwrap();
        let addresses = [base, base + bytes as u64 / 2, base + bytes as u64 - 4096];
        for address in addresses {
            assert_eq!(
                cached_translation(&pt, address).unwrap().1,
                MapFlags::USER_RW
            );
        }
        pt.protect(base, bytes, MapFlags::USER_RO).unwrap();
        for address in addresses {
            assert_eq!(
                cached_translation(&pt, address).unwrap().1,
                MapFlags::USER_RO
            );
        }
    }
}

#[test]
fn splitting_a_block_breaks_and_publishes_its_entire_descriptor_extent() {
    let mut pt = user_tables();
    let base = 1 << 30;
    pt.map(base, 0, 1 << 30, MapFlags::USER_RW).unwrap();
    pt.memory().invalidations.borrow_mut().clear();
    let page = base + (1 << 21) + 4096;
    pt.protect(page, 4096, MapFlags::USER_RO).unwrap();
    let ranges = pt.memory().invalidations.borrow();
    assert_eq!(
        &ranges[..2],
        &[base..base + (1 << 30), base..base + (1 << 30)]
    );
    assert_eq!(
        &ranges[2..4],
        &[
            base + (1 << 21)..base + (2 << 21),
            base + (1 << 21)..base + (2 << 21)
        ]
    );
    assert_eq!(&ranges[4..], &[page..page + 4096, page..page + 4096]);
}

#[test]
fn block_unmap_invalidates_remote_subpages_even_when_its_parent_table_stays_live() {
    let mut pt = user_tables();
    let base = 1 << 30;
    pt.map(base, 0, 2 << 30, MapFlags::USER_RW).unwrap();
    let tail = base + (1 << 30) - 4096;
    assert!(cached_translation(&pt, tail).is_some());
    pt.unmap(base, 1 << 30).unwrap();
    assert_eq!(cached_translation(&pt, tail), None);
    assert_eq!(
        pt.translate(base + (1 << 30)),
        Some((1 << 30, MapFlags::USER_RW))
    );
}

#[test]
fn large_blocks_translate_and_partial_protection_splits_them() {
    let mut pt = tables();
    pt.map(VA, 0x4000_0000, 1 << 30, MapFlags::KERNEL_RW)
        .unwrap();
    assert_eq!(pt.memory().pages.len(), 2);
    assert_eq!(pt.translate(VA & 0x0000_ffff_ffff_ffff), None);
    assert_eq!(
        pt.translate(VA + 0x123456),
        Some((0x40123456, MapFlags::KERNEL_RW))
    );
    pt.protect(VA + 4096, 4096, MapFlags::KERNEL_RO).unwrap();
    assert_eq!(pt.memory().pages.len(), 4);
    assert_eq!(
        pt.translate(VA + 4096),
        Some((0x40001000, MapFlags::KERNEL_RO))
    );
    assert_eq!(pt.translate(VA), Some((0x40000000, MapFlags::KERNEL_RW)));
    assert_eq!(
        pt.translate(VA + 8192),
        Some((0x40002000, MapFlags::KERNEL_RW))
    );
    pt.unmap(VA + 4096, 4096).unwrap();
    assert_eq!(pt.translate(VA + 4096), None);
    pt.map(VA + 4096, 0x12345000, 4096, MapFlags::KERNEL_RX)
        .unwrap();
    pt.unmap(VA, 1 << 30).unwrap();
    assert_eq!(pt.memory().pages.len(), 1);
}

#[test]
fn rejects_aliasing_ranges_invalid_flags_and_holes_atomically() {
    let mut pt = tables();
    pt.map(VA + 4096, 0x2000, 4096, MapFlags::DEVICE).unwrap();
    assert_eq!(
        pt.map(VA, 0, 8192, MapFlags::KERNEL_RW),
        Err(MapError::AlreadyMapped)
    );
    assert_eq!(pt.translate(VA), None);
    assert_eq!(pt.unmap(VA, 8192), Err(MapError::NotMapped));
    assert_eq!(pt.translate(VA + 4096), Some((0x2000, MapFlags::DEVICE)));
    assert_eq!(
        pt.map(
            VA,
            0,
            4096,
            MapFlags {
                executable: true,
                ..MapFlags::KERNEL_RW
            }
        ),
        Err(MapError::InvalidFlags)
    );
    assert_eq!(
        pt.map(VA + 1, 0, 4096, MapFlags::KERNEL_RW),
        Err(MapError::InvalidAddress)
    );
    assert_eq!(
        pt.map(0x1000000000000, 0, 4096, MapFlags::KERNEL_RW),
        Err(MapError::InvalidAddress)
    );
    assert_eq!(
        pt.map(VA, (1 << 48) - 4096, 8192, MapFlags::KERNEL_RW),
        Err(MapError::InvalidAddress)
    );
}

#[test]
fn allocation_failure_rolls_back_new_mappings_and_tables() {
    let mut pt = tables();
    pt.memory_mut().limit = 4;
    // Cross a 2 MiB boundary using 4 KiB pages, requiring a fifth table.
    assert_eq!(
        pt.map(VA + (1 << 21) - 4096, 0, 8192, MapFlags::KERNEL_RW),
        Err(MapError::OutOfMemory)
    );
    assert_eq!(pt.translate(VA + (1 << 21) - 4096), None);
    assert_eq!(pt.memory().pages.len(), 1);
}

#[test]
fn failed_split_keeps_old_permissions_and_mapping() {
    let mut pt = tables();
    pt.map(VA, 0, 1 << 30, MapFlags::KERNEL_RW).unwrap();
    pt.memory_mut().limit = 2;
    assert_eq!(
        pt.protect(VA + 4096, 4096, MapFlags::KERNEL_RO),
        Err(MapError::OutOfMemory)
    );
    assert_eq!(pt.translate(VA + 4096), Some((4096, MapFlags::KERNEL_RW)));
}

#[test]
fn user_roots_exclude_null_kernel_aliases_and_the_end_of_the_48_bit_range() {
    let mut pt = user_tables();
    assert_eq!(ArmPageTable::<Memory>::user_range(), 0x1000..1 << 48);
    for address in [0x1000, 1 << 47, (1 << 48) - 4096] {
        pt.map(address, 0x1234_5000, 4096, MapFlags::USER_RW)
            .unwrap();
        assert_eq!(
            pt.translate(address + 4095),
            Some((0x1234_5fff, MapFlags::USER_RW))
        );
        let alias = address | 0xffff_0000_0000_0000;
        assert_eq!(pt.translate(alias), None);
        assert_eq!(pt.unmap(alias, 4096), Err(MapError::InvalidAddress));
    }
    let pages = pt.memory().pages.len();
    for (address, size) in [
        (0, 4096),
        (1, 4096),
        (4096, 0),
        (4096, 4097),
        (1 << 48, 4096),
        ((1 << 48) - 4096, 8192),
        (0xffff_0000_0000_1000, 4096),
        (u64::MAX - 4095, 8192),
    ] {
        assert_eq!(
            pt.map(address, 0, size, MapFlags::USER_RW),
            Err(MapError::InvalidAddress)
        );
        assert_eq!(pt.unmap(address, size), Err(MapError::InvalidAddress));
        assert_eq!(
            pt.protect(address, size, MapFlags::USER_RO),
            Err(MapError::InvalidAddress)
        );
    }
    assert_eq!(pt.memory().pages.len(), pages);
    assert_eq!(pt.translate(0), None);
    assert_eq!(pt.translate(1 << 48), None);
}

#[test]
fn user_descriptors_are_non_global_and_never_executable_at_el1() {
    let mut pt = user_tables();
    let address = 0x1000;
    for flags in [
        MapFlags::USER_RW,
        MapFlags::USER_RO,
        MapFlags::USER_RX,
        MapFlags {
            memory: MemoryType::Device,
            ..MapFlags::USER_RW
        },
        MapFlags {
            memory: MemoryType::Uncached,
            ..MapFlags::USER_RO
        },
    ] {
        pt.map(address, 0x2000, 4096, flags).unwrap();
        let pte = descriptor(&pt, address);
        assert_ne!(pte & (1 << 6), 0, "EL0 access");
        assert_ne!(pte & (1 << 10), 0, "access flag");
        assert_ne!(pte & (1 << 11), 0, "ASID-tagged non-global mapping");
        assert_ne!(pte & (1 << 53), 0, "privileged execute-never");
        assert_eq!(pte & (1 << 54) == 0, flags.executable);
        assert_eq!(pte & (1 << 7) == 0, flags.writable);
        assert_eq!(pt.translate(address), Some((0x2000, flags)));
        pt.unmap(address, 4096).unwrap();
    }
    assert_eq!(pt.memory().pages.len(), 1);
}

#[test]
fn roots_reject_wrong_privilege_and_write_execute_without_mutation() {
    for (mut pt, va, valid, wrong) in [
        (tables(), VA, MapFlags::KERNEL_RW, MapFlags::USER_RW),
        (
            user_tables(),
            0x1000,
            MapFlags::USER_RW,
            MapFlags::KERNEL_RW,
        ),
    ] {
        let invalid = [
            wrong,
            MapFlags {
                executable: true,
                ..valid
            },
            MapFlags {
                writable: false,
                executable: true,
                memory: MemoryType::Device,
                ..valid
            },
            MapFlags {
                writable: false,
                executable: true,
                memory: MemoryType::Uncached,
                ..valid
            },
        ];
        for flags in invalid {
            assert_eq!(pt.map(va, 0, 4096, flags), Err(MapError::InvalidFlags));
        }
        assert_eq!(pt.memory().pages.len(), 1);
        pt.map(va, 0x3000, 4096, valid).unwrap();
        for flags in invalid {
            assert_eq!(pt.protect(va, 4096, flags), Err(MapError::InvalidFlags));
            assert_eq!(pt.translate(va), Some((0x3000, valid)));
        }
    }
}

#[test]
fn partial_user_blocks_keep_neighbor_permissions_and_reclaim_empty_tables() {
    let mut pt = user_tables();
    let va = 0x4000_0000;
    pt.map(va, 0x8000_0000, 1 << 30, MapFlags::USER_RW).unwrap();
    assert_eq!(pt.memory().pages.len(), 2);
    pt.protect(va + 4096, 4096, MapFlags::USER_RX).unwrap();
    assert_eq!(pt.memory().pages.len(), 4);
    assert_eq!(
        pt.translate(va + 4096),
        Some((0x8000_1000, MapFlags::USER_RX))
    );
    assert_eq!(
        pt.translate(va + 8192),
        Some((0x8000_2000, MapFlags::USER_RW))
    );
    let pte = descriptor(&pt, va + 4096);
    assert_ne!(pte & (1 << 53), 0);
    assert_eq!(pte & (1 << 54), 0);
    pt.unmap(va + 4096, 4096).unwrap();
    assert_eq!(pt.translate(va + 4096), None);
    pt.map(va + 4096, 0, 4096, MapFlags::USER_RO).unwrap();
    pt.unmap(va, 1 << 30).unwrap();
    assert_eq!(pt.memory().pages.len(), 1);
}

#[test]
fn user_construction_and_each_intermediate_allocation_can_fail_without_partial_mapping() {
    assert!(matches!(
        ArmPageTable::new_user(Memory::default()),
        Err(MapError::OutOfMemory)
    ));
    for limit in 1..=4 {
        let mut pt = user_tables();
        pt.memory_mut().limit = limit;
        let va = (1 << 21) - 4096;
        assert_eq!(
            pt.map(va, 0, 8192, MapFlags::USER_RW),
            Err(MapError::OutOfMemory)
        );
        assert_eq!(pt.translate(va), None);
        assert_eq!(pt.translate(va + 4096), None);
        assert_eq!(pt.memory().pages.len(), 1);
    }
    let mut pt = user_tables();
    pt.map(0x4000_0000, 0, 1 << 30, MapFlags::USER_RW).unwrap();
    for limit in 2..=3 {
        pt.memory_mut().limit = limit;
        assert_eq!(
            pt.protect(0x4000_1000, 4096, MapFlags::USER_RX),
            Err(MapError::OutOfMemory)
        );
        assert_eq!(pt.translate(0x4000_1000), Some((4096, MapFlags::USER_RW)));
    }
}

#[test]
fn activation_passes_root_asid_and_translation_domain_to_the_backend() {
    for (mut pt, kind) in [
        (tables(), TableKind::Kernel),
        (user_tables(), TableKind::User),
    ] {
        // SAFETY: this mock only records arguments and never changes mappings.
        unsafe {
            pt.activate(0xabcd);
        }
        assert_eq!(pt.memory().activated, Some((pt.root(), 0xabcd, kind)));
    }
}

#[test]
fn dropping_a_nonempty_root_invalidates_before_returning_exactly_its_table_pages() {
    for (mut pt, va, flags) in [
        (tables(), VA, MapFlags::KERNEL_RW),
        (user_tables(), 0x4000_0000, MapFlags::USER_RW),
    ] {
        // Mix 1 GiB, 2 MiB and 4 KiB leaves. Their physical data is deliberately
        // outside the mock's table allocator, which rejects every foreign free.
        let pa = 0x8000_0000;
        pt.map(va, pa, 1 << 30, flags).unwrap();
        pt.map(va + (1 << 30), pa, 1 << 21, flags).unwrap();
        pt.map(va + (1 << 31), pa, 4096, flags).unwrap();
        let owned = pt.memory().pages.keys().copied().collect::<Vec<_>>();
        let root = pt.root();
        let kind = pt.kind();
        let events = pt.memory().events.clone();
        events.borrow_mut().clear();
        // Teardown must not depend on any new table allocation succeeding.
        pt.memory_mut().limit = 0;
        drop(pt);
        let log = events.borrow();
        assert_eq!(log[..2], [Event::Retire(root, kind), Event::Invalidate]);
        assert_eq!(log.last(), Some(&Event::Free(root)));
        assert_eq!(log.len(), owned.len() + 2);
        let mut freed = log[2..]
            .iter()
            .map(|event| match event {
                Event::Free(address) => *address,
                _ => panic!("teardown allocated or redundantly flushed"),
            })
            .collect::<Vec<_>>();
        freed.sort_unstable();
        assert_eq!(freed, owned);
    }
}

#[test]
fn root_destruction_after_each_failure_returns_every_successful_table_allocation_once() {
    for limit in 0..=5 {
        let events = Rc::new(RefCell::new(Vec::new()));
        let result = ArmPageTable::new_user(Memory {
            limit,
            events: events.clone(),
            ..Memory::default()
        });
        if let Ok(mut pt) = result {
            let _ = pt.map((1 << 21) - 4096, 0x8000_0000, 8192, MapFlags::USER_RW);
        }
        let log = events.borrow();
        let mut allocated = log
            .iter()
            .filter_map(|event| match event {
                Event::Allocate(address) => Some(*address),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut freed = log
            .iter()
            .filter_map(|event| match event {
                Event::Free(address) => Some(*address),
                _ => None,
            })
            .collect::<Vec<_>>();
        allocated.sort_unstable();
        freed.sort_unstable();
        assert_eq!(allocated, freed);
    }
}

#[test]
fn a_thousand_sparse_mappings_destroy_on_a_bounded_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let mut pt = user_tables();
            pt.memory_mut().limit = 2048;
            for index in 0..1000 {
                pt.map((index << 21) + 4096, 0x8000_0000, 4096, MapFlags::USER_RW)
                    .unwrap();
            }
            let count = pt.memory().pages.len();
            assert!(count >= 1000);
            let root = pt.root();
            let events = pt.memory().events.clone();
            events.borrow_mut().clear();
            pt.memory_mut().limit = 0;
            drop(pt);
            let log = events.borrow();
            assert_eq!(log.len(), count + 2);
            assert_eq!(
                log[..2],
                [Event::Retire(root, TableKind::User), Event::Invalidate]
            );
            assert_eq!(log.last(), Some(&Event::Free(root)));
        })
        .unwrap()
        .join()
        .unwrap();
}
