//! Source generation for one protocol per Rust module.
mod schema;
use crate::{
    Document, Field, TypeDecl, TypeExpr,
    dynamic::{Codec, Part},
    parse_type, type_name,
};
use alloc::{collections::BTreeSet, format, string::String, vec::Vec};
use core::fmt::Write;

// Never interpolate arbitrary IDL text into an identifier or path.
fn ident(name: &str) -> Option<String> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || matches!(name, "_" | "Self" | "self" | "super" | "crate")
    {
        return None;
    }
    Some(match name {
        "as" | "async" | "await" | "break" | "const" | "continue" | "dyn" | "else" | "enum"
        | "extern" | "false" | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop" | "match"
        | "mod" | "move" | "mut" | "pub" | "ref" | "return" | "static" | "struct" | "trait"
        | "true" | "type" | "unsafe" | "use" | "where" | "while" | "abstract" | "become"
        | "box" | "do" | "final" | "gen" | "macro" | "override" | "priv" | "try" | "typeof"
        | "unsized" | "virtual" | "yield" => format!("r#{name}"),
        _ => name.into(),
    })
}

struct Generator<'a> {
    imports: &'a [&'a Document],
    emitted: BTreeSet<String>,
    has_messages: bool,
    output: String,
}

impl Generator<'_> {
    fn ty(&mut self, doc: &Document, ty: &TypeExpr) -> Option<String> {
        let mut arg = |i: usize| self.ty(doc, ty.arguments.get(i)?);
        let item = match ty.name.as_str() {
            "()" | "bool" | "u8" | "u16" | "u32" | "u64" | "i8" | "i16" | "i32" | "i64" | "f32"
            | "f64" => ty.name.clone(),
            "string" => "alloc::string::String".into(),
            "bytes" => "__wire::Bytes".into(),
            "vec" => format!("alloc::vec::Vec<{}>", arg(0)?),
            "map" => format!("alloc::collections::BTreeMap<{}, {}>", arg(0)?, arg(1)?),
            "option" => format!("core::option::Option<{}>", arg(0)?),
            "Result" => format!("core::result::Result<{}, {}>", arg(0)?, arg(1)?),
            "[]" => arg(0)?,
            "handle" | "slot" => "__wire::HandleIndex".into(),
            "channel" => {
                // Both directions carry messages, but only the index travels on this wire.
                arg(0)?;
                arg(1)?;
                "__wire::HandleIndex".into()
            }
            name => {
                let (owner, local) = if let Some((pkg, local)) = name.rsplit_once('.') {
                    let import = doc.imports.iter().find(|i| i.path == pkg)?;
                    let owner = self
                        .imports
                        .iter()
                        .copied()
                        .find(|d| d.package == pkg && d.package_version == import.version)?;
                    (owner, local)
                } else {
                    (doc, name)
                };
                let decl = owner.types.iter().find(|t| type_name(t) == local)?;
                let name = ident(local)?;
                let key = format!("{}@{}.{}", owner.package, owner.package_version, local);
                if self.emitted.insert(key) {
                    // Refuse ambiguous local aliases rather than silently binding
                    // a qualified type to another package's declaration.
                    if !self.emitted.insert(name.clone()) {
                        return None;
                    }
                    self.has_messages |= !matches!(decl, TypeDecl::Resource { .. });
                    match decl {
                        TypeDecl::Resource { base, .. } => {
                            if let Some(base) = base {
                                self.ty(owner, &parse_type(base).ok()?)?;
                            }
                            writeln!(self.output, "pub type {name} = __wire::HandleIndex;").ok()?
                        }
                        TypeDecl::Struct { fields, .. } => {
                            let members = self.fields(owner, fields)?;
                            self.record(&name, &members)?;
                        }
                        TypeDecl::Enum { variants, .. } => {
                            let mut cases = Vec::new();
                            for v in variants {
                                cases.push((ident(&v.name)?, self.fields(owner, &v.fields)?));
                            }
                            self.enumeration(&name, &cases)?;
                        }
                    }
                }
                name
            }
        };
        Some(if let Some(n) = ty.array_len {
            format!("[{item}; {n}]")
        } else {
            item
        })
    }

    fn fields(&mut self, doc: &Document, fields: &[Field]) -> Option<Fields> {
        fields
            .iter()
            .map(|f| Some((ident(&f.name)?, self.ty(doc, &parse_type(&f.ty).ok()?)?)))
            .collect()
    }

    fn record(&mut self, name: &str, fields: &Fields) -> Option<()> {
        let out = &mut self.output;
        writeln!(
            out,
            "#[derive(Debug, Clone, PartialEq)]\npub struct {name} {{"
        )
        .ok()?;
        for (field, ty) in fields {
            writeln!(out, "    pub {field}: {ty},").ok()?;
        }
        writeln!(out,"}}\nimpl __Message for {name} {{\n    const WIDTH: usize = {};\n    const HAS_HANDLES: bool = {};",width(fields),handles(fields)).ok()?;
        out.push_str(WRITE);
        for (field, ty) in fields {
            writeln!(out,"        self.{field}.write(__e, __at)?; let __at = __at + <{ty} as __Message>::WIDTH;").ok()?;
        }
        out.push_str("        Ok(())\n    }\n");
        out.push_str(READ);
        read_fields(out, fields);
        writeln!(
            out,
            "        Ok(Self {{ {} }})\n    }}\n}}",
            bindings(fields)
        )
        .ok()?;
        Some(())
    }

    fn enumeration(&mut self, name: &str, cases: &[(String, Fields)]) -> Option<()> {
        let out = &mut self.output;
        writeln!(
            out,
            "#[derive(Debug, Clone, PartialEq)]\npub enum {name} {{"
        )
        .ok()?;
        for (variant, fields) in cases {
            write!(out, "    {variant}").ok()?;
            if !fields.is_empty() {
                out.push_str(" { ");
                for (f, t) in fields {
                    write!(out, "{f}: {t}, ").ok()?;
                }
                out.push('}');
            }
            out.push_str(",\n");
        }
        writeln!(
            out,
            "}}\nimpl __Message for {name} {{\n    const WIDTH: usize = {{ let mut max = 0;"
        )
        .ok()?;
        for (_, fields) in cases {
            writeln!(
                out,
                "        let n = {}; if n > max {{ max = n; }}",
                width(fields)
            )
            .ok()?;
        }
        let has_handles = handles(cases.iter().flat_map(|(_, fields)| fields));
        writeln!(
            out,
            "        4 + max\n    }};\n    const HAS_HANDLES: bool = {has_handles};"
        )
        .ok()?;
        out.push_str(WRITE);
        out.push_str("        match self {\n");
        for (tag, (variant, fields)) in cases.iter().enumerate() {
            writeln!(out,"            Self::{variant} {{ {} }} => {{ __e.tag(__at, {tag})?; let __at = __at + 4;",bindings(fields)).ok()?;
            for (i, (_, t)) in fields.iter().enumerate() {
                writeln!(out,"                __v{i}.write(__e, __at)?; let __at = __at + <{t} as __Message>::WIDTH;").ok()?;
            }
            out.push_str("            }\n");
        }
        out.push_str("        }\n        Ok(())\n    }\n");
        out.push_str(READ);
        out.push_str("        match __d.tag(__at)? {\n");
        for (tag, (variant, fields)) in cases.iter().enumerate() {
            writeln!(
                out,
                "            {tag} => {{ let __end = __at + Self::WIDTH; let __at = __at + 4;"
            )
            .ok()?;
            read_fields(out, fields);
            writeln!(out,"                __d.zero(__at, __end - __at)?; Ok(Self::{variant} {{ {} }})\n            }}",bindings(fields)).ok()?;
        }
        out.push_str(
            "            _ => Err(__axi::dynamic::Error::InvalidWire),\n        }\n    }\n}\n",
        );
        Some(())
    }
}

type Fields = Vec<(String, String)>;
const WRITE: &str =
    "    fn write(&self, __e: &mut __wire::Encoder, __at: usize) -> __wire::WireResult<()> {\n";
const READ: &str =
    "    fn read(__d: &mut __wire::Decoder<'_>, __at: usize) -> __wire::WireResult<Self> {\n";
fn width(fields: &Fields) -> String {
    if fields.is_empty() {
        return "0".into();
    }
    fields
        .iter()
        .map(|(_, t)| format!("<{t} as __Message>::WIDTH"))
        .collect::<Vec<_>>()
        .join(" + ")
}
fn handles<'a>(fields: impl IntoIterator<Item = &'a (String, String)>) -> String {
    let types: BTreeSet<_> = fields.into_iter().map(|(_, t)| t).collect();
    if types.is_empty() {
        return "false".into();
    }
    types
        .into_iter()
        .map(|t| format!("<{t} as __Message>::HAS_HANDLES"))
        .collect::<Vec<_>>()
        .join(" || ")
}
fn bindings(fields: &Fields) -> String {
    fields
        .iter()
        .enumerate()
        .map(|(i, (name, _))| format!("{name}: __v{i}, "))
        .collect()
}
fn read_fields(out: &mut String, fields: &Fields) {
    for (i, (_, t)) in fields.iter().enumerate() {
        writeln!(out,"        let __v{i} = <{t} as __Message>::read(__d, __at)?; let __at = __at + <{t} as __Message>::WIDTH;").unwrap();
    }
}
fn docs(out: &mut String, text: Option<&str>, indent: &str) {
    if let Some(text) = text {
        for line in text.lines() {
            writeln!(out, "{indent}/// {line}").unwrap();
        }
    }
}

pub(super) fn generate_types(
    doc: &Document,
    names: &[&str],
    imports: &[&Document],
) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut g = Generator {
        imports,
        emitted: BTreeSet::new(),
        has_messages: false,
        output: String::from(
            "extern crate alloc;\nuse axon_axi as __axi;\nuse __axi::message as __wire;\n",
        ),
    };
    for &name in names {
        doc.types.iter().find(|decl| type_name(decl) == name)?;
        Codec::for_type(doc, imports, name).ok()?;
        g.ty(doc, &parse_type(name).ok()?)?;
    }
    if g.has_messages {
        g.output.push_str("use __axi::Message as __Message;\n");
    }
    Some(g.output)
}

pub(super) fn generate(doc: &Document, protocol: &str, imports: &[&Document]) -> Option<String> {
    let p = doc.protocols.iter().find(|p| p.name == protocol)?;
    let mut g = Generator {
        imports,
        emitted: BTreeSet::new(),
        has_messages: false,
        output: String::from(
            "extern crate alloc;\nuse axon_axi::{self as __axi, Message as __Message, message as __wire, rpc::Packet as __Packet};\n",
        ),
    };
    let mut server = String::new();
    docs(&mut server, p.docs.as_deref(), "");
    let prefix = ident(protocol)?;
    writeln!(
        server,
        "#[allow(async_fn_in_trait)]\npub trait {prefix}Server {{"
    )
    .ok()?;
    let mut resource_server = String::new();
    docs(&mut resource_server, p.docs.as_deref(), "");
    writeln!(
        resource_server,
        "#[allow(async_fn_in_trait)]\npub trait {prefix}ResourceServer<H> {{"
    )
    .ok()?;
    let mut client = format!(
        "pub struct {prefix}Client<S> {{ pub slot: S }}
impl<S: __axi::rpc::Inspect> __axi::rpc::Reflect for {prefix}Client<S> {{
    type Error = S::Error;
    fn schema(&self) -> core::result::Result<&'static __schema::ProtocolSchema, __axi::rpc::CallError<S::Error>> {{
        let id = self.slot.protocol_id().map_err(__axi::rpc::CallError::Transport)?;
        if id != PROTOCOL_ID {{ return Err(__axi::rpc::CallError::Body(__axi::dynamic::Error::UnknownProtocol)); }}
        Ok(&SCHEMA)
    }}
}}
impl<S: __axi::rpc::Slot> {prefix}Client<S> {{\n"
    );
    let mut resource_client = format!("impl<S: __axi::rpc::ResourceSlot> {prefix}Client<S> {{\n");
    let mut dispatch = format!(
        "pub async fn dispatch(server: &impl {prefix}Server, protocol: u32, ordinal: u16, body: &[u8]) -> __wire::WireResult<alloc::vec::Vec<u8>> {{\n"
    );
    let mut resource_dispatch = format!(
        "pub async fn dispatch_resources<H>(server: &impl {prefix}ResourceServer<H>, protocol: u32, ordinal: u16, packet: __Packet<alloc::vec::Vec<u8>, H>) -> __wire::WireResult<__Packet<alloc::vec::Vec<u8>, H>> {{\n"
    );
    for out in [&mut dispatch, &mut resource_dispatch] {
        out.push_str("    if protocol != PROTOCOL_ID as u32 { return Err(__axi::dynamic::Error::UnknownProtocol); }\n    match ordinal {\n");
    }
    writeln!(g.output, "pub const PROTOCOL_ID: u64 = {};", p.id).ok()?;
    schema::emit(&mut g.output, doc, p);
    for (index, m) in p.methods.iter().enumerate() {
        let ordinal = u16::try_from(index).ok()?;
        for part in [Part::Arguments, Part::Return] {
            Codec::new(doc, imports, protocol, &m.name, part).ok()?;
        }
        let method = ident(&m.name)?;
        // A slot may implement both transports, so both sets of inherent
        // client methods must share a single namespace.
        if !g.emitted.insert(format!("client.{}", m.name))
            || !g.emitted.insert(format!("client.{}_resources", m.name))
        {
            return None;
        }
        let base: String = m
            .name
            .split('_')
            .filter(|s| !s.is_empty())
            .map(|s| format!("{}{}", s[..1].to_ascii_uppercase(), &s[1..]))
            .collect();
        let request = format!("{base}Request");
        let response = format!("{base}Response");
        if !g.emitted.insert(request.clone()) || !g.emitted.insert(response.clone()) {
            return None;
        }
        let fields = g.fields(doc, &m.arguments)?;
        let result = g.ty(doc, &parse_type(m.result.as_deref().unwrap_or("()")).ok()?)?;
        g.record(&request, &fields)?;
        writeln!(g.output, "pub type {response} = {result};").ok()?;
        for out in [
            &mut server,
            &mut client,
            &mut resource_server,
            &mut resource_client,
        ] {
            docs(out, m.docs.as_deref(), "    ");
        }
        writeln!(
            server,
            "    async fn {method}(&self, request: {request}) -> {response};"
        )
        .ok()?;
        writeln!(client,"    pub async fn {method}(&self, request: {request}) -> core::result::Result<{response}, __axi::rpc::CallError<S::Error>> {{\n        __axi::rpc::invoke(&self.slot, PROTOCOL_ID as u32, {ordinal}, request).await\n    }}").ok()?;
        let call = format!("server.{method}({request}::decode(body)?).await");
        let reply = if result == "()" {
            format!("{call}; ().encode()")
        } else {
            format!("{call}.encode()")
        };
        writeln!(dispatch,"        {ordinal} => {{\n            if {request}::HAS_HANDLES || {response}::HAS_HANDLES {{ return Err(__axi::dynamic::Error::InvalidSchema); }}\n            {reply}\n        }}").ok()?;

        writeln!(resource_server,
            "    async fn {method}(&self, request: __Packet<{request}, H>) -> __Packet<{response}, H>;"
        ).ok()?;
        writeln!(resource_client,
            "    pub async fn {method}_resources(&self, request: __Packet<{request}, S::Handle>) -> core::result::Result<__Packet<{response}, S::Handle>, __axi::rpc::CallError<S::Error>> {{
        __axi::rpc::invoke_resources(&self.slot, PROTOCOL_ID as u32, {ordinal}, request).await
    }}"
        ).ok()?;
        writeln!(
            resource_dispatch,
            "        {ordinal} => server.{method}(packet.decode::<{request}>()?).await.encode(),"
        )
        .ok()?;
    }
    for out in [server, resource_server, client, resource_client] {
        g.output.push_str(&out);
        g.output.push_str("}\n");
    }
    for out in [dispatch, resource_dispatch] {
        g.output.push_str(&out);
        g.output
            .push_str("        _ => Err(__axi::dynamic::Error::UnknownMethod),\n    }\n}\n");
    }
    Some(g.output)
}
