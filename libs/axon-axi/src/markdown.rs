//! Markdown for one protocol and the declarations in its package.
use crate::{Annotation, Field, ProtocolSchema, TypeDecl, json_escape};
use alloc::{format, string::String};
use core::fmt::Write;

pub(super) fn generate(schema: &ProtocolSchema) -> String {
    let mut out = format!(
        "# {}\n\nProtocol ID: `{}`\n\nPackage: {}\n\n",
        heading(&schema.protocol),
        schema.id,
        code(&format!("{} @{}", schema.package, schema.version)),
    );
    docs(&mut out, schema.docs.as_deref());
    if !schema.imports.is_empty() {
        out.push_str("## Imports\n\n");
        for import in &schema.imports {
            let path = format!("{} @{}", import.path, import.version);
            writeln!(out, "- {}", code(&path)).unwrap();
        }
        out.push('\n');
    }
    if !schema.types.is_empty() {
        out.push_str("## Types\n\n");
        for declaration in &schema.types {
            write_type(&mut out, declaration);
        }
    }
    for (ordinal, method) in schema.methods.iter().enumerate() {
        writeln!(
            out,
            "## {}\n\nOrdinal: `{ordinal}`\n",
            heading(&method.name)
        )
        .unwrap();
        docs(&mut out, method.docs.as_deref());
        if !method.annotations.is_empty() {
            out.push_str("Annotations:");
            for annotation in &method.annotations {
                let text = match annotation {
                    Annotation::Effect(effect) => format!("@effect({effect})"),
                    Annotation::Idempotent => "@idempotent".into(),
                    Annotation::RequiresApproval => "@requires_approval".into(),
                    Annotation::Cost { cpu, io } => format!("@cost(cpu={cpu}, io={io})"),
                    Annotation::Deprecated(reason) => {
                        format!(r#"@deprecated("{}")"#, json_escape(reason))
                    }
                    Annotation::Since(minor) => format!("@since({minor})"),
                };
                write!(out, " {}", code(&text)).unwrap();
            }
            out.push_str("\n\n");
        }
        if !method.arguments.is_empty() {
            out.push_str("Arguments:\n");
            write_fields(&mut out, &method.arguments, "");
            out.push('\n');
        }
        if let Some(result) = &method.result {
            writeln!(out, "Returns: {}\n", code(result)).unwrap();
        }
    }
    out
}

fn write_type(out: &mut String, declaration: &TypeDecl) {
    match declaration {
        TypeDecl::Struct { name, fields } => {
            writeln!(out, "### struct {}\n", code(name)).unwrap();
            write_fields(out, fields, "");
        }
        TypeDecl::Enum { name, variants } => {
            writeln!(out, "### enum {}\n", code(name)).unwrap();
            for variant in variants {
                writeln!(out, "- {}", code(&variant.name)).unwrap();
                write_fields(out, &variant.fields, "  ");
            }
        }
        TypeDecl::Resource { name, base } => {
            writeln!(out, "### resource {}\n", code(name)).unwrap();
            if let Some(base) = base {
                writeln!(out, "Base: {}", code(base)).unwrap();
            }
        }
    }
    out.push('\n');
}

fn write_fields(out: &mut String, fields: &[Field], indent: &str) {
    for field in fields {
        writeln!(out, "{indent}- {}: {}", code(&field.name), code(&field.ty)).unwrap();
    }
}

// Keep ordinary heading text (and anchors) stable, including snake_case names.
fn heading(name: &str) -> String {
    if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.starts_with('_')
        && !name.ends_with('_')
    {
        name.into()
    } else {
        code(name)
    }
}

// Markdown backslash escapes don't work inside code spans. Use AXI string
// escapes so even a quoted deprecation reason cannot end the span or line.
fn code(value: &str) -> String {
    if value.is_empty() {
        return "` `".into();
    }
    let mut span = String::from("`");
    for ch in value.chars() {
        match ch {
            ch if ch == '`' || ch.is_control() => write!(span, "\\u{:04x}", ch as u32).unwrap(),
            _ => span.push(ch),
        }
    }
    span.push('`');
    span
}

// Doc comments are plain text, not authored Markdown. Preserve paragraph and
// line boundaries without allowing new blocks, links, emphasis or raw HTML.
fn docs(out: &mut String, value: Option<&str>) {
    let Some(value) = value else { return };
    for line in value.split('\n') {
        let mut digits = true;
        for ch in line.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                ch if ch.is_control() => write!(out, "\\u{:04x}", ch as u32).unwrap(),
                _ => {
                    if "\\`*_{}[]()#+-!|~=".contains(ch) || (ch == '.' && digits) {
                        out.push('\\');
                    }
                    out.push(ch);
                }
            }
            digits &= ch.is_ascii_digit();
        }
        out.push('\n');
    }
    out.push('\n');
}
