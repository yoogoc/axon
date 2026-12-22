use crate::{Annotation, Document, Field, Protocol, TypeDecl};
use alloc::{format, string::String};
use core::fmt::Write;

fn fields(data: &[Field]) -> String {
    let mut out = String::from("&[");
    for f in data {
        write!(out, "({:?},{:?}),", f.name, f.ty).unwrap();
    }
    out.push(']');
    out
}

pub(super) fn emit(out: &mut String, doc: &Document, p: &Protocol) {
    out.push_str("use __axi::schema as __schema;\npub static SCHEMA: __schema::ProtocolSchema = __schema::ProtocolSchema {\n");
    writeln!(
        out,
        "    package: {:?}, version: {}, protocol: {:?}, id: PROTOCOL_ID, docs: {:?},",
        doc.package, doc.package_version, p.name, p.docs
    )
    .unwrap();
    out.push_str("    imports: &[");
    for import in &doc.imports {
        write!(out, "({:?},{}),", import.path, import.version).unwrap();
    }
    out.push_str("],\n    types: &[\n");
    for decl in &doc.types {
        out.push_str("        __schema::Type::");
        match decl {
            TypeDecl::Struct { name, fields: data } => {
                writeln!(out, "Struct({name:?},{}),", fields(data)).unwrap()
            }
            TypeDecl::Resource { name, base } => {
                writeln!(out, "Resource({name:?},{base:?}),").unwrap()
            }
            TypeDecl::Enum { name, variants } => {
                write!(out, "Enum({name:?},&[").unwrap();
                for v in variants {
                    write!(out, "({:?},{}),", v.name, fields(&v.fields)).unwrap();
                }
                out.push_str("]),\n");
            }
        }
    }
    out.push_str("    ],\n    methods: &[\n");
    for m in &p.methods {
        writeln!(out,"        __schema::Method {{ name: {:?}, docs: {:?}, arguments: {}, result: {:?}, annotations: &[",m.name,m.docs,fields(&m.arguments),m.result).unwrap();
        for a in &m.annotations {
            let expr = match a {
                Annotation::Effect(e) => format!("Effect({e:?})"),
                Annotation::Idempotent => "Idempotent".into(),
                Annotation::RequiresApproval => "RequiresApproval".into(),
                Annotation::Deprecated(reason) => format!("Deprecated({reason:?})"),
                Annotation::Since(v) => format!("Since({v})"),
                Annotation::Cost { cpu, io } => format!("Cost {{ cpu: {cpu}, io: {io} }}"),
            };
            writeln!(out, "            __schema::Annotation::{expr},").unwrap();
        }
        out.push_str("        ] },\n");
    }
    out.push_str("    ],\n};\n");
}
