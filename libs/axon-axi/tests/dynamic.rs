use axon_axi::{
    Document, TypeExpr,
    dynamic::{
        Codec, Error,
        Part::{Arguments, Return},
        decode, encode,
    },
    parse_and_validate, parse_type,
};

fn round_trip(codec: &Codec<'_>, json: &str) -> Vec<u8> {
    let wire = codec.encode(json).unwrap();
    assert_eq!(codec.decode(&wire).unwrap(), json);
    wire
}

fn schema(source: &str) -> Document {
    parse_and_validate(source).unwrap()
}

#[test]
fn arguments_are_objects_in_any_order_but_wire_follows_schema() {
    let fs = schema(include_str!("../../../axi/axon.fs.axi"));
    let args = r#"{ "len": 1, "offset": 18446744073709551615 }"#;
    let wire = encode(&fs, "Node", "read", Arguments, args).unwrap();
    assert_eq!(wire, [u64::MAX.to_le_bytes(), 1u64.to_le_bytes()].concat());
    assert_eq!(
        decode(&fs, "Node", "read", Arguments, &wire).unwrap(),
        r#"{"offset":18446744073709551615,"len":1}"#
    );
    let read = Codec::new(&fs, &[], "Node", "read", Return).unwrap();
    let wire = round_trip(&read, r#"{"Ok":[0,255]}"#);
    assert_eq!(&wire[..4], &0u32.to_le_bytes());
    assert_eq!(&wire[4..8], &16u32.to_le_bytes());
    assert_eq!(&wire[8..12], &2u32.to_le_bytes());
    assert_eq!(&wire[16..], &[0, 255, 0, 0, 0, 0, 0, 0]);
    let err = round_trip(&read, r#"{"Err":{"Io":{"code":31}}}"#);
    assert_eq!(
        err,
        TypeExpr::encode_result(
            false,
            &TypeExpr::encode_enum(5, &31u64.to_le_bytes(), 8).unwrap(),
            12
        )
        .unwrap()
    );
    round_trip(&read, r#"{"Err":"NotFound"}"#);
}

#[test]
fn empty_and_unicode_values_interoperate_with_wire_helpers() {
    let dev = schema(include_str!("../../../axi/axon.dev.axi"));
    let args = Codec::new(&dev, &[], "Block", "get_id", Arguments).unwrap();
    assert!(round_trip(&args, "{}").is_empty());
    let id = Codec::new(&dev, &[], "Block", "get_id", Return).unwrap();
    let ty = parse_type("string").unwrap();
    assert_eq!(round_trip(&id, r#""""#), ty.encode_value(&[]).unwrap());
    let wire = id.encode(r#""雪𝄞\n\t\\\"\/""#).unwrap();
    assert_eq!(wire, ty.encode_value("雪𝄞\n\t\\\"/".as_bytes()).unwrap());
    assert_eq!(id.decode(&wire).unwrap(), r#""雪𝄞\n\t\\\"/""#);
}

#[test]
fn malformed_json_and_wire_are_errors() {
    let doc = schema("package test; protocol S { run(a:string, b:u8) -> option<bool>; }");
    let args = Codec::new(&doc, &[], "S", "run", Arguments).unwrap();
    for bad in [
        "",
        "{}",
        "[]",
        r#"{"a":"x","b":256}"#,
        r#"{"a":"x","b":-1}"#,
        r#"{"a":"x","b":1e0}"#,
        r#"{"a":"x","b":1,"c":0}"#,
        r#"{"a":"x","a":"y","b":1}"#,
        r#"{"a":"x","b":01}"#,
        r#"{"a":"x","b":1,}"#,
        r#"{"a":"x","b":1} {}"#,
        r#"{"a":"\uD800","b":0}"#,
        r#"{"a":"\uDC00","b":0}"#,
        r#"{"a":"\u0雪雪","b":0}"#,
        r#"{"a":"\q","b":0}"#,
        "{\"a\":\"\n\",\"b\":0}",
    ] {
        assert!(args.encode(bad).is_err(), "{bad}");
    }
    let wire = round_trip(&args, r#"{"a":"x","b":1}"#);
    for end in 0..wire.len() {
        assert!(args.decode(&wire[..end]).is_err());
    }
    for i in [0, 3, 4, 7, 9, 16, 23] {
        let mut bad = wire.clone();
        bad[i] = 255;
        assert_eq!(args.decode(&bad), Err(Error::InvalidWire), "byte {i}");
    }
    assert!(args.decode(&[wire, vec![0; 8]].concat()).is_err());
    let result = Codec::new(&doc, &[], "S", "run", Return).unwrap();
    for value in ["true", "false", "null"] {
        round_trip(&result, value);
    }
    for (tag, payload) in [(2, 0), (1, 2), (0, 1)] {
        let mut bad = [0; 16];
        bad[0] = tag;
        bad[4] = payload;
        assert_eq!(result.decode(&bad), Err(Error::InvalidWire));
    }
}
