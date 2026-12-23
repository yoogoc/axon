//! Native EL0 pager requests, including a supply that faults on its own input.
use super::*;
use axon_abi::{Handle, PacketKind, syscall::response};

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "pager-client")?;
    let resources = caller.process.resources().map_err(|_| "pager resources")?;
    let now = crate::time::now();
    let cap = CapTree::new(
        &caller.scope,
        Port::new(&caller.scope, 4).map_err(|_| "pager port")?,
        Grant {
            rights: Rights::WRITE | Rights::WAIT,
            badge: 0,
            expiry: None,
        },
        now,
    )
    .map_err(|_| "pager port cap")?;
    let port = resources
        .handles
        .insert_cap(&caller.scope, cap.root(), now)
        .map_err(|_| "pager port handle")?;
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "pager code")?;
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "pager report")?;
    let data = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "pager data")?;
    write(&data, 17, b"page-in!")?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &data, DATA, 4096, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks.try_reserve_exact(32).map_err(|_| "pager tasks")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "pager-anchor", 20)
            .map_err(|_| "pager anchor")?,
    );
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let pending = client.start(calls::pager_create(port))?;
        let pager = response::pager_create(client.reply(pending, Status::OK)?)
            .map_err(|_| "pager create")?;
        let koid = |handle: Handle| {
            resources
                .handles
                .lookup(handle, crate::time::now(), Rights::INSPECT)
                .map(|cap| cap.object().koid().as_raw())
                .map_err(|_| "pager object KOID")
        };
        let key = koid(pager)?;
        let mut create = || {
            let pending = client.start(calls::vmo_create_paged(pager, 8192))?;
            response::vmo_create_paged(client.reply(pending, Status::OK)?)
                .map_err(|_| "pager VMO create")
        };
        let target = create()?;
        let source = create()?;
        let input = resources
            .handles
            .lookup_object::<Buffer>(source, crate::time::now(), Rights::MAP)
            .map_err(|_| "pager supply input")?;
        map(&caller, &input, WAIT, 4096, MapFlags::USER_RO)?;
        // The VMOs retain their Port binding independently of the factory.
        client.invoke(calls::handle_close(pager), Status::OK)?;
        let request = |client: &mut Client<'_>, vmo, offset| {
            let pending = client.start(calls::port_wait(port, Instant(0)))?;
            let (route, kind, signals, object, start, len, token) =
                response::port_wait(client.reply(pending, Status::OK)?)
                    .map_err(|_| "pager port wait")?;
            if route != key
                || kind != PacketKind::PageRequest as u64
                || signals != 0
                || object != koid(vmo)?
                || start != offset
                || len != 4096
                || token == 0
            {
                return Err("pager request routing");
            }
            Ok(token)
        };

        let fetch = calls::vmo_read(target, 4096 + 17, DATA + 128, 8);
        client.invoke(fetch, Status::SHOULD_WAIT)?;
        client.invoke(fetch, Status::SHOULD_WAIT)?;
        let token = request(&mut client, target, 4096)?;
        client.invoke(calls::port_wait(port, Instant(0)), Status::TIMED_OUT)?;
        client.invoke(calls::vmo_fail(target, 4096, token + 1), Status::NOT_FOUND)?;
        client.invoke(
            calls::vmo_supply(target, 4096, token, 0),
            Status::INVALID_ADDRESS,
        )?;

        // Unlike a missing VMO page in vmo_read, a missing user copy page
        // parks the SVC. Reply to that second request from another EL0 thread.
        let supply = calls::vmo_supply(target, 4096, token, WAIT);
        let pending = client.start(supply)?;
        blocked(&pending.thread)?;
        let input_token = request(&mut client, source, 0)?;
        client.invoke(calls::vmo_supply(source, 0, input_token, DATA), Status::OK)?;
        client.finish(pending, Status::OK)?;
        client.invoke(supply, Status::NOT_FOUND)?;
        client.invoke(calls::vmo_fail(target, 4096, token), Status::NOT_FOUND)?;
        client.invoke(fetch, Status::OK)?;
        let mut bytes = [0; 8];
        read(&data, 128, &mut bytes)?;
        if &bytes != b"page-in!" {
            return Err("pager supplied bytes");
        }

        let missing = calls::vmo_read(target, 0, DATA + 128, 8);
        client.invoke(missing, Status::SHOULD_WAIT)?;
        let token = request(&mut client, target, 0)?;
        let fail = calls::vmo_fail(target, 0, token);
        client.invoke(fail, Status::OK)?;
        client.invoke(fail, Status::NOT_FOUND)?;
        client.invoke(calls::vmo_supply(target, 0, token, DATA), Status::NOT_FOUND)?;
        client.invoke(missing, Status::INVALID_ADDRESS)?;
        client.invoke(calls::port_wait(port, Instant(0)), Status::TIMED_OUT)?;

        // Closing the last Port handle stops new faults, not resident reads.
        client.invoke(calls::handle_close(port), Status::OK)?;
        client.invoke(calls::vmo_read(source, 4096, DATA, 8), Status::PEER_CLOSED)?;
        client.invoke(fetch, Status::OK)?;
        client.invoke(calls::handle_close(source), Status::OK)?;
        client.invoke(calls::handle_close(target), Status::OK)?;
        if resources.handles.info().live != 0 {
            return Err("pager live handles");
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
        .map_err(|_| "pager caller receipts")
}
