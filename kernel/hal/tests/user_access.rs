use axon_hal::user_access::{Error, UserPtr};

#[test]
fn typed_spans_check_the_full_byte_extent_without_requiring_alignment() {
    let pointer = UserPtr::<u64>::new(0x1001);
    let span = pointer.slice(3);
    assert_eq!(span.pointer().address(), 0x1001);
    assert_eq!(span.len(), 3);
    assert!(!span.is_empty());
    assert_eq!(span.byte_range(0x1000..0x2000), Ok(0x1001..0x1019));
    assert_eq!(
        pointer.slice(1).byte_range(0x1000..0x1009),
        Ok(0x1001..0x1009)
    );
    assert_eq!(
        pointer.slice(1).byte_range(0x1000..0x1008),
        Err(Error::InvalidAddress)
    );
}

#[test]
fn bounds_reject_null_guards_kernel_aliases_and_arithmetic_wraparound() {
    for width in [39, 47, 48] {
        let end = 1u64 << width;
        let range = 4096..end;
        for address in [0, 4095, end, end + 4096, u64::MAX, 0xffff_ffff_8000_0000] {
            assert_eq!(
                UserPtr::<u8>::new(address)
                    .slice(1)
                    .byte_range(range.clone()),
                Err(Error::InvalidAddress)
            );
        }
        assert_eq!(
            UserPtr::<u8>::new(end - 1)
                .slice(1)
                .byte_range(range.clone()),
            Ok(end - 1..end)
        );
        assert_eq!(
            UserPtr::<u8>::new(end - 1).slice(2).byte_range(range),
            Err(Error::InvalidAddress)
        );
    }
    assert_eq!(
        UserPtr::<u8>::new(u64::MAX - 1)
            .slice(4)
            .byte_range(1..u64::MAX),
        Err(Error::InvalidAddress)
    );
    assert_eq!(
        UserPtr::<u64>::new(4096)
            .slice(usize::MAX / 8 + 1)
            .byte_range(4096..u64::MAX),
        Err(Error::InvalidAddress)
    );
}

#[test]
fn empty_buffers_are_explicit_and_never_authorize_nonempty_null_or_zero_sized_access() {
    for address in [0, 4096, 8192] {
        let span = UserPtr::<u8>::new(address).slice(0);
        assert!(span.is_empty());
        assert_eq!(span.byte_range(4096..8192), Ok(address..address));
    }
    for address in [1, 4095, 8193, u64::MAX] {
        assert_eq!(
            UserPtr::<u8>::new(address).slice(0).byte_range(4096..8192),
            Err(Error::InvalidAddress)
        );
    }
    assert_eq!(
        UserPtr::<u8>::new(0).slice(1).byte_range(0..8192),
        Err(Error::InvalidAddress)
    );
    assert_eq!(
        UserPtr::<()>::new(4096).slice(1).byte_range(4096..8192),
        Err(Error::InvalidAddress)
    );
    assert_eq!(
        UserPtr::<u8>::new(0).slice(0).byte_range(4096..4096),
        Err(Error::InvalidAddress)
    );
}

#[test]
fn descriptors_do_not_require_the_pointed_to_type_to_be_copy_or_send() {
    struct Opaque(std::rc::Rc<()>);
    fn copy_send<T: Copy + Send + Sync>(_: T) {}
    let pointer = UserPtr::<Opaque>::new(4096);
    copy_send(pointer);
    copy_send(pointer.slice(2));
    let opaque = Opaque(std::rc::Rc::new(()));
    assert_eq!(std::rc::Rc::strong_count(&opaque.0), 1);
}
