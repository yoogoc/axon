#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;

use axon_abi::Status;
use axon_hal::{
    arm_page_table::{ArmPageTable, TableMemory},
    paging::*,
    table_pages::TablePages,
};
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeAllocator, ScopeState},
};
use axon_vm::table_pages::ScopedTablePages;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
struct State {
    owner: Weak<Owner>,
    live: AtomicUsize,
    next: AtomicUsize,
    left: AtomicUsize,
}
#[derive(Clone)]
struct Source(Arc<State>);
struct Page {
    state: Arc<State>,
    address: u64,
    words: Box<[u64; 512]>,
}
impl TablePage for Page {
    fn address(&self) -> PAddr {
        self.address
    }
    fn read(&self, index: usize) -> u64 {
        self.words[index]
    }
    fn write(&mut self, index: usize, value: u64) {
        self.words[index] = value;
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        if let Some(owner) = self.state.owner.upgrade() {
            assert!(
                owner.info().quota.used.phys_pages > 0,
                "quota returned before RAM"
            );
        }
        assert!(self.state.live.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl TablePageSource for Source {
    type Page = Page;
    fn allocate(&self) -> Result<Page, MapError> {
        self.0
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
                0 => None,
                usize::MAX => Some(left),
                _ => Some(left - 1),
            })
            .map_err(|_| MapError::OutOfMemory)?;
        let index = self.0.next.fetch_add(1, Ordering::Relaxed);
        self.0.live.fetch_add(1, Ordering::Relaxed);
        Ok(Page {
            state: self.0.clone(),
            address: ((index ^ 42) as u64 + 1) * 4096,
            words: Box::new([0; 512]),
        })
    }
}
#[derive(Default)]
struct Context(Arc<AtomicUsize>);
impl TableContext for Context {
    fn invalidate(&self, _: VRange, _: CpuSet) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    unsafe fn activate(&mut self, _: PAddr, _: Asid, _: TableKind) {
        panic!("host context never activates");
    }
}
type Memory =
    TablePages<ScopedTablePages<TestAllocator, Source>, Context, ScopeAllocator<TestAllocator>>;
fn fixture(pages: u64) -> (TestAllocator, Arc<Owner>, Source) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let owner = Arc::new(
        Scope::root(
            Quota {
                phys_pages: pages,
                ..Quota::kernel_bytes(4 * 1024 * 1024)
            },
            backend.clone(),
        )
        .unwrap(),
    );
    let source = Source(Arc::new(State {
        owner: Arc::downgrade(&owner),
        live: AtomicUsize::new(0),
        next: AtomicUsize::new(0),
        left: AtomicUsize::new(usize::MAX),
    }));
    (backend, owner, source)
}
fn memory(owner: &Owner, source: &Source) -> Memory {
    TablePages::new(
        ScopedTablePages::new(owner, source.clone()),
        Context::default(),
        owner.allocator(),
    )
}
fn recovered(backend: TestAllocator, owner: Arc<Owner>, source: Source) {
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    drop((owner, source));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn physical_pages_and_metadata_are_charged_until_their_actual_storage_returns() {
    let (backend, owner, source) = fixture(16);
    let mut pt = ArmPageTable::new_user(memory(&owner, &source)).unwrap();
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    for index in 0..512 {
        assert_eq!(pt.memory().read(pt.root(), index), 0);
    }
    pt.map(4096, 0x8000_0000, 4096, MapFlags::USER_RW).unwrap();
    assert_eq!(owner.info().quota.used.phys_pages, 4);
    assert!(owner.info().quota.used.kernel_bytes > 0);
    pt.protect(4096, 4096, MapFlags::USER_RO).unwrap();
    assert_eq!(pt.translate(4097), Some((0x8000_0001, MapFlags::USER_RO)));
    pt.unmap(4096, 4096).unwrap();
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    assert_eq!(pt.memory().len(), 1);
    drop(pt);
    recovered(backend, owner, source);
}

#[test]
fn root_retirement_and_tlb_completion_precede_physical_and_quota_reclamation() {
    use std::sync::Mutex;
    type Events = Arc<Mutex<Vec<(Option<PAddr>, usize)>>>;
    struct ManagedContext {
        source: Source,
        events: Events,
        retired: bool,
    }
    impl TableContext for ManagedContext {
        fn retire(&mut self, root: PAddr, kind: TableKind) {
            assert!(!self.retired);
            assert_eq!(kind, TableKind::User);
            self.events
                .lock()
                .unwrap()
                .push((Some(root), self.source.0.live.load(Ordering::Relaxed)));
            self.retired = true;
        }
        fn invalidate(&self, range: VRange, cpus: CpuSet) {
            if self.retired {
                assert_eq!(range, 0..u64::MAX);
                assert_eq!(cpus, u64::MAX);
                self.events
                    .lock()
                    .unwrap()
                    .push((None, self.source.0.live.load(Ordering::Relaxed)));
            }
        }
        unsafe fn activate(&mut self, _: PAddr, _: Asid, _: TableKind) {
            panic!("host context never activates");
        }
    }
    let (backend, owner, source) = fixture(16);
    let events = Arc::new(Mutex::new(Vec::new()));
    let context = ManagedContext {
        source: source.clone(),
        events: events.clone(),
        retired: false,
    };
    let mut table = ArmPageTable::new_user(TablePages::new(
        ScopedTablePages::new(&owner, source.clone()),
        context,
        owner.allocator(),
    ))
    .unwrap();
    table
        .map(4096, 0x8000_0000, 4096, MapFlags::USER_RW)
        .unwrap();
    let root = table.root();
    assert_eq!(owner.info().quota.used.phys_pages, 4);
    owner.begin_dispose();
    backend.fail(true);
    source.0.left.store(0, Ordering::Relaxed);
    drop(table);
    assert_eq!(*events.lock().unwrap(), [(Some(root), 4), (None, 4)]);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    recovered(backend, owner, source);
}

#[test]
fn physical_quota_exhaustion_rolls_back_every_intermediate_table() {
    for limit in 0..=5 {
        let (backend, owner, source) = fixture(limit);
        match ArmPageTable::new_user(memory(&owner, &source)) {
            Err(MapError::OutOfMemory) => assert_eq!(limit, 0),
            Ok(mut pt) => {
                let result = pt.map((1 << 21) - 4096, 0x8000_0000, 8192, MapFlags::USER_RW);
                if limit < 5 {
                    assert_eq!(result, Err(MapError::OutOfMemory));
                    assert_eq!(pt.memory().len(), 1);
                    assert_eq!(owner.info().quota.used.phys_pages, 1);
                    assert_eq!(pt.translate((1 << 21) - 4096), None);
                } else {
                    result.unwrap();
                }
            }
            _ => panic!("unexpected root error"),
        }
        recovered(backend, owner, source);
    }
}

#[test]
fn frame_failures_and_metadata_failures_refund_the_prepared_page() {
    for physical in [true, false] {
        for before_fail in 0..=5 {
            let (backend, owner, source) = fixture(16);
            if physical {
                source.0.left.store(before_fail, Ordering::Relaxed);
            } else {
                backend.fail_after(before_fail);
            }
            if let Ok(mut pt) = ArmPageTable::new_user(memory(&owner, &source)) {
                let result = pt.map((1 << 21) - 4096, 0x8000_0000, 8192, MapFlags::USER_RW);
                if result.is_err() {
                    assert_eq!(result, Err(MapError::OutOfMemory));
                    assert_eq!(pt.memory().len(), 1);
                    assert_eq!(source.0.live.load(Ordering::Relaxed), 1);
                    assert_eq!(owner.info().quota.used.phys_pages, 1);
                }
            }
            recovered(backend, owner, source);
        }
    }
}

#[test]
fn exhausted_byte_budget_still_allows_all_table_storage_to_be_reclaimed() {
    let (backend, owner, source) = fixture(16);
    let mut pt = ArmPageTable::new_user(memory(&owner, &source)).unwrap();
    let budget = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    assert_eq!(
        pt.map((1 << 21) - 4096, 0x8000_0000, 8192, MapFlags::USER_RW),
        Err(MapError::OutOfMemory)
    );
    assert_eq!(pt.memory().len(), 1);
    drop(pt);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    drop(budget);
    recovered(backend, owner, source);
}

#[test]
fn disposal_rejects_new_pages_and_waits_for_the_existing_tree_without_a_scope_cycle() {
    let (backend, owner, source) = fixture(16);
    let mut pt = ArmPageTable::new_user(memory(&owner, &source)).unwrap();
    pt.map(4096, 0x8000_0000, 4096, MapFlags::USER_RW).unwrap();
    owner.begin_dispose();
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    assert_eq!(
        pt.map(1 << 30, 0, 4096, MapFlags::USER_RW),
        Err(MapError::Closed)
    );
    assert_eq!(owner.info().quota.used.phys_pages, 4);
    drop(pt);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    recovered(backend, owner, source);

    let (backend, owner, source) = fixture(16);
    let mut pt = ArmPageTable::new_user(memory(&owner, &source)).unwrap();
    let weak = Arc::downgrade(&owner);
    drop(owner);
    assert!(
        weak.upgrade().is_none(),
        "table must not retain the public Scope"
    );
    assert_eq!(
        pt.map(4096, 0, 4096, MapFlags::USER_RW),
        Err(MapError::Closed)
    );
    drop((pt, source, weak));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn construction_paused_after_reservation_retains_charges_across_scope_disposal() {
    let (backend, owner, source) = fixture(16);
    let pause = backend.pause_after(0);
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| ArmPageTable::new_user(memory(&owner, &source)).unwrap());
        pause.wait_until_entered();
        owner.begin_dispose();
        assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
        pause.resume();
        let mut pt = worker.join().unwrap();
        assert_eq!(
            pt.map(4096, 0, 4096, MapFlags::USER_RW),
            Err(MapError::Closed)
        );
        drop(pt);
    });
    assert_eq!(owner.info().state, ScopeState::Disposed);
    recovered(backend, owner, source);
}

#[test]
fn more_than_a_thousand_tables_grow_past_bootstrap_capacity_and_drop_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let (backend, owner, source) = fixture(2048);
            let mut pt = ArmPageTable::new_user(memory(&owner, &source)).unwrap();
            let count = if cfg!(miri) { 16 } else { 1000 };
            for index in 0..count {
                pt.map((index << 21) + 4096, 0x8000_0000, 4096, MapFlags::USER_RW)
                    .unwrap();
            }
            assert!(pt.memory().len() > count as usize);
            assert_eq!(pt.memory().len() as u64, owner.info().quota.used.phys_pages);
            for index in 0..count {
                assert_eq!(
                    pt.translate((index << 21) + 4097),
                    Some((0x8000_0001, MapFlags::USER_RW))
                );
            }
            backend.fail(true);
            source.0.left.store(0, Ordering::Relaxed);
            owner.begin_dispose();
            drop(pt);
            assert_eq!(owner.info().state, ScopeState::Disposed);
            recovered(backend, owner, source);
        })
        .unwrap()
        .join()
        .unwrap();
}
