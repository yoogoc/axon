use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    port::Port,
    scope::{Scope, ScopedArc, ScopedWeak},
};
use axon_abi::{ObjKind, PacketKind, PortPacket, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, Ordering};

struct Binding<A: BlockAllocator> {
    irq: ScopedWeak<Irq<A>, A>,
    port: ScopedWeak<Port<A>, A>,
    key: u64,
    active: AtomicBool,
}

impl<A: BlockAllocator + Send + Sync + 'static> EffectTarget for Binding<A> {
    fn undo(&self) {
        let Some(irq) = self.irq.upgrade() else {
            return;
        };
        let retired = {
            let mut state = irq.binding.lock();
            self.active.store(false, Ordering::Release);
            state.take_if(|(current, _)| core::ptr::eq(current.as_ref(), self))
        };
        drop(retired);
    }
}

type RegisteredBinding<A> = (ScopedArc<Binding<A>, A>, EffectRegistration<A>);

pub struct Irq<A: BlockAllocator> {
    header: ObjectHeader<A>,
    number: u32,
    registration: SpinLock<Option<EffectRegistration<A>>>,
    unregister: SpinLock<Option<fn(&Self)>>,
    binding: SpinLock<Option<RegisteredBinding<A>>>,
}

impl<A: BlockAllocator + Send + Sync + 'static> Irq<A> {
    pub fn new(owner: &Scope<A>, number: u32) -> Result<ScopedArc<Self, A>, Status> {
        Self::new_with(owner, number, |irq| Ok(irq.clone()))
    }

    pub fn new_with<U>(
        owner: &Scope<A>,
        number: u32,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        owner.track_object_with(
            ObjKind::Irq,
            |header| {
                Ok(Self {
                    header,
                    number,
                    registration: SpinLock::new(None),
                    unregister: SpinLock::new(None),
                    binding: SpinLock::new(None),
                })
            },
            |irq, registration| {
                *irq.registration.lock() = Some(registration);
                publish(irq)
            },
        )
    }

    pub fn set_unregister(&self, callback: fn(&Self)) -> Result<(), Status> {
        let mut unregister = self.unregister.lock();
        if self.base().scope_closed() {
            return Err(Status::BAD_STATE);
        }
        if unregister.is_some() {
            return Err(Status::ALREADY_EXISTS);
        }
        *unregister = Some(callback);
        Ok(())
    }

    pub fn bind(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        port: &ScopedArc<Port<A>, A>,
        key: u64,
    ) -> Result<(), Status> {
        let binding = owner.allocate_arc(Binding {
            irq: alloc::sync::Arc::downgrade(this),
            port: alloc::sync::Arc::downgrade(port),
            key,
            active: AtomicBool::new(true),
        })?;
        let effect = owner.register_effect(EffectEntry::IrqBind(binding.clone()))?;
        let mut state = this.binding.lock();
        if this.base().scope_closed() || !binding.active.load(Ordering::Acquire) {
            return Err(Status::BAD_STATE);
        }
        if state.is_some() {
            return Err(Status::ALREADY_EXISTS);
        }
        *state = Some((binding, effect));
        Ok(())
    }

    pub fn ack(&self) -> Result<(), Status> {
        let state = self.binding.lock();
        let Some((binding, _)) = state.as_ref() else {
            return Err(Status::NOT_FOUND);
        };
        if binding.active.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(Status::PEER_CLOSED)
        }
    }

    pub fn trigger(&self) -> Result<(), Status> {
        let state = self.binding.lock();
        let Some((binding, _)) = state.as_ref() else {
            return Err(Status::NOT_FOUND);
        };
        if !binding.active.load(Ordering::Acquire) {
            return Err(Status::PEER_CLOSED);
        }
        let port = binding.port.upgrade().ok_or(Status::PEER_CLOSED)?;
        let packet = PortPacket {
            key: binding.key,
            kind: PacketKind::Irq,
            signals: 0,
            data: [u64::from(self.number), 0, 0, 0],
        };
        port.try_send(packet).map(|_| ())
    }

    pub fn number(&self) -> u32 {
        self.number
    }
}

impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Irq<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        crate::object::dispose_in_scope(self);
    }
    fn on_scope_dispose(&self) {
        let retired = self.binding.lock().take();
        drop(retired);
        let unregister = self.unregister.lock().take();
        if let Some(callback) = unregister {
            callback(self);
        }
    }
}
