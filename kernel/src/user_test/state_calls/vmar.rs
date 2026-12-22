//! Native EL0 mappings retain the VMO grant used by each vmar_map SVC.
use super::*;
use axon_abi::syscall::response;

const WRITABLE: u64 = 1 << 0;
const EXECUTABLE: u64 = 1 << 1;
const FIXED: u64 = 1 << 4;

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "vmar-client")?;
    let resources = caller.process.resources().map_err(|_| "vmar resources")?;
    let now = crate::time::now();
    let grant = |rights| Grant {
        rights,
        badge: 0,
        expiry: None,
    };
    let publish = |object, rights| {
        let cap = CapTree::new(&caller.scope, object, grant(rights), now)?;
        resources.handles.insert_cap(&caller.scope, cap.root(), now)
    };
    let region = publish(caller.root_vmar.clone(), Rights::MAP).map_err(|_| "vmar handle")?;
    let data = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmar data")?;
    let writable = publish(
        data.clone(),
        Rights::MAP | Rights::READ | Rights::WRITE | Rights::DUP,
    )
    .map_err(|_| "vmar writable handle")?;
    let attenuate = |rights| {
        resources
            .handles
            .attenuate(&caller.scope, writable, grant(rights), now)
            .map_err(|_| "vmar attenuate")
    };
    let map_only = attenuate(Rights::MAP)?;
    let read_only = attenuate(Rights::MAP | Rights::READ)?;

    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmar code")?;
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmar report")?;
    write(&report, 0, &[0xff; 4096])?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks.try_reserve_exact(16).map_err(|_| "vmar tasks")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "vmar-anchor", 20)
            .map_err(|_| "vmar anchor")?,
    );
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let before = caller.root_vmar.vmar_info();
        let fixed = |handle, address, flags| {
            calls::vmar_map(
                region,
                handle,
                address - before.range.start,
                0,
                4096,
                FIXED | flags,
            )
        };
        for (handle, flags) in [
            (map_only, 0),
            (read_only, WRITABLE),
            (read_only, EXECUTABLE),
        ] {
            client.invoke(fixed(handle, DATA, flags), Status::ACCESS_DENIED)?;
            if caller.root_vmar.vmar_info() != before {
                return Err("denied vmar_map published a mapping");
            }
        }
        client.invoke(calls::handle_close(map_only), Status::OK)?;

        // Two RO aliases of the same VMO must keep independent ceilings even
        // after the last VMO handle has been closed.
        let mapping = |address| {
            caller
                .root_vmar
                .lookup(address)
                .map(|view| view.info)
                .map_err(|_| "vmar missing mapping")
        };
        for (handle, address) in [(read_only, DATA), (writable, DATA + 4096)] {
            let pending = client.start(fixed(handle, address, 0))?;
            let reply = client.reply(pending, Status::OK)?;
            let info = mapping(address)?;
            if response::vmar_map(reply) != Ok(address)
                || reply.registers[2..] != [0; 6]
                || info.vmo != data.koid()
                || info.flags != MapFlags::USER_RO
            {
                return Err("vmar_map RO reply or mapping");
            }
            client.invoke(calls::handle_close(handle), Status::OK)?;
        }
        let original = mapping(DATA)?;
        if resources.handles.info().live != 1
            || original.flags != MapFlags::USER_RO
            || mapping(DATA + 4096)?.flags != MapFlags::USER_RO
        {
            return Err("VMO close retained a handle or changed mapping permissions");
        }
        for flags in [WRITABLE, EXECUTABLE] {
            client.invoke(
                calls::vmar_protect(region, DATA, 4096, flags),
                Status::ACCESS_DENIED,
            )?;
            if mapping(DATA)? != original {
                return Err("denied vmar_protect changed RO mapping");
            }
        }
        client.invoke(
            calls::vmar_protect(region, DATA + 4096, 4096, WRITABLE),
            Status::OK,
        )?;
        if mapping(DATA + 4096)?.flags != MapFlags::USER_RW || mapping(DATA)? != original {
            return Err("vmar_protect did not upgrade only the writable grant");
        }
        for address in [DATA, DATA + 4096] {
            client.invoke(calls::vmar_unmap(region, address, 4096), Status::OK)?;
        }
        client.invoke(calls::handle_close(region), Status::OK)?;
        if caller.root_vmar.vmar_info() != before || resources.handles.info().live != 0 {
            return Err("vmar retained mappings or handles");
        }
        Ok(())
    })();
    caller.process.terminate(Status::CANCELED.as_raw());
    let reaped = dispose::until(|| {
        tasks
            .iter()
            .all(|t| t.thread_info().state == ThreadState::Terminated)
    });
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        tasks,
        resources,
        code,
        report,
        data,
        caller.process,
        caller.root_vmar,
    ));
    caller.scope.begin_dispose();
    let disposed = dispose::until(|| caller.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT));
    result?;
    reaped?;
    disposed?;
    caller
        .scope
        .try_finish_dispose()
        .map_err(|_| "vmar caller receipts")
}
