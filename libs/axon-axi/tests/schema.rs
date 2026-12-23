use axon_axi::{
    dynamic::{Codec, Error, Part},
    parse_and_validate,
};

#[test]
fn schemas_preserve_exact_records_tags_bounds_and_nullable_values() {
    let doc = parse_and_validate(
        r#"package p;
        enum Error { Missing, Bad(i8) }
        protocol P {
            /// Read "n" values
            read(n: u16, filter: option<map<string,bytes>>) -> Result<[bool;2],Error>;
            close();
        }"#,
    )
    .unwrap();
    let catalog = doc.to_json_schema("P").unwrap();
    assert!(catalog.contains(r#""description":"Read \"n\" values""#));
    let body = |name, part| {
        Codec::new(&doc, &[], "P", name, part)
            .unwrap()
            .json_schema()
    };
    let input = body("read", Part::Arguments);
    let output = body("read", Part::Return);
    assert!(catalog.contains(&format!(r#""inputSchema":{input},"outputSchema":{output}"#)));
    assert!(input.contains(r#""required":["n","filter"],"additionalProperties":false"#));
    assert!(input.contains(r#""minimum":0,"maximum":65535"#));
    assert!(input.contains(
        r#""anyOf":[{"type":"null"},{"type":"object","additionalProperties":{"type":"array""#
    ));
    assert!(output.contains(r#""minItems":2,"maxItems":2"#));
    assert!(output.contains(r#""oneOf":[{"const":"Missing"}"#));
    assert!(output.contains(r#""_0":{"type":"integer","minimum":-128,"maximum":127}"#));
    assert_eq!(body("close", Part::Return), r#"{"type":"null"}"#);
    assert_eq!(
        body("close", Part::Arguments),
        r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"#
    );
}

#[test]
fn resolves_graph_only_with_the_declared_realm_version() {
    let graph = parse_and_validate(include_str!("../../../axi/axon.sysgraph.axi")).unwrap();
    let mut realm = parse_and_validate(include_str!("../../../axi/axon.realm.axi")).unwrap();
    let catalog = graph.json_schema_with_imports("Graph", &[&realm]).unwrap();
    assert!(catalog.contains(r#""instances":{"type":"array","items":{"type":"object""#));
    realm.package_version += 1;
    assert_eq!(
        graph.json_schema_with_imports("Graph", &[&realm]),
        Err(Error::UnknownType)
    );
    assert_eq!(
        graph.json_schema_with_imports("Graph", &[]),
        Err(Error::UnknownType)
    );
}
