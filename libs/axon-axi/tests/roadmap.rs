use axon_axi::{
    Annotation, TypeDecl,
    dynamic::{self, Part},
    parse_and_validate,
};

#[test]
fn parses_socket_example_and_normalizes_positional_enum_payloads() {
    let document = parse_and_validate(
        r#"
        package axon.net @1;
        import axon.common @1;
        /// TCP/UDP 套接字
        protocol Socket {
            @effect(write)
            connect(addr: SocketAddr, timeout_ms: u32) -> Result<Stream, NetError>;
            @effect(read) @idempotent
            local_addr() -> Result<SocketAddr, NetError>;
        }
        struct SocketAddr { ip: IpAddr, port: u16 }
        enum IpAddr { V4([u8; 4]), V6([u8; 16]) }
        resource Stream : channel<IoOp, IoDone>;
        protocol Inspector { show(ip: IpAddr); }
    "#,
    )
    .unwrap();
    let schema = document.describe("Socket").unwrap();
    assert_eq!(schema.docs.as_deref(), Some("TCP/UDP 套接字"));
    let TypeDecl::Enum { variants, .. } = &schema.types[1] else {
        panic!()
    };
    assert_eq!(variants[0].fields[0].name, "_0");
    assert_eq!(variants[0].fields[0].ty, "[u8;4]");
    assert_eq!(variants[1].fields[0].ty, "[u8;16]");
    let json = r#"{"ip":{"V4":{"_0":[127,0,0,1]}}}"#;
    let bytes = dynamic::encode(&document, "Inspector", "show", Part::Arguments, json).unwrap();
    assert_eq!(
        dynamic::decode(&document, "Inspector", "show", Part::Arguments, &bytes).unwrap(),
        json
    );
}

#[test]
fn channel_resource_emits_both_socket_messages_and_keeps_the_handle_alias() {
    let net = parse_and_validate(include_str!("../../../axi/axon.net.axi")).unwrap();
    for code in [
        net.generate_rust("Socket").unwrap(),
        net.generate_rust_types(&["Stream"], &[]).unwrap(),
    ] {
        for item in [
            "pub type Stream = __wire::HandleIndex;",
            "impl __Message for IoOp {",
            "impl __Message for IoDone {",
            "Message as __Message",
        ] {
            assert_eq!(code.matches(item).count(), 1, "{item}");
        }
    }
}

#[test]
fn imported_channel_resolves_messages_in_the_resource_owners_namespace() {
    let api = parse_and_validate(
        "package api; import transport; protocol P { open() -> transport.Stream; }",
    )
    .unwrap();
    let transport = parse_and_validate(
        "package transport; import payload @2;
         resource Stream: channel<Op, payload.Done>;
         enum Op { Send(payload.Tag) }",
    )
    .unwrap();
    let mut payload =
        parse_and_validate("package payload @2; struct Tag { id: u32 } struct Done { tag: Tag }")
            .unwrap();
    let code = api
        .generate_rust_with_imports("P", &[&transport, &payload])
        .unwrap();
    for item in ["pub enum Op {", "pub struct Done {", "pub struct Tag {"] {
        assert_eq!(code.matches(item).count(), 1, "{item}");
    }
    payload.package_version += 1;
    assert!(
        api.generate_rust_with_imports("P", &[&transport, &payload])
            .is_none()
    );
}

#[test]
fn channel_messages_are_deduplicated_across_directions_and_explicit_roots() {
    let doc = parse_and_validate(
        "package p; struct Frame { data: bytes } resource Pipe: channel<Frame, Frame>;",
    )
    .unwrap();
    for names in [&["Pipe"][..], &["Pipe", "Frame"]] {
        let code = doc.generate_rust_types(names, &[]).unwrap();
        assert_eq!(code.matches("pub struct Frame {").count(), 1);
        assert_eq!(code.matches("impl __Message for Frame {").count(), 1);
    }
}

#[test]
fn opaque_resources_do_not_require_message_declarations() {
    let doc = parse_and_validate(
        "package p; resource Token; resource Buffer: handle<Vmo>; resource Service: slot<P>;",
    )
    .unwrap();
    let names = ["Token", "Buffer", "Service"];
    let code = doc.generate_rust_types(&names, &[]).unwrap();
    for name in names {
        assert!(code.contains(&format!("pub type {name} = __wire::HandleIndex;")));
    }
    assert!(!code.contains("__Message"));
}

#[test]
fn annotation_literals_keep_unicode_and_escaped_quotes() {
    let doc = parse_and_validate(
        r#"package p; protocol P {
        @deprecated("请改用 \"new\"。") @since(3) old();
    }"#,
    )
    .unwrap();
    assert_eq!(
        doc.protocols[0].methods[0].annotations,
        [
            Annotation::Deprecated("请改用 \"new\"。".into()),
            Annotation::Since(3)
        ]
    );
    for malformed in [
        r#"@deprecated("oops)"#,
        r#"@deprecated("a\q")"#,
        r#"@since("3")"#,
    ] {
        assert!(
            parse_and_validate(&format!("package p; protocol P {{ {malformed} old(); }}")).is_err()
        );
    }
}

#[test]
fn positional_fields_are_only_valid_for_tuple_variants() {
    for declaration in [
        "struct S { u32 }",
        "enum E { V { u32 } }",
        "enum E { V(a:u32, bool) }",
        "enum E { V(u32, b:bool) }",
        "protocol P { f(u32); }",
        "structure S {}",
    ] {
        assert!(
            parse_and_validate(&format!("package p; {declaration}")).is_err(),
            "{declaration}"
        );
    }
}
