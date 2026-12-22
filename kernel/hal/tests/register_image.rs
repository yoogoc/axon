use axon_abi::thread_state::{Arm64FpState, Arm64GeneralState};
use axon_hal::{
    arm_fpsimd::State as FpState,
    arm_user_context::{NZCV, State, USER_END},
    user::{RegisterImage, RegisterImageError},
};

#[test]
fn general_image_preserves_user_registers_but_validates_the_whole_restore() {
    let mut state = State::new(0x1004, USER_END, 1, 2);
    state.x = core::array::from_fn(|i| u64::MAX - i as u64);
    state.flags = NZCV;
    state.tpidr = 0x1234;
    state.tpidrro = u64::MAX;
    let mut output = [0xcc; State::BYTE_LEN];
    state.encode(&mut output).unwrap();
    assert_eq!(State::decode(&output), Ok(state));
    let wire = Arm64GeneralState::from_bytes(&output).unwrap();
    assert_eq!(wire.x, state.x);
    assert_eq!(
        (wire.sp, wire.pc, wire.flags, wire.tpidr, wire.tpidrro),
        (state.sp, state.pc, state.flags, state.tpidr, state.tpidrro)
    );
    for pc in [0, 4092, 4097, USER_END, u64::MAX] {
        let mut bad = wire;
        bad.pc = pc;
        assert_eq!(
            State::decode(&bad.to_bytes()),
            Err(RegisterImageError::InvalidContents)
        );
    }
    for sp in [0, 4080, 4097, USER_END + 16, u64::MAX] {
        let mut bad = wire;
        bad.sp = sp;
        assert_eq!(
            State::decode(&bad.to_bytes()),
            Err(RegisterImageError::InvalidContents)
        );
    }
    for bit in 0..64 {
        let mut candidate = wire;
        candidate.flags = 1 << bit;
        assert_eq!(
            State::decode(&candidate.to_bytes()).is_ok(),
            candidate.flags & !NZCV == 0
        );
    }
    // Debuggers must be able to read invalid PC/SP that caused an exception.
    state.pc = 3;
    state.sp = 7;
    state.flags = u64::MAX;
    state.encode(&mut output).unwrap();
    let fault = Arm64GeneralState::from_bytes(&output).unwrap();
    assert_eq!((fault.pc, fault.sp, fault.flags), (3, 7, NZCV));
    assert_eq!(
        State::decode(&output),
        Err(RegisterImageError::InvalidContents)
    );
    let mut short = [0xcc; State::BYTE_LEN - 1];
    assert_eq!(
        state.encode(&mut short),
        Err(RegisterImageError::InvalidSize)
    );
    assert_eq!(short, [0xcc; State::BYTE_LEN - 1]);
    assert_eq!(State::decode(&short), Err(RegisterImageError::InvalidSize));
    assert_eq!(
        State::decode(&[0; State::BYTE_LEN + 1]),
        Err(RegisterImageError::InvalidSize)
    );
}

#[test]
fn fp_image_roundtrips_all_values_without_exposing_private_padding() {
    let mut state = FpState::ZERO;
    state.q = core::array::from_fn(|i| [0x1234_5678_0000_0000 | i as u64, !i as u64]);
    state.fpcr = u32::MAX;
    state.fpsr = u32::MAX;
    let mut output = [0xcc; FpState::BYTE_LEN];
    state.encode(&mut output).unwrap();
    assert_eq!(FpState::decode(&output), Ok(state));
    let wire = Arm64FpState::from_bytes(&output).unwrap();
    assert_eq!(
        (wire.q, wire.fpcr, wire.fpsr),
        (state.q, state.fpcr, state.fpsr)
    );
    assert_eq!(&output[520..], &[0; 8]);
    for offset in 520..528 {
        let mut bad = output;
        bad[offset] = 0xff;
        assert_eq!(
            FpState::decode(&bad),
            Err(RegisterImageError::InvalidContents)
        );
    }
    let mut long = [0xcc; FpState::BYTE_LEN + 1];
    assert_eq!(
        state.encode(&mut long),
        Err(RegisterImageError::InvalidSize)
    );
    assert_eq!(long, [0xcc; FpState::BYTE_LEN + 1]);
    assert_eq!(FpState::decode(&long), Err(RegisterImageError::InvalidSize));
    assert_eq!(
        FpState::decode(&[0; FpState::BYTE_LEN - 1]),
        Err(RegisterImageError::InvalidSize)
    );
}
