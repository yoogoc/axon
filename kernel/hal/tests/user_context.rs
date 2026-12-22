use axon_hal::{
    arm_user_context::{Error, Kind, NZCV, State, Trap, USER_END},
    trap::ExceptionClass,
};

#[test]
fn initial_user_state_exposes_only_the_two_explicit_bootstrap_arguments() {
    let state = State::new(0x1000, 0x3000, 0x1234, 0x5678);
    assert_eq!(&state.x[..2], &[0x1234, 0x5678]);
    assert!(state.x[2..].iter().all(|value| *value == 0));
    assert_eq!((state.flags, state.tpidr, state.tpidrro), (0, 0, 0));
    assert_eq!(state.validate(), Ok(()));
}

#[test]
fn entry_validation_rejects_kernel_null_tagged_and_unaligned_addresses_without_mutation() {
    for pc in [0, 4092, 4097, USER_END, 0xffff_ffff_8000_0000, u64::MAX] {
        let state = State::new(pc, 0x3000, 1, 2);
        let before = state;
        assert_eq!(state.validate(), Err(Error::InvalidPc));
        assert_eq!(state, before);
    }
    for sp in [
        0,
        4080,
        4097,
        USER_END + 16,
        0xffff_ffff_8000_0000,
        u64::MAX,
    ] {
        assert_eq!(
            State::new(0x1000, sp, 0, 0).validate(),
            Err(Error::InvalidStack)
        );
    }
    for (pc, sp) in [(4096, 4096), (USER_END - 4, USER_END)] {
        assert_eq!(State::new(pc, sp, 0, 0).validate(), Ok(()));
    }
}

#[test]
fn user_flags_cannot_select_a_privileged_mode_or_disable_interrupts() {
    for pan in [false, true] {
        for flags in (0..64).map(|bit| 1u64 << bit).chain([u64::MAX, 0, NZCV]) {
            let mut state = State::new(0x1000, 0x2000, 0, 0);
            state.flags = flags;
            let pstate = state.return_pstate(pan);
            assert_eq!(pstate & 0x1f, 0, "EL0t only");
            assert_eq!(pstate & 0x3c0, 0, "user cannot mask interrupts");
            assert_eq!(pstate & (1 << 23), 0, "UAO stays clear");
            assert_eq!(pstate & (1 << 22) != 0, pan, "PAN belongs to kernel policy");
            assert_eq!(pstate & NZCV, flags & NZCV);
            assert_eq!(pstate & !(NZCV | (1 << 22)), 0);
        }
    }
}

#[test]
fn only_aarch64_el0_exits_are_captured_and_unrelated_syndrome_registers_are_hidden() {
    let old_far = 0xffff_ffff_8000_1234;
    for vector in (0..8).chain(12..16) {
        assert_eq!(Trap::from_el0(vector, 0, 0x25 << 26, old_far), None);
    }
    for pstate in [4, 5, 0x10, 0x15, u64::MAX] {
        assert_eq!(Trap::from_el0(8, pstate, 0, 0), None);
    }
    let svc = Trap::from_el0(8, 0, 0x15 << 26, old_far).unwrap();
    assert_eq!(svc.kind, Kind::Synchronous(ExceptionClass::SystemCall));
    assert_eq!(svc.address, 0);
    for class in [0x20, 0x24] {
        assert_eq!(
            Trap::from_el0(8, 0, class << 26, 0x1234).unwrap().address,
            0x1234
        );
    }
    for (vector, kind) in [(9, Kind::Irq), (10, Kind::Fiq)] {
        assert_eq!(
            Trap::from_el0(vector, NZCV, u64::MAX, old_far),
            Some(Trap {
                kind,
                syndrome: 0,
                address: 0
            })
        );
    }
    assert_eq!(
        Trap::from_el0(11, 0, 0x2f << 26, old_far),
        Some(Trap {
            kind: Kind::SError,
            syndrome: 0x2f << 26,
            address: 0
        })
    );
}

#[test]
fn native_syscall_view_preserves_every_non_result_register_and_the_continuation() {
    use axon_hal::user::SyscallContext;
    let mut state = State::new(0x1004, 0x2000, 0, 0);
    state.x = core::array::from_fn(|i| u64::MAX - i as u64);
    state.flags = NZCV;
    state.tpidr = 0x1234;
    state.tpidrro = 0x5678;
    let mut expected = state;
    let event = Trap::from_el0(8, 0, (0x15 << 26) | (1 << 25), 0).unwrap();
    let mut call = state.native_syscall(event).unwrap();
    assert_eq!(call.number(), expected.x[8]);
    assert_eq!(call.arguments(), expected.x[..8]);
    let results = core::array::from_fn(|i| 0xabc0 + i as u64);
    call.complete(results);
    expected.x[..8].copy_from_slice(&results);
    assert_eq!(state, expected);
}

#[test]
fn malformed_svc_and_fault_events_cannot_enter_the_native_dispatcher() {
    let mut state = State::new(0x1004, 0x2000, 1, 2);
    let before = state;
    let svc = (0x15 << 26) | (1 << 25);
    for (vector, syndrome) in [
        (8, 0x15 << 26),
        (8, svc | (1 << 16)),
        (8, svc | (1 << 32)),
        (8, (0x24 << 26) | (1 << 25)),
        (9, svc),
        (10, svc),
        (11, svc),
    ] {
        let event = Trap::from_el0(vector, 0, syndrome, 0).unwrap();
        assert!(state.native_syscall(event).is_none());
        assert_eq!(state, before);
    }
}

#[test]
fn svc_immediate_never_selects_the_call_number() {
    use axon_hal::user::SyscallContext;
    let mut state = State::new(0x1004, 0x2000, 1, 2);
    state.x[8] = (1 << 32) | 123;
    for immediate in 0..=u16::MAX {
        let event =
            Trap::from_el0(8, 0, (0x15 << 26) | (1 << 25) | u64::from(immediate), 0).unwrap();
        assert_eq!(
            state.native_syscall(event).unwrap().number(),
            (1 << 32) | 123
        );
    }
}

#[test]
fn only_supported_lower_el_memory_faults_reach_vmar() {
    use axon_hal::user::{MemoryAccess, UserEvent};
    for ec in [0x20u64, 0x21, 0x24, 0x25] {
        for fsc in 0..64 {
            for write in [0, 1 << 6] {
                let syndrome = (ec << 26) | (1 << 25) | fsc | write;
                let event = Trap::from_el0(8, 0, syndrome, 0x1234).unwrap();
                let expected = if matches!(ec, 0x20 | 0x24) && (4..16).contains(&fsc) {
                    let access = if ec == 0x20 {
                        MemoryAccess::Execute
                    } else if write != 0 {
                        MemoryAccess::Write
                    } else {
                        MemoryAccess::Read
                    };
                    UserEvent::PageFault {
                        address: 0x1234,
                        access,
                    }
                } else {
                    UserEvent::Exception
                };
                assert_eq!(event.event(), expected);
                for invalid in [1 << 7, 1 << 10, 1 << 32] {
                    let invalid = Trap {
                        syndrome: syndrome | invalid,
                        ..event
                    };
                    assert_eq!(invalid.event(), UserEvent::Exception);
                }
                assert_eq!(
                    Trap {
                        syndrome: syndrome & !(1 << 25),
                        ..event
                    }
                    .event(),
                    UserEvent::Exception
                );
            }
        }
    }
    for vector in [9, 10, 11] {
        let event = Trap::from_el0(vector, 0, u64::MAX, u64::MAX).unwrap();
        assert_eq!(
            event.event(),
            if vector == 9 {
                UserEvent::Irq
            } else {
                UserEvent::Fatal
            }
        );
    }
}

#[test]
fn exception_reports_preserve_fault_pc_and_syndrome_but_hide_invalid_far() {
    use axon_hal::user::UserExceptionKind as ReportKind;
    let state = State::new(0x1234, 0x4000, 0, 0);
    for (esr, kind, address) in [
        (0, ReportKind::UndefinedInstruction, 0),
        ((0x24 << 26) | 4, ReportKind::ReadFault, 0x5555),
        ((0x24 << 26) | 4 | (1 << 6), ReportKind::WriteFault, 0x5555),
        ((0x20 << 26) | 4, ReportKind::ExecuteFault, 0x5555),
        ((0x24 << 26) | 0x21, ReportKind::Alignment, 0x5555),
        (0x22 << 26, ReportKind::Alignment, 0),
        (0x26 << 26, ReportKind::Alignment, 0),
        (0x3c << 26, ReportKind::Breakpoint, 0),
        ((0x24 << 26) | 0x10 | (1 << 10), ReportKind::ReadFault, 0),
        (0x3f << 26, ReportKind::Other, 0),
    ] {
        let trap = Trap::from_el0(8, 0, esr, 0x5555).unwrap();
        let report = state.exception_info(trap).unwrap();
        assert_eq!(
            (report.kind, report.syndrome, report.address, report.pc),
            (kind, esr, address, 0x1234)
        );
    }
    for (vector, esr) in [(8, (0x15 << 26) | (1 << 25)), (9, 0), (10, 0), (11, 0)] {
        assert!(
            state
                .exception_info(Trap::from_el0(vector, 0, esr, 0x5555).unwrap())
                .is_none()
        );
    }
}

#[test]
fn register_ipc_preserves_payload_over_native_number_register() {
    use axon_abi::ipc::{REGISTER_SVC, REGISTER_TAG, RegisterMessage};
    let mut state = State::new(0x1004, 0x2000, 1, 2);
    let trap = Trap::from_el0(8, 0, (0x15 << 26) | (1 << 25) | u64::from(REGISTER_SVC), 0).unwrap();
    assert!(state.register_ipc(trap).is_none());
    state.x[16] = REGISTER_TAG;
    state.x[8] = u64::MAX;
    state.x[12] = 30;
    let frame = state.register_ipc(trap).unwrap();
    assert_eq!(frame.words[6], u64::MAX);
    assert_eq!(frame.number, 30);
    let msg = RegisterMessage::new(
        axon_abi::MsgHeader {
            len: 64,
            ..Default::default()
        },
        &[0xab; 64],
    )
    .unwrap();
    state.finish_register_ipc(Ok(msg));
    assert_eq!(state.x[2..10], msg.words);
    state.finish_register_ipc(Err(axon_abi::Status::CANCELED));
    assert_eq!(state.x[1..12], [0; 11]);
    assert_eq!(state.x[16], REGISTER_TAG);
}
