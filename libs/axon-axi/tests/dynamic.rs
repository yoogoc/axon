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
fn command_prefix_preserves_quoted_delimiters_without_weakening_body_validation() {
    use axon_axi::dynamic::split_json;
    let doc = schema("package p; protocol P { lookup(name: string); }");
    let codec = Codec::new(&doc, &[], "P", "lookup", Arguments).unwrap();
    let json = r#"{"name":"a\"} | read {}"} "#;
    let line = format!("{json}| getattr {{}}");
    assert_eq!(split_json(&line), Ok((json, "| getattr {}")));
    assert_eq!(split_json(json), Ok((json, "")));
    assert!(codec.encode(json).is_ok());
    assert_eq!(codec.encode(&line), Err(Error::InvalidJson));
    assert!(split_json(r#"{"name":"unfinished} | read {}"#).is_err());
}

#[test]
fn all_checked_in_method_signatures_resolve_in_both_directions() {
    let realm = schema(include_str!("../../../axi/axon.realm.axi"));
    for source in [
        include_str!("../../../axi/axon.dev.axi"),
        include_str!("../../../axi/axon.events.axi"),
        include_str!("../../../axi/axon.fs.axi"),
        include_str!("../../../axi/axon.journal.axi"),
        include_str!("../../../axi/axon.lifecycle.axi"),
        include_str!("../../../axi/axon.log.axi"),
        include_str!("../../../axi/axon.net.axi"),
        include_str!("../../../axi/axon.realm.axi"),
        include_str!("../../../axi/axon.sysgraph.axi"),
    ] {
        let doc = schema(source);
        for protocol in &doc.protocols {
            for method in &protocol.methods {
                for part in [Arguments, Return] {
                    Codec::new(&doc, &[&realm], &protocol.name, &method.name, part).unwrap();
                }
            }
        }
    }
}

#[test]
fn standalone_payloads_share_method_layout_and_require_resolved_dependencies() {
    let graph = schema(include_str!("../../../axi/axon.sysgraph.axi"));
    let realm = schema(include_str!("../../../axi/axon.realm.axi"));
    let codec = Codec::for_type(&realm, &[], "Instance").unwrap();
    round_trip(&codec, r#"{"id":7,"name":"net","state":"Active"}"#);
    let code = realm
        .generate_rust_types(&["Instance", "InstanceState"], &[])
        .unwrap();
    assert_eq!(code.matches("pub enum InstanceState").count(), 1);
    assert!(!code.contains("ManagerClient"));
    assert!(realm.generate_rust_types(&[], &[]).is_none());
    assert!(realm.generate_rust_types(&["NoSuchType"], &[]).is_none());
    let recursive = schema("package p; struct Loop { child: Loop }");
    assert!(recursive.generate_rust_types(&["Loop"], &[]).is_none());
    assert!(
        graph
            .generate_rust_types(&["Snapshot"], &[&realm])
            .is_some()
    );
    let mut wrong = realm.clone();
    wrong.package_version += 1;
    assert!(
        graph
            .generate_rust_types(&["Snapshot"], &[&wrong])
            .is_none()
    );
    let name = "axon.realm.Instance";
    assert!(Codec::for_type(&graph, &[], name).is_err());
    assert!(Codec::for_type(&graph, &[&realm], name).is_ok());
    assert!(Codec::for_type(&realm, &[], "[u8; 512]").is_err());
}

#[test]
fn imported_records_use_their_own_namespace_and_version() {
    let graph = schema(include_str!("../../../axi/axon.sysgraph.axi"));
    let mut realm = schema(include_str!("../../../axi/axon.realm.axi"));
    let codec = Codec::new(&graph, &[&realm], "Graph", "snapshot", Return).unwrap();
    let snapshot = concat!(
        r#"[{"realm":{"id":1,"parent":null,"name":"root","instances":[{"id":2,"name":"log","state":"Active"}]},"#,
        r#""bindings":[{"key":"a","provider":2,"interceptors":[4,5]}],"scopes":[]}]"#,
    );
    round_trip(&codec, snapshot);
    realm.package_version += 1;
    for imports in [&[][..], &[&realm][..]] {
        assert!(matches!(
            Codec::new(&graph, imports, "Graph", "snapshot", Return),
            Err(Error::UnknownType)
        ));
    }
}

#[test]
fn nested_arguments_and_replies_match_real_services() {
    let realm = schema(include_str!("../../../axi/axon.realm.axi"));
    let patch = Codec::new(&realm, &[], "Manager", "apply_patch", Arguments).unwrap();
    round_trip(
        &patch,
        concat!(
            r#"{"realm":1,"patch":{"layer":"site","operations":[{"Remove":{"instance":3}},"#,
            r#"{"Add":{"manifest":{"name":"net","plugin":"p","provides":[],"injects":[],"restart":"Never","config":[1,2],"intercepts":[],"resources":[]}}}]}}"#,
        ),
    );
    let log = schema(include_str!("../../../axi/axon.log.axi"));
    round_trip(
        &Codec::new(&log, &[], "Sink", "write", Arguments).unwrap(),
        r#"{"record":{"level":"Info","target":"x","message":"","fields":{"a":"1","b":"two"}}}"#,
    );
    assert!(
        round_trip(
            &Codec::new(&log, &[], "Sink", "write", Return).unwrap(),
            "null"
        )
        .is_empty()
    );
    let journal = schema(include_str!("../../../axi/axon.journal.axi"));
    round_trip(
        &Codec::new(&journal, &[], "Journal", "query", Arguments).unwrap(),
        r#"{"filter":{"realm":1,"scope":null,"kind":"Log"},"range":{"first_seq":0,"limit":2}}"#,
    );
    let events = schema(include_str!("../../../axi/axon.events.axi"));
    round_trip(
        &Codec::new(&events, &[], "Bus", "publish", Return).unwrap(),
        r#"{"Ok":[[],[255],[1,2,3]]}"#,
    );
    let net = schema(include_str!("../../../axi/axon.net.axi"));
    let connect = Codec::new(&net, &[], "Socket", "connect", Arguments).unwrap();
    round_trip(
        &connect,
        r#"{"addr":{"ip":{"V4":{"octets":[127,0,0,1]}},"port":80},"timeout_ms":10}"#,
    );
    assert!(
        connect
            .encode(r#"{"addr":{"ip":{"V4":{"octets":[1]}},"port":80},"timeout_ms":10}"#)
            .is_err()
    );
}

#[test]
fn resources_handles_slots_and_channels_are_only_table_indices() {
    let net = schema(include_str!("../../../axi/axon.net.axi"));
    let dev = schema(include_str!("../../../axi/axon.dev.axi"));
    let fs = schema(include_str!("../../../axi/axon.fs.axi"));
    for (doc, protocol, method) in [
        (&net, "Socket", "connect"),
        (&dev, "Block", "open_queue"),
        (&fs, "Directory", "lookup"),
        (&fs, "Node", "mmap"),
    ] {
        let codec = Codec::new(doc, &[], protocol, method, Return).unwrap();
        let wire = round_trip(&codec, r#"{"Ok":4294967295}"#);
        assert_eq!(&wire[4..8], &u32::MAX.to_le_bytes());
        assert_eq!(codec.decode_with_handles(&wire, 1), Err(Error::InvalidWire));
        check_table(&codec, r#"{"Ok":0}"#, 1, Ok(()));
        check_table(&codec, r#"{"Ok":0}"#, 0, Err(Error::InvalidWire));
        assert!(codec.encode(r#"{"Ok":4294967296}"#).is_err());
    }
    let lifecycle = schema(include_str!("../../../axi/axon.lifecycle.axi"));
    let handoff = Codec::new(&lifecycle, &[], "Instance", "import_state", Arguments).unwrap();
    round_trip(
        &handoff,
        r#"{"snapshot":{"version":1,"state":[0,1],"handles":[2,7]}}"#,
    );
}

fn check_table(codec: &Codec<'_>, json: &str, count: usize, expected: Result<(), Error>) {
    let wire = round_trip(codec, json);
    assert_eq!(
        codec.encode_with_handles(json, count),
        expected.map(|()| wire.clone())
    );
    assert_eq!(
        codec.decode_with_handles(&wire, count),
        expected.map(|()| json.to_owned())
    );
}

#[test]
fn checked_handoff_accepts_permutations_but_requires_the_exact_table() {
    let doc = schema(include_str!("../../../axi/axon.lifecycle.axi"));
    let codec = Codec::new(&doc, &[], "Instance", "import_state", Arguments).unwrap();
    let check = |indices: &str, count, result| {
        let json = format!(r#"{{"snapshot":{{"version":1,"state":[0,1],"handles":[{indices}]}}}}"#);
        check_table(&codec, &json, count, result);
    };
    check("", 0, Ok(()));
    check("1,0", 2, Ok(()));
    for (indices, count) in [
        ("0", 0),
        ("1,1", 2),
        ("0", 2),
        ("2,0", 2),
        ("64", 64),
        ("4294967295", 1),
    ] {
        check(indices, count, Err(Error::InvalidWire));
    }
    let full = (0..64)
        .rev()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    check(&full, 64, Ok(()));
    check(&full, 65, Err(Error::LimitExceeded));
}

#[test]
fn imported_nested_resources_share_one_table_across_active_cases_only() {
    let doc = schema(
        "package api; import transport; protocol P { open() -> Result<transport.Batch, u32>; }",
    );
    let transport = schema(
        "package transport; resource Token; enum Item { Empty, Use(token: Token) } struct Batch { items: map<string, vec<Item>>, extra: option<handle<Vmo>> }",
    );
    let codec = Codec::new(&doc, &[&transport], "P", "open", Return).unwrap();
    for (json, count) in [
        (r#"{"Err":0}"#, 0),
        (r#"{"Ok":{"items":{"a":["Empty"]},"extra":null}}"#, 0),
        (
            r#"{"Ok":{"items":{"a":[{"Use":{"token":1}},"Empty"]},"extra":0}}"#,
            2,
        ),
    ] {
        check_table(&codec, json, count, Ok(()));
        check_table(&codec, json, count + 1, Err(Error::InvalidWire));
    }
    check_table(
        &codec,
        r#"{"Ok":{"items":{"a":[{"Use":{"token":0}}]},"extra":0}}"#,
        2,
        Err(Error::InvalidWire),
    );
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
fn malformed_nested_tails_cannot_alias_or_amplify() {
    let doc = schema("package p; protocol S { v() -> vec<bytes>; m() -> map<string,u8>; }");
    let vector = Codec::new(&doc, &[], "S", "v", Return).unwrap();
    let wire = round_trip(&vector, "[[1],[2]]");
    for (index, value) in [(4, 15), (8, 0), (8, 16), (8, 25), (16, 24), (20, 255)] {
        let mut bad = wire.clone();
        bad[index] = value;
        assert_eq!(vector.decode(&bad), Err(Error::InvalidWire));
    }
    let map = Codec::new(&doc, &[], "S", "m", Return).unwrap();
    let mut wire = round_trip(&map, r#"{"a":1,"b":2}"#);
    wire[48] = b'a';
    assert_eq!(map.decode(&wire), Err(Error::InvalidWire));
}

#[test]
fn explicit_budgets_bound_both_directions_and_schema_expansion() {
    use axon_axi::dynamic::{MAX_BYTES, MAX_DEPTH, MAX_VALUES};
    let doc = schema(
        "package p; struct Loop { x: Loop } protocol S {
      v() -> vec<u8>; b() -> bytes; s() -> string; r() -> Loop; a() -> [u64;999999999]; }",
    );
    let codec = |name| Codec::new(&doc, &[], "S", name, Return);
    let vector = codec("v").unwrap();
    let limit = Err(Error::LimitExceeded);
    assert_eq!(vector.encode(&"[".repeat(MAX_DEPTH + 1)), limit);
    assert_eq!(
        vector.encode(&format!("[{}1]", "1,".repeat(MAX_VALUES))),
        limit
    );
    assert_eq!(vector.encode(&" ".repeat(MAX_BYTES + 1)), limit);
    assert_eq!(
        vector.decode(&vec![0; MAX_BYTES + 1]),
        Err(Error::LimitExceeded)
    );
    let too_many = parse_type("bytes")
        .unwrap()
        .encode_value(&vec![0; MAX_VALUES])
        .unwrap();
    assert_eq!(
        codec("b").unwrap().decode(&too_many),
        Err(Error::LimitExceeded)
    );
    let escaped = parse_type("string")
        .unwrap()
        .encode_value(&vec![0; MAX_BYTES / 2])
        .unwrap();
    assert_eq!(
        codec("s").unwrap().decode(&escaped),
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        codec("s")
            .unwrap()
            .encode(&format!("\"{}\"", "a".repeat(MAX_BYTES - 2))),
        limit
    );
    for name in ["a", "r"] {
        assert!(matches!(codec(name), Err(Error::LimitExceeded)));
    }
    assert!(matches!(codec("missing"), Err(Error::UnknownMethod)));
}

#[test]
fn signed_values_finite_floats_and_multidimensional_arrays() {
    let doc = schema("package p; protocol S { f(x:i8, y:i64, z:[[i16;2];2]) -> f64; }");
    let args = Codec::new(&doc, &[], "S", "f", Arguments).unwrap();
    let json = r#"{"x":-128,"y":-9223372036854775808,"z":[[1,-1],[32767,-32768]]}"#;
    round_trip(&args, json);
    assert_eq!(
        args.encode(&json.replace("-128", "-129")),
        Err(Error::NumberOutOfRange)
    );
    let float = Codec::new(&doc, &[], "S", "f", Return).unwrap();
    round_trip(&float, "-0.0");
    assert_eq!(float.encode("1.5e+1").unwrap(), 15f64.to_le_bytes());
    for invalid in ["1.", ".0", "1e", "1e-", "+1", "NaN", "1e999"] {
        assert!(float.encode(invalid).is_err());
    }
    assert_eq!(
        float.decode(&f64::INFINITY.to_le_bytes()),
        Err(Error::InvalidWire)
    );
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
