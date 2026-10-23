use alloc::{vec, vec::Vec};
use axon_hal::{
    Arch, Cpu,
    interrupt::{IpiKind, IpiTarget, IrqController, IrqNum},
    sync::{Once, SpinLock},
};
use core::sync::atomic::{AtomicUsize, Ordering};

type IrqChip = <Cpu as Arch>::IrqChip;

type Handler = fn();
static HANDLERS: SpinLock<Vec<Option<Handler>>> = SpinLock::new(Vec::new());
static CHIP: Once<IrqChip> = Once::new();
static SGI_COUNT: AtomicUsize = AtomicUsize::new(0);
static IRQ_DEPTH: AtomicUsize = AtomicUsize::new(0);

pub fn in_handler() -> bool {
    IRQ_DEPTH.load(Ordering::Relaxed) != 0
}

pub fn init(boot: &<Cpu as Arch>::BootInfo) {
    let chip = IrqChip::initialize(boot);
    *HANDLERS.lock() = vec![None; chip.irq_count() as usize];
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
    IRQ_DEPTH.fetch_add(1, Ordering::Relaxed);
    let chip = chip();
    while let Some(irq) = chip.ack() {
        let handler = HANDLERS.lock().get(irq.0 as usize).copied().flatten();
        if let Some(handler) = handler {
            handler();
        } else {
            chip.disable(irq).expect("unsupported interrupt");
            log::warn!("masked unhandled IRQ {}", irq.0);
        }
        chip.eoi(irq);
    }
    IRQ_DEPTH.fetch_sub(1, Ordering::Relaxed);
}
fn sgi_probe() {
    SGI_COUNT.fetch_add(1, Ordering::Relaxed);
}
pub fn self_test() {
    SGI_COUNT.store(0, Ordering::Relaxed);
    let chip = chip();
    let irq = chip.ipi_irq(IpiKind::Reschedule);
    register(irq, sgi_probe).unwrap();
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
    HANDLERS.lock()[irq.0 as usize] = None;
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
