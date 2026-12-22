//! Native EL0 SVCs against a driver-local DMA issuer, without programming hardware.
use super::*;
use axon_abi::syscall::response;
use axon_object::resource::DmaResource;

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "dma-driver")?;
    let resources = caller.process.resources().map_err(|_| "DMA resources")?;
    let now = crate::time::now();
    let cap = CapTree::new(
        root,
        DmaResource::bootstrap(root).map_err(|_| "DMA resource")?,
        Grant {
            rights: Rights::MANAGE | Rights::REVOKE,
            badge: 0,
            expiry: None,
        },
        now,
    )
    .map_err(|_| "DMA cap")?;
    let issuer = resources
        .handles
        .insert_cap(&caller.scope, cap.root(), now)
        .map_err(|_| "DMA handle")?;
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "DMA code")?;
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "DMA report")?;
    let pager = Port::new(root, 4).map_err(|_| "DMA pager")?;
    let output =
        Vmo::paged(&caller.scope, 8192, RamFrames, pager.clone(), 73).map_err(|_| "DMA output")?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &output, WAIT, 8192, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks.try_reserve_exact(20).map_err(|_| "DMA tasks")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "dma-anchor", 20)
            .map_err(|_| "DMA anchor")?,
    );
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(
            calls::vmo_create_contiguous(issuer, 0, 4096),
            Status::INVALID_ARGS,
        )?;
        client.invoke(
            calls::vmo_create_contiguous(issuer, 4096, 1 << 23),
            Status::INVALID_ARGS,
        )?;
        let request = client.start(calls::vmo_create_contiguous(issuer, 8193, 65536))?;
        let vmo = response::vmo_create_contiguous(client.reply(request, Status::OK)?)
            .map_err(|_| "DMA create")?;
        let ram = resources
            .handles
            .lookup_object::<Buffer>(vmo, crate::time::now(), Rights::MAP)
            .map_err(|_| "DMA RAM")?;
        if ram.size() != 12288 || ram.vmo_info().committed_pages != 3 {
            return Err("DMA eager allocation");
        }
        client.invoke(calls::handle_dup(vmo), Status::ACCESS_DENIED)?;
        client.invoke(calls::vmo_unpin(issuer), Status::BAD_HANDLE)?;
        let handles = resources.handles.info().live;
        let pin = |address, capacity| calls::vmo_pin(issuer, vmo, 0, 12288, address, capacity);
        client.invoke(pin(WAIT, 2), Status::INVALID_ARGS)?;
        client.invoke(pin(CODE, 3), Status::INVALID_ADDRESS)?;
        // Copyout straddles two absent pages. Neither sleep can expose a pin.
        let pending = client.start(pin(WAIT + 4088, 3))?;
        static ZERO: [u8; 4096] = [0; 4096];
        for offset in [0, 4096] {
            blocked(&pending.thread)?;
            let packet = pager.try_recv().map_err(|_| "DMA output fault")?;
            if packet.data[1] != offset || resources.handles.info().live != handles {
                return Err("DMA provisional handle or wrong pager offset");
            }
            output
                .supply_page(offset, packet.data[3], &ZERO)
                .map_err(|_| "DMA output supply")?;
        }
        let (first, count) =
            response::vmo_pin(client.reply(pending, Status::OK)?).map_err(|_| "DMA pin reply")?;
        if count != 3 || resources.handles.info().live != handles + 1 {
            return Err("DMA pin publication");
        }
        let mut bytes = [0; 24];
        read(&output, 4088, &mut bytes)?;
        let addresses = bytes.as_chunks::<8>().0;
        let base = u64::from_le_bytes(addresses[0]);
        if base == 0 || !base.is_multiple_of(65536) {
            return Err("DMA base alignment");
        }
        map(&caller, &ram, DATA, 12288, MapFlags::USER_RW)?;
        for (i, address) in addresses.iter().enumerate() {
            let offset = i as u64 * 4096;
            let page = caller
                .root_vmar
                .fault(DATA + offset, axon_vm::vmar::FaultAccess::Write)
                .map_err(|_| "DMA RAM fault")?;
            let mut sample = [0xff; 64];
            read(&ram, offset, &mut sample)?;
            if page.frame != base + offset
                || page.frame != u64::from_le_bytes(*address)
                || page.flags != MapFlags::USER_RW
                || sample != [0; 64]
            {
                return Err("DMA addresses, attributes or zeroing");
            }
        }
        client.invoke(calls::handle_dup(first), Status::ACCESS_DENIED)?;
        let next = client.start(pin(WAIT, 3))?;
        let (second, _) =
            response::vmo_pin(client.reply(next, Status::OK)?).map_err(|_| "second DMA pin")?;
        client.invoke(calls::vmo_unpin(first), Status::OK)?;
        client.invoke(calls::vmo_unpin(first), Status::BAD_HANDLE)?;
        resources
            .handles
            .revoke(issuer, crate::time::now())
            .map_err(|_| "DMA revoke")?;
        client.invoke(pin(WAIT, 3), Status::BAD_HANDLE)?;
        client.invoke(calls::handle_close(vmo), Status::OK)?;
        client.invoke(calls::vmo_unpin(second), Status::OK)?;
        if resources.handles.info().live != 0 {
            return Err("DMA live handles");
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
        cap,
        resources,
        code,
        report,
        output,
        pager,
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
        .map_err(|_| "DMA caller receipts")
}
