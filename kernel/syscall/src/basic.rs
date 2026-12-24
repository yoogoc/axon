use crate::{Handler, ScopeCalls};
use axon_abi::{Handle, Instant, Status};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{handle_table::HandleTable, quota::Quota, scope::Scope};

/// Borrow the caller's handle table and its accounting owner for dispatch.
/// This is not a process runnable-state token: the process loop must separately
/// stop execution on termination. Table/capability operations retain their own
/// publication, expiry, revocation and Scope-disposal checks.
pub struct Basic<'a, A: BlockAllocator, C> {
    owner: &'a Scope<A>,
    table: &'a HandleTable<A>,
    clock: C,
}
impl<'a, A: BlockAllocator, C: FnMut() -> Instant> Basic<'a, A, C> {
    /// `clock` is the trusted kernel monotonic clock, not a user-supplied time.
    /// It runs before entering any table/capability locks.
    pub fn new(owner: &'a Scope<A>, table: &'a HandleTable<A>, clock: C) -> Result<Self, Status> {
        if table.info().scope != owner.id() {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            owner,
            table,
            clock,
        })
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, C> Basic<'_, A, C> {
    fn create_irq(
        &self,
        owner: &Scope<A>,
        resource: Handle,
        number: u64,
        now: Instant,
        rights: axon_abi::Rights,
    ) -> Result<Handle, Status> {
        let number = u32::try_from(number).map_err(|_| Status::INVALID_ARGS)?;
        let authority = self.table.lookup(resource, now, axon_abi::Rights::MANAGE)?;
        let object = (authority.object().as_ref() as &dyn core::any::Any)
            .downcast_ref::<axon_object::resource::IrqResource<A>>()
            .ok_or(Status::BAD_HANDLE)?;
        object.authorize_in(&authority, now, number, owner.id())?;
        axon_object::irq::Irq::new_with(owner, number, |irq| {
            self.publish_with_rights(owner, irq.clone(), now, rights)
        })
    }
    fn publish(
        &self,
        owner: &Scope<A>,
        object: axon_object::ObjectRef<A>,
        now: Instant,
    ) -> Result<Handle, Status> {
        self.publish_with_rights(owner, object, now, axon_abi::Rights::ALL)
    }
    fn publish_with_rights(
        &self,
        owner: &Scope<A>,
        object: axon_object::ObjectRef<A>,
        now: Instant,
        rights: axon_abi::Rights,
    ) -> Result<Handle, Status> {
        use axon_object::capability::{CapTree, Grant};
        let cap = CapTree::new(
            owner,
            object,
            Grant {
                rights,
                badge: 0,
                expiry: None,
            },
            now,
        )?;
        self.table.insert_cap(self.owner, cap.root(), now)
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, C: FnMut() -> Instant> Handler for Basic<'_, A, C> {
    fn notify_create(&mut self, scope: Handle) -> Result<Handle, Status> {
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<axon_object::scope_object::ScopeObject<A>>(
                scope,
                now,
                axon_abi::Rights::MANAGE,
            )?;
        controller.with_scope(|owner| {
            axon_object::notification::Notification::new_with(owner, |object| {
                self.publish(owner, object.clone(), now)
            })
        })
    }
    fn port_create(&mut self, scope: Handle, capacity: u64) -> Result<Handle, Status> {
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<axon_object::scope_object::ScopeObject<A>>(
                scope,
                now,
                axon_abi::Rights::MANAGE,
            )?;
        controller.with_scope(|owner| {
            axon_object::port::Port::new_with(
                owner,
                capacity.try_into().map_err(|_| Status::INVALID_ARGS)?,
                |object| self.publish(owner, object.clone(), now),
            )
        })
    }
    fn notify_signal(&mut self, notification: Handle, bits: u64) -> Result<(), Status> {
        self.table
            .lookup_object::<axon_object::notification::Notification<A>>(
                notification,
                (self.clock)(),
                axon_abi::Rights::SIGNAL,
            )?
            .signal(bits)
    }
    fn port_bind(
        &mut self,
        port: Handle,
        notification: Handle,
        mask: u64,
        key: u64,
        mode: u64,
    ) -> Result<(), Status> {
        let now = (self.clock)();
        let dest = self.table.lookup_object::<axon_object::port::Port<A>>(
            port,
            now,
            axon_abi::Rights::WRITE,
        )?;
        let once = match mode {
            0 => true,
            1 => false,
            _ => return Err(Status::INVALID_ARGS),
        };
        let cap = self
            .table
            .lookup(notification, now, axon_abi::Rights::WAIT)?;
        let object: axon_object::scope::ScopedArc<dyn core::any::Any + Send + Sync, A> =
            cap.object().clone();
        match object.downcast::<axon_object::notification::Notification<A>>() {
            Ok(source) => source.bind(&dest, mask, key, once),
            Err(other) => match other.downcast::<axon_object::slot::Slot<A>>() {
                Ok(slot) => slot.bind_port(&dest, mask, key, once),
                Err(other) => other
                    .downcast::<axon_object::endpoint::Endpoint<A>>()
                    .map_err(|_| Status::BAD_HANDLE)?
                    .bind_port(&dest, mask, key, once),
            },
        }
    }
    fn port_unbind(&mut self, port: Handle, source: Handle, key: u64) -> Result<(), Status> {
        let now = (self.clock)();
        let dest = self.table.lookup_object::<axon_object::port::Port<A>>(
            port,
            now,
            axon_abi::Rights::WRITE,
        )?;
        let cap = self.table.lookup(source, now, axon_abi::Rights::WAIT)?;
        let object = cap.object().as_ref() as &dyn core::any::Any;
        if let Some(note) = object.downcast_ref::<axon_object::notification::Notification<A>>() {
            note.unbind(&dest, key)
        } else if let Some(slot) = object.downcast_ref::<axon_object::slot::Slot<A>>() {
            slot.unbind_port(&dest, key)
        } else {
            object
                .downcast_ref::<axon_object::endpoint::Endpoint<A>>()
                .ok_or(Status::BAD_HANDLE)?
                .unbind_port(&dest, key)
        }
    }
    fn notify_take(&mut self, source: Handle, mask: u64) -> Result<u64, Status> {
        let cap = self
            .table
            .lookup(source, (self.clock)(), axon_abi::Rights::WAIT)?;
        let object = cap.object().as_ref() as &dyn core::any::Any;
        if let Some(note) = object.downcast_ref::<axon_object::notification::Notification<A>>() {
            note.try_take(mask)
        } else {
            object
                .downcast_ref::<axon_object::slot::Slot<A>>()
                .ok_or(Status::BAD_HANDLE)?
                .take_changes(mask)
        }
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
        port: Handle,
        _: Instant,
    ) -> Result<(u64, u64, u64, u64, u64, u64, u64), Status> {
        let now = (self.clock)();
        let port = self.table.lookup_object::<axon_object::port::Port<A>>(
            port,
            now,
            axon_abi::Rights::WAIT,
        )?;
        let packet = port.try_recv()?;
        Ok((
            packet.key,
            packet.kind as u64,
            packet.signals,
            packet.data[0],
            packet.data[1],
            packet.data[2],
            packet.data[3],
        ))
    }
    fn ipc_call(
        &mut self,
        endpoint: Handle,
        header_lo: u64,
        header_hi: u64,
        _: u64,
        _: u64,
        deadline: Instant,
    ) -> Result<(), Status> {
        let now = (self.clock)();
        let endpoint = self
            .table
            .lookup_object::<axon_object::endpoint::Endpoint<A>>(
                endpoint,
                now,
                axon_abi::Rights::WRITE,
            )?;
        let header = axon_abi::MsgHeader::from_words([header_lo, header_hi])?;
        if deadline <= now {
            return Err(Status::TIMED_OUT);
        }
        if header.flags & axon_abi::MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        if header.handles != 0 || header.len != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        if header.protocol != endpoint.protocol() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        // A synchronous call requires a scheduler-owned continuation to retain
        // the Call across syscall return. Basic does not own that continuation.
        Err(Status::NOT_SUPPORTED)
    }
    fn ipc_call_async(
        &mut self,
        slot: Handle,
        lo: u64,
        hi: u64,
        _: u64,
        port: Handle,
        key: u64,
    ) -> Result<(), Status> {
        let header = axon_abi::MsgHeader::from_words([lo, hi])?;
        if header.flags & axon_abi::MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        // Basic has no user address space. Native dispatch snapshots payloads.
        if header.len != 0 || header.handles != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        let message = axon_object::endpoint::Message::new(header, &[])?;
        self.table
            .ipc_call_async(self.owner, slot, message, port, key, (self.clock)())
    }
    fn ipc_take_reply(
        &mut self,
        port: Handle,
        token: u64,
        output: u64,
        capacity: u64,
    ) -> Result<(), Status> {
        self.table.ipc_take_reply(port, token, (self.clock)(), |_| {
            if (output, capacity) == (0, 0) {
                Ok(())
            } else {
                Err(Status::NOT_SUPPORTED)
            }
        })
    }
    fn ipc_defer_reply(&mut self) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_finish_reply(&mut self, _: u64, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_reply_recv(
        &mut self,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: Instant,
    ) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_send(
        &mut self,
        endpoint: Handle,
        header_lo: u64,
        header_hi: u64,
        payload: u64,
    ) -> Result<(), Status> {
        let now = (self.clock)();
        let (endpoint, badge) = self
            .table
            .lookup_badged::<axon_object::endpoint::Endpoint<A>>(
                endpoint,
                now,
                axon_abi::Rights::WRITE,
            )?;
        let header = axon_abi::MsgHeader::from_words([header_lo, header_hi])?;
        if header.flags & axon_abi::MsgHeader::ONEWAY == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if header.handles != 0 || header.len != 0 || payload != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        if header.protocol != endpoint.protocol() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let message = axon_object::endpoint::Message::new(header, &[])?;
        axon_object::endpoint::Endpoint::submit(&endpoint, badge, message).map(|_| ())
    }
    fn slot_intercept(
        &mut self,
        slot: Handle,
        interceptor: Handle,
        position: u64,
    ) -> Result<u64, Status> {
        use axon_abi::Rights;
        use axon_object::slot::Slot;
        let now = (self.clock)();
        let slot = self
            .table
            .lookup_object::<Slot<A>>(slot, now, Rights::MANAGE)?;
        let ep = self
            .table
            .lookup_object::<axon_object::endpoint::Endpoint<A>>(
                interceptor,
                now,
                Rights::WRITE | Rights::DUP,
            )?;
        Slot::intercept(
            &slot,
            self.owner,
            ep,
            usize::try_from(position).map_err(|_| Status::INVALID_ARGS)?,
        )
    }
    fn obj_koid(&mut self, object: Handle) -> Result<u64, Status> {
        let info =
            self.table
                .obj_info(object, axon_abi::ObjInfoTopic::Basic as u32, (self.clock)())?;
        Ok(info.koid.as_raw())
    }
    fn slot_protocol(&mut self, slot: Handle) -> Result<u64, Status> {
        let slot = self.table.lookup_object::<axon_object::slot::Slot<A>>(
            slot,
            (self.clock)(),
            axon_abi::Rights::INSPECT,
        )?;
        Ok(slot.protocol_id())
    }
    fn slot_quiesce(&mut self, slot: Handle, pause: u64) -> Result<(), Status> {
        if pause > 1 {
            return Err(Status::INVALID_ARGS);
        }
        self.table
            .lookup_object::<axon_object::slot::Slot<A>>(
                slot,
                (self.clock)(),
                axon_abi::Rights::MANAGE,
            )?
            .quiesce(pause == 1)
    }
    fn slot_unbind(&mut self, slot: Handle) -> Result<(), Status> {
        self.table
            .lookup_object::<axon_object::slot::Slot<A>>(
                slot,
                (self.clock)(),
                axon_abi::Rights::MANAGE,
            )?
            .unbind()
    }
    fn slot_detach(&mut self, slot: Handle, id: u64) -> Result<(), Status> {
        self.table
            .lookup_object::<axon_object::slot::Slot<A>>(
                slot,
                (self.clock)(),
                axon_abi::Rights::MANAGE,
            )?
            .detach(id)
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
    fn slot_create(&mut self, scope: Handle, key: u64, protocol_id: u64) -> Result<Handle, Status> {
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<axon_object::scope_object::ScopeObject<A>>(
                scope,
                now,
                axon_abi::Rights::MANAGE,
            )?;
        controller.with_scope(|owner| {
            axon_object::slot::Slot::new_with(owner, key, protocol_id, |s| {
                self.publish(owner, s.clone(), now)
            })
        })
    }
    fn slot_rebind_batch(&mut self, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn slot_rebind(&mut self, slot: Handle, provider: Handle) -> Result<(), Status> {
        use axon_abi::Rights;
        let now = (self.clock)();
        let slot =
            self.table
                .lookup_object::<axon_object::slot::Slot<A>>(slot, now, Rights::MANAGE)?;
        let ep = self
            .table
            .lookup_object::<axon_object::endpoint::Endpoint<A>>(
                provider,
                now,
                Rights::WRITE | Rights::DUP,
            )?;
        axon_object::slot::Slot::rebind(&slot, self.owner, ep).map(|_| ())
    }
    fn endpoint_create(&mut self, scope: Handle, protocol_id: u64) -> Result<Handle, Status> {
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<axon_object::scope_object::ScopeObject<A>>(
                scope,
                now,
                axon_abi::Rights::MANAGE,
            )?;
        controller.with_scope(|owner| {
            axon_object::endpoint::Endpoint::with_protocol(
                owner,
                u32::try_from(protocol_id).map_err(|_| Status::INVALID_ARGS)?,
                |object| self.publish(owner, object.clone(), now),
            )
        })
    }
    fn vmo_create(&mut self, _: Handle, _: u64) -> Result<Handle, Status> {
        // The native adapter supplies its owned-RAM frame source.
        Err(Status::BAD_STATE)
    }
    fn virtio_claim(&mut self, _: Handle, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn virtio_read(&mut self, _: Handle, _: u64) -> Result<u32, Status> {
        Err(Status::BAD_STATE)
    }
    fn virtio_write(&mut self, _: Handle, _: u64, _: u32) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn virtio_queue_bind(&mut self, _: Handle, _: Handle, _: Handle, _: u32) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn dma_queue_create_in(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
    ) -> Result<(Handle, Handle, u64), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_create_contiguous(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_pin(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<(Handle, u64), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_unpin(&mut self, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_clone(&mut self, _: Handle, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn pager_create(&mut self, _: Handle) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_create_paged(&mut self, _: Handle, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_create_shared_paged(&mut self, _: Handle, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_pager_write_view(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_writeback_begin(&mut self, _: Handle, _: u64, _: u64) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_writeback_end(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_pager_view(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_prefetch(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_fail(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_supply(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_map(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_unmap(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_protect(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_read(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        // Requires the native user-memory and frame-source adapters.
        Err(Status::BAD_STATE)
    }
    fn vmo_write(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn scope_dispose(&mut self, _: Handle, _: Instant) -> Result<(), Status> {
        // Completion requires a running-thread wait adapter.
        Err(Status::BAD_STATE)
    }
    fn scope_set_disposer(&mut self, scope: Handle, notification: Handle) -> Result<(), Status> {
        ScopeCalls::new(self.table, (self.clock)()).set_disposer(scope, notification)
    }
    fn scope_dispose_ack(&mut self, scope: Handle) -> Result<(), Status> {
        ScopeCalls::new(self.table, (self.clock)()).dispose_ack(scope)
    }
    fn scope_info(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn scope_create(
        &mut self,
        parent: Handle,
        kernel_bytes: u64,
        objects: u64,
        handles: u64,
        phys_pages: u64,
    ) -> Result<Handle, Status> {
        ScopeCalls::new(self.table, (self.clock)()).create(
            self.owner,
            parent,
            Quota {
                kernel_bytes,
                objects,
                handles,
                phys_pages,
            },
        )
    }
    fn dma_resource_restrict(&mut self, resource: Handle) -> Result<Handle, Status> {
        let now = (self.clock)();
        let authority = self.table.lookup(resource, now, axon_abi::Rights::MANAGE)?;
        let object = (authority.object().as_ref() as &dyn core::any::Any)
            .downcast_ref::<axon_object::resource::DmaResource<A>>()
            .ok_or(Status::BAD_HANDLE)?;
        let restricted = object.restrict(self.owner, &authority, now)?;
        self.publish(self.owner, restricted, now)
    }
    fn dma_queue_grant(&mut self, resource: Handle, pages: u64) -> Result<Handle, Status> {
        use axon_abi::Rights;
        let now = (self.clock)();
        let authority = self.table.lookup(resource, now, Rights::MANAGE)?;
        let object = (authority.object().as_ref() as &dyn core::any::Any)
            .downcast_ref::<axon_object::resource::DmaResource<A>>()
            .ok_or(Status::BAD_HANDLE)?;
        let grant = object.queue_grant(self.owner, &authority, now, pages)?;
        self.publish_with_rights(self.owner, grant, now, Rights::MANAGE)
    }
    fn irq_create(&mut self, resource: Handle, number: u64) -> Result<Handle, Status> {
        let now = (self.clock)();
        self.create_irq(self.owner, resource, number, now, axon_abi::Rights::ALL)
    }
    fn irq_create_in(
        &mut self,
        scope: Handle,
        resource: Handle,
        number: u64,
    ) -> Result<Handle, Status> {
        use axon_abi::Rights;
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<axon_object::scope_object::ScopeObject<A>>(
                scope,
                now,
                Rights::MANAGE,
            )?;
        controller.with_scope(|owner| {
            self.create_irq(
                owner,
                resource,
                number,
                now,
                Rights::MANAGE | Rights::SIGNAL | Rights::DUP | Rights::TRANSFER,
            )
        })
    }
    fn irq_bind(&mut self, irq: Handle, port: Handle, key: u64) -> Result<(), Status> {
        let now = (self.clock)();
        let irq = self.table.lookup_object::<axon_object::irq::Irq<A>>(
            irq,
            now,
            axon_abi::Rights::MANAGE,
        )?;
        let port = self.table.lookup_object::<axon_object::port::Port<A>>(
            port,
            now,
            axon_abi::Rights::WRITE,
        )?;
        axon_object::irq::Irq::bind(&irq, self.owner, &port, key)
    }
    fn irq_ack(&mut self, irq: Handle) -> Result<(), Status> {
        let now = (self.clock)();
        let irq = self.table.lookup_object::<axon_object::irq::Irq<A>>(
            irq,
            now,
            axon_abi::Rights::SIGNAL,
        )?;
        irq.ack()
    }
    fn proc_bind_exception_port(&mut self, _: Handle, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_resume_exception(&mut self, _: Handle, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn proc_start(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: Handle,
    ) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn proc_create(
        &mut self,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<(Handle, Handle, Handle), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_create(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_start(&mut self, _: Handle, _: u64, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_read_state(&mut self, _: Handle, _: u32, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_write_state(&mut self, _: Handle, _: u32, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn sched_configure(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_kick(&mut self, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_exit(&mut self) -> Result<(), Status> {
        // Only a running-thread adapter may acknowledge an exit request.
        Err(Status::BAD_STATE)
    }
    fn ipc_buffer(&mut self) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn debuglog_read(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn debuglog_write(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn clock_get(&mut self) -> Result<Instant, Status> {
        Ok((self.clock)())
    }
    fn handle_close(&mut self, handle: Handle) -> Result<(), Status> {
        // Cleanup does not need rights or a fresh clock sample. Expired entries
        // remain closable, but stale generation/check bits still fail.
        self.table.close(handle)
    }
    fn handle_dup(&mut self, handle: Handle) -> Result<Handle, Status> {
        self.table.duplicate(self.owner, handle, (self.clock)())
    }
    fn handle_restrict(&mut self, handle: Handle, rights: u32) -> Result<Handle, Status> {
        use axon_abi::Rights;
        use axon_object::capability::{CapNode, Grant};
        let rights = Rights::from_bits(rights).ok_or(Status::INVALID_ARGS)?;
        let now = (self.clock)();
        let parent = self.table.lookup(handle, now, Rights::DUP)?;
        let grant = Grant {
            rights,
            ..parent.grant()
        };
        let child = CapNode::derive(&parent, self.owner, grant, now)?;
        self.table.insert_cap(self.owner, &child, now)
    }
    fn handle_revoke(&mut self, handle: Handle) -> Result<(), Status> {
        self.table.revoke(handle, (self.clock)()).map(|_| ())
    }
}
