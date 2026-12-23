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
    port: ScopedWeak<Port<A>, A>,
    key: u64,
    active: AtomicBool,
}

impl<A: BlockAllocator + Send + Sync + 'static> EffectTarget for Binding<A> {
    fn undo(&self) {
        self.active.store(false, Ordering::Release);
    }
}

pub struct Irq<A: BlockAllocator> {
    header: ObjectHeader<A>,
    number: u32,
    binding: SpinLock<Option<(ScopedArc<Binding<A>, A>, EffectRegistration<A>)>>,
}

impl<A: BlockAllocator + Send + Sync + 'static> Irq<A> {
    pub fn new(owner: &Scope<A>, number: u32) -> Result<ScopedArc<Self, A>, Status> {
        owner.create_object(ObjKind::Irq, |header| {
            Ok(Self {
                header,
                number,
                binding: SpinLock::new(None),
            })
        })
    }

    pub fn bind(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        port: &ScopedArc<Port<A>, A>,
        key: u64,
    ) -> Result<(), Status> {
        let binding = owner.allocate_arc(Binding {
            port: alloc::sync::Arc::downgrade(port),
            key,
            active: AtomicBool::new(true),
        })?;
        let effect = owner.register_effect(EffectEntry::IrqBind(binding.clone()))?;
        let mut state = this.binding.lock();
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
    fn on_scope_dispose(&self) {
        let _ = self.binding.lock().take();
    }
}
