//! Architecture-neutral mapping contract. Construction accepts an owned table
//! allocator so boot can build page tables before the kernel heap exists.
pub type VAddr = u64;
pub type PAddr = u64;
pub type Asid = u16;
pub type CpuSet = u64;
pub type VRange = core::ops::Range<u64>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Kernel,
    User,
}

/// An exclusively owned, zero-initialized page-table page. Drop returns its
/// physical storage. Implementations must bounds-check every word access.
pub trait TablePage {
    fn address(&self) -> PAddr;
    fn read(&self, index: usize) -> u64;
    fn write(&mut self, index: usize, value: u64);
}

pub trait TablePageSource {
    type Page: TablePage;
    fn allocate(&self) -> Result<Self::Page, MapError>;
}

pub(crate) mod sealed {
    pub trait ResidentTablePage {}
}
/// A HAL-owned physical table page. Safe test backends may implement TablePage,
/// but cannot claim this proof and therefore cannot enter user execution.
pub trait ResidentTablePage: TablePage + sealed::ResidentTablePage {}

/// Attach accounting/lifetime metadata without replacing a page's storage or
/// access methods. The page is released before its receipt.
/// Wrapping a simulated page cannot create physical ownership:
/// ```compile_fail
/// use axon_hal::paging::{TablePage, ResidentTablePage, RetainedTablePage};
/// struct Fake;
/// impl TablePage for Fake {
///     fn address(&self) -> u64 { 0x1000 }
///     fn read(&self, _: usize) -> u64 { 0 }
///     fn write(&mut self, _: usize, _: u64) {}
/// }
/// fn physical<T: ResidentTablePage>(_: T) {}
/// physical(RetainedTablePage::new(Fake, ()));
/// ```
pub struct RetainedTablePage<P, R> {
    page: P,
    _receipt: R,
}
impl<P, R> RetainedTablePage<P, R> {
    pub fn new(page: P, receipt: R) -> Self {
        Self {
            page,
            _receipt: receipt,
        }
    }
}
impl<P: TablePage, R> TablePage for RetainedTablePage<P, R> {
    fn address(&self) -> PAddr {
        self.page.address()
    }
    fn read(&self, index: usize) -> u64 {
        self.page.read(index)
    }
    fn write(&mut self, index: usize, value: u64) {
        self.page.write(index, value);
    }
}
impl<P: ResidentTablePage, R> sealed::ResidentTablePage for RetainedTablePage<P, R> {}
impl<P: ResidentTablePage, R> ResidentTablePage for RetainedTablePage<P, R> {}

/// Privileged translation operations, independent of page ownership/accounting.
pub trait TableContext {
    fn invalidate(&self, range: VRange, cpus: CpuSet);
    /// Stop any managed installations before invalidation and page reclamation.
    /// Raw unsafe activations still obey their caller's lifetime contract.
    fn retire(&mut self, _root: PAddr, _kind: TableKind) {}
    /// # Safety
    /// Same contract as PageTable::activate, including keeping the entire tree
    /// alive until all CPUs have stopped using it.
    unsafe fn activate(&mut self, root: PAddr, asid: Asid, kind: TableKind);
}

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
    pub const USER_RW: Self = Self {
        user: true,
        ..Self::KERNEL_RW
    };
    pub const USER_RO: Self = Self {
        user: true,
        ..Self::KERNEL_RO
    };
    pub const USER_RX: Self = Self {
        user: true,
        ..Self::KERNEL_RX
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
    Closed,
}

pub trait PageTable: Sized {
    type Memory;
    fn new_kernel(memory: Self::Memory) -> Result<Self, MapError>;
    fn new_user(memory: Self::Memory) -> Result<Self, MapError>;
    /// Usable user addresses, excluding the null guard page. The implementation
    /// supplies the architecture's translation width, not the VM core.
    fn user_range() -> VRange;
    fn map(&mut self, va: VAddr, pa: PAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    /// Success completes required TLB invalidation on all CPUs that can use
    /// this table before returning, so backing frames may then be released.
    fn unmap(&mut self, va: VAddr, size: usize) -> Result<(), MapError>;
    /// Success completes permission-change invalidation before returning.
    fn protect(&mut self, va: VAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    fn translate(&self, va: VAddr) -> Option<(PAddr, MapFlags)>;
    /// # Safety
    /// The new mappings must preserve all live code, stacks, data, page-table
    /// storage and device accesses. ASID reuse requires prior invalidation.
    /// A user root must leave the kernel mappings intact. The table and its
    /// backing storage must remain alive until every CPU has stopped using it.
    unsafe fn activate(&mut self, asid: Asid);
    fn flush(&self, range: VRange, cpus: CpuSet);
}

/// Results of hardware translation with user read/write permission checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslationProbe {
    pub read: Option<PAddr>,
    pub write: Option<PAddr>,
}
/// Optional hardware diagnostic; it never dereferences the target address or
/// leaves the tested address space active after returning.
pub trait PageTableProbe: PageTable {
    fn probe(&mut self, address: VAddr) -> TranslationProbe;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserRunError {
    InvalidState,
    Busy,
    Unavailable,
    InvalidBacking,
    Table(MapError),
}

/// One synchronous user episode. No callbacks, scheduling or fault handling
/// run until the root has been stopped and this method has returned. The caller
/// retains each resolved frame for the entire borrow, and handles returned IRQs
/// before unmasking them. Each user thread needs its own HAL thread context.
pub trait PageTableRun<F: crate::frame::Frame>: PageTable {
    type UserState;
    type Trap;
    /// Check the caller's entry conditions before acquiring the address-space
    /// lock. Native execution requires IRQs masked and no preexisting locks.
    fn check_run_entry() -> Result<(), UserRunError>;
    /// The address-space lock may remain held only until the next user trap.
    /// Implementations must validate every installed mapping against retained
    /// physical ownership before allowing user instructions to execute.
    fn run_owned<'a>(
        &mut self,
        state: &mut Self::UserState,
        resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<Self::Trap, UserRunError>
    where
        F: 'a;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserCopyError {
    InvalidAddress,
    Context(UserRunError),
}

/// Bounded byte copies through an owned user root. Implementations validate all
/// installed leaves against retained physical ownership, use user permissions,
/// and stop the root before returning. They never fault in pages, allocate,
/// schedule, or retain references to a caller's kernel buffer. A hardware fault
/// can leave a copied prefix; callers must not publish partially decoded input.
pub trait PageTableCopy<F: crate::frame::Frame>: PageTable {
    /// Check before acquiring the address-space lock (native: masked IRQs and
    /// no preexisting lock). The copy may hold that one lock until completion.
    fn check_copy_entry() -> Result<(), UserCopyError>;
    fn copy_from_owned<'a>(
        &mut self,
        destination: &mut [u8],
        source: crate::user_access::UserPtr<u8>,
        resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<(), UserCopyError>
    where
        F: 'a;
    fn copy_to_owned<'a>(
        &mut self,
        destination: crate::user_access::UserPtr<u8>,
        source: &[u8],
        resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<(), UserCopyError>
    where
        F: 'a;
}
