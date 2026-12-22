use axon_abi::Status;

#[test]
fn wire_status_is_signed_fixed_width_and_preserves_unknown_errors() {
    assert_eq!(core::mem::size_of::<Status>(), 8);
    assert_eq!(Status::OK.as_raw(), 0);
    assert!(Status::OK.is_ok());
    let errors = [
        Status::INVALID_ARGS,
        Status::BAD_HANDLE,
        Status::ACCESS_DENIED,
        Status::NO_MEMORY,
        Status::NO_RESOURCES,
        Status::BAD_STATE,
        Status::TIMED_OUT,
        Status::SHOULD_WAIT,
        Status::PEER_CLOSED,
        Status::NOT_FOUND,
        Status::ALREADY_EXISTS,
        Status::INVALID_ADDRESS,
        Status::NOT_SUPPORTED,
        Status::CANCELED,
        Status::PROTOCOL_MISMATCH,
    ];
    for (index, status) in errors.into_iter().enumerate() {
        assert_eq!(status.as_raw(), -(index as i64 + 1));
        assert!(!status.is_ok());
        assert_eq!(Status::from_raw(status.as_raw()), Some(status));
    }
    for raw in [-1000, i64::MIN] {
        assert_eq!(Status::from_raw(raw).unwrap().as_raw(), raw);
    }
    assert_eq!(Status::from_raw(1), None);
    assert_eq!(Status::from_raw(i64::MAX), None);
}
