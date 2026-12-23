use axon_axi::{
    Message,
    dynamic::{self, Error, Part},
    message::{Bytes, HandleIndex},
    parse_and_validate,
};
use std::collections::BTreeMap;

fn compare<T: Message + std::fmt::Debug + PartialEq>(ty: &str, json: &str, value: T) {
    let doc = parse_and_validate(&format!("package p; protocol P {{ f() -> {ty}; }}")).unwrap();
    let expected = dynamic::encode(&doc, "P", "f", Part::Return, json).unwrap();
    assert_eq!(value.encode().unwrap(), expected);
    assert_eq!(T::decode(&expected).unwrap(), value);
    for n in 0..expected.len() {
        assert!(T::decode(&expected[..n]).is_err());
    }
    let mut trailing = expected;
    trailing.extend([0; 8]);
    assert_eq!(T::decode(&trailing), Err(Error::InvalidWire));
}

#[test]
fn typed_and_dynamic_bodies_are_interoperable() {
    compare(
        "Result<vec<option<string>>, i32>",
        r#"{"Ok":["雪",null,"b"]}"#,
        Ok::<_, i32>(vec![Some("雪".to_owned()), None, Some("b".into())]),
    );
    compare("Result<bytes, ()>", r#"{"Err":null}"#, Err::<Bytes, _>(()));
    compare(
        "map<string, [i16;2]>",
        r#"{"a":[-1,2],"b":[3,4]}"#,
        BTreeMap::from([("a".into(), [-1i16, 2]), ("b".into(), [3, 4])]),
    );
    compare(
        "vec<bytes>",
        "[[0,255],[],[2]]",
        vec![Bytes(vec![0, 255]), Bytes(vec![]), Bytes(vec![2])],
    );
    compare("handle<Vmo>", "4", HandleIndex(4));
    compare("[bool;2]", "[false,true]", [false, true]);
    compare("f32", "1.25", 1.25f32);
    compare("u64", "18446744073709551615", u64::MAX);
}

fn check_handles<T: Message + std::fmt::Debug + PartialEq>(
    value: T,
    count: usize,
    expected: Result<(), Error>,
) {
    // Ordinary byte codecs do not require a matching attachment table.
    let bytes = value.encode().unwrap();
    assert_eq!(T::decode(&bytes).unwrap(), value);
    assert_eq!(
        value.encode_with_handles(count),
        expected.map(|_| bytes.clone())
    );
    assert_eq!(
        T::decode_with_handles(&bytes, count),
        expected.map(|_| value)
    );
}

#[test]
fn handle_indices_are_checked_across_nested_values_in_any_order() {
    let nested = |last| {
        BTreeMap::from([
            ("a".into(), vec![Some(HandleIndex(2)), None]),
            (
                "b".into(),
                vec![Some(HandleIndex(0)), Some(HandleIndex(last))],
            ),
        ])
    };
    check_handles(nested(1), 3, Ok(()));
    check_handles(nested(2), 3, Err(Error::InvalidWire));
    check_handles(nested(3), 3, Err(Error::InvalidWire));
    check_handles(nested(1), 4, Err(Error::InvalidWire));
    check_handles([HandleIndex(0); 2], 1, Err(Error::InvalidWire));
}

#[test]
fn only_active_handle_fields_consume_attachments() {
    check_handles(None::<HandleIndex>, 0, Ok(()));
    check_handles(Err::<HandleIndex, _>(()), 0, Ok(()));
    check_handles(Ok::<_, HandleIndex>(0u32), 0, Ok(()));
    check_handles(Err::<(), _>(HandleIndex(0)), 1, Ok(()));
    check_handles(None::<HandleIndex>, 1, Err(Error::InvalidWire));
    check_handles(0u32, 1, Err(Error::InvalidWire));
    check_handles(HandleIndex(0), 0, Err(Error::InvalidWire));
}

#[test]
fn handle_table_and_indices_respect_the_64_slot_limit() {
    let full: Vec<_> = (0..64).rev().map(HandleIndex).collect();
    check_handles(full, 64, Ok(()));
    check_handles(HandleIndex(64), 1, Err(Error::InvalidWire));
    check_handles(HandleIndex(u32::MAX), 1, Err(Error::InvalidWire));
    check_handles((), 65, Err(Error::LimitExceeded));
    check_handles((), usize::MAX, Err(Error::LimitExceeded));
}

#[test]
fn rejects_invalid_tags_padding_nonfinite_and_noncanonical_tails() {
    assert_eq!(bool::decode(&2u64.to_le_bytes()), Err(Error::InvalidWire));
    assert_eq!(i8::decode(&[255; 8]), Err(Error::InvalidWire));
    assert_eq!(
        f64::decode(&f64::INFINITY.to_le_bytes()),
        Err(Error::InvalidWire)
    );
    assert_eq!(f32::NAN.encode(), Err(Error::NumberOutOfRange));
    let mut bytes = None::<u16>.encode().unwrap();
    bytes[5] = 1;
    assert_eq!(Option::<u16>::decode(&bytes), Err(Error::InvalidWire));
    let mut bytes = vec!["a".to_owned(), "b".to_owned()].encode().unwrap();
    bytes[16] = bytes[8];
    assert_eq!(Vec::<String>::decode(&bytes), Err(Error::InvalidWire));
    assert_eq!(Vec::<()>::new().encode(), Err(Error::InvalidSchema));
    assert_eq!(vec![vec![0u8; 256]; 2].encode(), Err(Error::LimitExceeded));
    assert_eq!(
        Bytes(vec![0; dynamic::MAX_BYTES]).encode(),
        Err(Error::LimitExceeded)
    );
}
