use alloc::{vec, vec::Vec};
use axon_hal::slab::SlabAllocator;
use axon_hal::{
    Arch, Cpu,
    interrupt::{IpiKind, IpiTarget, IrqController, IrqNum},
    sync::{Once, SpinLock},
};
use axon_object::{
    KernelObject,
    scope::{ScopedArc, ScopedWeak},
};
use core::sync::atomic::{AtomicUsize, Ordering};

type IrqChip = <Cpu as Arch>::IrqChip;

type Handler = fn();
static HANDLERS: SpinLock<Vec<Option<Handler>>> = SpinLock::new(Vec::new());
static CHIP: Once<IrqChip> = Once::new();
static SGI_COUNT: AtomicUsize = AtomicUsize::new(0);
static IRQ_DEPTH: [AtomicUsize; axon_hal::devices::MAX_CPUS] =
    [const { AtomicUsize::new(0) }; axon_hal::devices::MAX_CPUS];
type UserIrq = ScopedWeak<axon_object::irq::Irq<SlabAllocator>, SlabAllocator>;
static USER_IRQS: SpinLock<Vec<Option<UserIrq>>> = SpinLock::new(Vec::new());

pub fn in_handler() -> bool {
    IRQ_DEPTH[axon_hal::diagnostics::cpu_id() as usize].load(Ordering::Relaxed) != 0
}

pub fn init(boot: &<Cpu as Arch>::BootInfo) {
    let chip = IrqChip::initialize(boot);
    *HANDLERS.lock() = vec![None; chip.irq_count() as usize];
    *USER_IRQS.lock() = vec![None; chip.irq_count() as usize];
    log::info!(
        "GICv3: {} interrupt IDs, CPU interface enabled",
        chip.irq_count()
    );
    CHIP.set(chip)
        .unwrap_or_else(|_| panic!("IRQ chip already initialized"));
}
pub fn chip() -> IrqChip {
    *CHIP.get().expect("IRQ chip not initialized")
}
/// Returns the IRQ chip if initialized; `None` during early boot.
pub fn try_chip() -> Option<IrqChip> {
    CHIP.get().copied()
}
pub fn register(irq: IrqNum, handler: Handler) -> Result<(), &'static str> {
    let mut handlers = HANDLERS.lock();
    let slot = handlers.get_mut(irq.0 as usize).ok_or("IRQ out of range")?;
    if slot.is_some() {
        return Err("IRQ handler already registered");
    }
    *slot = Some(handler);
    Ok(())
}
pub fn dispatch() {
    IRQ_DEPTH[axon_hal::diagnostics::cpu_id() as usize].fetch_add(1, Ordering::Relaxed);
    let chip = chip();
    while let Some(irq) = chip.ack() {
        let handler = HANDLERS.lock().get(irq.0 as usize).copied().flatten();
        if let Some(handler) = handler {
            handler();
        } else {
            let user = {
                let table = USER_IRQS.lock();
                chip.disable(irq)
                    .expect("mask user IRQ until acknowledgement");
                table
                    .get(irq.0 as usize)
                    .and_then(|entry| entry.as_ref().and_then(ScopedWeak::upgrade))
            };
            if let Some(user) = user {
                let _ = user.trigger();
            } else {
                log::warn!(target: "kernel.logd", "masked unhandled IRQ {}", irq.0);
            }
        }
        chip.eoi(irq);
    }
    IRQ_DEPTH[axon_hal::diagnostics::cpu_id() as usize].fetch_sub(1, Ordering::Relaxed);
}

pub fn register_user(
    object: &ScopedArc<axon_object::irq::Irq<SlabAllocator>, SlabAllocator>,
) -> Result<(), &'static str> {
    let mut table = USER_IRQS.lock();
    let slot = table
        .get_mut(object.number() as usize)
        .ok_or("IRQ out of range")?;
    if slot.is_some() {
        return Err("IRQ already registered");
    }
    object
        .set_unregister(unregister_user)
        .map_err(|_| "IRQ retired")?;
    *slot = Some(alloc::sync::Arc::downgrade(object));
    Ok(())
}

fn unregister_user(object: &axon_object::irq::Irq<SlabAllocator>) {
    let mut table = USER_IRQS.lock();
    let slot = &mut table[object.number() as usize];
    if slot
        .as_ref()
        .is_some_and(|entry| core::ptr::eq(entry.as_ptr(), object))
    {
        chip()
            .disable(IrqNum(object.number()))
            .expect("mask retired IRQ");
        let retired = slot.take();
        drop(table);
        drop(retired);
    }
}

pub fn enable_user(object: &axon_object::irq::Irq<SlabAllocator>) -> Result<(), &'static str> {
    let table = USER_IRQS.lock();
    let entry = table
        .get(object.number() as usize)
        .and_then(Option::as_ref)
        .ok_or("IRQ not registered")?;
    if !core::ptr::eq(entry.as_ptr(), object) || object.base().scope_closed() {
        return Err("IRQ retired");
    }
    chip()
        .enable(IrqNum(object.number()))
        .map_err(|_| "IRQ enable failed")
}
fn sgi_probe() {
    SGI_COUNT.fetch_add(1, Ordering::Relaxed);
}
/// Register IPI handlers for SMP and enable the corresponding SGIs on the BSP.
/// Must be called before secondary CPUs are booted so handlers exist when APs
/// open their interrupts.
pub fn register_ipi_handlers() {
    let chip = chip();

    // SGI 0 — Reschedule: set the reschedule flag on this CPU.
    let resched_irq = chip.ipi_irq(IpiKind::Reschedule);
    register(resched_irq, || {
        crate::sched::request_reschedule();
    })
    .expect("register Reschedule IPI");
    chip.enable(resched_irq).expect("enable Reschedule SGI");

    // SGI 1 — TLB shootdown: placeholder until full TLB shootdown protocol.
    let tlb_irq = chip.ipi_irq(IpiKind::TlbShootdown);
    register(tlb_irq, || {
        // The shootdown protocol will be implemented alongside per-CPU VMAR
        // tracking. For now the interrupt is acknowledged and EOI'd by dispatch.
    })
    .expect("register TlbShootdown IPI");
    chip.enable(tlb_irq).expect("enable TlbShootdown SGI");

    // SGI 2 — Stop: halt this CPU permanently.
    let stop_irq = chip.ipi_irq(IpiKind::Stop);
    register(stop_irq, || {
        axon_hal::halt();
    })
    .expect("register Stop IPI");
    chip.enable(stop_irq).expect("enable Stop SGI");
}

pub fn self_test() {
    SGI_COUNT.store(0, Ordering::Relaxed);
    let chip = chip();
    let irq = chip.ipi_irq(IpiKind::Reschedule);
    // Save any existing handler (e.g. the IPI reschedule handler) and install
    // the probe handler for the duration of the test.
    let saved = {
        let mut handlers = HANDLERS.lock();
        let slot = &mut handlers[irq.0 as usize];
        let prev = slot.take();
        *slot = Some(sgi_probe);
        prev
    };
    chip.enable(irq).unwrap();
    axon_hal::sync::enable_interrupts();
    chip.send_ipi(IpiTarget::ThisCpu, IpiKind::Reschedule)
        .unwrap();
    wait_sgi(1);
    chip.disable(irq).unwrap();
    chip.send_ipi(IpiTarget::ThisCpu, IpiKind::Reschedule)
        .unwrap();
    for _ in 0..10_000 {
        core::hint::spin_loop();
    }
    assert_eq!(SGI_COUNT.load(Ordering::Relaxed), 1);
    chip.enable(irq).unwrap();
    wait_sgi(2);
    chip.disable(irq).unwrap();
    // Restore the previous handler (or clear the slot if there was none).
    HANDLERS.lock()[irq.0 as usize] = saved;
    if saved.is_some() {
        chip.enable(irq).unwrap();
    }
    crate::kprintln!("GIC PASS: SGI dispatch, masking, pending delivery and EOI");
}
fn wait_sgi(count: usize) {
    for _ in 0..10_000_000 {
        if SGI_COUNT.load(Ordering::Relaxed) == count {
            return;
        }
        core::hint::spin_loop();
    }
    panic!("SGI delivery timed out");
}
