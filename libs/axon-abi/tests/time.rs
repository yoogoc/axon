use axon_abi::Instant;

#[test]
fn monotonic_instants_have_fixed_width_and_no_wrapping_comparison() {
    assert_eq!(core::mem::size_of::<Instant>(), 8);
    assert_eq!(core::mem::align_of::<Instant>(), 8);
    assert!(Instant(0) < Instant(1));
    assert!(Instant(1 << 63) < Instant(u64::MAX));
    assert_eq!(Instant::default(), Instant(0));
}
