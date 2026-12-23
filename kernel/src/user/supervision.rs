use super::{Runner, State, ThreadWake};
use axon_abi::{ExceptionKind, Status};
use axon_hal::user::{UserException, UserExceptionKind};
use axon_process::ExceptionArm;

/// Called with IRQs masked and the user root stopped. A kick does not authorize
/// recovery: only resume_exception's matching delivered sequence does that.
pub(super) fn handle(
    runner: &mut Runner,
    state: &mut State,
    info: UserException,
) -> Result<(), Status> {
    let kind = match info.kind {
        UserExceptionKind::UndefinedInstruction => ExceptionKind::UndefinedInstruction,
        UserExceptionKind::ReadFault => ExceptionKind::ReadFault,
        UserExceptionKind::WriteFault => ExceptionKind::WriteFault,
        UserExceptionKind::ExecuteFault => ExceptionKind::ExecuteFault,
        UserExceptionKind::Alignment => ExceptionKind::Alignment,
        UserExceptionKind::Breakpoint => ExceptionKind::Breakpoint,
        UserExceptionKind::Other => ExceptionKind::Other,
    };
    runner.raise_exception(*state, kind, info.syndrome, info.address, info.pc)?;
    // The exception Port alone receives the syndrome, address and registers.
    log::warn!(target: "kernel.logd", "supervised EL0 exception: {kind:?}");
    loop {
        let binding = runner
            .process()
            .exception_binding()?
            .ok_or(Status::PEER_CLOSED)?;
        loop {
            if runner.stopping() {
                return Err(Status::CANCELED);
            }
            if binding.revoked() {
                break;
            }
            if binding.port_closed() {
                return Err(Status::PEER_CLOSED);
            }
            if runner.exception_resumed() {
                *state = runner.resume()?;
                return Ok(());
            }
            let delivered = match runner.publish_exception(&binding) {
                Ok(()) => true,
                Err(Status::SHOULD_WAIT) => false,
                Err(Status::CANCELED) if binding.revoked() => break,
                Err(error) => return Err(error),
            };
            // A Port reader can respond synchronously in the send notification.
            if runner.exception_resumed() {
                continue;
            }
            let arm = runner.process().with_scope(|owner| {
                let target = owner.allocate_arc(ThreadWake(crate::sched::current().0))?;
                binding.arm(owner, delivered, target)
            })?;
            if let ExceptionArm::Pending(wait) = arm {
                loop {
                    let token = crate::sched::prepare_wait();
                    if runner.stopping() || runner.exception_resumed() || wait.notified() {
                        break;
                    }
                    // Discard ordinary kick hints; this report remains suspended.
                    runner.take_kick();
                    token.block();
                }
                drop(wait);
            }
        }
        // Preserve register edits but retire the old supervisor's recovery ID.
        runner.retarget_exception()?;
    }
}
