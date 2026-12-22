use axon_axi::parse_and_validate;

#[test]
fn socket_includes_package_types_and_only_selected_methods() {
    let doc = parse_and_validate(include_str!("../../../axi/axon.net.axi")).unwrap();
    let md = doc.to_markdown("Socket").unwrap();
    assert!(md.starts_with(&format!(
        "# Socket\n\nProtocol ID: `{}`",
        doc.protocols[0].id
    )));
    assert!(md.contains("Package: `axon.net @1`"));
    assert!(!md.contains("## Imports"));
    assert!(md.contains(
        "### enum `IpAddr`\n\n- `V4`\n  - `octets`: `[u8;4]`\n- `V6`\n  - `octets`: `[u8;16]`"
    ));
    assert!(md.contains("### struct `SocketAddr`\n\n- `ip`: `IpAddr`\n- `port`: `u16`"));
    assert!(md.contains("### resource `Stream`\n\nBase: `channel<IoOp, IoDone>`"));
    assert!(md.contains("## connect\n\nOrdinal: `0`"));
    assert!(md.contains("Arguments:\n- `addr`: `SocketAddr`\n- `timeout_ms`: `u32`"));
    assert!(md.contains("Returns: `Result<Stream, NetError>`"));
    assert!(
        md.contains("## local_addr\n\nOrdinal: `1`\n\nAnnotations: `@effect(read)` `@idempotent`")
    );
    assert!(!md.contains("## lookup"));
    assert!(!md.contains("## addresses"));
    let resolver = doc.to_markdown("Resolver").unwrap();
    assert!(resolver.contains("## lookup\n\nOrdinal: `0`"));
    assert!(!resolver.contains("## connect"));
    assert_eq!(doc.to_markdown("Missing"), None);
}

#[test]
fn graph_lists_declared_imports_without_resolving_them() {
    let doc = parse_and_validate(include_str!("../../../axi/axon.sysgraph.axi")).unwrap();
    let md = doc.to_markdown("Graph").unwrap();
    assert!(md.contains("## Imports\n\n- `axon.realm @1`"));
    assert!(md.contains("### struct `Snapshot`\n\n- `realm`: `axon.realm.Realm`"));
    assert!(md.contains("- `bindings`: `vec<Binding>`"));
}

#[test]
fn preserves_multiline_docs_and_all_annotations_in_source_order() {
    let doc = parse_and_validate(
        r#"package example @3;
        import common @2;
        import other;
        /// 示例
        /// Second line.
        protocol P {
            /// Old method.
            ///
            /// Use the new method instead.
            @effect(destructive) @idempotent @requires_approval @cost(cpu=2, io=5)
            @deprecated("请改用 \"new\"。") @since(4) old();
        }
        enum State { Idle, Busy(u32, bool) }
        resource Token;
        "#,
    )
    .unwrap();
    let md = doc.to_markdown("P").unwrap();
    assert!(md.contains("Package: `example @3`"));
    assert!(md.contains("- `common @2`\n- `other @1`"));
    assert!(md.contains("示例\nSecond line."));
    assert!(md.contains("Old method.\n\nUse the new method instead."));
    assert!(md.contains(r#"Annotations: `@effect(destructive)` `@idempotent` `@requires_approval` `@cost(cpu=2, io=5)` `@deprecated("请改用 \"new\"。")` `@since(4)`"#));
    assert!(md.contains("- `Idle`\n- `Busy`\n  - `_0`: `u32`\n  - `_1`: `bool`"));
    assert!(md.contains("### resource `Token`"));
    for absent in ["Base:", "Arguments:", "Returns:"] {
        assert!(!md.contains(absent));
    }
}

#[test]
fn programmatic_names_and_types_cannot_break_headings_or_spans() {
    let mut doc = parse_and_validate("package p; protocol P { f(a: u32) -> bool; }").unwrap();
    let method = &mut doc.protocols[0].methods[0];
    method.name = "f\n## extra".into();
    method.arguments[0].ty = "u32`\r\n# extra".into();
    let md = doc.to_markdown("P").unwrap();
    assert!(md.contains("## `f\\u000a## extra`"));
    assert!(md.contains("- `a`: `u32\\u0060\\u000d\\u000a# extra`"));
}

#[test]
fn comments_and_quoted_reasons_cannot_inject_markdown_blocks() {
    let doc = parse_and_validate(
        r#"package p;
        /// # Heading <b> & **bold**
        /// 1. [link](url) | `code`
        protocol P {
            /// > quote
            /// ```html
            /// <script>alert(1)</script>
            @deprecated("old`\n## injected\r\n```\\end") old();
        }"#,
    )
    .unwrap();
    let md = doc.to_markdown("P").unwrap();
    assert!(md.contains(r"\# Heading &lt;b&gt; &amp; \*\*bold\*\*"));
    assert!(md.contains(r"1\. \[link\]\(url\) \| \`code\`"));
    assert!(md.contains("&gt; quote\n\\`\\`\\`html\n&lt;script&gt;"));
    let reason = md
        .lines()
        .find(|line| line.starts_with("Annotations:"))
        .unwrap();
    assert_eq!(reason.matches('`').count(), 2);
    assert_eq!(reason.matches("\\u0060").count(), 4);
    assert!(reason.contains(r"\n## injected\r\n"));
    assert!(!md.contains("\n## injected"));
    assert!(!md.contains("<script>"));
}
