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
        let before = state.clone();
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
