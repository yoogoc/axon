//! Anonymous VMO pages are committed lazily and retained by explicit page leases.
use crate::radix::Radix;
use axon_abi::{ObjKind, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource, PAGE_SIZE},
    sync::SpinLock,
};
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    quota::Quota,
    scope::{Charge, Scope, ScopeAllocator, ScopeBudget, ScopedArc},
};

pub struct CommittedPage<A: BlockAllocator, F: Frame> {
    frame: F,
    _charge: Charge<A>, // RAM is returned before its physical-page receipt.
}
impl<A: BlockAllocator, F: Frame> CommittedPage<A, F> {
    pub fn address(&self) -> u64 {
        self.frame.address()
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Status> {
        self.frame.read(offset, output).map_err(frame_error)
    }
    pub fn write(&self, offset: usize, input: &[u8]) -> Result<(), Status> {
        self.frame.write(offset, input).map_err(frame_error)
    }
}
pub type PageRef<A, F> = ScopedArc<CommittedPage<A, F>, A>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmoInfo {
    pub size: u64,
    pub committed_pages: u64,
    pub closed: bool,
}
struct State<A: BlockAllocator, F: Frame> {
    pages: Radix<PageRef<A, F>, A>,
    closed: bool,
}
pub struct Vmo<A: BlockAllocator, S: FrameSource> {
    state: SpinLock<State<A, S::Frame>>,
    source: S,
    budget: ScopeBudget<A>,
    allocator: ScopeAllocator<A>,
    size: u64,
    header: ObjectHeader<A>,
}
fn frame_error(error: FrameError) -> Status {
    match error {
        FrameError::OutOfMemory => Status::NO_MEMORY,
        FrameError::OutOfBounds => Status::INVALID_ADDRESS,
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Vmo<A, S> {
    /// Round byte size up to a page; zero-sized VMOs are valid empty objects.
    pub fn anonymous(owner: &Scope<A>, size: u64, source: S) -> Result<ScopedArc<Self, A>, Status> {
        let size = size
            .checked_add(PAGE_SIZE as u64 - 1)
            .ok_or(Status::INVALID_ARGS)?
            & !(PAGE_SIZE as u64 - 1);
        owner.create_object(ObjKind::Vmo, |header| {
            Ok(Self {
                state: SpinLock::new(State {
                    pages: Radix::new(owner.allocator()),
                    closed: false,
                }),
                source,
                budget: owner.budget(),
                allocator: owner.allocator(),
                size,
                header,
            })
        })
    }
    pub fn vmo_info(&self) -> VmoInfo {
        let state = self.state.lock();
        VmoInfo {
            size: self.size,
            committed_pages: state.pages.len(),
            closed: state.closed || self.header.base().scope_closed(),
        }
    }
    /// Commit the page containing this byte offset. The VMO lock serializes
    /// duplicate faults so one-page quota is sufficient for concurrent callers.
    /// FrameSource is nonblocking and must not reenter this VMO.
    pub fn commit_page(&self, offset: u64) -> Result<PageRef<A, S::Frame>, Status> {
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let mut state = self.state.lock();
        if state.closed || self.header.base().scope_closed() {
            return Err(Status::BAD_STATE);
        }
        let index = offset / PAGE_SIZE as u64;
        if let Some(page) = state.pages.get(index) {
            return Ok(page.clone());
        }
        let charge = self.budget.reserve_quota(Quota {
            phys_pages: 1,
            ..Quota::ZERO
        })?;
        let frame = self.source.allocate_zeroed().map_err(frame_error)?;
        self.budget.check_active()?;
        if frame.address() & (PAGE_SIZE as u64 - 1) != 0 {
            return Err(Status::INVALID_ADDRESS);
        }
        let page = accounted::try_arc(
            CommittedPage {
                frame,
                _charge: charge,
            },
            self.allocator.clone(),
        )
        .map_err(|_| {
            self.budget
                .check_active()
                .err()
                .unwrap_or(Status::NO_MEMORY)
        })?;
        let inserted = state.pages.insert(index, page.clone());
        drop(state);
        match inserted {
            Ok(()) => Ok(page),
            Err((error, rejected)) => {
                drop(rejected);
                Err(self.budget.check_active().err().unwrap_or(error))
            }
        }
    }
    fn close(&self) {
        let removed = {
            let mut state = self.state.lock();
            state.closed = true;
            core::mem::replace(&mut state.pages, Radix::new(self.allocator.clone()))
        };
        drop(removed); // final frame/metadata release is outside the VMO lock
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> KernelObject for Vmo<A, S> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_scope_dispose(&self) {
        self.close();
    }
}
