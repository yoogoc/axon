use super::{
    Region, Table,
    memory::{Memory, Missing},
};
use axon_abi::{
    Handle, Instant, Status,
    syscall::{Call, Reply},
};
use axon_hal::{
    data_frames::RamFrames,
    slab::SlabAllocator,
    table_pages::TablePages,
    user_context::State,
    user_tables::{RamTablePages, UserContext},
};
use axon_object::{
    handle_table::HandleTable,
    quota::Quota,
    scope::{DisposalArm, DisposalWait, Scope},
};
use axon_syscall::{
    Basic, Handler, ProcessCalls, ScopeCalls, ThreadCalls, VmarCalls, VmoCalls, dispatch,
};
use axon_vm::table_pages::ScopedTablePages;

type Threads<'a> =
    ThreadCalls<'a, SlabAllocator, RamFrames, Table, crate::sched::Task<State>, Memory<'a>>;
type Processes<'a> = ProcessCalls<'a, SlabAllocator, RamFrames, Table, Memory<'a>>;
type PortRef = super::ScopedArc<axon_object::port::Port<SlabAllocator>, SlabAllocator>;
#[allow(
    clippy::large_enum_variant,
    reason = "inline IPC must not allocate a box on each syscall"
)]
pub(super) enum Outcome {
    Futex(super::futex::Ticket, Instant),
    Port(PortRef, Instant),
    Complete { reply: Reply, exit: bool },
    Pending(Missing),
    Ipc(super::ipc::Request),
    Disposal(DisposalWait<SlabAllocator>),
}
type Vmars<'a> = VmarCalls<'a, SlabAllocator, RamFrames, Table>;
struct Running<'a, H> {
    owner: &'a Scope<SlabAllocator>,
    table: &'a super::ScopedArc<HandleTable<SlabAllocator>, SlabAllocator>,
    basic: H,
    threads: Threads<'a>,
    processes: Processes<'a>,
    scopes: ScopeCalls<'a, SlabAllocator>,
    vmos: VmoCalls<'a, SlabAllocator, RamFrames>,
    vmars: Vmars<'a>,
    scope_memory: Memory<'a>,
    exit: bool,
    futex: Option<(super::futex::Ticket, Instant)>,
    port_wait: Option<(PortRef, Instant)>,
    ipc: Option<super::ipc::Request>,
    reply_slot: &'a mut Option<axon_object::endpoint::Reply<SlabAllocator>>,
    deferred: &'a mut axon_object::endpoint::DeferredReplies<SlabAllocator>,
    disposal: Option<DisposalWait<SlabAllocator>>,
}
impl<H> Running<'_, H> {
    fn register_irq(&self, handle: Handle) -> Result<Handle, Status> {
        let result = self
            .table
            .lookup_object::<axon_object::irq::Irq<SlabAllocator>>(
                handle,
                crate::time::now(),
                axon_abi::Rights::MANAGE,
            )
            .and_then(|object| {
                crate::irq::register_user(&object).map_err(|_| Status::ACCESS_DENIED)
            });
        if let Err(error) = result {
            let _ = self.table.close(handle);
            return Err(error);
        }
        Ok(handle)
    }
}
impl<H: Handler> Handler for Running<'_, H> {
    fn notify_create(&mut self, scope: Handle) -> Result<Handle, Status> {
        self.basic.notify_create(scope)
    }
    fn port_create(&mut self, scope: Handle, capacity: u64) -> Result<Handle, Status> {
        self.basic.port_create(scope, capacity)
    }
    fn notify_signal(&mut self, notification: Handle, bits: u64) -> Result<(), Status> {
        self.basic.notify_signal(notification, bits)
    }
    fn port_bind(
        &mut self,
        port: Handle,
        notification: Handle,
        mask: u64,
        key: u64,
        mode: u64,
    ) -> Result<(), Status> {
        let now = crate::time::now();
        if let Ok(end) = self.table.lookup_object::<super::channel::End>(
            notification,
            now,
            axon_abi::Rights::WAIT,
        ) {
            let dest = self
                .table
                .lookup_object::<axon_object::port::Port<SlabAllocator>>(
                    port,
                    now,
                    axon_abi::Rights::WRITE,
                )?;
            return end.bind(
                &dest,
                mask,
                key,
                match mode {
                    0 => true,
                    1 => false,
                    _ => return Err(Status::INVALID_ARGS),
                },
            );
        }
        if let Ok(thread) =
            self.table
                .lookup_object::<super::UserThread>(notification, now, axon_abi::Rights::WAIT)
        {
            if mode != 0 || mask != axon_abi::signals::TERMINATED {
                return Err(Status::INVALID_ARGS);
            }
            let dest = self
                .table
                .lookup_object::<axon_object::port::Port<SlabAllocator>>(
                    port,
                    now,
                    axon_abi::Rights::WRITE,
                )?;
            return thread.bind_termination(&dest, key);
        }
        self.basic.port_bind(port, notification, mask, key, mode)
    }
    fn port_unbind(&mut self, port: Handle, source: Handle, key: u64) -> Result<(), Status> {
        let now = crate::time::now();
        if let Ok(end) =
            self.table
                .lookup_object::<super::channel::End>(source, now, axon_abi::Rights::WAIT)
        {
            let dest = self
                .table
                .lookup_object::<axon_object::port::Port<SlabAllocator>>(
                    port,
                    now,
                    axon_abi::Rights::WRITE,
                )?;
            return end.unbind(&dest, key);
        }
        if let Ok(thread) =
            self.table
                .lookup_object::<super::UserThread>(source, now, axon_abi::Rights::WAIT)
        {
            let dest = self
                .table
                .lookup_object::<axon_object::port::Port<SlabAllocator>>(
                    port,
                    now,
                    axon_abi::Rights::WRITE,
                )?;
            return thread.unbind_termination(&dest, key);
        }
        self.basic.port_unbind(port, source, key)
    }
    fn notify_take(&mut self, source: Handle, mask: u64) -> Result<u64, Status> {
        self.basic.notify_take(source, mask)
    }
    fn futex_wait(&mut self, address: u64, expected: u64, deadline: Instant) -> Result<(), Status> {
        self.futex = Some((
            super::futex::compare(&mut self.scope_memory, address, expected)?,
            deadline,
        ));
        Err(Status::SHOULD_WAIT)
    }
    fn futex_wake(&mut self, address: u64, count: u64) -> Result<u64, Status> {
        super::futex::wake(&mut self.scope_memory, address, count, None)
    }
    fn futex_requeue(
        &mut self,
        address: u64,
        count: u64,
        target: u64,
        limit: u64,
    ) -> Result<u64, Status> {
        super::futex::wake(
            &mut self.scope_memory,
            address,
            count,
            Some((target, limit)),
        )
    }
    fn port_wait(
        &mut self,
        port: Handle,
        deadline: Instant,
    ) -> Result<(u64, u64, u64, u64, u64, u64, u64), Status> {
        let port = self
            .table
            .lookup_object::<axon_object::port::Port<SlabAllocator>>(
                port,
                crate::time::now(),
                axon_abi::Rights::WAIT,
            )?;
        self.port_wait = Some((port, deadline));
        Err(Status::SHOULD_WAIT)
    }
    fn ipc_call(
        &mut self,
        endpoint: Handle,
        lo: u64,
        hi: u64,
        payload: u64,
        output: u64,
        deadline: Instant,
    ) -> Result<(), Status> {
        self.ipc = Some(super::ipc::Request::prepare(
            self.owner,
            self.table,
            &mut self.scope_memory,
            endpoint,
            [lo, hi],
            payload,
            output,
            deadline,
            true,
        )?);
        Ok(())
    }
    fn ipc_call_async(
        &mut self,
        slot: Handle,
        lo: u64,
        hi: u64,
        payload: u64,
        port: Handle,
        key: u64,
    ) -> Result<(), Status> {
        let header = axon_abi::MsgHeader::from_words([lo, hi])?;
        if header.flags & axon_abi::MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        let message = super::ipc::snapshot(
            self.owner,
            self.table,
            &mut self.scope_memory,
            header,
            payload,
        )?;
        self.table
            .ipc_call_async(self.owner, slot, message, port, key, crate::time::now())
    }
    fn ipc_take_reply(
        &mut self,
        port: Handle,
        token: u64,
        output: u64,
        capacity: u64,
    ) -> Result<(), Status> {
        axon_syscall::ipc::take_reply(
            self.owner,
            self.table,
            &mut self.scope_memory,
            port,
            token,
            (output, capacity),
            crate::time::now,
        )
    }
    fn ipc_defer_reply(&mut self) -> Result<u64, Status> {
        self.deferred
            .save(self.reply_slot.take().ok_or(Status::BAD_STATE)?)
    }
    fn ipc_finish_reply(
        &mut self,
        token: u64,
        lo: u64,
        hi: u64,
        payload: u64,
    ) -> Result<(), Status> {
        if (lo, hi, payload) == (0, 0, 0) {
            drop(self.deferred.take(token)?);
            return Ok(());
        }
        let header = axon_abi::MsgHeader::from_words([lo, hi])?;
        if header.flags & axon_abi::MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        // A user page fault can restart dispatch. Consume nothing until the
        // entire snapshot is ready, exactly as for an implicit reply.
        let message = super::ipc::snapshot(
            self.owner,
            self.table,
            &mut self.scope_memory,
            header,
            payload,
        )?;
        self.deferred.finish(token, message, crate::time::now())
    }
    fn ipc_reply_recv(
        &mut self,
        endpoint: Handle,
        lo: u64,
        hi: u64,
        payload: u64,
        output: u64,
        deadline: Instant,
    ) -> Result<(), Status> {
        self.ipc = Some(super::ipc::Request::prepare(
            self.owner,
            self.table,
            &mut self.scope_memory,
            endpoint,
            [lo, hi],
            payload,
            output,
            deadline,
            false,
        )?);
        Ok(())
    }
    fn ipc_send(&mut self, handle: Handle, lo: u64, hi: u64, payload: u64) -> Result<(), Status> {
        use axon_abi::{MsgHeader, Rights};
        use axon_object::endpoint::Endpoint;
        let (ep, badge) = self.table.lookup_badged::<Endpoint<SlabAllocator>>(
            handle,
            crate::time::now(),
            Rights::WRITE,
        )?;
        let header = MsgHeader::from_words([lo, hi])?;
        if header.flags & MsgHeader::ONEWAY == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let message = super::ipc::snapshot(
            self.owner,
            self.table,
            &mut self.scope_memory,
            header,
            payload,
        )?;
        Endpoint::submit(&ep, badge, message)?;
        Ok(())
    }
    fn slot_intercept(&mut self, slot: Handle, ep: Handle, pos: u64) -> Result<u64, Status> {
        self.basic.slot_intercept(slot, ep, pos)
    }
    fn obj_koid(&mut self, object: Handle) -> Result<u64, Status> {
        self.basic.obj_koid(object)
    }
    fn slot_protocol(&mut self, slot: Handle) -> Result<u64, Status> {
        self.basic.slot_protocol(slot)
    }
    fn slot_detach(&mut self, slot: Handle, id: u64) -> Result<(), Status> {
        self.basic.slot_detach(slot, id)
    }
    fn chan_create(
        &mut self,
        scope: Handle,
        entries: u64,
        entry_size: u64,
    ) -> Result<(Handle, Handle), Status> {
        super::channel::create(self.owner, self.table, scope, entries, entry_size)
    }
    fn chan_map(&mut self, channel: Handle) -> Result<(u64, u64, u64, u64, u64), Status> {
        super::channel::map(self.owner, self.table, self.scope_memory.root, channel)
    }
    fn chan_ring(&mut self, channel: Handle) -> Result<(), Status> {
        self.table
            .lookup_object::<super::channel::End>(
                channel,
                crate::time::now(),
                axon_abi::Rights::SIGNAL,
            )?
            .ring()
    }
    fn chan_take(&mut self, channel: Handle) -> Result<u64, Status> {
        self.table
            .lookup_object::<super::channel::End>(
                channel,
                crate::time::now(),
                axon_abi::Rights::WAIT,
            )?
            .take()
    }
    fn slot_create(&mut self, scope: Handle, key: u64, protocol_id: u64) -> Result<Handle, Status> {
        self.basic.slot_create(scope, key, protocol_id)
    }
    fn slot_quiesce(&mut self, slot: Handle, pause: u64) -> Result<(), Status> {
        self.basic.slot_quiesce(slot, pause)
    }
    fn slot_unbind(&mut self, slot: Handle) -> Result<(), Status> {
        self.basic.slot_unbind(slot)
    }
    fn slot_rebind_batch(&mut self, pairs: u64, count: u64) -> Result<(), Status> {
        use axon_abi::{Rights, ipc::MAX_HANDLES};
        use axon_object::slot::Slot;
        use axon_syscall::UserMemory;
        if !(1..=MAX_HANDLES as u64).contains(&count) {
            return Err(Status::INVALID_ARGS);
        }
        let mut bytes = [0u8; MAX_HANDLES * 8];
        let input = &mut bytes[..count as usize * 8];
        self.scope_memory.read(pairs, input)?;
        let now = crate::time::now();
        Slot::rebind_batch(
            self.owner,
            input.as_chunks::<8>().0.iter().map(|pair| {
                let slot = Handle::from_raw(u32::from_le_bytes(pair[..4].try_into().unwrap()));
                let provider = Handle::from_raw(u32::from_le_bytes(pair[4..].try_into().unwrap()));
                Ok((
                    self.table.lookup_object(slot, now, Rights::MANAGE)?,
                    self.table
                        .lookup_object(provider, now, Rights::WRITE | Rights::DUP)?,
                ))
            }),
        )
    }
    fn slot_rebind(&mut self, slot: Handle, provider: Handle) -> Result<(), Status> {
        self.basic.slot_rebind(slot, provider)
    }
    fn dma_resource_restrict(&mut self, resource: Handle) -> Result<Handle, Status> {
        self.basic.dma_resource_restrict(resource)
    }
    fn dma_queue_grant(&mut self, resource: Handle, pages: u64) -> Result<Handle, Status> {
        self.basic.dma_queue_grant(resource, pages)
    }
    fn irq_create(&mut self, resource: Handle, number: u64) -> Result<Handle, Status> {
        let handle = self.basic.irq_create(resource, number)?;
        self.register_irq(handle)
    }
    fn irq_create_in(
        &mut self,
        scope: Handle,
        resource: Handle,
        number: u64,
    ) -> Result<Handle, Status> {
        let handle = self.basic.irq_create_in(scope, resource, number)?;
        self.register_irq(handle)
    }
    fn irq_bind(&mut self, irq: Handle, port: Handle, key: u64) -> Result<(), Status> {
        self.basic.irq_bind(irq, port, key)?;
        let object = self
            .table
            .lookup_object::<axon_object::irq::Irq<SlabAllocator>>(
                irq,
                crate::time::now(),
                axon_abi::Rights::MANAGE,
            )?;
        crate::irq::enable_user(&object).map_err(|_| Status::BAD_STATE)
    }
    fn irq_ack(&mut self, irq: Handle) -> Result<(), Status> {
        let object = self
            .table
            .lookup_object::<axon_object::irq::Irq<SlabAllocator>>(
                irq,
                crate::time::now(),
                axon_abi::Rights::SIGNAL,
            )?;
        object.ack()?;
        crate::irq::enable_user(&object).map_err(|_| Status::BAD_STATE)
    }
    fn endpoint_create(&mut self, scope: Handle, protocol_id: u64) -> Result<Handle, Status> {
        self.basic.endpoint_create(scope, protocol_id)
    }
    fn vmo_create(&mut self, scope: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos.create(self.owner, scope, size, RamFrames)
    }
    fn virtio_claim(&mut self, device: Handle, scope: Handle) -> Result<(), Status> {
        use axon_abi::Rights;
        use axon_object::scope_object::ScopeObject;
        let now = crate::time::now();
        let device =
            self.table
                .lookup_object::<crate::init::VirtioDevice>(device, now, Rights::MANAGE)?;
        let controller =
            self.table
                .lookup_object::<ScopeObject<SlabAllocator>>(scope, now, Rights::MANAGE)?;
        controller.with_scope(|owner| {
            let info = owner.info();
            let limit = info.quota.limit;
            if info.parent != device.issuer
                || owner.id() == self.owner.id()
                || limit.kernel_bytes > 320 << 10
                || limit.objects > 16
                || limit.handles > 8
                || limit.phys_pages > if device.queues == 1 { 21 } else { 26 }
            {
                return Err(Status::ACCESS_DENIED);
            }
            let mut claim = device.gate.lock();
            if let Some(existing) = claim.as_ref() {
                match existing.info() {
                    Ok(info) if info.state == axon_object::scope::ScopeState::Disposed => {
                        claim.take();
                    }
                    Ok(_) => return Err(Status::BAD_STATE),
                    Err(Status::BAD_STATE) => {
                        claim.take();
                    }
                    Err(error) => return Err(error),
                }
            }
            device
                .claims
                .claim(owner.id(), device.irq, device.queues.into())?;
            let claim_effect = owner.allocate_arc(axon_object::resource::DriverClaim::new(
                device.claims.clone(),
                owner.id(),
            ))?;
            let registration = match owner
                .register_effect(axon_object::effect::EffectEntry::DriverClaim(claim_effect))
            {
                Ok(registration) => registration,
                Err(error) => {
                    device.claims.release(owner.id());
                    return Err(error);
                }
            };
            registration.persist();
            *claim = Some(owner.control());
            Ok(())
        })
    }
    fn virtio_read(&mut self, device: Handle, offset: u64) -> Result<u32, Status> {
        let device = self.table.lookup_object::<crate::init::VirtioDevice>(
            device,
            crate::time::now(),
            axon_abi::Rights::READ,
        )?;
        let claim = device.gate.lock();
        match claim.as_ref() {
            Some(owner) => owner.with_scope(|_| device.slot.read(offset)),
            None if matches!(offset, 0 | 4 | 8 | 12) => device.slot.read(offset),
            None => Err(Status::ACCESS_DENIED),
        }
    }
    fn virtio_write(&mut self, device: Handle, offset: u64, value: u32) -> Result<(), Status> {
        let device = self.table.lookup_object::<crate::init::VirtioDevice>(
            device,
            crate::time::now(),
            axon_abi::Rights::WRITE,
        )?;
        let claim = device.gate.lock();
        claim
            .as_ref()
            .ok_or(Status::ACCESS_DENIED)?
            .with_scope(|_| device.slot.write(offset, value, device.queues))
    }
    fn virtio_queue_bind(
        &mut self,
        device: Handle,
        irq: Handle,
        pin: Handle,
        index: u32,
    ) -> Result<(), Status> {
        use axon_abi::Rights;
        use axon_object::KernelObject;
        type Pin = axon_object::dma_pin::DmaPin<
            SlabAllocator,
            axon_vm::vmo::PinnedPages<SlabAllocator, axon_hal::data_frames::RamFrame>,
        >;
        let now = crate::time::now();
        let device =
            self.table
                .lookup_object::<crate::init::VirtioDevice>(device, now, Rights::MANAGE)?;
        let irq = self
            .table
            .lookup_object::<axon_object::irq::Irq<SlabAllocator>>(irq, now, Rights::MANAGE)?;
        let pin = self.table.lookup_object::<Pin>(pin, now, Rights::MANAGE)?;
        if device.irq != irq.number()
            || irq.info().scope != pin.info().scope
            || index >= device.queues
        {
            return Err(Status::ACCESS_DENIED);
        }
        let claim = device.gate.lock();
        claim
            .as_ref()
            .ok_or(Status::ACCESS_DENIED)?
            .with_scope(|owner| {
                if owner.id() != irq.info().scope {
                    return Err(Status::ACCESS_DENIED);
                }
                pin.with_backing(|backing| {
                    let count = device.queues as usize;
                    if backing.addresses().len() != count || irq.base().scope_closed() {
                        return Err(Status::ACCESS_DENIED);
                    }
                    let mut pages = [0; 2];
                    for (dest, address) in pages.iter_mut().zip(backing.addresses()) {
                        *dest = address;
                    }
                    device.slot.configure(index, &pages[..count])
                })
            })
    }
    fn dma_queue_create_in(
        &mut self,
        scope: Handle,
        resource: Handle,
        pages: u64,
    ) -> Result<(Handle, Handle, u64), Status> {
        self.vmos
            .create_queue_in(self.owner, scope, resource, pages, RamFrames)
    }
    fn vmo_create_contiguous(
        &mut self,
        resource: Handle,
        size: u64,
        align: u64,
    ) -> Result<Handle, Status> {
        self.vmos
            .create_contiguous(self.owner, resource, size, align, RamFrames)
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
        self.vmos.pin(
            self.owner,
            resource,
            vmo,
            offset,
            len,
            output,
            capacity,
            &mut self.scope_memory,
        )
    }
    fn vmo_unpin(&mut self, pin: Handle) -> Result<(), Status> {
        self.vmos.unpin(pin)
    }
    fn vmo_clone(
        &mut self,
        vmo: Handle,
        scope: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status> {
        self.vmos.clone(self.owner, vmo, scope, offset, len)
    }
    fn pager_create(&mut self, port: Handle) -> Result<Handle, Status> {
        self.vmos.pager_create(self.owner, port)
    }
    fn vmo_create_paged(&mut self, pager: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos.create_paged(self.owner, pager, size, RamFrames)
    }
    fn vmo_create_shared_paged(&mut self, pager: Handle, size: u64) -> Result<Handle, Status> {
        self.vmos
            .create_shared_paged(self.owner, pager, size, RamFrames)
    }
    fn vmo_pager_write_view(
        &mut self,
        vmo: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status> {
        self.vmos.pager_write_view(self.owner, vmo, offset, len)
    }
    fn vmo_writeback_begin(
        &mut self,
        vmo: Handle,
        offset: u64,
        generation: u64,
    ) -> Result<u64, Status> {
        self.vmos.writeback_begin(vmo, offset, generation)
    }
    fn vmo_writeback_end(
        &mut self,
        vmo: Handle,
        offset: u64,
        attempt: u64,
        success: u64,
    ) -> Result<(), Status> {
        self.vmos.writeback_end(vmo, offset, attempt, success)
    }
    fn vmo_pager_view(&mut self, vmo: Handle, offset: u64, len: u64) -> Result<Handle, Status> {
        self.vmos.pager_view(self.owner, vmo, offset, len)
    }
    fn vmo_prefetch(&mut self, vmo: Handle, offset: u64, buffer: u64) -> Result<(), Status> {
        self.vmos
            .prefetch(vmo, offset, buffer, &mut self.scope_memory)
    }
    fn vmo_fail(&mut self, vmo: Handle, offset: u64, request: u64) -> Result<(), Status> {
        self.vmos.fail(vmo, offset, request)
    }
    fn vmo_supply(
        &mut self,
        vmo: Handle,
        offset: u64,
        request: u64,
        buffer: u64,
    ) -> Result<(), Status> {
        self.vmos
            .supply(vmo, offset, request, buffer, &mut self.scope_memory)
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
        self.vmars.map(
            self.owner,
            vmar,
            vmo,
            offset,
            vmo_offset,
            len,
            flags,
            super::placement_sample,
        )
    }
    fn vmar_unmap(&mut self, vmar: Handle, address: u64, len: u64) -> Result<(), Status> {
        self.vmars.unmap(vmar, address, len)
    }
    fn vmar_protect(
        &mut self,
        vmar: Handle,
        address: u64,
        len: u64,
        flags: u64,
    ) -> Result<(), Status> {
        self.vmars.protect(vmar, address, len, flags)
    }
    fn vmo_read(&mut self, vmo: Handle, offset: u64, buffer: u64, size: u64) -> Result<(), Status> {
        self.vmos
            .read(vmo, offset, buffer, size, &mut self.scope_memory)
    }
    fn vmo_write(
        &mut self,
        vmo: Handle,
        offset: u64,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.vmos
            .write(vmo, offset, buffer, size, &mut self.scope_memory)
    }
    fn scope_dispose(&mut self, scope: Handle, deadline: Instant) -> Result<(), Status> {
        match self.scopes.dispose(
            self.owner,
            scope,
            deadline,
            crate::scope_disposal::queue(),
            || {
                self.owner
                    .allocate_arc(super::ThreadWake(crate::sched::current().0))
                    .map(|wake| wake as _)
            },
        )? {
            DisposalArm::Ready => Ok(()),
            DisposalArm::Pending(wait) => {
                self.disposal = Some(wait);
                // call() transfers the guard before any reply reaches EL0.
                Ok(())
            }
        }
    }
    fn scope_set_disposer(&mut self, scope: Handle, notification: Handle) -> Result<(), Status> {
        self.basic.scope_set_disposer(scope, notification)
    }
    fn scope_dispose_ack(&mut self, scope: Handle) -> Result<(), Status> {
        self.basic.scope_dispose_ack(scope)
    }
    fn scope_info(&mut self, scope: Handle, buffer: u64, size: u64) -> Result<(), Status> {
        self.scopes
            .info(scope, buffer, size, &mut self.scope_memory)
    }
    fn scope_create(
        &mut self,
        parent: Handle,
        kernel_bytes: u64,
        objects: u64,
        handles: u64,
        phys_pages: u64,
    ) -> Result<Handle, Status> {
        self.basic
            .scope_create(parent, kernel_bytes, objects, handles, phys_pages)
    }
    fn proc_bind_exception_port(&mut self, process: Handle, port: Handle) -> Result<(), Status> {
        self.processes.bind_exception_port(process, port)
    }
    fn thread_resume_exception(&mut self, thread: Handle, sequence: u64) -> Result<(), Status> {
        self.threads.resume_exception(thread, sequence)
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
        self.processes.start::<crate::sched::Task<State>>(
            self.owner,
            process,
            thread,
            bootstrap_handle,
            State::new(entry, sp, arg0, 0),
            |mut state, handle| {
                state.x[1] = u64::from(handle.as_raw());
                state
            },
        )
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
        self.processes.create(
            self.owner,
            parent_scope,
            Quota {
                kernel_bytes,
                objects,
                handles,
                phys_pages,
            },
            name,
            name_len,
            |owner| {
                Ok(TablePages::new(
                    ScopedTablePages::new(owner, RamTablePages),
                    UserContext::default(),
                    owner.allocator(),
                ))
            },
        )
    }
    fn thread_create(
        &mut self,
        process: Handle,
        name: u64,
        name_len: u64,
    ) -> Result<Handle, Status> {
        self.threads
            .create(self.owner, process, name, name_len, |owner, runner| {
                super::prepare_task(owner, 20, runner)
            })
    }
    fn thread_start(
        &mut self,
        thread: Handle,
        entry: u64,
        sp: u64,
        arg0: u64,
        arg1: u64,
    ) -> Result<(), Status> {
        self.threads
            .start(thread, State::new(entry, sp, arg0, arg1))
    }
    fn thread_read_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.threads.read_state(thread, flavor, buffer, size)
    }
    fn thread_write_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.threads.write_state(thread, flavor, buffer, size)
    }
    fn sched_configure(
        &mut self,
        thread: Handle,
        period_ns: u64,
        budget_ns: u64,
        priority: u64,
    ) -> Result<(), Status> {
        self.threads.configure_prepared(thread, |id| {
            crate::sched::split_budget(
                id,
                period_ns,
                budget_ns,
                priority.try_into().map_err(|_| Status::INVALID_ARGS)?,
            )
        })
    }
    fn thread_kick(&mut self, thread: Handle) -> Result<(), Status> {
        self.threads.kick(thread)
    }
    fn ipc_buffer(&mut self) -> Result<u64, Status> {
        axon_abi::ipc::buffer_address(crate::sched::slot_index(crate::sched::current().0))
            .ok_or(Status::BAD_STATE)
    }
    fn debuglog_read(
        &mut self,
        log: Handle,
        first_seq: u64,
        output: u64,
        size: u64,
    ) -> Result<(), Status> {
        use axon_syscall::UserMemory;
        self.table.lookup_object::<crate::init::DebugLog>(
            log,
            crate::time::now(),
            axon_abi::Rights::READ,
        )?;
        if size != axon_abi::debuglog::SIZE as u64 {
            return Err(Status::INVALID_ARGS);
        }
        // Never hold the IRQ-safe ring lock across a faultable user copy.
        let bytes = crate::console::snapshot(first_seq)?;
        self.scope_memory.write(output, &bytes)
    }
    fn debuglog_write(&mut self, log: Handle, buffer: u64, size: u64) -> Result<(), Status> {
        use axon_syscall::UserMemory;
        self.table.lookup_object::<crate::init::DebugLog>(
            log,
            crate::time::now(),
            axon_abi::Rights::WRITE,
        )?;
        let mut bytes = [0; 256];
        let dst = bytes
            .get_mut(..usize::try_from(size).map_err(|_| Status::INVALID_ARGS)?)
            .ok_or(Status::INVALID_ARGS)?;
        self.scope_memory.read(buffer, dst)?;
        let text = core::str::from_utf8(dst).map_err(|_| Status::INVALID_ARGS)?;
        if text.chars().any(char::is_control) {
            return Err(Status::INVALID_ARGS);
        }
        crate::kprintln!("[user] {text}");
        Ok(())
    }
    fn clock_get(&mut self) -> Result<Instant, Status> {
        self.basic.clock_get()
    }
    fn handle_close(&mut self, handle: Handle) -> Result<(), Status> {
        self.basic.handle_close(handle)
    }
    fn handle_dup(&mut self, handle: Handle) -> Result<Handle, Status> {
        self.basic.handle_dup(handle)
    }
    fn handle_restrict(&mut self, handle: Handle, rights: u32) -> Result<Handle, Status> {
        self.basic.handle_restrict(handle, rights)
    }
    fn handle_revoke(&mut self, handle: Handle) -> Result<(), Status> {
        self.basic.handle_revoke(handle)
    }
    fn thread_exit(&mut self) -> Result<(), Status> {
        self.exit = true;
        Ok(())
    }
}
pub(super) fn call(
    owner: &Scope<SlabAllocator>,
    table: &super::ScopedArc<HandleTable<SlabAllocator>, SlabAllocator>,
    root: &Region,
    call: Call,
    reply_slot: &mut Option<axon_object::endpoint::Reply<SlabAllocator>>,
    deferred: &mut axon_object::endpoint::DeferredReplies<SlabAllocator>,
) -> Result<Outcome, Status> {
    let now = crate::time::now();
    let mut handler = Running {
        owner,
        table,
        basic: Basic::new(owner, table, crate::time::now)?,
        threads: Threads::new(table, now, Memory::new(root)),
        processes: Processes::new(table, now, now.0 as u8, Memory::new(root)),
        scopes: ScopeCalls::new(table, now),
        vmos: VmoCalls::new(table, now),
        vmars: Vmars::new(table, now),
        scope_memory: Memory::new(root),
        exit: false,
        port_wait: None,
        futex: None,
        ipc: None,
        reply_slot,
        deferred,
        disposal: None,
    };
    let reply = dispatch(&mut handler, call);
    if let Some((ticket, deadline)) = handler.futex {
        return Ok(Outcome::Futex(ticket, deadline));
    }
    if let Some((port, deadline)) = handler.port_wait {
        return Ok(Outcome::Port(port, deadline));
    }
    if let Some(request) = handler.ipc {
        return Ok(Outcome::Ipc(request));
    }
    if let Some(wait) = handler.disposal {
        return Ok(Outcome::Disposal(wait));
    }
    if let Some(missing) = handler
        .threads
        .memory()
        .pending
        .or(handler.processes.memory().pending)
        .or(handler.scope_memory.pending)
    {
        return Ok(Outcome::Pending(missing));
    }
    Ok(Outcome::Complete {
        reply,
        exit: handler.exit,
    })
}
