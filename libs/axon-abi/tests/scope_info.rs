use axon_abi::{
    Instant, Koid, Status,
    scope_info::{Quota, ScopeInfo, ScopeState, disposal_flags as flags},
};
fn fixture() -> ScopeInfo {
    let quota = |base| Quota {
        kernel_bytes: base,
        objects: base + 1,
        handles: base + 2,
        phys_pages: base + 3,
    };
    ScopeInfo {
        koid: Koid::from_raw(0x0102_0304_0506_0708).unwrap(),
        parent: Koid::INVALID,
        state: ScopeState::Disposing,
        disposal_flags: flags::ALL,
        limit: quota(1 << 60),
        used: quota(1 << 50),
        delegated: quota(1 << 40),
        available: quota(1 << 30),
        pending_charges: 0x1122,
        effects: 0x3344,
        children: 0x5566,
        quota_children: u64::MAX,
        disposer: Koid::from_raw(9).unwrap(),
        deadline: Instant(u64::MAX),
    }
}
#[test]
fn scope_snapshot_layout_is_fixed_full_width_and_unaligned_safe() {
    let info = fixture();
    let bytes = info.to_bytes();
    assert_eq!(&bytes[..8], &[8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(&bytes[16..20], &2u32.to_le_bytes());
    assert_eq!(&bytes[20..24], &flags::ALL.to_le_bytes());
    for (start, quota) in [
        (24, info.limit),
        (56, info.used),
        (88, info.delegated),
        (120, info.available),
    ] {
        for (i, value) in [
            quota.kernel_bytes,
            quota.objects,
            quota.handles,
            quota.phys_pages,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                &bytes[start + i * 8..start + i * 8 + 8],
                &value.to_le_bytes()
            );
        }
    }
    for (offset, value) in [
        (152, info.pending_charges),
        (160, info.effects),
        (168, info.children),
        (176, info.quota_children),
        (184, info.disposer.as_raw()),
        (192, info.deadline.0),
    ] {
        assert_eq!(&bytes[offset..offset + 8], &value.to_le_bytes());
    }
    let mut unaligned = [0xee; 202];
    unaligned[1..201].copy_from_slice(&bytes);
    assert_eq!(ScopeInfo::from_bytes(&unaligned[1..201]), Ok(info));
    for state in [
        ScopeState::Active,
        ScopeState::Disposing,
        ScopeState::Disposed,
    ] {
        let sample = ScopeInfo { state, ..info };
        assert_eq!(ScopeState::from_raw(state as u32), Some(state));
        assert_eq!(ScopeInfo::from_bytes(&sample.to_bytes()), Ok(sample));
    }
}
#[test]
fn scope_snapshot_rejects_bad_length_state_flags_identity_and_absent_deadline_bytes() {
    let info = fixture();
    for len in (0..200).chain(201..400) {
        assert_eq!(
            ScopeInfo::from_bytes(&vec![0; len]),
            Err(Status::INVALID_ARGS)
        );
    }
    for state in [0u32, 4, u32::MAX] {
        let mut bad = info.to_bytes();
        bad[16..20].copy_from_slice(&state.to_le_bytes());
        assert_eq!(ScopeInfo::from_bytes(&bad), Err(Status::INVALID_ARGS));
    }
    for bit in 5..32 {
        let mut bad = info.to_bytes();
        bad[20..24].copy_from_slice(&(flags::ALL | 1 << bit).to_le_bytes());
        assert_eq!(ScopeInfo::from_bytes(&bad), Err(Status::INVALID_ARGS));
    }
    let mut bad = info.to_bytes();
    bad[..8].fill(0);
    assert_eq!(ScopeInfo::from_bytes(&bad), Err(Status::INVALID_ARGS));
    let absent = ScopeInfo {
        disposal_flags: 0,
        deadline: Instant(0),
        disposer: Koid::INVALID,
        ..info
    };
    assert_eq!(ScopeInfo::from_bytes(&absent.to_bytes()), Ok(absent));
    let mut bad = absent.to_bytes();
    bad[192] = 1;
    assert_eq!(ScopeInfo::from_bytes(&bad), Err(Status::INVALID_ARGS));
    let finite_zero = ScopeInfo {
        disposal_flags: flags::HAS_DEADLINE,
        ..absent
    };
    assert_eq!(
        ScopeInfo::from_bytes(&finite_zero.to_bytes()),
        Ok(finite_zero)
    );
}
