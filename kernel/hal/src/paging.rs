//! Architecture-neutral mapping contract. Construction accepts an owned table
//! allocator so boot can build page tables before the kernel heap exists.
pub type VAddr = u64;
pub type PAddr = u64;
pub type Asid = u16;
pub type CpuSet = u64;
pub type VRange = core::ops::Range<u64>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryType {
    Normal,
    Device,
    Uncached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapFlags {
    pub writable: bool,
    pub executable: bool,
    pub user: bool,
    pub memory: MemoryType,
}
impl MapFlags {
    pub const KERNEL_RW: Self = Self {
        writable: true,
        executable: false,
        user: false,
        memory: MemoryType::Normal,
    };
    pub const KERNEL_RO: Self = Self {
        writable: false,
        ..Self::KERNEL_RW
    };
    pub const KERNEL_RX: Self = Self {
        executable: true,
        ..Self::KERNEL_RO
    };
    pub const DEVICE: Self = Self {
        memory: MemoryType::Device,
        ..Self::KERNEL_RW
    };

    pub fn validate(self) -> Result<(), MapError> {
        if self.executable && (self.writable || self.memory != MemoryType::Normal) {
            Err(MapError::InvalidFlags)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    InvalidAddress,
    InvalidFlags,
    AlreadyMapped,
    NotMapped,
    OutOfMemory,
    CorruptTable,
}

pub trait PageTable: Sized {
    type Memory;
    fn new_kernel(memory: Self::Memory) -> Result<Self, MapError>;
    fn map(&mut self, va: VAddr, pa: PAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    fn unmap(&mut self, va: VAddr, size: usize) -> Result<(), MapError>;
    fn protect(&mut self, va: VAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    fn translate(&self, va: VAddr) -> Option<(PAddr, MapFlags)>;
    /// # Safety
    /// The new mappings must preserve all live code, stacks, data, page-table
    /// storage and device accesses. ASID reuse requires prior invalidation.
    unsafe fn activate(&mut self, asid: Asid);
    fn flush(&self, range: VRange, cpus: CpuSet);
}
