use axon_hal::arm_fpsimd::{Owner, State};

#[test]
fn state_image_covers_all_vectors_controls_and_zero_startup() {
    assert_eq!(core::mem::size_of::<State>(), 528);
    assert_eq!(core::mem::align_of::<State>(), 16);
    assert_eq!(core::mem::offset_of!(State, fpcr), 512);
    assert_eq!(core::mem::offset_of!(State, fpsr), 516);
    assert_eq!(State::ZERO.q, [[0; 2]; 32]);
    assert_eq!((State::ZERO.fpcr, State::ZERO.fpsr), (0, 0));
}
#[test]
fn integer_threads_and_same_owner_returns_do_not_transfer_fp_state() {
    let mut owner = Owner::new();
    let mut transfers = Vec::new();
    owner.fault(1, |old, new| transfers.push((old, new)));
    assert!(owner.owns(1));
    assert!(!owner.owns(2)); // integer-only switch probes ownership, not fault()
    assert!(owner.owns(1)); // return to 1 still needs no load
    owner.fault(1, |old, new| transfers.push((old, new)));
    owner.fault(2, |old, new| transfers.push((old, new)));
    owner.fault(1, |old, new| transfers.push((old, new)));
    assert_eq!(transfers, [(None, 1), (Some(1), 2), (Some(2), 1)]);
}
#[test]
fn retirement_compares_full_generation_and_never_saves_a_dead_owner() {
    let mut owner = Owner::new();
    let old = (3, 1);
    let new = (3, 2);
    owner.fault(old, |_, _| {});
    owner.forget((4, 1));
    assert!(owner.owns(old));
    owner.forget(old);
    assert_eq!(owner.current(), None);
    owner.fault(new, |previous, next| {
        assert_eq!(previous, None);
        assert_eq!(next, new);
    });
    owner.forget(old);
    assert!(owner.owns(new));
}
