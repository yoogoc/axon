use axon_axi::{
    Document,
    dynamic::{Codec, Error, Part, Revision, Transcoder},
    parse_and_validate,
};

fn contract(extra: &str) -> Document {
    parse_and_validate(&format!(
        "package p; struct Row {{ label: string {extra} }}
        enum State {{ Off, On(level:u8) }}
        protocol Table {{ put(rows:vec<Row>, suffix:string) -> Result<map<string,Row>,State>; }}"
    ))
    .unwrap()
}
fn codec(doc: &Document, part: Part) -> Codec<'_> {
    Codec::new(doc, &[], "Table", "put", part).unwrap()
}
fn conversion<'a>(a: &'a Document, b: &'a Document, part: Part) -> Result<Transcoder<'a>, Error> {
    Transcoder::new(a.into(), b.into(), "Table", "put", part)
}

#[test]
fn both_directions_relocate_tails_in_vectors_maps_and_unions() {
    let old = contract("");
    let new = contract(", size:u32, label2:string, state:State, data:bytes, maybe:option<u64>");
    for (part, original, expected, rich) in [
        (
            Part::Arguments,
            r#"{"rows":[{"label":"a"},{"label":"雪"}],"suffix":"z"}"#,
            r#"{"rows":[{"label":"a","size":0,"label2":"","state":"Off","data":[],"maybe":null},{"label":"雪","size":0,"label2":"","state":"Off","data":[],"maybe":null}],"suffix":"z"}"#,
            r#"{"rows":[{"label":"a","size":5,"label2":"test","state":{"On":{"level":3}},"data":[7],"maybe":42},{"label":"雪","size":1,"label2":"s","state":"Off","data":[],"maybe":null}],"suffix":"z"}"#,
        ),
        (
            Part::Return,
            r#"{"Ok":{"x":{"label":"hi"}}}"#,
            r#"{"Ok":{"x":{"label":"hi","size":0,"label2":"","state":"Off","data":[],"maybe":null}}}"#,
            r#"{"Ok":{"x":{"label":"hi","size":1,"label2":"!","state":"Off","data":[1],"maybe":8}}}"#,
        ),
    ] {
        let a = codec(&old, part).encode(original).unwrap();
        let b = codec(&new, part).encode(rich).unwrap();
        let up = conversion(&old, &new, part).unwrap();
        let down = conversion(&new, &old, part).unwrap();
        assert_eq!(up.decode(&a).unwrap(), expected);
        assert_eq!(
            up.transcode(&a).unwrap(),
            codec(&new, part).encode(expected).unwrap()
        );
        assert_eq!(down.transcode(&b).unwrap(), a);
        assert_eq!(down.decode(&b).unwrap(), original);
        for n in 0..b.len() {
            assert!(down.decode(&b[..n]).is_err());
        }
        let mut bad = b;
        *bad.last_mut().unwrap() = 1;
        assert_eq!(down.decode(&bad), Err(Error::InvalidWire));
    }
}

#[test]
fn refuses_ambiguous_contracts_and_never_invents_capabilities() {
    let old = contract("");
    let changed = contract(", count:u32");
    let mut major = old.clone();
    major.package_version = 2;
    for other in [&major, &contract(", count:i32"), &contract(", other:u32")] {
        assert!(matches!(
            conversion(&changed, other, Part::Arguments),
            Err(Error::InvalidSchema)
        ));
    }
    let wire = codec(&old, Part::Arguments)
        .encode(r#"{"rows":[{"label":""}],"suffix":""}"#)
        .unwrap();
    let new = contract(", resource:handle<Vmo>");
    assert_eq!(
        conversion(&old, &new, Part::Arguments)
            .unwrap()
            .decode(&wire),
        Err(Error::InvalidSchema)
    );
    let new = contract(", resource:option<handle<Vmo>>");
    assert_eq!(
        conversion(&old, &new, Part::Arguments)
            .unwrap()
            .decode(&wire)
            .unwrap(),
        r#"{"rows":[{"label":"","resource":null}],"suffix":""}"#
    );
    let huge = contract(", expanded:[[();32];32]");
    assert_eq!(
        conversion(&old, &huge, Part::Arguments)
            .unwrap()
            .decode(&wire),
        Err(Error::LimitExceeded)
    );
}

#[test]
fn appended_fields_require_explicit_transcoding_before_typed_decode() {
    let old = parse_and_validate(
        "package axon.realm; enum RestartPolicy { Never } \
         struct Service { key:string, protocol:string } \
         struct Manifest { name:string, plugin:string, provides:vec<Service>, \
         injects:vec<Service>, restart:RestartPolicy, config:bytes } \
         protocol Manager { apply(manifest:Manifest); }",
    )
    .unwrap();
    let new = parse_and_validate(
        "package axon.realm; enum RestartPolicy { Never } \
         struct Service { key:string, protocol:string } \
         struct Manifest { name:string, plugin:string, provides:vec<Service>, \
         injects:vec<Service>, restart:RestartPolicy, config:bytes, \
         intercepts:vec<Service> } \
         protocol Manager { apply(manifest:Manifest); }",
    )
    .unwrap();
    let old_codec = Codec::new(&old, &[], "Manager", "apply", Part::Arguments).unwrap();
    let body = old_codec
        .encode(
            r#"{"manifest":{"name":"net","plugin":"p","provides":[],"injects":[],"restart":"Never","config":[]}}"#,
        )
        .unwrap();
    let new_codec = Codec::new(&new, &[], "Manager", "apply", Part::Arguments).unwrap();
    assert!(new_codec.decode(&body).is_err());
    let transcoder = Transcoder::new(
        (&old).into(),
        (&new).into(),
        "Manager",
        "apply",
        Part::Arguments,
    )
    .unwrap();
    assert_eq!(
        transcoder.decode(&body).unwrap(),
        r#"{"manifest":{"name":"net","plugin":"p","provides":[],"injects":[],"restart":"Never","config":[],"intercepts":[]}}"#
    );
}

#[test]
fn resolves_each_sides_imports_and_rejects_incompatible_imported_layouts() {
    let api =
        parse_and_validate("package api; import dep @1; protocol S { get() -> dep.Row; }").unwrap();
    let old = parse_and_validate("package dep; struct Row { name:string }").unwrap();
    let new = parse_and_validate("package dep; struct Row { name:string, n:i16 }").unwrap();
    let bad = parse_and_validate("package dep; struct Row { name:bytes }").unwrap();
    let bytes = Codec::new(&api, &[&old], "S", "get", Part::Return)
        .unwrap()
        .encode(r#"{"name":"abc"}"#)
        .unwrap();
    let from = Revision {
        document: &api,
        imports: &[&old],
    };
    for (other, ok) in [(&new, true), (&bad, false)] {
        let to = Revision {
            document: &api,
            imports: &[other],
        };
        let result =
            Transcoder::new(from, to, "S", "get", Part::Return).and_then(|t| t.decode(&bytes));
        if ok {
            assert_eq!(result.unwrap(), r#"{"name":"abc","n":0}"#);
        } else {
            assert_eq!(result, Err(Error::InvalidSchema));
        }
    }
}
