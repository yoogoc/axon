#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;

use axon_abi::{
    Handle, Instant, ObjKind, Rights, Status,
    syscall::{request, response},
};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant},
    endpoint::Endpoint,
    handle_table::HandleTable,
    quota::Quota,
    scope::Scope,
};
use axon_syscall::{Basic, dispatch};
use std::cell::Cell;
use support::TestAllocator;
type Owner = Scope<TestAllocator>;
type Table = HandleTable<TestAllocator>;
struct Object(ObjectHeader<TestAllocator>);
impl KernelObject for Object {
    fn base(&self) -> &ObjectBase {
        self.0.base()
    }
}
fn root_scope(backend: &TestAllocator, handles: u64) -> Owner {
    Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 16,
            handles,
            phys_pages: 0,
        },
        backend.clone(),
    )
    .unwrap()
}
fn tree(owner: &Owner, rights: Rights, expiry: Option<Instant>) -> CapTree<TestAllocator> {
    let object = owner
        .create_object(ObjKind::Endpoint, |header| Ok(Object(header)))
        .unwrap();
    CapTree::new(
        owner,
        object,
        Grant {
            rights,
            expiry,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap()
}
fn reclaim(owner: Owner) {
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
}
fn empty(backend: &TestAllocator) {
    let (frames, slab) = backend.stats();
    assert_eq!(frames.free_pages, frames.total_pages);
    assert_eq!(slab, axon_kmem::slab::SlabStats::default());
    assert_eq!(backend.owners(), 1);
}
#[test]
fn async_reply_copyout_retries_without_reissuing_the_request() {
    use axon_abi::{MsgHeader, ipc::FRAME_PREFIX};
    use axon_object::{ObjectRef, port::Port};
    use axon_syscall::{UserMemory, ipc};
    struct Memory([u8; 128]);
    impl UserMemory for Memory {
        fn read(&mut self, address: u64, out: &mut [u8]) -> Result<(), Status> {
            let at = address as usize;
            out.copy_from_slice(&self.0[at..at + out.len()]);
            Ok(())
        }
        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Status> {
            let at = address as usize;
            self.0
                .get_mut(at..at + bytes.len())
                .ok_or(Status::INVALID_ADDRESS)?
                .copy_from_slice(bytes);
            Ok(())
        }
    }
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 8);
    {
        let table = owner.allocate_arc(Table::new(&owner, 2).unwrap()).unwrap();
        let now = || Instant(1);
        let publish = |object: ObjectRef<TestAllocator>| {
            let grant = Grant {
                rights: Rights::ALL,
                expiry: None,
                badge: 41,
            };
            let cap = CapTree::new(&owner, object, grant, now()).unwrap();
            table.insert_cap(&owner, cap.root(), now()).unwrap()
        };
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 1).unwrap();
        let handle = publish(port.clone());
        let header = MsgHeader {
            len: 80,
            method: 3,
            ..Default::default()
        };
        let mut memory = Memory([42; 128]);
        let message = ipc::snapshot(&owner, &table, &mut memory, header, 8, now).unwrap();
        memory.0.fill(0);
        table
            .ipc_call_async(&owner, publish(ep.clone()), message, handle, 17, now())
            .unwrap();
        let request = Endpoint::receive(&ep).unwrap();
        request.reply.unwrap().send(request.message).unwrap();
        let token = port.try_recv().unwrap().data[0];
        let mut take =
            |output| ipc::take_reply(&owner, &table, &mut memory, handle, token, output, now);
        assert_eq!(take((8, 103)), Err(Status::NO_RESOURCES));
        assert_eq!(take((64, 104)), Err(Status::INVALID_ADDRESS));
        assert_eq!(take((8, 104)), Ok(()));
        assert_eq!(take((0, 0)), Err(Status::NOT_FOUND));
        assert_eq!(
            &memory.0[8..8 + FRAME_PREFIX],
            &ipc::prefix(header, 0).unwrap()
        );
        assert_eq!(&memory.0[8 + FRAME_PREFIX..112], &[42; 80]);
    }
    reclaim(owner);
    empty(&backend);
}

#[test]
fn ipc_send_enqueues_one_way_message_and_validates_protocol() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 8);
    let table = Table::new(&owner, 2).unwrap();
    let endpoint = Endpoint::with_protocol(&owner, 7, |ep| Ok(ep.clone())).unwrap();
    let cap = CapTree::new(
        &owner,
        endpoint.clone(),
        Grant {
            rights: Rights::WRITE,
            expiry: None,
            badge: 41,
        },
        Instant(0),
    )
    .unwrap();
    let handle = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    let mut handler = Basic::new(&owner, &table, || Instant(1)).unwrap();
    let header = axon_abi::MsgHeader {
        protocol: 7,
        flags: axon_abi::MsgHeader::ONEWAY,
        ..Default::default()
    };
    let [lo, hi] = header.words().unwrap();
    assert_eq!(
        response::ipc_send(dispatch(&mut handler, request::ipc_send(handle, lo, hi, 0))),
        Ok(())
    );
    let delivery = Endpoint::receive(&endpoint).unwrap();
    assert_eq!(delivery.badge, 41);
    assert_eq!(delivery.message.header(), header);
    assert_eq!(
        response::ipc_send(dispatch(
            &mut handler,
            request::ipc_send(handle, lo ^ 1, hi, 0)
        )),
        Err(Status::PROTOCOL_MISMATCH)
    );
    drop((table, cap, endpoint));
    reclaim(owner);
    empty(&backend);
}

#[test]
fn ipc_send_rejects_calls_and_payloads() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 8);
    let table = Table::new(&owner, 1).unwrap();
    let endpoint = Endpoint::with_protocol(&owner, 3, |ep| Ok(ep.clone())).unwrap();
    let cap = CapTree::new(
        &owner,
        endpoint,
        Grant {
            rights: Rights::WRITE,
            expiry: None,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap();
    let handle = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    let mut handler = Basic::new(&owner, &table, || Instant(1)).unwrap();
    let header = axon_abi::MsgHeader {
        protocol: 3,
        len: 1,
        ..Default::default()
    };
    let [lo, hi] = header.words().unwrap();
    assert_eq!(
        response::ipc_send(dispatch(&mut handler, request::ipc_send(handle, lo, hi, 0))),
        Err(Status::INVALID_ARGS)
    );
    drop((table, cap));
    reclaim(owner);
    empty(&backend);
}

#[test]
fn ipc_call_validates_message_and_reports_pending_call() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 8);
    let table = Table::new(&owner, 1).unwrap();
    let endpoint = Endpoint::with_protocol(&owner, 9, |ep| Ok(ep.clone())).unwrap();
    let cap = CapTree::new(
        &owner,
        endpoint.clone(),
        Grant {
            rights: Rights::WRITE,
            expiry: None,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap();
    let handle = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    let mut handler = Basic::new(&owner, &table, || Instant(1)).unwrap();
    let header = axon_abi::MsgHeader {
        protocol: 9,
        ..Default::default()
    };
    let [lo, hi] = header.words().unwrap();
    assert_eq!(
        response::ipc_call(dispatch(
            &mut handler,
            request::ipc_call(handle, lo, hi, 0, 0, Instant(10))
        )),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        response::ipc_call(dispatch(
            &mut handler,
            request::ipc_call(handle, lo, hi, 0, 0, Instant(1))
        )),
        Err(Status::TIMED_OUT)
    );
    let wrong = axon_abi::MsgHeader {
        protocol: 8,
        ..Default::default()
    };
    let [wrong_lo, wrong_hi] = wrong.words().unwrap();
    assert_eq!(
        response::ipc_call(dispatch(
            &mut handler,
            request::ipc_call(handle, wrong_lo, wrong_hi, 0, 0, Instant(10))
        )),
        Err(Status::PROTOCOL_MISMATCH)
    );
    drop((table, cap, endpoint));
    reclaim(owner);
    empty(&backend);
}

#[test]
fn restricted_handles_keep_identity_badge_expiry_and_parent_revocation() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 16);
    let table = Table::new(&owner, 3).unwrap();
    let tree = tree(&owner, Rights::ALL, None);
    let root = table.insert_cap(&owner, tree.root(), Instant(0)).unwrap();
    let grant = Grant {
        rights: Rights::READ | Rights::DUP,
        expiry: Some(Instant(8)),
        badge: 37,
    };
    let h = table.attenuate(&owner, root, grant, Instant(1)).unwrap();
    let mut handler = Basic::new(&owner, &table, || Instant(2)).unwrap();
    let mut restrict = |h, bits| {
        response::handle_restrict(dispatch(&mut handler, request::handle_restrict(h, bits)))
    };
    assert_eq!(restrict(h, 1 << 31), Err(Status::INVALID_ARGS));
    assert_eq!(
        restrict(h, Rights::WRITE.bits()),
        Err(Status::ACCESS_DENIED)
    );
    let child = restrict(h, Rights::READ.bits()).unwrap();
    assert_eq!(restrict(child, 0), Err(Status::ACCESS_DENIED));
    table.close(h).unwrap();
    let cap = table.lookup(child, Instant(7), Rights::READ).unwrap();
    assert_eq!(
        cap.grant(),
        Grant {
            rights: Rights::READ,
            ..grant
        }
    );
    assert_eq!(cap.object().koid(), tree.root().object().koid());
    assert_eq!(cap.check(Instant(8), Rights::READ), Err(Status::BAD_HANDLE));
    table.revoke(root, Instant(3)).unwrap();
    assert_eq!(table.info().live, 0);
    drop((cap, table, tree));
    reclaim(owner);
    empty(&backend);
}

#[test]
fn rights_expiry_and_stale_handles_are_checked_by_real_operations() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 16);
    let table = Table::new(&owner, 3).unwrap();
    let tree = tree(&owner, Rights::ALL, Some(Instant(10)));
    let root = table.insert_cap(&owner, tree.root(), Instant(0)).unwrap();
    let read = table
        .attenuate(
            &owner,
            root,
            Grant {
                rights: Rights::READ,
                expiry: Some(Instant(10)),
                badge: 0,
            },
            Instant(0),
        )
        .unwrap();
    let now = Cell::new(9);
    let samples = Cell::new(0);
    let mut handler = Basic::new(&owner, &table, || {
        // Reenter the table: the handler must sample time outside its lock.
        let _ = table.info();
        samples.set(samples.get() + 1);
        Instant(now.get())
    })
    .unwrap();
    assert_eq!(
        response::clock_get(dispatch(&mut handler, request::clock_get())),
        Ok(Instant(9))
    );
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(read))),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        response::handle_revoke(dispatch(&mut handler, request::handle_revoke(read))),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        response::thread_exit(dispatch(&mut handler, request::thread_exit())),
        Err(Status::BAD_STATE)
    );
    for call in [
        request::thread_read_state(root, 1, 4096, 288),
        request::thread_write_state(root, 1, 4096, 288),
        request::thread_kick(root),
        request::thread_start(root, 4096, 8192, 1, 2),
        request::thread_create(root, 0, 0),
        request::proc_create(root, 0, 0, 0, 0, 0, 0),
        request::proc_start(root, root, 4096, 8192, 0, root),
        request::proc_bind_exception_port(root, Handle::INVALID),
        request::thread_resume_exception(root, 1),
        request::scope_info(root, 4096, 200),
    ] {
        assert_eq!(
            dispatch(&mut handler, call),
            axon_abi::syscall::Reply::error(Status::BAD_STATE)
        );
    }
    let duplicate =
        response::handle_dup(dispatch(&mut handler, request::handle_dup(root))).unwrap();
    assert_ne!(duplicate, root);
    assert_eq!(
        table.lookup(root, Instant(9), Rights::ALL).unwrap().id(),
        table
            .lookup(duplicate, Instant(9), Rights::ALL)
            .unwrap()
            .id()
    );
    now.set(10);
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(root))),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        response::handle_revoke(dispatch(&mut handler, request::handle_revoke(root))),
        Err(Status::BAD_HANDLE)
    );
    let before = samples.get();
    for handle in [root, read, duplicate] {
        assert_eq!(
            response::handle_close(dispatch(&mut handler, request::handle_close(handle))),
            Ok(())
        );
        assert_eq!(
            response::handle_close(dispatch(&mut handler, request::handle_close(handle))),
            Err(Status::BAD_HANDLE)
        );
    }
    assert_eq!(samples.get(), before);
    assert_eq!(owner.info().quota.used.handles, 0);
    drop((table, tree));
    reclaim(owner);
    empty(&backend);
}
#[test]
fn revocation_reaches_other_tables_and_scope_disposal_withdraws_live_handlers() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 16);
    let other = root_scope(&backend, 16);
    let table = Table::new(&owner, 1).unwrap();
    let remote = Table::new(&other, 2).unwrap();
    let tree = tree(&owner, Rights::ALL, None);
    let root = table.insert_cap(&owner, tree.root(), Instant(0)).unwrap();
    let derived = table
        .attenuate(
            &owner,
            root,
            Grant {
                rights: Rights::DUP,
                expiry: None,
                badge: 1,
            },
            Instant(0),
        )
        .unwrap();
    let cap = table.lookup(derived, Instant(0), Rights::DUP).unwrap();
    let remote_handle = remote.insert_cap(&other, &cap, Instant(0)).unwrap();
    let mut local = Basic::new(&owner, &table, || Instant(1)).unwrap();
    let mut distant = Basic::new(&other, &remote, || Instant(1)).unwrap();
    assert_eq!(
        response::handle_revoke(dispatch(&mut local, request::handle_revoke(root))),
        Ok(())
    );
    assert_eq!((table.info().live, remote.info().live), (0, 0));
    assert_eq!(
        response::handle_dup(dispatch(&mut distant, request::handle_dup(remote_handle))),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        response::handle_revoke(dispatch(&mut local, request::handle_revoke(root))),
        Err(Status::BAD_HANDLE)
    );
    drop((cap, tree));
    let fresh = self::tree(&owner, Rights::ALL, None);
    let handle = table.insert_cap(&owner, fresh.root(), Instant(1)).unwrap();
    owner.begin_dispose();
    assert_eq!(
        response::handle_dup(dispatch(&mut local, request::handle_dup(handle))),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        response::handle_close(dispatch(&mut local, request::handle_close(handle))),
        Err(Status::BAD_HANDLE)
    );
    drop((table, remote, fresh));
    reclaim(owner);
    reclaim(other);
    empty(&backend);
}
#[test]
fn wrong_account_and_allocation_failure_cannot_publish_or_leak_a_duplicate() {
    let backend = TestAllocator::new();
    let owner = root_scope(&backend, 1);
    let foreign = root_scope(&backend, 16);
    let table = Table::new(&owner, 0).unwrap();
    assert!(matches!(
        Basic::new(&foreign, &table, || Instant(0)),
        Err(Status::INVALID_ARGS)
    ));
    let tree = tree(&owner, Rights::ALL, None);
    let handle = table.insert_cap(&owner, tree.root(), Instant(0)).unwrap();
    let before = owner.info().quota.used;
    let mut handler = Basic::new(&owner, &table, || Instant(1)).unwrap();
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(handle))),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(owner.info().quota.used, before);
    backend.fail(true);
    assert_eq!(
        response::handle_dup(dispatch(&mut handler, request::handle_dup(handle))),
        Err(Status::NO_MEMORY)
    );
    backend.fail(false);
    assert_eq!(owner.info().quota.used, before);
    assert_eq!(table.info().live, 1);
    assert_eq!(
        response::handle_close(dispatch(
            &mut handler,
            request::handle_close(Handle::INVALID)
        )),
        Err(Status::BAD_HANDLE)
    );
    drop((table, tree));
    reclaim(owner);
    reclaim(foreign);
    empty(&backend);
}
