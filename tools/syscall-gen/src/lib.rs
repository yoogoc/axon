//! Build-time only: one strict schema produces both sides of the wire contract.
use serde::Deserialize;
use std::{collections::BTreeSet, fmt::Write, path::Path};

#[derive(Clone, Copy)]
pub enum Output {
    Abi,
    Kernel,
    User,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schema {
    version: u32,
    common_errors: Vec<String>,
    syscall: Vec<Call>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    number: u32,
    name: String,
    args: Vec<Param>,
    returns: Vec<Param>,
    rights: Vec<Right>,
    errors: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Param {
    name: String,
    #[serde(rename = "type")]
    ty: Type,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Right {
    arg: String,
    flags: Vec<String>,
}
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Type {
    U64,
    U32,
    Handle,
    Rights,
    Instant,
}
impl Type {
    fn rust(self) -> &'static str {
        match self {
            Self::U64 => "u64",
            Self::U32 => "u32",
            Self::Handle => "axon_abi::Handle",
            Self::Rights => "axon_abi::Rights",
            Self::Instant => "axon_abi::Instant",
        }
    }
    fn encode(self, value: &str) -> String {
        match self {
            Self::U64 => value.into(),
            Self::U32 => format!("u64::from({value})"),
            Self::Handle => format!("u64::from({value}.as_raw())"),
            Self::Rights => format!("u64::from({value}.bits())"),
            Self::Instant => format!("{value}.0"),
        }
    }
    fn decode(self, value: &str, error: &str) -> String {
        let narrow = format!("u32::try_from({value}).map_err(|_| {error})?");
        match self {
            Self::U64 => value.into(),
            Self::U32 => narrow,
            Self::Handle => format!("axon_abi::Handle::from_raw({narrow})"),
            Self::Rights => format!("axon_abi::Rights::from_bits({narrow}).ok_or({error})?"),
            Self::Instant => format!("axon_abi::Instant({value})"),
        }
    }
}
const ERRORS: &[&str] = &[
    "INVALID_ARGS",
    "BAD_HANDLE",
    "ACCESS_DENIED",
    "NO_MEMORY",
    "NO_RESOURCES",
    "BAD_STATE",
    "TIMED_OUT",
    "SHOULD_WAIT",
    "PEER_CLOSED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "INVALID_ADDRESS",
    "NOT_SUPPORTED",
    "CANCELED",
    "PROTOCOL_MISMATCH",
];
const RIGHTS: &[&str] = &[
    "READ", "WRITE", "EXEC", "MAP", "DUP", "TRANSFER", "SIGNAL", "WAIT", "REVOKE", "INSPECT",
    "MANAGE",
];
fn identifier(value: &str) -> bool {
    // Reject Rust keywords and generator-local names, in addition to injection.
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && ![
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match",
            "mod", "move", "mut", "pub", "ref", "return", "self", "static", "struct", "super",
            "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become",
            "box", "do", "final", "macro", "override", "priv", "try", "typeof", "unsized",
            "virtual", "yield", "call", "handler", "reply", "values", "invoke",
        ]
        .contains(&value)
}
fn named_set(values: &[String], allowed: &[&str]) -> bool {
    let mut seen = BTreeSet::new();
    values
        .iter()
        .all(|v| allowed.contains(&v.as_str()) && seen.insert(v))
}
fn validate(schema: &Schema) -> Result<(), String> {
    if schema.version != 1 || schema.syscall.is_empty() {
        return Err("expected schema version 1 with at least one syscall".into());
    }
    if !named_set(&schema.common_errors, ERRORS)
        || ["INVALID_ARGS", "BAD_STATE", "NOT_SUPPORTED"]
            .iter()
            .any(|name| !schema.common_errors.iter().any(|e| e == name))
    {
        return Err("invalid common_errors (must include wire/dispatch errors)".into());
    }
    let mut numbers = BTreeSet::new();
    let mut names = BTreeSet::new();
    for call in &schema.syscall {
        let fail = |reason| Err(format!("{}: {reason}", call.name));
        if !identifier(&call.name) || !names.insert(&call.name) || !numbers.insert(call.number) {
            return fail("invalid/duplicate name or number");
        }
        if call.args.len() > 8 || call.returns.len() > 7 {
            return fail("register budget exceeded (8 arguments, 7 return values)");
        }
        for params in [&call.args, &call.returns] {
            let mut seen = BTreeSet::new();
            if params
                .iter()
                .any(|p| !identifier(&p.name) || !seen.insert(&p.name))
            {
                return fail("invalid/duplicate parameter name");
            }
        }
        let mut checked = BTreeSet::new();
        for right in &call.rights {
            if !call
                .args
                .iter()
                .any(|p| p.name == right.arg && p.ty == Type::Handle)
                || !checked.insert(&right.arg)
                || !named_set(&right.flags, RIGHTS)
            {
                return fail("invalid rights requirement");
            }
        }
        if call
            .args
            .iter()
            .any(|p| p.ty == Type::Handle && !checked.contains(&p.name))
        {
            return fail("each handle needs an explicit rights requirement (possibly empty)");
        }
        let errors = schema
            .common_errors
            .iter()
            .chain(&call.errors)
            .cloned()
            .collect::<Vec<_>>();
        if !named_set(&errors, ERRORS) {
            return fail("invalid/duplicate error code");
        }
    }
    Ok(())
}
fn params(call: &Call) -> String {
    call.args
        .iter()
        .map(|p| format!("{}: {}", p.name, p.ty.rust()))
        .collect::<Vec<_>>()
        .join(", ")
}
fn names(call: &Call) -> String {
    call.args
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
fn tuple(items: &[String]) -> String {
    match items {
        [] => "()".into(),
        [one] => one.clone(),
        _ => format!("({},)", items.join(", ")),
    }
}
fn returns(call: &Call) -> String {
    if call.returns.len() >= 5 {
        return format!(
            "Result<axon_abi::syscall::results::{}, axon_abi::Status>",
            call.name.to_uppercase()
        );
    }
    format!(
        "Result<{}, axon_abi::Status>",
        tuple(
            &call
                .returns
                .iter()
                .map(|p| p.ty.rust().into())
                .collect::<Vec<_>>()
        )
    )
}
fn abi(schema: &Schema, out: &mut String) {
    out.push_str("pub mod results {\n");
    for c in &schema.syscall {
        if c.returns.len() >= 5 {
            let types = c
                .returns
                .iter()
                .map(|p| p.ty.rust().into())
                .collect::<Vec<_>>();
            writeln!(
                out,
                "#[allow(non_camel_case_types)] pub type {} = {};",
                c.name.to_uppercase(),
                tuple(&types)
            )
            .unwrap();
        }
    }
    out.push_str("}\n");
    out.push_str("pub mod number {\n");
    for c in &schema.syscall {
        writeln!(
            out,
            "pub const {}: u64 = {};",
            c.name.to_uppercase(),
            c.number
        )
        .unwrap();
    }
    out.push_str("}\npub const CALLS: &[Metadata] = &[\n");
    for c in &schema.syscall {
        writeln!(
            out,
            "Metadata {{ name: {:?}, number: {}, args: &[",
            c.name, c.number
        )
        .unwrap();
        for p in &c.args {
            writeln!(
                out,
                "Parameter {{ name: {:?}, ty: WireType::{:?} }},",
                p.name, p.ty
            )
            .unwrap();
        }
        out.push_str("], returns: &[\n");
        for p in &c.returns {
            writeln!(
                out,
                "Parameter {{ name: {:?}, ty: WireType::{:?} }},",
                p.name, p.ty
            )
            .unwrap();
        }
        out.push_str("], rights: &[\n");
        for r in &c.rights {
            let index = c.args.iter().position(|p| p.name == r.arg).unwrap();
            let flags = r
                .flags
                .iter()
                .fold("axon_abi::Rights::NONE".to_owned(), |s, f| {
                    format!("{s}.union(axon_abi::Rights::{f})")
                });
            writeln!(out, "Requirement {{ argument: {index}, rights: {flags} }},").unwrap();
        }
        out.push_str("], errors: &[\n");
        for e in schema.common_errors.iter().chain(&c.errors) {
            writeln!(out, "axon_abi::Status::{e},").unwrap();
        }
        out.push_str("] },\n");
    }
    out.push_str("];\npub mod request {\nuse super::*;\n");
    for c in &schema.syscall {
        writeln!(
            out,
            "#[allow(clippy::too_many_arguments)]\npub fn {}({}) -> Call {{\nCall {{ number: number::{}, args: [",
            c.name,
            params(c),
            c.name.to_uppercase()
        )
        .unwrap();
        for i in 0..8 {
            writeln!(
                out,
                "{},",
                c.args.get(i).map_or("0".into(), |p| p.ty.encode(&p.name))
            )
            .unwrap();
        }
        out.push_str("] } }\n");
    }
    out.push_str("}\npub mod response {\nuse super::*;\n");
    for c in &schema.syscall {
        let values = c
            .returns
            .iter()
            .enumerate()
            .map(|(i, p)| {
                p.ty.decode(
                    &format!("reply.registers[{}]", i + 1),
                    "axon_abi::Status::BAD_STATE",
                )
            })
            .collect::<Vec<_>>();
        let result = tuple(&values);
        writeln!(
            out,
            "pub fn {}(reply: Reply) -> {} {{ reply.status()?; let value = {result}; Ok(value) }}",
            c.name,
            returns(c)
        )
        .unwrap();
    }
    out.push_str("}\n");
}
fn kernel(schema: &Schema, out: &mut String) {
    out.push_str("/// Handlers must perform capability/lifetime checks at the operation itself.\n/// Schema rights are documentation, never proof of a completed authorization.\n#[allow(clippy::too_many_arguments)]\npub trait Handler {\n");
    for c in &schema.syscall {
        for right in &c.rights {
            writeln!(
                out,
                "/// Required rights on `{}`: {}.",
                right.arg,
                if right.flags.is_empty() {
                    "none".into()
                } else {
                    right.flags.join(" | ")
                }
            )
            .unwrap();
        }
        writeln!(
            out,
            "fn {}(&mut self{}{}) -> {};",
            c.name,
            if c.args.is_empty() { "" } else { ", " },
            params(c),
            returns(c)
        )
        .unwrap();
    }
    out.push_str("}\npub fn dispatch(handler: &mut impl Handler, call: axon_abi::syscall::Call) -> axon_abi::syscall::Reply {\nlet result = (|| -> Result<[u64; 7], axon_abi::Status> {\nmatch call.number {\n");
    for c in &schema.syscall {
        writeln!(
            out,
            "axon_abi::syscall::number::{} => {{",
            c.name.to_uppercase()
        )
        .unwrap();
        for (i, p) in c.args.iter().enumerate() {
            writeln!(
                out,
                "let {} = {};",
                p.name,
                p.ty.decode(&format!("call.args[{i}]"), "axon_abi::Status::INVALID_ARGS")
            )
            .unwrap();
        }
        let bindings = (0..c.returns.len())
            .map(|i| format!("out{i}"))
            .collect::<Vec<_>>();
        writeln!(
            out,
            "let {} = handler.{}({})?;\nOk([",
            tuple(&bindings),
            c.name,
            names(c)
        )
        .unwrap();
        for value in c
            .returns
            .iter()
            .zip(&bindings)
            .map(|(p, name)| p.ty.encode(name))
            .chain(core::iter::repeat("0".into()))
            .take(7)
        {
            writeln!(out, "{value},").unwrap();
        }
        out.push_str("]) },\n");
    }
    out.push_str("_ => Err(axon_abi::Status::NOT_SUPPORTED),\n} })();\nmatch result { Ok(values) => axon_abi::syscall::Reply::success(values), Err(error) => axon_abi::syscall::Reply::error(error) }\n}\n");
}
fn user(schema: &Schema, out: &mut String) {
    for c in &schema.syscall {
        writeln!(out, "/// Raw `{}` syscall.\n/// # Safety\n/// The caller owns any supplied handles and upholds the syscall's lifetime\n/// and synchronization rules. See axon_abi::syscall::CALLS for its contract.\n#[allow(clippy::too_many_arguments)]\npub unsafe fn {}({}) -> {} {{\n// SAFETY: forwarded raw syscall preconditions are the caller's responsibility.\nlet reply = unsafe {{ crate::invoke(axon_abi::syscall::request::{}({})) }};\naxon_abi::syscall::response::{}(reply)\n}}", c.name, c.name, params(c), returns(c), c.name, names(c), c.name).unwrap();
    }
}
pub fn generate(source: &str, output: Output) -> Result<String, String> {
    let mut schema: Schema = toml::from_str(source).map_err(|e| e.to_string())?;
    validate(&schema)?;
    schema.syscall.sort_by_key(|c| c.number);
    let mut out = String::from("// Generated from axon-abi/syscalls.toml; do not edit.\n");
    match output {
        Output::Abi => abi(&schema, &mut out),
        Output::Kernel => kernel(&schema, &mut out),
        Output::User => user(&schema, &mut out),
    }
    Ok(out)
}
pub fn build(schema: impl AsRef<Path>, output: Output) {
    let schema = schema.as_ref();
    println!("cargo:rerun-if-changed={}", schema.display());
    let source = std::fs::read_to_string(schema).expect("read syscall schema");
    let generated =
        generate(&source, output).unwrap_or_else(|e| panic!("{}: {e}", schema.display()));
    let dir = std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR");
    std::fs::write(Path::new(&dir).join("syscalls.rs"), generated)
        .expect("write generated syscalls");
}
