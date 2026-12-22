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
