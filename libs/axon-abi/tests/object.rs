use axon_abi::{Koid, ObjKind, ObjectInfo};

#[test]
fn object_info_wire_layout_has_no_padding_and_validates_discriminants() {
    assert_eq!(core::mem::size_of::<ObjectInfo>(), 40);
    assert_eq!(core::mem::offset_of!(ObjectInfo, koid), 0);
    assert_eq!(core::mem::offset_of!(ObjectInfo, scope), 8);
    assert_eq!(core::mem::offset_of!(ObjectInfo, signals), 16);
    assert_eq!(core::mem::offset_of!(ObjectInfo, handles), 24);
    assert_eq!(core::mem::offset_of!(ObjectInfo, kind), 32);
    assert_eq!(core::mem::offset_of!(ObjectInfo, flags), 36);
    for value in 1..=13 {
        assert_eq!(ObjKind::from_raw(value).unwrap() as u32, value);
    }
    for value in [0, 14, u32::MAX] {
        assert_eq!(ObjKind::from_raw(value), None);
    }
    assert_eq!(Koid::from_raw(0), None);
    assert_eq!(Koid::INVALID.as_raw(), 0);
    assert_eq!(Koid::from_raw(u64::MAX).unwrap().as_raw(), u64::MAX);
}
