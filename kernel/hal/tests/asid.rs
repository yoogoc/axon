use axon_hal::asid::{Context, Error, Pool, Tag};
use std::{
    alloc::{AllocError, Allocator, Global, Layout},
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[test]
fn configured_width_reserves_zero_and_wraps_only_after_every_user_tag() {
    for width in [2, 8, 12, 16] {
        let mut pool = Pool::try_new(width, 1, Global).unwrap();
        assert_eq!(pool.width(), width);
        assert_eq!(pool.cpu_count(), 1);
        let flushes = Cell::new(0);
        for expected in 1..1u32 << width {
            let mut context = Context::new();
            let tag = pool
                .switch(
                    0,
                    &mut context,
                    || flushes.set(flushes.get() + 1),
                    |tag| assert_eq!(u32::from(tag), expected),
                )
                .unwrap();
            assert_eq!(tag.generation(), 1);
            assert_eq!(u32::from(tag.hardware()), expected);
        }
        assert_eq!(flushes.get(), 0);
        let mut next = Context::new();
        let tag = pool
            .switch(
                0,
                &mut next,
                || flushes.set(flushes.get() + 1),
                |tag| assert_eq!(tag, 1),
            )
            .unwrap();
        assert_eq!(tag.generation(), 2);
        assert_eq!(flushes.get(), 1);
    }
    for width in [0, 17, 255] {
        assert!(matches!(
            Pool::try_new(width, 1, Global),
            Err(Error::InvalidWidth)
        ));
    }
    for (width, cpus) in [(1, 1), (2, 0), (2, 3), (8, 65)] {
        assert!(matches!(
            Pool::try_new(width, cpus, Global),
            Err(Error::InvalidCpuCount)
        ));
    }
    let mut large = Pool::try_new(7, 64, Global).unwrap();
    let mut context = Context::new();
    for cpu in 0..64 {
        large
            .switch(cpu, &mut context, || panic!("flush"), |_| {})
            .unwrap();
    }
    assert_eq!(large.active_cpus(&context), Ok(u64::MAX));
    large.deactivate(63, || {}).unwrap();
    assert_eq!(large.active_cpus(&context), Ok(u64::MAX >> 1));
}

#[test]
fn cached_bindings_install_each_time_and_reject_invalid_or_foreign_requests() {
    let mut pool = Pool::try_new(3, 4, Global).unwrap();
    let mut context = Context::new();
    let installs = Cell::new(0);
    assert_eq!(pool.active_cpus(&context), Ok(0));
    let initial = pool
        .switch(
            0,
            &mut context,
            || panic!("unexpected flush"),
            |_| installs.set(installs.get() + 1),
        )
        .unwrap();
    for cpu in [1, 2, 3, 3] {
        assert_eq!(
            pool.switch(
                cpu,
                &mut context,
                || panic!("unexpected flush"),
                |_| installs.set(installs.get() + 1)
            )
            .unwrap(),
            initial
        );
    }
    assert_eq!(installs.get(), 5);
    assert_eq!(pool.active_cpus(&context), Ok(15));
    assert_eq!(
        pool.switch(4, &mut context, || panic!("flush"), |_| panic!("install")),
        Err(Error::InvalidCpu)
    );
    assert_eq!(
        pool.deactivate(4, || panic!("stop")),
        Err(Error::InvalidCpu)
    );
    assert_eq!(context.tag(), Some(initial));
    assert_eq!(pool.active_cpus(&context), Ok(15));
    let mut foreign = Pool::try_new(3, 4, Global).unwrap();
    assert_eq!(
        foreign.switch(0, &mut context, || panic!("flush"), |_| panic!("install")),
        Err(Error::ForeignContext)
    );
    assert_eq!(foreign.active_cpus(&context), Err(Error::ForeignContext));
    let stops = Cell::new(0);
    pool.deactivate(2, || stops.set(stops.get() + 1)).unwrap();
    assert_eq!(stops.get(), 1);
    assert_eq!(pool.active_cpus(&context), Ok(11));
}

#[derive(Default)]
struct Hardware {
    active: [Option<(u16, usize)>; 4],
    tlb: BTreeMap<u16, usize>,
    flushes: usize,
    installs: usize,
}
impl Hardware {
    fn flush(&mut self) {
        self.flushes += 1;
        self.tlb.clear();
        // Stalled CPUs keep executing and may immediately refill translations.
        for (tag, owner) in self.active.iter().flatten() {
            assert!(
                self.tlb
                    .insert(*tag, *owner)
                    .is_none_or(|old| old == *owner)
            );
        }
    }
    fn install(&mut self, cpu: usize, owner: usize, tag: u16) {
        assert_ne!(tag, 0);
        for (index, active) in self.active.iter().enumerate() {
            if index != cpu
                && let Some((other, previous)) = active
            {
                assert!(tag != *other || owner == *previous, "active ASID collision");
            }
        }
        assert!(
            self.tlb.insert(tag, owner).is_none_or(|old| old == owner),
            "stale TLB reaches another owner"
        );
        self.active[cpu] = Some((tag, owner));
        self.installs += 1;
    }
}
fn switch(
    pool: &mut Pool<Global>,
    cpu: usize,
    owner: usize,
    context: &mut Context,
    hardware: &RefCell<Hardware>,
) -> Tag {
    let tag = pool
        .switch(
            cpu,
            context,
            || hardware.borrow_mut().flush(),
            |tag| hardware.borrow_mut().install(cpu, owner, tag),
        )
        .unwrap();
    assert_eq!(tag.generation(), pool.generation());
    tag
}

#[test]
fn stalled_cpu_survives_many_rollovers_and_promotion_updates_every_cpu_copy() {
    let mut pool = Pool::try_new(3, 4, Global).unwrap();
    let hardware = RefCell::new(Hardware::default());
    let mut stalled = Context::new();
    let original = switch(&mut pool, 0, 0, &mut stalled, &hardware);
    switch(&mut pool, 1, 0, &mut stalled, &hardware);
    for owner in 1..100 {
        switch(&mut pool, 3, owner, &mut Context::new(), &hardware);
    }
    assert!(pool.generation() > original.generation() + 10);
    assert_eq!(stalled.tag(), Some(original));
    assert_eq!(pool.active_cpus(&stalled), Ok(3));
    let promoted = switch(&mut pool, 2, 0, &mut stalled, &hardware);
    assert_eq!(promoted.hardware(), original.hardware());
    assert_eq!(pool.active_cpus(&stalled), Ok(7));
    pool.deactivate(2, || hardware.borrow_mut().active[2] = None)
        .unwrap();
    for owner in 100..200 {
        switch(&mut pool, 2, owner, &mut Context::new(), &hardware);
    }
    assert_eq!(pool.active_cpus(&stalled), Ok(3));
    let promoted_again = switch(&mut pool, 3, 0, &mut stalled, &hardware);
    assert_eq!(promoted_again.hardware(), original.hardware());
    assert_eq!(pool.active_cpus(&stalled), Ok(11));
}

#[test]
fn deactivation_keeps_cached_tags_reserved_until_a_completed_broadcast() {
    let mut pool = Pool::try_new(2, 2, Global).unwrap();
    let hardware = RefCell::new(Hardware::default());
    let mut first = Context::new();
    assert_eq!(switch(&mut pool, 0, 1, &mut first, &hardware).hardware(), 1);
    pool.deactivate(0, || hardware.borrow_mut().active[0] = None)
        .unwrap();
    assert_eq!(pool.active_cpus(&first), Ok(0));
    assert_eq!(hardware.borrow().tlb.get(&1), Some(&1));
    for owner in 2..=3 {
        assert_eq!(
            switch(&mut pool, 1, owner, &mut Context::new(), &hardware).hardware(),
            owner as u16
        );
    }
    assert_eq!(hardware.borrow().flushes, 0);
    assert_eq!(
        switch(&mut pool, 0, 4, &mut Context::new(), &hardware).hardware(),
        1
    );
    assert_eq!(hardware.borrow().flushes, 1);
    // The stale original binding's old identifier now belongs to owner 4.
    // It must receive a different one, even though its cached hardware tag is 1.
    assert_eq!(switch(&mut pool, 1, 1, &mut first, &hardware).hardware(), 2);
    assert_eq!(pool.active_cpus(&first), Ok(2));
}

#[test]
fn mixed_switches_stops_and_reactivations_match_a_tlb_and_active_cpu_model() {
    let mut pool = Pool::try_new(3, 4, Global).unwrap();
    let hardware = RefCell::new(Hardware::default());
    let mut owners: [Context; 32] = core::array::from_fn(|_| Context::new());
    let mut seed = 0x3c6e_f372_fe94_f82bu64;
    for _ in 0..if cfg!(miri) { 300 } else { 10000 } {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let cpu = (seed >> 32) as usize % 4;
        if seed & 7 == 0 {
            pool.deactivate(cpu, || hardware.borrow_mut().active[cpu] = None)
                .unwrap();
        } else {
            let owner = (seed >> 16) as usize % owners.len();
            switch(&mut pool, cpu, owner, &mut owners[owner], &hardware);
        }
        for (owner, context) in owners.iter().enumerate() {
            let expected =
                hardware
                    .borrow()
                    .active
                    .iter()
                    .enumerate()
                    .fold(0, |set, (cpu, active)| {
                        if active.is_some_and(|(_, current)| current == owner) {
                            set | (1 << cpu)
                        } else {
                            set
                        }
                    });
            assert_eq!(pool.active_cpus(context), Ok(expected));
        }
    }
    assert!(hardware.borrow().flushes > 10);
}

#[derive(Default)]
struct Accounting {
    calls: AtomicUsize,
    bytes: AtomicUsize,
    fail_at: AtomicUsize,
    disabled: AtomicBool,
}
#[derive(Clone)]
struct CheckedAllocator(Arc<Accounting>);
// SAFETY: forwards unchanged layouts to Global; accounting is atomic and
// failed allocations return no storage. Clones share the same backend.
unsafe impl Allocator for CheckedAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let call = self.0.calls.fetch_add(1, Ordering::Relaxed);
        if self.0.disabled.load(Ordering::Relaxed) || call == self.0.fail_at.load(Ordering::Relaxed)
        {
            return Err(AllocError);
        }
        let block = Global.allocate(layout)?;
        self.0.bytes.fetch_add(layout.size(), Ordering::Relaxed);
        Ok(block)
    }
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.0.bytes.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the allocation came from Global with this layout.
        unsafe {
            Global.deallocate(ptr, layout);
        }
    }
}

#[test]
fn constructor_allocation_failures_refund_and_switching_needs_no_allocation() {
    for fail_at in 0..3 {
        let state = Arc::new(Accounting::default());
        state.fail_at.store(fail_at, Ordering::Relaxed);
        let result = Pool::try_new(3, 4, CheckedAllocator(state.clone()));
        if fail_at < 2 {
            assert!(matches!(result, Err(Error::OutOfMemory)));
        } else {
            let mut pool = result.unwrap();
            assert_eq!(state.calls.load(Ordering::Relaxed), 2);
            let bytes = state.bytes.load(Ordering::Relaxed);
            state.disabled.store(true, Ordering::Relaxed);
            for owner in 0..100 {
                let mut context = Context::new();
                pool.switch(owner % 4, &mut context, || {}, |_| {}).unwrap();
            }
            for cpu in 0..4 {
                pool.deactivate(cpu, || {}).unwrap();
            }
            assert_eq!(state.calls.load(Ordering::Relaxed), 2);
            assert_eq!(state.bytes.load(Ordering::Relaxed), bytes);
            drop(pool);
        }
        assert_eq!(state.bytes.load(Ordering::Relaxed), 0);
        assert_eq!(Arc::strong_count(&state), 1);
    }
}
