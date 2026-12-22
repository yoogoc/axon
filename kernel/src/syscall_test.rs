use axon_abi::{
    Handle, ObjKind, Rights, Status,
    syscall::{Call, Reply, number, request, response},
};
use axon_hal::{slab::SlabAllocator, user_context::syscall_probe};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    quota::Quota,
    scope::Scope,
};
use axon_syscall::{Basic, Handler, dispatch_context};
type Result<T = ()> = core::result::Result<T, &'static str>;
struct Object(ObjectHeader<SlabAllocator>);
impl KernelObject for Object {
    fn base(&self) -> &ObjectBase {
        self.0.base()
    }
}
fn call(handler: &mut impl Handler, call: Call) -> Result<Reply> {
    syscall_probe(call.number, call.args, |context| {
        dispatch_context(handler, context)
    })
    .map(|registers| Reply { registers })
}
fn error(handler: &mut impl Handler, call_args: Call, status: Status) -> Result {
    if call(handler, call_args)? != Reply::error(status) {
        return Err("EL0 syscall error/result clearing");
    }
    Ok(())
}
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}
fn exercise() -> Result {
    // Cover all eight result registers with nonzero values before the ordinary
    // handlers, which currently return at most one additional scalar.
    let words = core::array::from_fn(|i| 0xfedc_0000_0000_0000 | i as u64);
    if syscall_probe(u64::MAX, [u64::MAX; 8], |context| context.complete(words))? != words {
        return Err("EL0 eight-register reply");
    }
    let owner = Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 4,
            handles: 3,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .map_err(|_| "syscall Scope")?;
    let result = (|| {
        let object = owner
            .create_object(ObjKind::Endpoint, |header| Ok(Object(header)))
            .map_err(|_| "syscall object")?;
        let tree = CapTree::new(&owner, object, grant(Rights::ALL), crate::time::now())
            .map_err(|_| "syscall capability")?;
        let table = HandleTable::new(&owner, 6).map_err(|_| "syscall handles")?;
        let root = table
            .insert_cap(&owner, tree.root(), crate::time::now())
            .map_err(|_| "syscall root handle")?;
        let read = table
            .attenuate(&owner, root, grant(Rights::READ), crate::time::now())
            .map_err(|_| "syscall read handle")?;
        let mut handler =
            Basic::new(&owner, &table, crate::time::now).map_err(|_| "syscall handler")?;
        let before = crate::time::now();
        let clock = call(
            &mut handler,
            Call {
                number: number::CLOCK_GET,
                args: [u64::MAX; 8],
            },
        )?;
        let observed = response::clock_get(clock).map_err(|_| "EL0 clock result")?;
        if observed < before || observed > crate::time::now() || clock.registers[2..] != [0; 6] {
            return Err("EL0 clock value or unused result registers");
        }
        error(
            &mut handler,
            request::handle_dup(read),
            Status::ACCESS_DENIED,
        )?;
        error(
            &mut handler,
            request::handle_revoke(read),
            Status::ACCESS_DENIED,
        )?;
        for number in [u64::MAX, (1 << 32) | number::HANDLE_REVOKE] {
            error(
                &mut handler,
                Call {
                    number,
                    args: [u64::from(root.as_raw()); 8],
                },
                Status::NOT_SUPPORTED,
            )?;
        }
        error(
            &mut handler,
            Call {
                number: number::HANDLE_CLOSE,
                args: [(1 << 32) | u64::from(root.as_raw()); 8],
            },
            Status::INVALID_ARGS,
        )?;
        error(
            &mut handler,
            request::handle_close(Handle::INVALID),
            Status::BAD_HANDLE,
        )?;
        let duplicated = call(&mut handler, request::handle_dup(root))?;
        let duplicate = response::handle_dup(duplicated).map_err(|_| "EL0 handle duplicate")?;
        if duplicate == root || table.info().live != 3 || duplicated.registers[2..] != [0; 6] {
            return Err("EL0 duplicate handle/publication");
        }
        let charges = owner.info().quota.used;
        error(&mut handler, request::handle_dup(root), Status::NO_MEMORY)?;
        if owner.info().quota.used != charges || table.info().live != 3 {
            return Err("EL0 failed duplicate leaked");
        }
        if call(&mut handler, request::handle_close(duplicate))? != Reply::success([0; 7]) {
            return Err("EL0 close result");
        }
        error(
            &mut handler,
            request::handle_close(duplicate),
            Status::BAD_HANDLE,
        )?;
        if call(&mut handler, request::handle_revoke(root))? != Reply::success([0; 7]) {
            return Err("EL0 revoke result");
        }
        if table.info().live != 0 {
            return Err("EL0 revoke left live handles");
        }
        error(&mut handler, request::handle_dup(read), Status::BAD_HANDLE)?;
        Ok(())
    })();
    owner.begin_dispose();
    if owner.info().quota.used != Quota::ZERO {
        return Err("EL0 syscall retained Scope quota");
    }
    owner
        .try_finish_dispose()
        .map_err(|_| "EL0 syscall Scope finish")?;
    result
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slab = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let result = exercise();
    // Check/report only after both HAL scratch roots and object owners retired.
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slab);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    result.expect("EL0 native syscall roundtrip");
}
