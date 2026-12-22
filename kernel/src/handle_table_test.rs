use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Handle, Instant, ObjInfoTopic, ObjKind, Rights, Status};
use axon_hal::{slab::SlabAllocator, sync::SpinLock};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant, RevokeStats},
    handle_table::HandleTable,
    handle_value::HandleCodec,
    quota::Quota,
    scope::{Scope, ScopedWeak},
};
use core::sync::atomic::{AtomicUsize, Ordering};

type Table = HandleTable<SlabAllocator>;
static CLOSED: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
static REENTER: SpinLock<Option<ScopedWeak<Table, SlabAllocator>>> = SpinLock::new(None);
struct Probe {
    header: ObjectHeader<SlabAllocator>,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        CLOSED.fetch_add(1, Ordering::Relaxed);
        let table = REENTER.lock().as_ref().and_then(ScopedWeak::upgrade);
        if let Some(table) = table {
            // Reenter the process lock after revocation removed the final entry.
            assert_eq!(table.info().live, 0);
            table.shutdown();
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}
fn grant(rights: Rights, badge: u64) -> Grant {
    Grant {
        rights,
        badge,
        expiry: Some(Instant(u64::MAX)),
    }
}
pub fn syscall() {
    use axon_abi::syscall::{request, response};
    use axon_syscall::{Basic, dispatch};
    struct SyscallObject(ObjectHeader<SlabAllocator>);
    impl KernelObject for SyscallObject {
        fn base(&self) -> &ObjectBase {
            self.0.base()
        }
    }
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let owner = Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 4,
            handles: 16,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap();
    let object = owner
        .create_object(ObjKind::Endpoint, |header| Ok(SyscallObject(header)))
        .unwrap();
    let tree = CapTree::new(&owner, object, grant(Rights::ALL, 0), crate::time::now()).unwrap();
    let table = Table::new(&owner, 4).unwrap();
    let root = table
        .insert_cap(&owner, tree.root(), crate::time::now())
        .unwrap();
    let read = table
        .attenuate(&owner, root, grant(Rights::READ, 1), crate::time::now())
        .unwrap();
    let mut handler = Basic::new(&owner, &table, crate::time::now).unwrap();
    let before = crate::time::now();
    let now = response::clock_get(dispatch(&mut handler, request::clock_get())).unwrap();
    assert!(now >= before && now <= crate::time::now());
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(read))),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        response::handle_revoke(dispatch(&mut handler, request::handle_revoke(read))),
        Err(Status::ACCESS_DENIED)
    );
    let mut stale = Handle::INVALID;
    for _ in 0..64 {
        let duplicate =
            response::handle_dup(dispatch(&mut handler, request::handle_dup(root))).unwrap();
        assert_ne!(duplicate, stale);
        assert_eq!(
            response::handle_close(dispatch(&mut handler, request::handle_close(stale))),
            Err(Status::BAD_HANDLE)
        );
        assert_eq!(
            response::handle_close(dispatch(&mut handler, request::handle_close(duplicate))),
            Ok(())
        );
        stale = duplicate;
    }
    assert_eq!(
        response::handle_revoke(dispatch(&mut handler, request::handle_revoke(root))),
        Ok(())
    );
    assert_eq!(table.info().live, 0);
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(read))),
        Err(Status::BAD_HANDLE)
    );
    drop((table, tree));
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
pub fn run() {
    fresh_batch();
    transfer();
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let page_tables = axon_hal::mmu::table_count();
    let closed = CLOSED.load(Ordering::Relaxed);
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    let owner = Scope::root(
        Quota {
            kernel_bytes: 16 * 1024 * 1024,
            objects: 8,
            handles: 4096,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap();
    let remote = owner
        .child(Quota {
            kernel_bytes: 4 * 1024 * 1024,
            objects: 4,
            handles: 1024,
            phys_pages: 0,
        })
        .unwrap();
    let object = remote
        .create_object(ObjKind::Endpoint, |header| Ok(Probe { header }))
        .unwrap();
    let tree = CapTree::new(&remote, object, grant(Rights::ALL, 0), crate::time::now()).unwrap();
    let a = owner.allocate_arc(Table::new(&owner, 6).unwrap()).unwrap();
    let b = Table::new(&remote, 7).unwrap();
    *REENTER.lock() = Some(Arc::downgrade(&a));
    let anchor = a
        .insert_cap(&owner, tree.root(), crate::time::now())
        .unwrap();
    let codec = HandleCodec::new(6);
    let mut previous = Handle::INVALID;
    for generation in 1..=255 {
        let handle = a.duplicate(&owner, anchor, crate::time::now()).unwrap();
        let parts = codec.decode(handle).unwrap();
        assert_eq!((parts.index, parts.generation.get()), (1, generation));
        assert_eq!(a.close(previous), Err(Status::BAD_HANDLE));
        assert!(a.lookup(handle, crate::time::now(), Rights::READ).is_ok());
        a.close(handle).unwrap();
        previous = handle;
    }
    assert_eq!(a.info().retired, 1);
    for bit in 0..32 {
        let corrupt = Handle::from_raw(anchor.as_raw() ^ (1 << bit));
        assert_eq!(
            a.lookup(corrupt, crate::time::now(), Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
    }
    // Allocate the test's handle list through its Scope too; no large arrays
    // are constructed on the 16 KiB kernel stack.
    let mut handles = Vec::new_in(owner.allocator());
    handles.try_reserve_exact(1025).unwrap();
    for index in 2..1027 {
        let handle = a.duplicate(&owner, anchor, crate::time::now()).unwrap();
        assert_eq!(codec.decode(handle).unwrap().index, index);
        handles.push(handle);
    }
    assert_eq!((a.info().pages, a.info().live), (2, 1026));
    assert_eq!(
        a.obj_info(anchor, ObjInfoTopic::Basic as u32, crate::time::now())
            .unwrap()
            .handles,
        1026
    );
    let saved = a
        .lookup(handles[1024], crate::time::now(), Rights::READ)
        .unwrap();
    let irq_enabled = axon_hal::sync::interrupts_enabled();
    assert!(a.lookup(anchor, crate::time::now(), Rights::READ).is_ok());
    assert_eq!(axon_hal::sync::interrupts_enabled(), irq_enabled);
    let branch = a
        .attenuate(
            &owner,
            anchor,
            grant(Rights::ALL, 0xface),
            crate::time::now(),
        )
        .unwrap();
    let leaf = a
        .attenuate(
            &owner,
            branch,
            grant(Rights::READ, 0xbeef),
            crate::time::now(),
        )
        .unwrap();
    assert_eq!(
        a.obj_info(leaf, ObjInfoTopic::Basic as u32, crate::time::now()),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        a.duplicate(&owner, leaf, crate::time::now()),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        a.lookup(leaf, Instant(u64::MAX), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    let branch_cap = a.lookup(branch, crate::time::now(), Rights::ALL).unwrap();
    let leaf_cap = a.lookup(leaf, crate::time::now(), Rights::READ).unwrap();
    assert_eq!(leaf_cap.grant().badge, 0xbeef);
    let remote_branch = b
        .insert_cap(&remote, &branch_cap, crate::time::now())
        .unwrap();
    let remote_leaf = b
        .insert_cap(&remote, &leaf_cap, crate::time::now())
        .unwrap();
    assert_eq!(remote.info().quota.used.handles, 2);
    assert_eq!(
        a.revoke(branch, crate::time::now()),
        Ok(RevokeStats {
            nodes: 2,
            handles: 4
        })
    );
    for (table, handle) in [
        (&*a, branch),
        (&*a, leaf),
        (&b, remote_branch),
        (&b, remote_leaf),
    ] {
        assert_eq!(
            table.lookup(handle, crate::time::now(), Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
    }
    assert_eq!((a.info().live, b.info().live), (1026, 0));
    assert_eq!(remote.info().quota.used.handles, 0);
    // Scope disposal now automatically closes its registered handles. Exhaust
    // byte budgets instead to keep this test focused on allocation-free cap
    // revocation; Scope-driven cleanup has its own integration test.
    let remote_budget = remote
        .reserve(Quota::kernel_bytes(
            remote.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let owner_budget = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    assert_eq!(
        a.duplicate(&owner, anchor, crate::time::now()),
        Err(Status::NO_MEMORY)
    );
    let typed = a
        .lookup_object::<Probe>(anchor, crate::time::now(), Rights::INSPECT)
        .unwrap();
    assert_eq!(typed.info().handles, 1026);
    assert_eq!(
        a.lookup_object::<axon_object::notification::Notification<SlabAllocator>>(
            anchor,
            crate::time::now(),
            Rights::INSPECT,
        )
        .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        a.revoke(anchor, crate::time::now()),
        Ok(RevokeStats {
            nodes: 1,
            handles: 1026
        })
    );
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1);
    assert_eq!(owner.info().quota.used.handles, 0);
    for handle in handles.iter().copied() {
        assert_eq!(
            a.lookup(handle, crate::time::now(), Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
    }
    assert!(a.info().closed); // final-handle callback reentered shutdown
    assert_eq!(
        a.lookup_object::<Probe>(anchor, crate::time::now(), Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(typed.info().handles, 0); // A prior lookup still retains its object.
    drop((handles, a, b, branch_cap, leaf_cap, tree, typed));
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed);
    drop(saved);
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed);
    owner.begin_dispose();
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + 1);
    let weak = REENTER.lock().take();
    drop(weak);
    drop((remote_budget, owner_budget));
    assert_eq!(remote.info().quota.used, Quota::ZERO);
    remote.begin_dispose();
    remote.try_finish_dispose().unwrap();
    drop(remote);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), page_tables);
    crate::kprintln!(
        "HANDLE TABLE PASS: 2 levels, 255 generations, authority checks, cross-table revocation and complete reclamation"
    );
}

fn transfer() {
    struct TransferObject(ObjectHeader<SlabAllocator>);
    impl KernelObject for TransferObject {
        fn base(&self) -> &ObjectBase {
            self.0.base()
        }
        fn on_last_handle_closed(&self) {
            assert_eq!(axon_hal::sync::preempt_count(), 0);
        }
    }
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let owner = Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 4,
            handles: 8,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap();
    let receiver = owner
        .child(Quota {
            kernel_bytes: 1 << 20,
            handles: 4,
            ..Quota::ZERO
        })
        .unwrap();
    let object = owner
        .create_object(ObjKind::Endpoint, |header| Ok(TransferObject(header)))
        .unwrap();
    let cap = CapTree::new(
        &owner,
        object,
        grant(Rights::READ | Rights::TRANSFER, 0xface),
        crate::time::now(),
    )
    .unwrap();
    let from = Table::new(&owner, 1).unwrap();
    let to = Table::new(&receiver, 2).unwrap();
    let original = from
        .insert_cap(&owner, cap.root(), crate::time::now())
        .unwrap();
    let mut passed = true;
    for _ in 0..260 {
        let pending = from
            .prepare_transfer(original, &to, &receiver, crate::time::now())
            .unwrap();
        passed &= to
            .lookup(pending.handle(), crate::time::now(), Rights::NONE)
            .is_err();
        passed &= to.close(pending.handle()) == Err(Status::BAD_HANDLE);
        drop(pending);
        passed &= to.info().live == 0 && to.info().retired == 0;
        passed &= cap.root().object().info().handles == 1;
        passed &= from
            .lookup(original, crate::time::now(), Rights::READ)
            .is_ok();
    }
    let mut pending = from
        .prepare_transfer(original, &to, &receiver, crate::time::now())
        .unwrap();
    let target = pending.handle();
    let from_limit = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let to_limit = receiver
        .reserve(Quota::kernel_bytes(
            receiver.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    pending.commit(crate::time::now()).unwrap();
    drop(pending);
    passed &= owner.info().quota.used.handles == 0 && receiver.info().quota.used.handles == 1;
    passed &= from
        .lookup(original, crate::time::now(), Rights::NONE)
        .is_err();
    let incoming = to.lookup(target, crate::time::now(), Rights::READ).unwrap();
    passed &= incoming.id() == cap.root().id() && incoming.grant().badge == 0xface;
    let parts = HandleCodec::new(2).decode(target).unwrap();
    passed &= (parts.index, parts.generation.get()) == (0, 1);
    to.close(target).unwrap();
    drop((from_limit, to_limit, incoming, from, to, cap));
    receiver.begin_dispose();
    receiver.try_finish_dispose().unwrap();
    drop(receiver);
    owner.begin_dispose();
    passed &= owner.info().quota.used == Quota::ZERO;
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert!(passed);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
}

fn fresh_batch() {
    struct BatchObject(ObjectHeader<SlabAllocator>);
    impl KernelObject for BatchObject {
        fn base(&self) -> &ObjectBase {
            self.0.base()
        }
        fn on_last_handle_closed(&self) {
            assert_eq!(axon_hal::sync::preempt_count(), 0);
        }
    }
    fn fresh(owner: &Scope<SlabAllocator>) -> [CapTree<SlabAllocator>; 3] {
        core::array::from_fn(|_| {
            let object = owner
                .create_object(ObjKind::Endpoint, |header| Ok(BatchObject(header)))
                .unwrap();
            CapTree::new(owner, object, grant(Rights::ALL, 0), crate::time::now()).unwrap()
        })
    }
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let owner = Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 4,
            handles: 8,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap();
    let table = Table::new(&owner, 3).unwrap();
    let held = owner
        .reserve(Quota {
            handles: 6,
            ..Quota::ZERO
        })
        .unwrap();
    let mut rolled_back = true;
    for _ in 0..260 {
        let child = owner
            .child(Quota {
                kernel_bytes: 128 << 10,
                objects: 3,
                ..Quota::ZERO
            })
            .unwrap();
        let trees = fresh(&child);
        let result = table.insert_new_caps(
            &owner,
            trees.each_ref().map(CapTree::root),
            crate::time::now(),
        );
        rolled_back &= result == Err(Status::NO_MEMORY);
        rolled_back &= table.info().live == 0 && table.info().retired == 0;
        rolled_back &= owner.info().quota.used.handles == 6;
        rolled_back &= trees
            .iter()
            .all(|tree| tree.root().object().info().handles == 0);
        drop(trees);
        child.begin_dispose();
        rolled_back &= child.info().quota.used == Quota::ZERO;
        child.try_finish_dispose().unwrap();
    }
    drop(held);
    let trees = fresh(&owner);
    let handles = table
        .insert_new_caps(
            &owner,
            trees.each_ref().map(CapTree::root),
            crate::time::now(),
        )
        .unwrap();
    let mut published = table.info().live == 3;
    for (index, handle) in handles.into_iter().enumerate() {
        let parts = HandleCodec::new(3).decode(handle).unwrap();
        published &= (parts.index, parts.generation.get()) == (index as u32, 1);
        published &= table
            .lookup(handle, crate::time::now(), Rights::ALL)
            .unwrap()
            .id()
            == trees[index].root().id();
    }
    for handle in handles {
        table.close(handle).unwrap();
    }
    drop((table, trees));
    owner.begin_dispose();
    let reclaimed = owner.info().quota.used == Quota::ZERO;
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert!(rolled_back && published && reclaimed);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
}
