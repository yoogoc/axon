use axon_abi::{Handle, Rights};

#[test]
fn handle_wire_values_remain_untrusted_until_table_lookup() {
    assert_eq!(core::mem::size_of::<Handle>(), 4);
    assert_eq!(core::mem::align_of::<Handle>(), 4);
    assert_eq!(Handle::INVALID.as_raw(), 0);
    for raw in [0, 1, 0x1234_5678, u32::MAX] {
        assert_eq!(Handle::from_raw(raw).as_raw(), raw);
    }
}

#[test]
fn rights_reject_unknown_bits_and_enforce_every_subset() {
    assert_eq!(core::mem::size_of::<Rights>(), 4);
    let named = [
        Rights::READ,
        Rights::WRITE,
        Rights::EXEC,
        Rights::MAP,
        Rights::DUP,
        Rights::TRANSFER,
        Rights::SIGNAL,
        Rights::WAIT,
        Rights::REVOKE,
        Rights::INSPECT,
        Rights::MANAGE,
    ];
    for (bit, right) in named.into_iter().enumerate() {
        assert_eq!(right.bits(), 1 << bit);
    }
    for bit in 11..32 {
        assert_eq!(Rights::from_bits(1 << bit), None);
        assert_eq!(Rights::from_bits(Rights::ALL.bits() | 1 << bit), None);
    }
    for parent in 0..=Rights::ALL.bits() {
        let parent = Rights::from_bits(parent).unwrap();
        assert!(parent.contains(Rights::NONE));
        for child in 0..=Rights::ALL.bits() {
            let child = Rights::from_bits(child).unwrap();
            assert_eq!(parent.contains(child), child.bits() & !parent.bits() == 0);
            assert!(parent.contains(parent & child));
            assert!(parent.contains(parent.without(child)));
            assert!((parent | child).contains(parent));
        }
    }
}
