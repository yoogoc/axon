use axon_hal::{
    arm_page_table::{ArmPageTable, TableMemory},
    paging::*,
};
use std::collections::BTreeMap;

#[derive(Default)]
struct Memory {
    pages: BTreeMap<u64, Box<[u64; 512]>>,
    next: u64,
    limit: usize,
}
impl TableMemory for Memory {
    fn allocate(&mut self) -> Result<u64, MapError> {
        if self.pages.len() == self.limit {
            return Err(MapError::OutOfMemory);
        }
        self.next += 4096;
        self.pages.insert(self.next, Box::new([0; 512]));
        Ok(self.next)
    }
    fn free(&mut self, table: u64) {
        assert!(self.pages.remove(&table).is_some());
    }
    fn read(&self, table: u64, index: usize) -> u64 {
        self.pages[&table][index]
    }
    fn write(&mut self, table: u64, index: usize, value: u64) {
        self.pages.get_mut(&table).unwrap()[index] = value;
    }
    fn invalidate(&self, _: VRange, _: CpuSet) {}
    unsafe fn activate(&mut self, _: u64, _: Asid) {}
}
const VA: u64 = 0xffff_0000_4000_0000;
fn tables() -> ArmPageTable<Memory> {
    ArmPageTable::new_kernel(Memory {
        limit: 128,
        ..Memory::default()
    })
    .unwrap()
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
