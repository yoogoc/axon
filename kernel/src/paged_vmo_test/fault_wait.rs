use super::*;
use axon_hal::sync::SpinLock;
use axon_vm::vmar::FaultArm;
type Result<T = ()> = core::result::Result<T, &'static str>;
static OUTCOME: SpinLock<Option<core::result::Result<(), Status>>> = SpinLock::new(None);
fn case(mode: u8) -> Result {
    *OUTCOME.lock() = None;
    let scope = owner();
    let mapped = owner();
    let space = root(&scope);
    let port = Port::new(&scope, 1).map_err(|_| "fault wait Port")?;
    let vmo =
        Vmo::paged(&scope, 8192, RamFrames, port.clone(), 17).map_err(|_| "fault wait VMO")?;
    let map = space
        .map(&mapped, &vmo, request(0), no_entropy)
        .map_err(|_| "fault wait mapping")?;
    let address = map.range.start + 4096;
    if space.fault(address, FaultAccess::Write) != Err(Status::SHOULD_WAIT) {
        return Err("fault did not request pager");
    }
    let parent = crate::sched::current().0;
    let target = scope
        .allocate_arc(ThreadWake(parent))
        .map_err(|_| "fault wait target")?;
    let FaultArm::Pending(wait) = space
        .arm_fault(&scope, address, FaultAccess::Write, target.clone())
        .map_err(|_| "fault arm")?
    else {
        return Err("fault unexpectedly ready");
    };
    let service_space = space.clone();
    let service_vmo = vmo.clone();
    let service_port = port.clone();
    let control = mapped.control();
    let worker = crate::sched::spawn("fault-wait-service", 20, move || {
        let result = (|| {
            match mode {
                0 => {
                    let packet = service_port.try_recv()?;
                    if packet.data[1] != 4096 {
                        return Err(Status::BAD_STATE);
                    }
                    service_vmo.supply_page(4096, packet.data[3], &[0x5a; 4096])?;
                }
                1 => service_space.unmap(address, 4096)?,
                2 => service_space.protect(address, 4096, MapFlags::USER_RO)?,
                3 => service_space.destroy(),
                _ => control.begin_dispose(),
            }
            Ok(())
        })();
        *OUTCOME.lock() = Some(result);
        if result.is_err() {
            crate::sched::wake(parent);
        }
    });
    // Masking local IRQs cannot exclude a remote wake between check and block.
    loop {
        let token = crate::sched::prepare_wait();
        if wait.notified() || OUTCOME.lock().is_some() {
            break;
        }
        token.block();
    }
    // The VM callback wakes us inside the operation, before result publication
    // and before the worker releases its references. Join independently.
    while crate::sched::is_alive(worker) {
        crate::sched::sleep(Duration::from_millis(1));
    }
    if OUTCOME.lock().take() != Some(Ok(())) {
        return Err("fault wait service failed");
    }
    if !wait.notified() {
        return Err("fault wait notification missing");
    }
    drop(wait);
    if mode == 0 {
        space
            .fault(address, FaultAccess::Write)
            .map_err(|_| "supplied fault retry")?;
        let mut bytes = [0; 8];
        vmo.commit_page(4096)
            .map_err(|_| "supplied fault page")?
            .read(0, &mut bytes)
            .map_err(|_| "supplied fault read")?;
        if bytes != [0x5a; 8] {
            return Err("pager bytes");
        }
    } else if space.fault(address, FaultAccess::Write).is_ok() {
        return Err("revoked fault remained writable");
    }
    drop((target, space, vmo, port));
    mapped.begin_dispose();
    mapped
        .try_finish_dispose()
        .map_err(|_| "fault mapping Scope retained")?;
    scope.begin_dispose();
    scope
        .try_finish_dispose()
        .map_err(|_| "fault caller Scope retained")?;
    if mapped.info().quota.used != Quota::ZERO || scope.info().quota.used != Quota::ZERO {
        return Err("fault wait quota retained");
    }
    Ok(())
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let result = (0..5).try_for_each(case);
    assert_eq!(result, Ok(()));
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
