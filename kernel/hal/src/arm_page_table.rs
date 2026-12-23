//! AArch64 4-level / 4 KiB descriptor engine, also exercised on the host.
//! Physical access and TLB maintenance are supplied by the privileged backend.
use crate::paging::*;

pub const PAGE_SIZE: u64 = 4096;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;
const VALID: u64 = 1;
const TABLE: u64 = 3;
const AF: u64 = 1 << 10;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;

pub trait TableMemory {
    /// Ownership query for validating a root before safe user execution. A
    /// backend which does not support execution can keep the rejecting default.
    fn contains_table(&self, _table: u64) -> bool {
        false
    }
    /// Returns an owned, zeroed, page-aligned physical table page.
    fn allocate(&mut self) -> Result<u64, MapError>;
    /// Return one owned table page. Leaf data pages belong to the VMO, not this
    /// table hierarchy, and are never passed here by ArmPageTable.
    fn free(&mut self, table: u64);
    fn read(&self, table: u64, index: usize) -> u64;
    fn write(&mut self, table: u64, index: usize, value: u64);
    /// DSB/TLBI/DSB/ISB as required, including break-before-make completion.
    fn invalidate(&self, range: VRange, cpus: CpuSet);
    /// Stop managed installations before invalidation and page reclamation.
    fn retire(&mut self, _root: u64, _kind: TableKind) {}
    /// # Safety
    /// Same contract as PageTable::activate; the backend configures the CPU.
    unsafe fn activate(&mut self, root: u64, asid: Asid, kind: TableKind);
}

pub struct ArmPageTable<M: TableMemory> {
    root: u64,
    memory: M,
    kind: TableKind,
}

#[derive(Clone, Copy)]
struct Entry {
    table: u64,
    index: usize,
    descriptor: u64,
    level: usize,
}

fn span(level: usize) -> u64 {
    1 << (39 - 9 * level)
}
fn index(va: u64, level: usize) -> usize {
    ((va >> (39 - 9 * level)) & 511) as usize
}
fn is_table(descriptor: u64, level: usize) -> bool {
    level < 3 && descriptor & 3 == TABLE
}
fn contains(kind: TableKind, va: u64) -> bool {
    match kind {
        TableKind::Kernel => va >> 48 == 0xffff,
        TableKind::User => (PAGE_SIZE..1 << 48).contains(&va),
    }
}

fn attributes(flags: MapFlags) -> u64 {
    AF | (if flags.memory == MemoryType::Device {
        2
    } else {
        3
    } << 8)
        | (u64::from(!flags.writable) << 7)
        | (u64::from(flags.user) << 6)
        | (u64::from(flags.user) << 11)
        | if !flags.executable || flags.user {
            PXN
        } else {
            0
        }
        | if !flags.executable || !flags.user {
            UXN
        } else {
            0
        }
        | match flags.memory {
            MemoryType::Normal => 0,
            MemoryType::Device => 1 << 2,
            MemoryType::Uncached => 2 << 2,
        }
}
fn flags(descriptor: u64) -> MapFlags {
    let user = descriptor & (1 << 6) != 0;
    MapFlags {
        writable: descriptor & (1 << 7) == 0,
        executable: descriptor & if user { UXN } else { PXN } == 0,
        user,
        memory: match (descriptor >> 2) & 7 {
            1 => MemoryType::Device,
            2 => MemoryType::Uncached,
            _ => MemoryType::Normal,
        },
    }
}

fn validate_range(kind: TableKind, va: u64, size: usize) -> Result<(), MapError> {
    if size == 0 || va & 4095 != 0 || size & 4095 != 0 {
        return Err(MapError::InvalidAddress);
    }
    let last = va
        .checked_add(size as u64 - 1)
        .ok_or(MapError::InvalidAddress)?;
    if !contains(kind, va) || !contains(kind, last) {
        return Err(MapError::InvalidAddress);
    }
    Ok(())
}

impl<M: TableMemory> ArmPageTable<M> {
    /// Validate the complete hierarchy, including non-present entries, before
    /// executing untrusted instructions. Only canonical user normal-RAM 4 KiB
    /// leaves are accepted. Every child must belong to this memory backend;
    /// traversal has a fixed maximum depth even if descriptors are corrupted.
    /// The callback proves each leaf's retained data-page ownership separately.
    pub fn validate_user_pages(
        &self,
        mut retained: impl FnMut(VAddr, PAddr) -> bool,
    ) -> Result<(), UserRunError> {
        if self.kind != TableKind::User {
            return Err(UserRunError::Table(MapError::InvalidFlags));
        }
        self.validate_user_level(self.root, 0, 0, &mut retained, &|_, _| false)
    }
    /// Device leaves require a separate, exact VA-to-PA platform grant. They
    /// cannot be authorized by a RAM owner or grant executable access.
    pub fn validate_driver_pages(
        &self,
        mut retained: impl FnMut(VAddr, PAddr) -> bool,
        device: impl Fn(VAddr, PAddr) -> bool,
    ) -> Result<(), UserRunError> {
        if self.kind != TableKind::User {
            return Err(UserRunError::Table(MapError::InvalidFlags));
        }
        self.validate_user_level(self.root, 0, 0, &mut retained, &device)
    }
    fn validate_user_level(
        &self,
        table: PAddr,
        base: VAddr,
        level: usize,
        retained: &mut impl FnMut(VAddr, PAddr) -> bool,
        device: &impl Fn(VAddr, PAddr) -> bool,
    ) -> Result<(), UserRunError> {
        let corrupt = UserRunError::Table(MapError::CorruptTable);
        if !self.memory.contains_table(table) {
            return Err(corrupt);
        }
        for index in 0..512 {
            let descriptor = self.memory.read(table, index);
            if descriptor == 0 {
                continue;
            }
            let pa = descriptor & ADDRESS;
            let va = base + index as u64 * span(level);
            if is_table(descriptor, level) {
                if descriptor != pa | TABLE {
                    return Err(corrupt);
                }
                self.validate_user_level(pa, va, level + 1, retained, device)?;
            } else {
                let flags = flags(descriptor);
                if level != 3
                    || !contains(TableKind::User, va)
                    || !flags.user
                    || flags.validate().is_err()
                    || descriptor != pa | attributes(flags) | TABLE
                {
                    return Err(corrupt);
                }
                match flags.memory {
                    MemoryType::Normal if retained(va, pa) => {}
                    MemoryType::Normal => return Err(UserRunError::InvalidBacking),
                    MemoryType::Device if !flags.executable && device(va, pa) => {}
                    _ => return Err(corrupt),
                }
            }
        }
        Ok(())
    }
    fn new(mut memory: M, kind: TableKind) -> Result<Self, MapError> {
        let root = memory.allocate()?;
        Ok(Self { root, memory, kind })
    }
    pub fn root(&self) -> u64 {
        self.root
    }
    pub fn kind(&self) -> TableKind {
        self.kind
    }
    pub fn memory(&self) -> &M {
        &self.memory
    }
    pub fn memory_mut(&mut self) -> &mut M {
        &mut self.memory
    }
    fn validate_flags(&self, flags: MapFlags) -> Result<(), MapError> {
        flags.validate()?;
        if flags.user != (self.kind == TableKind::User) {
            return Err(MapError::InvalidFlags);
        }
        Ok(())
    }

    fn walk(&self, va: u64) -> Result<Entry, MapError> {
        let mut table = self.root;
        for level in 0..4 {
            let index = index(va, level);
            let descriptor = self.memory.read(table, index);
            if !is_table(descriptor, level) {
                if descriptor & VALID != 0
                    && (level == 0 || (level == 3 && descriptor & 3 != TABLE))
                {
                    return Err(MapError::CorruptTable);
                }
                return Ok(Entry {
                    table,
                    index,
                    descriptor,
                    level,
                });
            }
            table = descriptor & ADDRESS;
        }
        unreachable!()
    }

    fn replace(&mut self, entry: Entry, value: u64, va: u64) {
        // A cached block may be represented by several smaller translations.
        // Replacing/splitting its descriptor must invalidate the entire slot,
        // including walk caches, not merely the faulting 4 KiB address.
        let bytes = span(entry.level);
        let start = va & !(bytes - 1);
        let range = start..start.saturating_add(bytes);
        // Invalidate the old descriptor before changing PA, size or attributes.
        if entry.descriptor & VALID != 0 {
            self.memory.write(entry.table, entry.index, 0);
            self.memory.invalidate(range.clone(), u64::MAX);
        }
        if value != 0 {
            self.memory.write(entry.table, entry.index, value);
            self.memory.invalidate(range, u64::MAX);
        }
    }

    fn map_leaf(
        &mut self,
        va: u64,
        pa: u64,
        remaining: u64,
        flags: MapFlags,
    ) -> Result<u64, MapError> {
        loop {
            let entry = self.walk(va)?;
            if entry.descriptor & VALID != 0 {
                return Err(MapError::AlreadyMapped);
            }
            let bytes = span(entry.level);
            if entry.level > 0
                && va & (bytes - 1) == 0
                && pa & (bytes - 1) == 0
                && remaining >= bytes
            {
                let kind = if entry.level == 3 { TABLE } else { VALID };
                self.replace(entry, pa | attributes(flags) | kind, va);
                return Ok(bytes);
            }
            let child = self.memory.allocate()?;
            self.replace(entry, child | TABLE, va);
        }
    }

    fn split(&mut self, entry: Entry, va: u64) -> Result<(), MapError> {
        let child = self.memory.allocate()?;
        let base = entry.descriptor & ADDRESS;
        let next = entry.level + 1;
        let attrs = entry.descriptor & !ADDRESS & !3;
        let kind = if next == 3 { TABLE } else { VALID };
        for i in 0..512 {
            self.memory
                .write(child, i, (base + i as u64 * span(next)) | attrs | kind);
        }
        self.replace(entry, child | TABLE, va);
        Ok(())
    }

    // Split partial blocks and verify the whole interval before modifying any
    // mapping permissions. OOM may refine table structure but preserves mappings.
    fn prepare(&mut self, va: u64, size: usize) -> Result<(), MapError> {
        validate_range(self.kind, va, size)?;
        let mut done = 0;
        while done < size as u64 {
            let address = va + done;
            let entry = self.walk(address)?;
            if entry.descriptor & VALID == 0 {
                return Err(MapError::NotMapped);
            }
            let bytes = span(entry.level);
            if address & (bytes - 1) != 0 || size as u64 - done < bytes {
                self.split(entry, address)?;
            } else {
                done += bytes;
            }
        }
        Ok(())
    }

    fn prune(&mut self, table: u64, level: usize) -> bool {
        let mut empty = true;
        for i in 0..512 {
            let descriptor = self.memory.read(table, i);
            if descriptor & VALID == 0 {
                continue;
            }
            if is_table(descriptor, level) && self.prune(descriptor & ADDRESS, level + 1) {
                self.memory.write(table, i, 0);
                self.memory.invalidate(0..u64::MAX, u64::MAX);
                self.memory.free(descriptor & ADDRESS);
            } else {
                empty = false;
            }
        }
        empty
    }

    fn free_tree(&mut self, table: u64, level: usize) {
        for i in 0..512 {
            let descriptor = self.memory.read(table, i);
            self.memory.write(table, i, 0);
            if descriptor & VALID != 0 && is_table(descriptor, level) {
                self.free_tree(descriptor & ADDRESS, level + 1);
            }
        }
        self.memory.free(table);
    }
}

impl<M: TableMemory> Drop for ArmPageTable<M> {
    fn drop(&mut self) {
        // Managed contexts stop their installations here; raw activate's caller
        // must already have stopped every CPU using this root. With no possible
        // refills, invalidate cached translations before
        // returning any table storage. Recursion is bounded by four levels;
        // teardown allocates nothing and does not free mapped VMO data pages.
        self.memory.retire(self.root, self.kind);
        self.memory.invalidate(0..u64::MAX, u64::MAX);
        self.free_tree(self.root, 0);
    }
}

impl<M: TableMemory> PageTable for ArmPageTable<M> {
    type Memory = M;
    fn new_kernel(memory: M) -> Result<Self, MapError> {
        Self::new(memory, TableKind::Kernel)
    }
    fn new_user(memory: M) -> Result<Self, MapError> {
        Self::new(memory, TableKind::User)
    }
    fn user_range() -> VRange {
        PAGE_SIZE..1 << 48
    }

    fn map(&mut self, va: u64, pa: u64, size: usize, flags: MapFlags) -> Result<(), MapError> {
        validate_range(self.kind, va, size)?;
        self.validate_flags(flags)?;
        if pa & 4095 != 0
            || pa
                .checked_add(size as u64 - 1)
                .is_none_or(|last| last >= 1 << 48)
        {
            return Err(MapError::InvalidAddress);
        }
        // Preflight collisions, skipping entire unmapped table slots.
        let mut done = 0;
        while done < size as u64 {
            let entry = self.walk(va + done)?;
            if entry.descriptor & VALID != 0 {
                return Err(MapError::AlreadyMapped);
            }
            done += (span(entry.level) - ((va + done) & (span(entry.level) - 1)))
                .min(size as u64 - done);
        }
        done = 0;
        while done < size as u64 {
            match self.map_leaf(va + done, pa + done, size as u64 - done, flags) {
                Ok(bytes) => done += bytes,
                Err(error) => {
                    if done != 0 {
                        self.unmap(va, done as usize)
                            .expect("rollback of fresh mappings");
                    }
                    self.prune(self.root, 0);
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn unmap(&mut self, va: u64, size: usize) -> Result<(), MapError> {
        self.prepare(va, size)?;
        let mut done = 0;
        while done < size as u64 {
            let entry = self.walk(va + done)?;
            self.replace(entry, 0, va + done);
            done += span(entry.level);
        }
        self.prune(self.root, 0);
        Ok(())
    }

    fn protect(&mut self, va: u64, size: usize, flags: MapFlags) -> Result<(), MapError> {
        self.validate_flags(flags)?;
        self.prepare(va, size)?;
        let mut done = 0;
        while done < size as u64 {
            let entry = self.walk(va + done)?;
            let descriptor = (entry.descriptor & (ADDRESS | 3)) | attributes(flags);
            self.replace(entry, descriptor, va + done);
            done += span(entry.level);
        }
        Ok(())
    }

    fn translate(&self, va: u64) -> Option<(u64, MapFlags)> {
        if !contains(self.kind, va) {
            return None;
        }
        let entry = self.walk(va).ok()?;
        (entry.descriptor & VALID != 0).then(|| {
            (
                (entry.descriptor & ADDRESS) + (va & (span(entry.level) - 1)),
                flags(entry.descriptor),
            )
        })
    }
    unsafe fn activate(&mut self, asid: Asid) {
        // SAFETY: the caller upholds the PageTable activation contract.
        unsafe {
            self.memory.activate(self.root, asid, self.kind);
        }
    }
    fn flush(&self, range: VRange, cpus: CpuSet) {
        self.memory.invalidate(range, cpus);
    }
}
