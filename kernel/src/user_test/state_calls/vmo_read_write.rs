use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::{scope::ScopeState, scope_object::ScopeObject};
use axon_vm::vmo::VmoKind;
type Controller = ScopeObject<SlabAllocator>;
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}
/// Address past REPORT and WAIT for the user read/write buffer.
const BUFFER: u64 = DATA + 0xc000;

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "vmo-rw-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "vmo rw caller resources")?;
    // Target scope that will own the VMO.
    let target = root
        .child(Quota {
            kernel_bytes: 2 << 20,
            objects: 16,
            handles: 0,
            phys_pages: 8,
        })
        .map_err(|_| "vmo rw target")?;
    let (controller, target_handle) = Controller::adopt_with(root, target, |controller| {
        let cap = CapTree::new(
            root,
            controller.clone(),
            grant(Rights::ALL),
            crate::time::now(),
        )?;
        Ok((
            controller.clone(),
            resources
                .handles
                .insert_cap(&caller.scope, cap.root(), crate::time::now())?,
        ))
    })
    .map_err(|_| "vmo rw target publication")?;

    // Code VMO: SVC trampoline that stores results to the report page.
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmo rw code")?;
    let mut words = alloc::vec![0xd400_0001]; // SVC #0
    for i in 0..4 {
        // STP x(2i), x(2i+1), [x20, #(16*i)]
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000); // B .
    program(&code, &words)?;

    // Report and buffer VMOs.
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmo rw report")?;
    write(&report, 0, &[0xff; 4096])?;
    let buffer_vmo = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmo rw buffer")?;
    // Pre-fill the first 128 bytes of the buffer with a known pattern.
    let pattern: alloc::vec::Vec<u8> = (0..128).map(|i| (i * 3 + 0x11) as u8).collect();
    write(&buffer_vmo, 0, &pattern)?;

    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &buffer_vmo, BUFFER, 4096, MapFlags::USER_RW)?;

    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(32)
        .map_err(|_| "vmo rw task tracking")?;
    // Anchor thread to keep process alive between invocations.
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "vmo-rw-anchor", 20)
            .map_err(|_| "vmo rw anchor")?,
    );

    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };

        // ---- Step 1: Create a VMO in the target scope (1 page) ----
        let pending = client.start(calls::vmo_create(target_handle, 4096))?;
        let reply = client.reply(pending, Status::OK)?;
        let vmo_handle =
            response::vmo_create(reply).map_err(|_| "vmo rw create returned handle")?;

        // ---- Step 2: vmo_write 128 bytes from BUFFER into the VMO ----
        client.invoke(calls::vmo_write(vmo_handle, 0, BUFFER, 128), Status::OK)?;

        // ---- Step 3: Clear the user buffer (write zeros) ----
        write(&buffer_vmo, 0, &[0u8; 128]).map_err(|_| "vmo rw clear buffer")?;

        // ---- Step 4: vmo_read 128 bytes from the VMO back into BUFFER+256 ----
        client.invoke(
            calls::vmo_read(vmo_handle, 0, BUFFER + 256, 128),
            Status::OK,
        )?;

        // ---- Step 5: Verify the round-trip from the kernel side ----
        let mut readback = [0u8; 128];
        read(&buffer_vmo, 256, &mut readback)?;
        if readback[..] != pattern[..] {
            return Err("vmo rw round-trip data mismatch");
        }

        // ---- Step 6: Error cases ----

        // Read-only attenuated handle rejects write.
        let read_only = resources
            .handles
            .attenuate(
                &caller.scope,
                vmo_handle,
                grant(Rights::READ | Rights::INSPECT),
                crate::time::now(),
            )
            .map_err(|_| "vmo rw read-only handle")?;
        client.invoke(
            calls::vmo_write(read_only, 0, BUFFER, 8),
            Status::ACCESS_DENIED,
        )?;

        // Write-only attenuated handle rejects read.
        let write_only = resources
            .handles
            .attenuate(
                &caller.scope,
                vmo_handle,
                grant(Rights::WRITE | Rights::INSPECT),
                crate::time::now(),
            )
            .map_err(|_| "vmo rw write-only handle")?;
        client.invoke(
            calls::vmo_read(write_only, 0, BUFFER, 8),
            Status::ACCESS_DENIED,
        )?;

        // Out-of-bounds: offset + size > VMO size.
        client.invoke(
            calls::vmo_read(vmo_handle, 4000, BUFFER, 128),
            Status::INVALID_ARGS,
        )?;
        client.invoke(
            calls::vmo_write(vmo_handle, 4000, BUFFER, 128),
            Status::INVALID_ARGS,
        )?;

        // Invalid handle.
        client.invoke(
            calls::vmo_read(Handle::INVALID, 0, BUFFER, 8),
            Status::BAD_HANDLE,
        )?;
        client.invoke(
            calls::vmo_write(Handle::INVALID, 0, BUFFER, 8),
            Status::BAD_HANDLE,
        )?;

        // Empty read/write succeed.
        client.invoke(calls::vmo_read(vmo_handle, 0, BUFFER, 0), Status::OK)?;
        client.invoke(calls::vmo_write(vmo_handle, 0, BUFFER, 0), Status::OK)?;

        // ---- Step 7: Dispose target and confirm rejection ----
        client.invoke(calls::handle_close(vmo_handle), Status::OK)?;

        Ok(())
    })();

    // Reap: terminate all published client threads before error propagation.
    controller
        .request_dispose(Instant(0), crate::time::now())
        .ok();
    caller.process.terminate(Status::CANCELED.as_raw());
    for _ in 0..1024 {
        crate::sched::yield_now();
        if tasks
            .iter()
            .all(|thread| thread.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        tasks,
        controller,
        resources,
        code,
        report,
        buffer_vmo,
        caller.process,
        caller.root_vmar,
    ));
    let completed = caller.scope.try_finish_dispose();
    drop(caller.scope);
    let idle = dispose::until(crate::scope_disposal::idle);
    result?;
    completed.map_err(|_| "vmo rw caller receipts")?;
    idle
}
