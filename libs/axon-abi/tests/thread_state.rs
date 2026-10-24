use axon_abi::{
    Status,
    thread_state::{Arm64FpState, Arm64GeneralState, ThreadStateFlavor},
};

#[test]
fn native_flavors_and_general_image_layout_are_fixed_and_unaligned_safe() {
    assert_eq!(ThreadStateFlavor::General as u32, 1);
    assert_eq!(ThreadStateFlavor::FloatingPoint as u32, 2);
    for value in [0, 3, 1 << 16, u32::MAX] {
        assert_eq!(ThreadStateFlavor::from_raw(value), None);
    }
    assert_eq!(
        ThreadStateFlavor::from_raw(1),
        Some(ThreadStateFlavor::General)
    );
    assert_eq!(
        ThreadStateFlavor::from_raw(2),
        Some(ThreadStateFlavor::FloatingPoint)
    );
    let state = Arm64GeneralState {
        x: core::array::from_fn(|i| 0x0102_0304_0506_0708 + i as u64),
        sp: 0x1122,
        pc: 0x3344,
        flags: 0xf000_0000,
        tpidr: u64::MAX,
        tpidrro: 0xabcd,
    };
    let bytes = state.to_bytes();
    assert_eq!(bytes.len(), 288);
    assert_eq!(&bytes[..8], &[8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(&bytes[240..248], &state.x[30].to_le_bytes());
    for (offset, value) in [
        (248, state.sp),
        (256, state.pc),
        (264, state.flags),
        (272, state.tpidr),
        (280, state.tpidrro),
    ] {
        assert_eq!(&bytes[offset..offset + 8], &value.to_le_bytes());
    }
    let mut unaligned = [0xee; 290];
    unaligned[1..289].copy_from_slice(&bytes);
    assert_eq!(Arm64GeneralState::from_bytes(&unaligned[1..289]), Ok(state));
    for size in (0..288).chain(289..=600) {
        assert_eq!(
            Arm64GeneralState::from_bytes(&vec![0; size]),
            Err(Status::INVALID_ARGS)
        );
    }
}

#[test]
fn fp_image_preserves_all_bits_and_rejects_nonzero_reserved_bytes() {
    let mut state = Arm64FpState::ZERO;
    state.q = core::array::from_fn(|i| [i as u64, u64::MAX - i as u64]);
    state.fpcr = u32::MAX;
    state.fpsr = 0x1234_5678;
    let bytes = state.to_bytes();
    assert_eq!(bytes.len(), 528);
    for (i, q) in state.q.iter().enumerate() {
        assert_eq!(&bytes[i * 16..i * 16 + 8], &q[0].to_le_bytes());
        assert_eq!(&bytes[i * 16 + 8..i * 16 + 16], &q[1].to_le_bytes());
    }
    assert_eq!(
        &bytes[512..520],
        &[255, 255, 255, 255, 0x78, 0x56, 0x34, 0x12]
    );
    assert_eq!(&bytes[520..], &[0; 8]);
    let mut unaligned = [0xee; 530];
    unaligned[1..529].copy_from_slice(&bytes);
    assert_eq!(Arm64FpState::from_bytes(&unaligned[1..529]), Ok(state));
    for offset in 520..528 {
        let mut bad = bytes;
        bad[offset] = 1;
        assert_eq!(Arm64FpState::from_bytes(&bad), Err(Status::INVALID_ARGS));
    }
    for size in (0..528).chain(529..=600) {
        assert_eq!(
            Arm64FpState::from_bytes(&vec![0; size]),
            Err(Status::INVALID_ARGS)
        );
    }
}
