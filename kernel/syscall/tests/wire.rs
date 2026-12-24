use axon_abi::{
    Handle, Instant, Rights, Status,
    syscall::{self, Call, Reply, number, request, response},
};
use axon_syscall::{Handler, dispatch};

#[test]
fn virtio_register_calls_reject_truncated_handles_and_values() {
    let mut backend = Backend::default();
    let device = Handle::from_raw(42);
    let read = request::virtio_read(device, u64::MAX);
    let claim = request::virtio_claim(device, Handle::from_raw(43));
    assert_eq!(
        response::virtio_claim(dispatch(&mut backend, claim)),
        Ok(())
    );
    let write = request::virtio_write(device, u64::MAX, u32::MAX);
    let bind = request::virtio_queue_bind(device, Handle::from_raw(43), Handle::from_raw(44), 1);
    assert_eq!(
        response::virtio_read(dispatch(&mut backend, read)),
        Ok(u32::MAX)
    );
    assert_eq!(
        response::virtio_write(dispatch(&mut backend, write)),
        Ok(())
    );
    assert_eq!(
        response::virtio_queue_bind(dispatch(&mut backend, bind)),
        Ok(())
    );
    for (mut call, index) in [
        (read, 0),
        (claim, 0),
        (claim, 1),
        (write, 0),
        (write, 2),
        (bind, 0),
        (bind, 1),
        (bind, 2),
        (bind, 3),
    ] {
        call.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls.len(), 4);
}

#[test]
fn scoped_dma_queue_checks_handles_and_preserves_physical_address() {
    let mut backend = Backend::default();
    let resource = Handle::from_raw(0x8000_0042);
    let call = request::dma_queue_create_in(Handle::from_raw(48), resource, u64::MAX);
    assert_eq!(
        response::dma_queue_create_in(dispatch(&mut backend, call)),
        Ok((Handle::from_raw(42), Handle::from_raw(43), 1 << 48))
    );
    for index in [0, 1] {
        let mut bad = call;
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls, [("dma_queue_create_in", resource)]);
}

#[test]
fn scoped_irq_preserves_number_and_checks_both_handles() {
    let mut backend = Backend::default();
    let resource = Handle::from_raw(0x8000_0042);
    let call = request::irq_create_in(Handle::from_raw(47), resource, u64::MAX);
    assert_eq!(
        response::irq_create_in(dispatch(&mut backend, call)),
        Ok(Handle::from_raw(42))
    );
    for index in [0, 1] {
        let mut bad = call;
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls, [("irq_create_in", resource)]);
}

#[test]
fn dma_queue_grant_preserves_page_limit_and_rejects_wide_handles() {
    let mut backend = Backend::default();
    let resource = Handle::from_raw(0x8000_0001);
    let mut call = request::dma_queue_grant(resource, u64::MAX);
    assert_eq!(
        response::dma_queue_grant(dispatch(&mut backend, call)),
        Ok(Handle::from_raw(42))
    );
    call.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.calls, [("dma_queue_grant", resource)]);
}

#[test]
fn dma_wire_preserves_wide_arguments_and_rejects_truncated_handles() {
    let mut backend = Backend::default();
    let resource = Handle::from_raw(0x8000_0001);
    let vmo = Handle::from_raw(u32::MAX);
    let (offset, len, output, capacity) = (1 << 48, 1 << 60, u64::MAX - 7, u64::MAX);
    let create = request::vmo_create_contiguous(resource, len, offset);
    let pin = request::vmo_pin(resource, vmo, offset, len, output, capacity);
    let unpin = request::vmo_unpin(vmo);
    assert_eq!(
        response::vmo_create_contiguous(dispatch(&mut backend, create)),
        Ok(vmo)
    );
    let reply = dispatch(&mut backend, pin);
    assert_eq!(
        reply,
        Reply::success([u32::MAX as u64, capacity, 0, 0, 0, 0, 0])
    );
    assert_eq!(response::vmo_pin(reply), Ok((vmo, capacity)));
    assert_eq!(response::vmo_unpin(dispatch(&mut backend, unpin)), Ok(()));
    assert_eq!(
        backend.vmo_ios,
        [
            ("contiguous", resource, len, offset, 0),
            ("pin", vmo, offset, len, output)
        ]
    );
    assert_eq!(
        backend.calls,
        [("contiguous", resource), ("pin", resource), ("unpin", vmo)]
    );
    for (mut call, index) in [(create, 0), (pin, 0), (pin, 1), (unpin, 0)] {
        call.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls.len(), 3);
    backend.error = Some(Status::ACCESS_DENIED);
    for call in [create, pin, unpin] {
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::ACCESS_DENIED)
        );
    }
    assert!(response::vmo_pin(Reply::success([1 << 32, 1, 0, 0, 0, 0, 0])).is_err());
}

#[test]
fn debuglog_snapshot_preserves_cursor_and_rejects_wide_handles() {
    let mut backend = Backend::default();
    let log = Handle::from_raw(0x8000_0001);
    let mut call = request::debuglog_read(log, u64::MAX, 1 << 50, axon_abi::debuglog::SIZE as u64);
    assert_eq!(
        response::debuglog_read(dispatch(&mut backend, call)),
        Ok(())
    );
    backend.error = Some(Status::SHOULD_WAIT);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::SHOULD_WAIT)
    );
    call.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.calls, [("debuglog_read", log); 2]);
}

#[derive(Default)]
struct Backend {
    calls: Vec<(&'static str, Handle)>,
    error: Option<Status>,
    state_calls: Vec<(Handle, u32, u64, u64)>,
    starts: Vec<(Handle, [u64; 4])>,
    processes: Vec<(Handle, [u64; 6])>,
    process_starts: Vec<[u64; 6]>,
    exception_calls: Vec<(&'static str, Handle, u64)>,
    scopes: Vec<(Handle, [u64; 4])>,
    vmos: Vec<(Handle, u64)>,
    vmo_clone_ios: Vec<(Handle, Handle, u64, u64)>,
    vmo_supply_ios: Vec<(Handle, u64, u64, u64)>,
    vmo_ios: Vec<(&'static str, Handle, u64, u64, u64)>,
    vmar_map_ios: Vec<(Handle, Handle, u64, u64, u64, u64)>,
    vmar_unmap_ios: Vec<(Handle, u64, u64)>,
    vmar_protect_ios: Vec<(Handle, u64, u64, u64)>,
}
impl Backend {
    fn operation(&mut self, name: &'static str, handle: Handle) -> Result<(), Status> {
        self.calls.push((name, handle));
        self.error.map_or(Ok(()), Err)
    }
}
impl Handler for Backend {
    fn notify_create(&mut self, _: Handle) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn port_create(&mut self, _: Handle, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn notify_signal(&mut self, _: Handle, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn port_bind(&mut self, _: Handle, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn port_unbind(&mut self, _: Handle, _: Handle, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn notify_take(&mut self, _: Handle, _: u64) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn futex_wait(&mut self, _: u64, _: u64, _: Instant) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn futex_wake(&mut self, _: u64, _: u64) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn futex_requeue(&mut self, _: u64, _: u64, _: u64, _: u64) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn port_wait(
        &mut self,
        _: Handle,
        _: Instant,
    ) -> Result<(u64, u64, u64, u64, u64, u64, u64), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_call(
        &mut self,
        endpoint: Handle,
        _lo: u64,
        _hi: u64,
        _payload: u64,
        _output: u64,
        _deadline: Instant,
    ) -> Result<(), Status> {
        self.operation("ipc_call", endpoint)
    }
    fn ipc_call_async(
        &mut self,
        slot: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: Handle,
        _: u64,
    ) -> Result<(), Status> {
        self.operation("ipc_call_async", slot)
    }
    fn ipc_take_reply(&mut self, port: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        self.operation("ipc_take_reply", port)
    }
    fn ipc_defer_reply(&mut self) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_finish_reply(&mut self, _: u64, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_reply_recv(
        &mut self,
        endpoint: Handle,
        _lo: u64,
        _hi: u64,
        _payload: u64,
        _output: u64,
        _deadline: Instant,
    ) -> Result<(), Status> {
        self.operation("ipc_reply_recv", endpoint)
    }
    fn ipc_send(&mut self, endpoint: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        self.operation("ipc_send", endpoint)
    }
    fn slot_intercept(&mut self, _: Handle, _: Handle, _: u64) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn obj_koid(&mut self, object: Handle) -> Result<u64, Status> {
        self.operation("obj_koid", object).map(|_| u64::MAX)
    }
    fn slot_protocol(&mut self, _: Handle) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn slot_detach(&mut self, _: Handle, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn chan_create(&mut self, _: Handle, _: u64, _: u64) -> Result<(Handle, Handle), Status> {
        Err(Status::BAD_STATE)
    }
    fn chan_map(&mut self, _: Handle) -> Result<(u64, u64, u64, u64, u64), Status> {
        Err(Status::BAD_STATE)
    }
    fn chan_ring(&mut self, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn chan_take(&mut self, _: Handle) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn slot_create(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn slot_quiesce(&mut self, slot: Handle, _: u64) -> Result<(), Status> {
        self.operation("slot_quiesce", slot)
    }
    fn slot_unbind(&mut self, slot: Handle) -> Result<(), Status> {
        self.operation("slot_unbind", slot)
    }
    fn dma_resource_restrict(&mut self, resource: Handle) -> Result<Handle, Status> {
        self.operation("dma_resource_restrict", resource)?;
        Ok(Handle::from_raw(42))
    }
    fn dma_queue_grant(&mut self, resource: Handle, pages: u64) -> Result<Handle, Status> {
        assert_eq!(pages, u64::MAX);
        self.operation("dma_queue_grant", resource)?;
        Ok(Handle::from_raw(42))
    }
    fn irq_create_in(
        &mut self,
        scope: Handle,
        resource: Handle,
        number: u64,
    ) -> Result<Handle, Status> {
        assert_eq!(scope, Handle::from_raw(47));
        assert_eq!(number, u64::MAX);
        self.operation("irq_create_in", resource)?;
        Ok(Handle::from_raw(42))
    }
    fn irq_create(&mut self, resource: Handle, _: u64) -> Result<Handle, Status> {
        self.operation("irq_create", resource)?;
        Ok(Handle::from_raw(42))
    }
    fn irq_bind(&mut self, irq: Handle, _: Handle, _: u64) -> Result<(), Status> {
        self.operation("irq_bind", irq)
    }
    fn irq_ack(&mut self, irq: Handle) -> Result<(), Status> {
        self.operation("irq_ack", irq)
    }
    fn slot_rebind_batch(&mut self, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn slot_rebind(&mut self, _: Handle, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn endpoint_create(&mut self, scope: Handle, protocol_id: u64) -> Result<Handle, Status> {
        let _ = u32::try_from(protocol_id).map_err(|_| Status::INVALID_ARGS)?;
        self.operation("endpoint_create", scope)?;
        Ok(Handle::from_raw(42))
    }
    fn virtio_read(&mut self, device: Handle, offset: u64) -> Result<u32, Status> {
        assert_eq!(offset, u64::MAX);
        self.operation("virtio_read", device)?;
        Ok(u32::MAX)
    }
    fn virtio_write(&mut self, device: Handle, offset: u64, value: u32) -> Result<(), Status> {
        assert_eq!((offset, value), (u64::MAX, u32::MAX));
        self.operation("virtio_write", device)
    }
    fn virtio_claim(&mut self, device: Handle, scope: Handle) -> Result<(), Status> {
        assert_eq!(scope.as_raw(), 43);
        self.operation("virtio_claim", device)
    }
    fn virtio_queue_bind(
        &mut self,
        device: Handle,
        irq: Handle,
        pin: Handle,
        index: u32,
    ) -> Result<(), Status> {
        assert_eq!((irq.as_raw(), pin.as_raw(), index), (43, 44, 1));
        self.operation("virtio_queue_bind", device)
    }
    fn dma_queue_create_in(
        &mut self,
        scope: Handle,
        resource: Handle,
        pages: u64,
    ) -> Result<(Handle, Handle, u64), Status> {
        assert_eq!(scope, Handle::from_raw(48));
        assert_eq!(pages, u64::MAX);
        self.operation("dma_queue_create_in", resource)?;
        Ok((Handle::from_raw(42), Handle::from_raw(43), 1 << 48))
    }
    fn vmo_create_contiguous(
        &mut self,
        resource: Handle,
        size: u64,
        align: u64,
    ) -> Result<Handle, Status> {
        self.vmo_ios.push(("contiguous", resource, size, align, 0));
        self.operation("contiguous", resource)?;
        Ok(Handle::from_raw(u32::MAX))
    }
    fn vmo_pin(
        &mut self,
        resource: Handle,
        vmo: Handle,
        offset: u64,
        len: u64,
        output: u64,
        capacity: u64,
    ) -> Result<(Handle, u64), Status> {
        self.vmo_ios.push(("pin", vmo, offset, len, output));
        self.operation("pin", resource)?;
        Ok((Handle::from_raw(u32::MAX), capacity))
    }
    fn vmo_unpin(&mut self, pin: Handle) -> Result<(), Status> {
        self.operation("unpin", pin)
    }
    fn vmo_create(&mut self, scope: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos.push((scope, size));
        self.operation("vmo_create", scope)?;
        Ok(Handle::from_raw(u32::MAX))
    }
    fn vmo_clone(
        &mut self,
        vmo: Handle,
        scope: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status> {
        self.vmo_clone_ios.push((vmo, scope, offset, len));
        self.operation("vmo_clone", vmo)
            .map(|_| Handle::from_raw(99))
    }
    fn pager_create(&mut self, port: Handle) -> Result<Handle, Status> {
        self.operation("pager_create", port)
            .map(|_| Handle::from_raw(98))
    }
    fn vmo_create_paged(&mut self, pager: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos.push((pager, size));
        self.operation("vmo_create_paged", pager)
            .map(|_| Handle::from_raw(99))
    }
    fn vmo_create_shared_paged(&mut self, pager: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos.push((pager, size));
        self.operation("vmo_create_shared_paged", pager)
            .map(|_| Handle::from_raw(101))
    }
    fn vmo_pager_write_view(
        &mut self,
        vmo: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status> {
        self.vmo_ios.push(("write_view", vmo, offset, len, 0));
        self.operation("vmo_pager_write_view", vmo)
            .map(|_| Handle::from_raw(102))
    }
    fn vmo_writeback_begin(
        &mut self,
        vmo: Handle,
        offset: u64,
        generation: u64,
    ) -> Result<u64, Status> {
        self.vmo_ios.push(("begin", vmo, offset, generation, 0));
        self.operation("vmo_writeback_begin", vmo).map(|_| u64::MAX)
    }
    fn vmo_writeback_end(
        &mut self,
        vmo: Handle,
        offset: u64,
        attempt: u64,
        success: u64,
    ) -> Result<(), Status> {
        self.vmo_ios.push(("end", vmo, offset, attempt, success));
        self.operation("vmo_writeback_end", vmo)
    }
    fn vmo_pager_view(&mut self, vmo: Handle, offset: u64, len: u64) -> Result<Handle, Status> {
        self.vmo_ios.push(("view", vmo, offset, len, 0));
        self.operation("vmo_pager_view", vmo)
            .map(|_| Handle::from_raw(100))
    }
    fn vmo_prefetch(&mut self, vmo: Handle, offset: u64, buffer: u64) -> Result<(), Status> {
        self.vmo_ios.push(("prefetch", vmo, offset, buffer, 0));
        self.operation("vmo_prefetch", vmo)
    }
    fn vmo_fail(&mut self, vmo: Handle, offset: u64, request: u64) -> Result<(), Status> {
        self.vmo_ios.push(("fail", vmo, offset, request, 0));
        self.operation("vmo_fail", vmo)
    }
    fn vmo_supply(
        &mut self,
        vmo: Handle,
        offset: u64,
        request: u64,
        buffer: u64,
    ) -> Result<(), Status> {
        self.vmo_supply_ios.push((vmo, offset, request, buffer));
        self.operation("vmo_supply", vmo)
    }
    fn vmo_read(&mut self, vmo: Handle, offset: u64, buffer: u64, size: u64) -> Result<(), Status> {
        self.vmo_ios.push(("read", vmo, offset, buffer, size));
        self.operation("vmo_read", vmo)
    }
    fn vmo_write(
        &mut self,
        vmo: Handle,
        offset: u64,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.vmo_ios.push(("write", vmo, offset, buffer, size));
        self.operation("vmo_write", vmo)
    }
    fn vmar_map(
        &mut self,
        vmar: Handle,
        vmo: Handle,
        offset: u64,
        vmo_offset: u64,
        len: u64,
        flags: u64,
    ) -> Result<u64, Status> {
        self.vmar_map_ios
            .push((vmar, vmo, offset, vmo_offset, len, flags));
        self.operation("vmar_map", vmar)?;
        Ok(0x4000_0000)
    }
    fn vmar_unmap(&mut self, vmar: Handle, address: u64, len: u64) -> Result<(), Status> {
        self.vmar_unmap_ios.push((vmar, address, len));
        self.operation("vmar_unmap", vmar)
    }
    fn vmar_protect(
        &mut self,
        vmar: Handle,
        address: u64,
        len: u64,
        flags: u64,
    ) -> Result<(), Status> {
        self.vmar_protect_ios.push((vmar, address, len, flags));
        self.operation("vmar_protect", vmar)
    }
    fn scope_dispose(&mut self, scope: Handle, deadline: Instant) -> Result<(), Status> {
        self.exception_calls.push(("dispose", scope, deadline.0));
        self.operation("dispose", scope)
    }
    fn scope_set_disposer(&mut self, scope: Handle, notification: Handle) -> Result<(), Status> {
        self.exception_calls
            .push(("disposer", scope, notification.as_raw() as u64));
        self.operation("disposer", scope)
    }
    fn scope_dispose_ack(&mut self, scope: Handle) -> Result<(), Status> {
        self.operation("dispose_ack", scope)
    }
    fn scope_info(&mut self, scope: Handle, buffer: u64, size: u64) -> Result<(), Status> {
        self.state_calls.push((scope, 0, buffer, size));
        self.operation("scope_info", scope)
    }
    fn scope_create(
        &mut self,
        parent: Handle,
        kernel_bytes: u64,
        objects: u64,
        handles: u64,
        phys_pages: u64,
    ) -> Result<Handle, Status> {
        self.scopes
            .push((parent, [kernel_bytes, objects, handles, phys_pages]));
        self.operation("scope_create", parent)?;
        Ok(Handle::from_raw(u32::MAX))
    }
    fn proc_bind_exception_port(&mut self, process: Handle, port: Handle) -> Result<(), Status> {
        self.exception_calls
            .push(("bind", process, u64::from(port.as_raw())));
        self.operation("bind", process)
    }
    fn thread_resume_exception(&mut self, thread: Handle, sequence: u64) -> Result<(), Status> {
        self.exception_calls.push(("resume", thread, sequence));
        self.operation("resume", thread)
    }
    fn proc_start(
        &mut self,
        process: Handle,
        thread: Handle,
        entry: u64,
        sp: u64,
        arg0: u64,
        bootstrap_handle: Handle,
    ) -> Result<(), Status> {
        self.process_starts.push([
            process.as_raw() as u64,
            thread.as_raw() as u64,
            entry,
            sp,
            arg0,
            bootstrap_handle.as_raw() as u64,
        ]);
        self.operation("proc_start", process)
    }
    fn proc_create(
        &mut self,
        parent_scope: Handle,
        kernel_bytes: u64,
        objects: u64,
        handles: u64,
        phys_pages: u64,
        name: u64,
        name_len: u64,
    ) -> Result<(Handle, Handle, Handle), Status> {
        self.processes.push((
            parent_scope,
            [kernel_bytes, objects, handles, phys_pages, name, name_len],
        ));
        self.operation("proc_create", parent_scope)?;
        Ok((
            Handle::from_raw(1),
            Handle::from_raw(2),
            Handle::from_raw(3),
        ))
    }
    fn thread_create(
        &mut self,
        process: Handle,
        name: u64,
        name_len: u64,
    ) -> Result<Handle, Status> {
        self.state_calls.push((process, 0, name, name_len));
        self.operation("create", process)?;
        Ok(Handle::from_raw(0xabcdef))
    }
    fn thread_start(
        &mut self,
        thread: Handle,
        entry: u64,
        sp: u64,
        arg0: u64,
        arg1: u64,
    ) -> Result<(), Status> {
        self.starts.push((thread, [entry, sp, arg0, arg1]));
        self.operation("start", thread)
    }
    fn thread_read_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.state_calls.push((thread, flavor, buffer, size));
        self.operation("read_state", thread)
    }
    fn thread_write_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.state_calls.push((thread, flavor, buffer, size));
        self.operation("write_state", thread)
    }
    fn sched_configure(&mut self, thread: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        self.operation("sched_configure", thread)
    }
    fn thread_kick(&mut self, thread: Handle) -> Result<(), Status> {
        self.operation("kick", thread)
    }
    fn thread_exit(&mut self) -> Result<(), Status> {
        self.operation("exit", Handle::INVALID)
    }

    fn ipc_buffer(&mut self) -> Result<u64, Status> {
        Ok(0x4000)
    }
    fn debuglog_read(
        &mut self,
        log: Handle,
        first: u64,
        output: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.operation("debuglog_read", log)?;
        assert_eq!(
            (first, output, size),
            (u64::MAX, 1 << 50, axon_abi::debuglog::SIZE as u64)
        );
        Ok(())
    }
    fn debuglog_write(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn clock_get(&mut self) -> Result<Instant, Status> {
        self.operation("clock", Handle::INVALID)?;
        Ok(Instant(u64::MAX))
    }
    fn handle_close(&mut self, handle: Handle) -> Result<(), Status> {
        self.operation("close", handle)
    }
    fn handle_dup(&mut self, handle: Handle) -> Result<Handle, Status> {
        self.operation("dup", handle)?;
        Ok(Handle::from_raw(u32::MAX))
    }
    fn handle_restrict(&mut self, handle: Handle, rights: u32) -> Result<Handle, Status> {
        self.operation("restrict", handle)?;
        Ok(Handle::from_raw(rights))
    }
    fn handle_revoke(&mut self, handle: Handle) -> Result<(), Status> {
        self.operation("revoke", handle)
    }
}

#[test]
fn generated_requests_and_results_roundtrip_through_kernel_dispatch() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(0xfedc_ba98);
    let clock = dispatch(&mut backend, request::clock_get());
    assert_eq!(response::clock_get(clock), Ok(Instant(u64::MAX)));
    assert_eq!(clock.registers, [0, u64::MAX, 0, 0, 0, 0, 0, 0]);
    let duplicate = dispatch(&mut backend, request::handle_dup(handle));
    assert_eq!(
        response::handle_dup(duplicate),
        Ok(Handle::from_raw(u32::MAX))
    );
    assert_eq!(duplicate.registers, [0, u32::MAX as u64, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        response::handle_close(dispatch(&mut backend, request::handle_close(handle))),
        Ok(())
    );
    assert_eq!(
        response::handle_revoke(dispatch(&mut backend, request::handle_revoke(handle))),
        Ok(())
    );
    assert_eq!(
        backend.calls,
        [
            ("clock", Handle::INVALID),
            ("dup", handle),
            ("close", handle),
            ("revoke", handle)
        ]
    );
    for call in [
        request::handle_dup(handle),
        request::handle_close(handle),
        request::handle_revoke(handle),
    ] {
        assert_eq!(call.args, [handle.as_raw() as u64, 0, 0, 0, 0, 0, 0, 0]);
    }
}
#[test]
fn restriction_rejects_truncation_of_either_argument_before_dispatch() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(0xfedc_ba98);
    let rights = (Rights::WRITE | Rights::TRANSFER | Rights::INSPECT).bits();
    let call = request::handle_restrict(handle, rights);
    assert_eq!(
        call.args,
        [0xfedc_ba98, u64::from(rights), 0, 0, 0, 0, 0, 0]
    );
    for i in [0, 1] {
        let mut bad = call;
        bad.args[i] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    let reply = dispatch(&mut backend, call);
    assert_eq!(
        response::handle_restrict(reply),
        Ok(Handle::from_raw(rights))
    );
    assert_eq!(reply.registers[2..], [0; 6]);
    assert_eq!(backend.calls, [("restrict", handle)]);
}

#[test]
fn asynchronous_ipc_keeps_full_width_keys_and_rejects_high_handle_bits() {
    let mut backend = Backend::default();
    let slot = Handle::from_raw(3);
    let port = Handle::from_raw(5);
    let submit = request::ipc_call_async(slot, 7, 1, 0x1000, port, u64::MAX);
    let take = request::ipc_take_reply(port, u64::MAX, 0x2000, 77);
    assert_eq!(submit.args, [3, 7, 1, 0x1000, 5, u64::MAX, 0, 0]);
    assert_eq!(take.args, [5, u64::MAX, 0x2000, 77, 0, 0, 0, 0]);
    for (mut bad, index) in [(submit, 0), (submit, 4), (take, 0)] {
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert!(backend.calls.is_empty());
    assert_eq!(
        response::ipc_call_async(dispatch(&mut backend, submit)),
        Ok(())
    );
    backend.error = Some(Status::NOT_FOUND);
    assert_eq!(
        response::ipc_take_reply(dispatch(&mut backend, take)),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(
        backend.calls,
        [("ipc_call_async", slot), ("ipc_take_reply", port)]
    );
}

#[test]
fn object_identity_is_a_full_word_and_never_truncates_the_handle() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(u32::MAX);
    let mut call = request::obj_koid(handle);
    assert_eq!(
        response::obj_koid(dispatch(&mut backend, call)),
        Ok(u64::MAX)
    );
    call.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.calls, [("obj_koid", handle)]);
}

#[test]
fn hostile_numbers_and_high_handle_bits_never_reach_a_handler() {
    let mut backend = Backend::default();
    let first_unknown = syscall::CALLS.len() as u64;
    for number in [
        first_unknown,
        1000,
        1 << 32,
        (1 << 32) | number::HANDLE_DUP,
        u64::MAX,
    ] {
        let reply = dispatch(
            &mut backend,
            Call {
                number,
                args: [u64::MAX; 8],
            },
        );
        assert_eq!(reply, Reply::error(Status::NOT_SUPPORTED));
    }
    let mut seed = 1u64;
    for _ in 0..10_000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        for number in [
            number::HANDLE_DUP,
            number::HANDLE_CLOSE,
            number::HANDLE_REVOKE,
        ] {
            let reply = dispatch(
                &mut backend,
                Call {
                    number,
                    args: [seed | (1 << 32); 8],
                },
            );
            assert_eq!(reply, Reply::error(Status::INVALID_ARGS));
        }
    }
    assert!(backend.calls.is_empty());
}
#[test]
fn errors_never_return_data_and_malformed_successes_are_rejected() {
    let mut backend = Backend::default();
    for status in [
        Status::BAD_HANDLE,
        Status::ACCESS_DENIED,
        Status::NO_MEMORY,
        Status::OK,
        Status::from_raw(-900).unwrap(),
        Status::from_raw(i64::MIN).unwrap(),
    ] {
        backend.error = Some(status);
        let reply = dispatch(&mut backend, request::handle_dup(Handle::INVALID));
        let expected = if status == Status::OK {
            Status::BAD_STATE
        } else {
            status
        };
        assert_eq!(response::handle_dup(reply), Err(expected));
        assert_eq!(&reply.registers[1..], &[0; 7]);
    }
    for raw in [1, i64::MAX as u64] {
        assert_eq!(
            response::clock_get(Reply {
                registers: [raw; 8]
            }),
            Err(Status::BAD_STATE)
        );
    }
    assert_eq!(
        response::handle_dup(Reply::success([1 << 32; 7])),
        Err(Status::BAD_STATE)
    );
    // Unused argument registers do not affect the current signature.
    backend.error = None;
    assert_eq!(
        response::clock_get(dispatch(
            &mut backend,
            Call {
                number: number::CLOCK_GET,
                args: [u64::MAX; 8]
            }
        )),
        Ok(Instant(u64::MAX))
    );
}
#[test]
fn public_numbers_rights_and_error_catalog_are_stable() {
    assert_eq!(
        [
            number::CLOCK_GET,
            number::HANDLE_CLOSE,
            number::HANDLE_DUP,
            number::HANDLE_REVOKE,
            number::THREAD_EXIT,
            number::THREAD_READ_STATE,
            number::THREAD_WRITE_STATE,
            number::THREAD_KICK,
            number::THREAD_START,
            number::THREAD_CREATE,
            number::PROC_CREATE,
            number::PROC_START,
            number::PROC_BIND_EXCEPTION_PORT,
            number::THREAD_RESUME_EXCEPTION,
            number::SCOPE_CREATE,
            number::SCOPE_INFO,
            number::SCOPE_SET_DISPOSER,
            number::SCOPE_DISPOSE_ACK,
            number::SCOPE_DISPOSE,
            number::VMO_CREATE,
            number::VMO_READ,
            number::VMO_WRITE,
            number::VMO_CLONE,
            number::VMO_SUPPLY,
            number::VMAR_MAP,
            number::VMAR_UNMAP,
            number::VMAR_PROTECT,
            number::SCHED_CONFIGURE,
            number::ENDPOINT_CREATE,
            number::IPC_SEND,
            number::IPC_CALL,
            number::IPC_REPLY_RECV,
            number::IPC_BUFFER,
            number::NOTIFY_CREATE,
            number::PORT_CREATE,
            number::NOTIFY_SIGNAL,
            number::PORT_BIND,
            number::PORT_WAIT,
            number::FUTEX_WAIT,
            number::FUTEX_WAKE,
            number::FUTEX_REQUEUE,
            number::SLOT_CREATE,
            number::SLOT_REBIND,
            number::SLOT_INTERCEPT,
            number::SLOT_DETACH,
            number::CHAN_CREATE,
            number::CHAN_MAP,
            number::CHAN_RING,
            number::CHAN_TAKE,
            number::DEBUGLOG_WRITE,
            number::IPC_CALL_ASYNC,
            number::IPC_TAKE_REPLY,
            number::PORT_UNBIND,
            number::NOTIFY_TAKE,
            number::IPC_DEFER_REPLY,
            number::IPC_FINISH_REPLY,
            number::SLOT_PROTOCOL,
            number::VMO_CREATE_CONTIGUOUS,
            number::VMO_PIN,
            number::VMO_UNPIN,
            number::PAGER_CREATE,
            number::VMO_CREATE_PAGED,
            number::VMO_FAIL,
            number::OBJ_KOID,
            number::VMO_PREFETCH,
            number::VMO_PAGER_VIEW,
            number::HANDLE_RESTRICT,
            number::VMO_CREATE_SHARED_PAGED,
            number::VMO_PAGER_WRITE_VIEW,
            number::VMO_WRITEBACK_BEGIN,
            number::VMO_WRITEBACK_END,
            number::DEBUGLOG_READ,
            number::SLOT_UNBIND,
            number::DMA_RESOURCE_RESTRICT,
            number::IRQ_CREATE,
            number::IRQ_BIND,
            number::IRQ_ACK,
            number::SLOT_QUIESCE,
            number::SLOT_REBIND_BATCH,
            number::DMA_QUEUE_GRANT,
            number::IRQ_CREATE_IN,
            number::DMA_QUEUE_CREATE_IN,
            number::VIRTIO_READ,
            number::VIRTIO_WRITE,
            number::VIRTIO_QUEUE_BIND,
            number::VIRTIO_CLAIM,
        ],
        [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
            24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45,
            46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
            68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85
        ]
    );
    assert_eq!(syscall::CALLS.len(), 86);
    assert_eq!(syscall::CALLS[77].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[73].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[74].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[75].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[76].rights[0].rights, Rights::SIGNAL);
    assert_eq!(syscall::CALLS[71].rights[0].rights, Rights::READ);
    assert_eq!(syscall::CALLS[49].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[67].rights[0].rights, Rights::MANAGE);
    assert_eq!(
        syscall::CALLS[68].rights[0].rights,
        Rights::MANAGE | Rights::READ | Rights::WRITE | Rights::MAP
    );
    for n in [69, 70] {
        assert_eq!(
            syscall::CALLS[n].rights[0].rights,
            Rights::MANAGE | Rights::WRITE
        );
    }
    assert_eq!(syscall::CALLS[66].rights[0].rights, Rights::DUP);
    assert_eq!(
        syscall::CALLS[65].rights[0].rights,
        Rights::MANAGE | Rights::READ | Rights::MAP
    );
    assert_eq!(syscall::CALLS[64].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[63].rights[0].rights, Rights::INSPECT);
    assert_eq!(syscall::CALLS[60].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[61].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[62].rights[0].rights, Rights::WRITE);
    for number in 57..=59 {
        assert_eq!(syscall::CALLS[number].rights[0].argument, 0);
        assert_eq!(syscall::CALLS[number].rights[0].rights, Rights::MANAGE);
    }
    assert_eq!(syscall::CALLS[58].rights[1].argument, 1);
    assert_eq!(
        syscall::CALLS[58].rights[1].rights,
        Rights::READ | Rights::WRITE
    );
    assert_eq!(syscall::CALLS[56].rights[0].rights, Rights::INSPECT);
    assert_eq!(syscall::CALLS[52].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[52].rights[1].rights, Rights::WAIT);
    assert_eq!(syscall::CALLS[53].rights[0].rights, Rights::WAIT);
    assert_eq!(syscall::CALLS[50].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[50].rights[1].argument, 4);
    assert_eq!(syscall::CALLS[50].rights[1].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[51].rights[0].rights, Rights::WAIT);
    for metadata in syscall::CALLS {
        assert!(metadata.errors.contains(&Status::INVALID_ARGS));
        assert!(metadata.errors.contains(&Status::BAD_STATE));
        assert!(metadata.errors.contains(&Status::NOT_SUPPORTED));
    }
    assert_eq!(syscall::CALLS[1].rights[0].rights, Rights::NONE);
    assert_eq!(syscall::CALLS[2].rights[0].rights, Rights::DUP);
    assert_eq!(syscall::CALLS[3].rights[0].rights, Rights::REVOKE);
    assert_eq!(syscall::CALLS[2].rights[0].argument, 0);
    assert_eq!(syscall::CALLS[5].rights[0].rights, Rights::INSPECT);
    assert_eq!(syscall::CALLS[6].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[7].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[8].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[9].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[10].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[12].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[12].rights[1].rights, Rights::SIGNAL);
    assert_eq!(syscall::CALLS[13].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[14].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[15].rights[0].rights, Rights::INSPECT);
    assert_eq!(syscall::CALLS[16].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[16].rights[1].rights, Rights::SIGNAL);
    assert_eq!(syscall::CALLS[17].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[18].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[19].rights[0].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[20].rights[0].rights, Rights::READ);
    assert_eq!(syscall::CALLS[21].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[22].rights[0].rights, Rights::DUP);
    assert_eq!(syscall::CALLS[22].rights[1].rights, Rights::MANAGE);
    assert_eq!(syscall::CALLS[23].rights[0].rights, Rights::WRITE);
    assert_eq!(syscall::CALLS[24].rights[0].rights, Rights::MAP);
    assert_eq!(
        syscall::CALLS[24].rights[1].rights,
        Rights::MAP | Rights::READ
    );
    assert_eq!(syscall::CALLS[25].rights[0].rights, Rights::MAP);
    assert_eq!(syscall::CALLS[26].rights[0].rights, Rights::MAP);
    for (requirement, (argument, rights)) in syscall::CALLS[11].rights.iter().zip([
        (0, Rights::MANAGE),
        (1, Rights::MANAGE),
        (5, Rights::TRANSFER),
    ]) {
        assert_eq!(requirement.argument, argument);
        assert_eq!(requirement.rights, rights);
    }
}

#[test]
fn vmo_creation_preserves_full_size_and_zeroes_unused_results() {
    let mut backend = Backend::default();
    let scope = Handle::from_raw(0xfedc_ba98);
    for size in [0, 4097, 1 << 63, u64::MAX] {
        let call = request::vmo_create(scope, size);
        assert_eq!(call.number, number::VMO_CREATE);
        assert_eq!(call.args, [scope.as_raw() as u64, size, 0, 0, 0, 0, 0, 0]);
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([u32::MAX as u64, 0, 0, 0, 0, 0, 0]));
        assert_eq!(response::vmo_create(reply), Ok(Handle::from_raw(u32::MAX)));
        let mut bad = call;
        bad.args[0] |= 1 << 32;
        let count = backend.vmos.len();
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
        assert_eq!(backend.vmos.len(), count);
    }
    assert_eq!(
        backend.vmos,
        [0, 4097, 1 << 63, u64::MAX].map(|size| (scope, size))
    );
    for &error in syscall::CALLS[19].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmo_create(scope, 1));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmo_create(reply), Err(error));
    }
    assert_eq!(
        response::vmo_create(Reply::success([1 << 32, 0, 0, 0, 0, 0, 0])),
        Err(Status::BAD_STATE)
    );
}

#[test]
fn vmo_read_write_preserve_full_offset_buffer_size_and_validate_handle_high_bits() {
    let mut backend = Backend::default();
    let vmo = Handle::from_raw(0xdead_beef);
    for (offset, buffer, size) in [(0, 0x1000, 4096), (1 << 48, u64::MAX, u64::MAX)] {
        let read = request::vmo_read(vmo, offset, buffer, size);
        assert_eq!(read.number, number::VMO_READ);
        assert_eq!(
            read.args,
            [vmo.as_raw() as u64, offset, buffer, size, 0, 0, 0, 0]
        );
        let reply = dispatch(&mut backend, read);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::vmo_read(reply), Ok(()));

        let write = request::vmo_write(vmo, offset, buffer, size);
        assert_eq!(write.number, number::VMO_WRITE);
        assert_eq!(
            write.args,
            [vmo.as_raw() as u64, offset, buffer, size, 0, 0, 0, 0]
        );
        let reply = dispatch(&mut backend, write);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::vmo_write(reply), Ok(()));

        // High handle bits rejected before reaching the handler.
        for mut bad in [read, write] {
            bad.args[0] |= 1 << 32;
            let count = backend.vmo_ios.len();
            assert_eq!(
                dispatch(&mut backend, bad),
                Reply::error(Status::INVALID_ARGS)
            );
            assert_eq!(backend.vmo_ios.len(), count);
        }
    }
    assert_eq!(backend.vmo_ios.len(), 4);
    for (i, &(op, handle, offset, buffer, size)) in backend.vmo_ios.iter().enumerate() {
        assert_eq!(handle, vmo);
        assert_eq!(op, if i % 2 == 0 { "read" } else { "write" });
        let _ = (offset, buffer, size);
    }
    for &error in syscall::CALLS[20].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmo_read(vmo, 0, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmo_read(reply), Err(error));
    }
    for &error in syscall::CALLS[21].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmo_write(vmo, 0, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmo_write(reply), Err(error));
    }
}

#[test]
fn vmo_clone_preserves_handles_offset_len_and_validates_high_bits() {
    let mut backend = Backend::default();
    let vmo = Handle::from_raw(0xdead_beef);
    let scope = Handle::from_raw(0x1234_5678);
    for (offset, len) in [(0, 0), (4096, 1 << 48), (u64::MAX, u64::MAX)] {
        let call = request::vmo_clone(vmo, scope, offset, len);
        assert_eq!(call.number, number::VMO_CLONE);
        assert_eq!(
            call.args,
            [
                vmo.as_raw() as u64,
                scope.as_raw() as u64,
                offset,
                len,
                0,
                0,
                0,
                0
            ]
        );
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([99, 0, 0, 0, 0, 0, 0]));
        assert_eq!(response::vmo_clone(reply), Ok(Handle::from_raw(99)));
        // High handle bits rejected before reaching the handler.
        for index in [0, 1] {
            let mut bad = call;
            bad.args[index] |= 1 << 32;
            let count = backend.vmo_clone_ios.len();
            assert_eq!(
                dispatch(&mut backend, bad),
                Reply::error(Status::INVALID_ARGS)
            );
            assert_eq!(backend.vmo_clone_ios.len(), count);
        }
    }
    assert_eq!(backend.vmo_clone_ios.len(), 3);
    for &(handle, sc, _, _) in &backend.vmo_clone_ios {
        assert_eq!(handle, vmo);
        assert_eq!(sc, scope);
    }
    for &error in syscall::CALLS[22].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmo_clone(vmo, scope, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmo_clone(reply), Err(error));
    }
    assert_eq!(
        response::vmo_clone(Reply::success([1 << 32, 0, 0, 0, 0, 0, 0])),
        Err(Status::BAD_STATE)
    );
}

#[test]
fn shared_pager_wire_preserves_offsets_generations_and_attempts() {
    let mut backend = Backend::default();
    let h = Handle::from_raw(101);
    let offset = 1 << 54;
    let generation = u64::MAX - 1;
    let create = request::vmo_create_shared_paged(Handle::from_raw(98), u64::MAX);
    let view = request::vmo_pager_write_view(h, offset, 4096);
    let begin = request::vmo_writeback_begin(h, offset, generation);
    let end = request::vmo_writeback_end(h, offset, u64::MAX, 1);
    assert_eq!(
        response::vmo_create_shared_paged(dispatch(&mut backend, create)),
        Ok(h)
    );
    assert_eq!(
        response::vmo_pager_write_view(dispatch(&mut backend, view)),
        Ok(Handle::from_raw(102))
    );
    assert_eq!(
        response::vmo_writeback_begin(dispatch(&mut backend, begin)),
        Ok(u64::MAX)
    );
    assert_eq!(
        response::vmo_writeback_end(dispatch(&mut backend, end)),
        Ok(())
    );
    assert_eq!(
        backend.vmo_ios,
        [
            ("write_view", h, offset, 4096, 0),
            ("begin", h, offset, generation, 0),
            ("end", h, offset, u64::MAX, 1)
        ]
    );
    for mut call in [create, view, begin, end] {
        call.args[0] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls.len(), 4);
}

#[test]
fn pager_wire_preserves_identity_size_and_failure_token() {
    let mut backend = Backend::default();
    let port = Handle::from_raw(u32::MAX);
    let pager = Handle::from_raw(98);
    let vmo = Handle::from_raw(99);
    let create = request::pager_create(port);
    let paged = request::vmo_create_paged(pager, u64::MAX);
    let fail = request::vmo_fail(vmo, 1 << 54, u64::MAX);
    assert_eq!(
        response::pager_create(dispatch(&mut backend, create)),
        Ok(pager)
    );
    assert_eq!(
        response::vmo_create_paged(dispatch(&mut backend, paged)),
        Ok(vmo)
    );
    assert_eq!(dispatch(&mut backend, fail), Reply::success([0; 7]));
    assert_eq!(
        backend.calls,
        [
            ("pager_create", port),
            ("vmo_create_paged", pager),
            ("vmo_fail", vmo)
        ]
    );
    assert_eq!(backend.vmos, [(pager, u64::MAX)]);
    assert_eq!(backend.vmo_ios, [("fail", vmo, 1 << 54, u64::MAX, 0)]);
    for mut call in [create, paged, fail] {
        call.args[0] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls.len(), 3);
    backend.error = Some(Status::NOT_FOUND);
    assert_eq!(
        response::vmo_fail(dispatch(&mut backend, fail)),
        Err(Status::NOT_FOUND)
    );
}

#[test]
fn vmo_supply_preserves_offset_request_buffer_and_validates_handle_high_bits() {
    let mut backend = Backend::default();
    let vmo = Handle::from_raw(0xdead_beef);
    for (offset, request, buffer) in [(0, 0, 0x1000), (4096, u64::MAX, u64::MAX)] {
        let call = request::vmo_supply(vmo, offset, request, buffer);
        assert_eq!(call.number, number::VMO_SUPPLY);
        assert_eq!(
            call.args,
            [vmo.as_raw() as u64, offset, request, buffer, 0, 0, 0, 0]
        );
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::vmo_supply(reply), Ok(()));
        // High handle bits rejected before reaching the handler.
        let mut bad = call;
        bad.args[0] |= 1 << 32;
        let count = backend.vmo_supply_ios.len();
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
        assert_eq!(backend.vmo_supply_ios.len(), count);
    }
    assert_eq!(backend.vmo_supply_ios.len(), 2);
    for &(handle, _, _, _) in &backend.vmo_supply_ios {
        assert_eq!(handle, vmo);
    }
    for &error in syscall::CALLS[23].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmo_supply(vmo, 0, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmo_supply(reply), Err(error));
    }
}

#[test]
fn vmar_map_preserves_all_six_args_and_validates_both_handle_high_bits() {
    let mut backend = Backend::default();
    let vmar = Handle::from_raw(0xaaaa_bbbb);
    let vmo = Handle::from_raw(0xcccc_dddd);
    for (offset, vmo_offset, len, flags) in [(0, 0, 4096, 0u64), (0x1000, u64::MAX, u64::MAX, 0x11)]
    {
        let call = request::vmar_map(vmar, vmo, offset, vmo_offset, len, flags);
        assert_eq!(call.number, number::VMAR_MAP);
        assert_eq!(
            call.args,
            [
                vmar.as_raw() as u64,
                vmo.as_raw() as u64,
                offset,
                vmo_offset,
                len,
                flags,
                0,
                0
            ]
        );
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([0x4000_0000, 0, 0, 0, 0, 0, 0]));
        assert_eq!(response::vmar_map(reply), Ok(0x4000_0000));
        for index in [0, 1] {
            let mut bad = call;
            bad.args[index] |= 1 << 32;
            let count = backend.vmar_map_ios.len();
            assert_eq!(
                dispatch(&mut backend, bad),
                Reply::error(Status::INVALID_ARGS)
            );
            assert_eq!(backend.vmar_map_ios.len(), count);
        }
    }
    assert_eq!(backend.vmar_map_ios.len(), 2);
    for &(h_vmar, h_vmo, _, _, _, _) in &backend.vmar_map_ios {
        assert_eq!(h_vmar, vmar);
        assert_eq!(h_vmo, vmo);
    }
    for &error in syscall::CALLS[24].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmar_map(vmar, vmo, 0, 0, 4096, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmar_map(reply), Err(error));
    }
    assert_eq!(response::vmar_map(Reply::success([0; 7])), Ok(0));
}

#[test]
fn vmar_unmap_preserves_address_len_and_validates_handle_high_bits() {
    let mut backend = Backend::default();
    let vmar = Handle::from_raw(0xaaaa_bbbb);
    for (address, len) in [(0x1000, 4096u64), (u64::MAX, u64::MAX)] {
        let call = request::vmar_unmap(vmar, address, len);
        assert_eq!(call.number, number::VMAR_UNMAP);
        assert_eq!(
            call.args,
            [vmar.as_raw() as u64, address, len, 0, 0, 0, 0, 0]
        );
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::vmar_unmap(reply), Ok(()));
        let mut bad = call;
        bad.args[0] |= 1 << 32;
        let count = backend.vmar_unmap_ios.len();
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
        assert_eq!(backend.vmar_unmap_ios.len(), count);
    }
    assert_eq!(backend.vmar_unmap_ios.len(), 2);
    for &error in syscall::CALLS[25].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmar_unmap(vmar, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmar_unmap(reply), Err(error));
    }
}

#[test]
fn vmar_protect_preserves_address_len_flags_and_validates_handle_high_bits() {
    let mut backend = Backend::default();
    let vmar = Handle::from_raw(0xaaaa_bbbb);
    for (address, len, flags) in [(0x1000, 4096u64, 1u64), (u64::MAX, u64::MAX, 0x13)] {
        let call = request::vmar_protect(vmar, address, len, flags);
        assert_eq!(call.number, number::VMAR_PROTECT);
        assert_eq!(
            call.args,
            [vmar.as_raw() as u64, address, len, flags, 0, 0, 0, 0]
        );
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::vmar_protect(reply), Ok(()));
        let mut bad = call;
        bad.args[0] |= 1 << 32;
        let count = backend.vmar_protect_ios.len();
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
        assert_eq!(backend.vmar_protect_ios.len(), count);
    }
    assert_eq!(backend.vmar_protect_ios.len(), 2);
    for &error in syscall::CALLS[26].errors {
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::vmar_protect(vmar, 0, 0, 0));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::vmar_protect(reply), Err(error));
    }
}

#[test]
fn disposer_calls_validate_each_handle_and_return_only_status() {
    let mut backend = Backend::default();
    let scope = Handle::from_raw(0xfedc_ba98);
    let note = Handle::from_raw(u32::MAX);
    let bind = request::scope_set_disposer(scope, note);
    let clear = request::scope_set_disposer(scope, Handle::INVALID);
    let ack = request::scope_dispose_ack(scope);
    assert_eq!(bind.number, number::SCOPE_SET_DISPOSER);
    assert_eq!(ack.number, number::SCOPE_DISPOSE_ACK);
    assert_eq!(&bind.args[..2], &[scope.as_raw() as u64, u32::MAX as u64]);
    assert_eq!(ack.args, [scope.as_raw() as u64, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        response::scope_set_disposer(dispatch(&mut backend, bind)),
        Ok(())
    );
    assert_eq!(
        response::scope_set_disposer(dispatch(&mut backend, clear)),
        Ok(())
    );
    assert_eq!(
        response::scope_dispose_ack(dispatch(&mut backend, ack)),
        Ok(())
    );
    assert_eq!(
        backend.exception_calls,
        [("disposer", scope, u32::MAX as u64), ("disposer", scope, 0)]
    );
    let count = backend.calls.len();
    for (call, index) in [(bind, 0), (bind, 1), (ack, 0)] {
        let mut bad = call;
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.calls.len(), count);
    for call in [bind, clear, ack] {
        backend.error = Some(Status::BAD_STATE);
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::BAD_STATE)
        );
        backend.error = None;
        assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
    }
}

#[test]
fn dispose_preserves_finite_deadline_words_and_returns_only_final_status() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(u32::MAX);
    for raw in [0, 1 << 32, u64::MAX] {
        let call = request::scope_dispose(handle, Instant(raw));
        assert_eq!(call.number, 18);
        assert_eq!(call.args, [u32::MAX as u64, raw, 0, 0, 0, 0, 0, 0]);
        let reply = dispatch(&mut backend, call);
        assert_eq!(reply, Reply::success([0; 7]));
        assert_eq!(response::scope_dispose(reply), Ok(()));
        assert_eq!(
            backend.exception_calls.last(),
            Some(&("dispose", handle, raw))
        );
        let count = backend.calls.len();
        let mut invalid = call;
        invalid.args[0] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, invalid),
            Reply::error(Status::INVALID_ARGS)
        );
        assert_eq!(backend.calls.len(), count);
    }
    for error in [
        Status::BAD_HANDLE,
        Status::ACCESS_DENIED,
        Status::NO_MEMORY,
        Status::NO_RESOURCES,
        Status::CANCELED,
    ] {
        assert!(syscall::CALLS[18].errors.contains(&error));
        backend.error = Some(error);
        let reply = dispatch(&mut backend, request::scope_dispose(handle, Instant(0)));
        assert_eq!(reply, Reply::error(error));
        assert_eq!(response::scope_dispose(reply), Err(error));
    }
}

#[test]
fn scope_info_uses_full_buffer_words_and_rejects_wide_handles() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(0xfedc_ba98);
    let call = request::scope_info(handle, u64::MAX, 1 << 63);
    assert_eq!(call.number, number::SCOPE_INFO);
    assert_eq!(
        call.args,
        [handle.as_raw() as u64, u64::MAX, 1 << 63, 0, 0, 0, 0, 0]
    );
    assert_eq!(response::scope_info(dispatch(&mut backend, call)), Ok(()));
    assert_eq!(backend.state_calls, [(handle, 0, u64::MAX, 1 << 63)]);
    let mut bad = call;
    bad.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, bad),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.state_calls.len(), 1);
    backend.error = Some(Status::SHOULD_WAIT);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::SHOULD_WAIT)
    );
    backend.error = None;
    assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
}

#[test]
fn scope_creation_preserves_full_quota_words_and_returns_one_handle() {
    let mut backend = Backend::default();
    let parent = Handle::from_raw(0xfedc_ba98);
    let quota = [u64::MAX, 1 << 63, (1 << 32) + 7, 0x1234_5678_9abc_def0];
    let call = request::scope_create(parent, quota[0], quota[1], quota[2], quota[3]);
    assert_eq!(call.number, number::SCOPE_CREATE);
    assert_eq!(
        call.args,
        [
            parent.as_raw() as u64,
            quota[0],
            quota[1],
            quota[2],
            quota[3],
            0,
            0,
            0
        ]
    );
    let reply = dispatch(&mut backend, call);
    assert_eq!(reply, Reply::success([u32::MAX as u64, 0, 0, 0, 0, 0, 0]));
    assert_eq!(
        response::scope_create(reply),
        Ok(Handle::from_raw(u32::MAX))
    );
    assert_eq!(backend.scopes, [(parent, quota)]);
    let mut bad = call;
    bad.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, bad),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.scopes.len(), 1);
    backend.error = Some(Status::NO_MEMORY);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::NO_MEMORY)
    );
    assert_eq!(
        response::scope_create(Reply::success([1 << 32, 0, 0, 0, 0, 0, 0])),
        Err(Status::BAD_STATE)
    );
}

#[test]
fn exception_calls_validate_handles_and_preserve_full_recovery_sequence() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(u32::MAX);
    let port = Handle::from_raw(0x1234);
    let bind = request::proc_bind_exception_port(handle, port);
    let unbind = request::proc_bind_exception_port(handle, Handle::INVALID);
    let resume = request::thread_resume_exception(handle, u64::MAX);
    assert_eq!(bind.number, number::PROC_BIND_EXCEPTION_PORT);
    assert_eq!(resume.number, number::THREAD_RESUME_EXCEPTION);
    assert_eq!(&bind.args[..2], &[u32::MAX as u64, 0x1234]);
    assert_eq!(&resume.args[..2], &[u32::MAX as u64, u64::MAX]);
    assert_eq!(
        response::proc_bind_exception_port(dispatch(&mut backend, bind)),
        Ok(())
    );
    assert_eq!(
        response::proc_bind_exception_port(dispatch(&mut backend, unbind)),
        Ok(())
    );
    assert_eq!(
        response::thread_resume_exception(dispatch(&mut backend, resume)),
        Ok(())
    );
    assert_eq!(
        backend.exception_calls,
        [
            ("bind", handle, 0x1234),
            ("bind", handle, u64::from(Handle::INVALID.as_raw())),
            ("resume", handle, u64::MAX),
        ]
    );
    for (call, index) in [(bind, 0), (bind, 1), (resume, 0)] {
        let mut bad = call;
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.exception_calls.len(), 3);
    for call in [bind, unbind, resume] {
        backend.error = Some(Status::BAD_STATE);
        assert_eq!(
            dispatch(&mut backend, call),
            Reply::error(Status::BAD_STATE)
        );
        backend.error = None;
        assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
    }
}

#[test]
fn process_start_validates_all_three_handles_and_keeps_full_entry_words() {
    let mut backend = Backend::default();
    let args = [
        0x1234,
        0xabcd,
        u64::MAX,
        1 << 63,
        0xfedc_ba98_7654_3210,
        u32::MAX as u64,
    ];
    let call = request::proc_start(
        Handle::from_raw(args[0] as u32),
        Handle::from_raw(args[1] as u32),
        args[2],
        args[3],
        args[4],
        Handle::from_raw(args[5] as u32),
    );
    assert_eq!(call.number, number::PROC_START);
    assert_eq!(&call.args[..6], &args);
    assert_eq!(response::proc_start(dispatch(&mut backend, call)), Ok(()));
    assert_eq!(backend.process_starts, [args]);
    for index in [0, 1, 5] {
        let mut bad = call;
        bad.args[index] |= 1 << 32;
        assert_eq!(
            dispatch(&mut backend, bad),
            Reply::error(Status::INVALID_ARGS)
        );
    }
    assert_eq!(backend.process_starts.len(), 1);
    backend.error = Some(Status::NO_MEMORY);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::NO_MEMORY)
    );
    backend.error = None;
    assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
}

#[test]
fn process_creation_preserves_full_quotas_and_returns_three_handles() {
    let mut backend = Backend::default();
    let parent = Handle::from_raw(0x1234);
    let values = [
        u64::MAX,
        1 << 63,
        1 << 40,
        u64::MAX - 1,
        0xabcd_1234_5678_9010,
        64,
    ];
    let call = request::proc_create(
        parent, values[0], values[1], values[2], values[3], values[4], values[5],
    );
    let reply = dispatch(&mut backend, call);
    assert_eq!(reply.registers, [0, 1, 2, 3, 0, 0, 0, 0]);
    assert_eq!(
        response::proc_create(reply),
        Ok((
            Handle::from_raw(1),
            Handle::from_raw(2),
            Handle::from_raw(3)
        ))
    );
    assert_eq!(backend.processes, [(parent, values)]);
    let mut invalid = call;
    invalid.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, invalid),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.processes.len(), 1);
    backend.error = Some(Status::NO_MEMORY);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::NO_MEMORY)
    );
    for index in 1..4 {
        let mut invalid = reply;
        invalid.registers[index] |= 1 << 32;
        assert_eq!(response::proc_create(invalid), Err(Status::BAD_STATE));
    }
}

#[test]
fn create_preserves_name_range_and_returns_one_handle() {
    let mut backend = Backend::default();
    let process = Handle::from_raw(0x1234);
    let call = request::thread_create(process, u64::MAX - 1, u64::MAX);
    let reply = dispatch(&mut backend, call);
    assert_eq!(
        response::thread_create(reply),
        Ok(Handle::from_raw(0xabcdef))
    );
    assert_eq!(reply.registers, [0, 0xabcdef, 0, 0, 0, 0, 0, 0]);
    let mut invalid = call;
    invalid.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, invalid),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(backend.state_calls, [(process, 0, u64::MAX - 1, u64::MAX)]);
    backend.error = Some(Status::NO_MEMORY);
    assert_eq!(
        dispatch(&mut backend, call),
        Reply::error(Status::NO_MEMORY)
    );
}

#[test]
fn start_preserves_all_entry_words_and_rejects_a_wide_handle() {
    let mut backend = Backend::default();
    let handle = Handle::from_raw(0x1234);
    let call = request::thread_start(
        handle,
        u64::MAX,
        1 << 63,
        0x1234_5678_9abc_def0,
        u64::MAX - 1,
    );
    assert_eq!(response::thread_start(dispatch(&mut backend, call)), Ok(()));
    let mut invalid = call;
    invalid.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, invalid),
        Reply::error(Status::INVALID_ARGS)
    );
    assert_eq!(
        backend.starts,
        [(
            handle,
            [u64::MAX, 1 << 63, 0x1234_5678_9abc_def0, u64::MAX - 1]
        )]
    );
}

#[test]
fn state_calls_preserve_full_addresses_sizes_and_reject_wide_selectors() {
    let mut backend = Backend::default();
    let thread = Handle::from_raw(0x1234);
    for make in [request::thread_read_state, request::thread_write_state] {
        let call = make(thread, 2, u64::MAX - 1, u64::MAX);
        assert_eq!(call.args, [0x1234, 2, u64::MAX - 1, u64::MAX, 0, 0, 0, 0]);
        assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
        for index in [0, 1] {
            let mut invalid = call;
            invalid.args[index] |= 1 << 32;
            assert_eq!(
                dispatch(&mut backend, invalid),
                Reply::error(Status::INVALID_ARGS)
            );
        }
    }
    assert_eq!(
        backend.state_calls,
        [(thread, 2, u64::MAX - 1, u64::MAX); 2]
    );
    assert_eq!(
        dispatch(&mut backend, request::thread_kick(thread)),
        Reply::success([0; 7])
    );
    assert_eq!(backend.calls.last(), Some(&("kick", thread)));
}

#[test]
fn context_dispatch_uses_full_number_and_updates_only_result_words() {
    use axon_hal::user::SyscallContext;
    struct Context {
        call: Call,
        completed: Option<[u64; 8]>,
    }
    impl SyscallContext for Context {
        fn number(&self) -> u64 {
            self.call.number
        }
        fn arguments(&self) -> [u64; 8] {
            self.call.args
        }
        fn complete(&mut self, words: [u64; 8]) {
            assert!(self.completed.replace(words).is_none());
        }
    }
    let mut backend = Backend::default();
    for call in [
        request::handle_dup(Handle::from_raw(123)),
        Call {
            number: (1 << 32) | number::HANDLE_DUP,
            args: [123; 8],
        },
    ] {
        let mut context = Context {
            call,
            completed: None,
        };
        axon_syscall::dispatch_context(&mut backend, &mut context);
        assert_eq!(context.call, call);
        let expected = if call.number == number::HANDLE_DUP {
            [0, u32::MAX as u64, 0, 0, 0, 0, 0, 0]
        } else {
            Reply::error(Status::NOT_SUPPORTED).registers
        };
        assert_eq!(context.completed, Some(expected));
    }
    assert_eq!(backend.calls, [("dup", Handle::from_raw(123))]);
}

#[test]
fn thread_exit_routes_without_arguments_and_propagates_errors() {
    let mut backend = Backend::default();
    let call = request::thread_exit();
    assert_eq!(call.args, [0; 8]);
    assert_eq!(dispatch(&mut backend, call), Reply::success([0; 7]));
    backend.error = Some(Status::BAD_STATE);
    assert_eq!(
        response::thread_exit(dispatch(&mut backend, call)),
        Err(Status::BAD_STATE)
    );
    assert_eq!(backend.calls, [("exit", Handle::INVALID); 2]);
}

#[test]
fn sched_configure_validates_handle_and_preserves_budget_words() {
    let mut backend = Backend::default();
    let thread = Handle::from_raw(43);
    let mut call = request::sched_configure(thread, u64::MAX, 1 << 40, 255);
    assert_eq!(call.args, [43, u64::MAX, 1 << 40, 255, 0, 0, 0, 0]);
    assert_eq!(syscall::CALLS[27].rights[0].rights, Rights::MANAGE);
    assert_eq!(
        response::sched_configure(dispatch(&mut backend, call)),
        Ok(())
    );
    call.args[0] |= 1 << 32;
    assert_eq!(
        dispatch(&mut backend, call).status(),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(backend.calls, [("sched_configure", thread)]);
}
