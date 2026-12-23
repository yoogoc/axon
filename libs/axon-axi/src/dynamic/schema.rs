//! Self-contained JSON Schema fragments derived from the same resolved layouts
//! as the wire codec, including version-checked imports and positional fields.
use super::{
    Codec,
    layout::{Kind, Layout},
};
use crate::json_escape;
use alloc::{format, string::String};
use core::fmt::Write;

impl Codec<'_> {
    /// Draft 2020-12 schema for one method body. Aggregate wire/JSON size and
    /// nesting budgets are enforced separately by the codec.
    pub fn json_schema(&self) -> String {
        let mut out = String::new();
        render(&self.0, &mut out);
        out
    }
}

fn render(layout: &Layout<'_>, out: &mut String) {
    match &layout.kind {
        Kind::Unit => out.push_str(r#"{"type":"null"}"#),
        Kind::Bool => out.push_str(r#"{"type":"boolean"}"#),
        Kind::Unsigned(n) => {
            let max = u64::MAX >> (8 * (8 - n));
            write!(out, r#"{{"type":"integer","minimum":0,"maximum":{max}}}"#).unwrap();
        }
        Kind::Signed(n) => {
            let max = i64::MAX >> (8 * (8 - n));
            write!(
                out,
                r#"{{"type":"integer","minimum":{},"maximum":{max}}}"#,
                !max
            )
            .unwrap();
        }
        Kind::F32 | Kind::F64 => {
            let max = if matches!(layout.kind, Kind::F32) {
                f32::MAX as f64
            } else {
                f64::MAX
            };
            write!(
                out,
                r#"{{"type":"number","minimum":-{max:e},"maximum":{max:e}}}"#
            )
            .unwrap();
        }
        Kind::Index => out.push_str(
            r#"{"type":"integer","minimum":0,"maximum":4294967295,"x-axi-handle-index":true}"#,
        ),
        Kind::String => out.push_str(r#"{"type":"string"}"#),
        Kind::Bytes => {
            out.push_str(r#"{"type":"array","items":{"type":"integer","minimum":0,"maximum":255}}"#)
        }
        Kind::Option(item) => {
            out.push_str(r#"{"anyOf":[{"type":"null"},"#);
            render(item, out);
            out.push_str("]}");
        }
        Kind::Map(item) => {
            out.push_str(r#"{"type":"object","additionalProperties":"#);
            render(item, out);
            out.push('}');
        }
        Kind::Array(item, _) | Kind::Vector(item) => {
            out.push_str(r#"{"type":"array","items":"#);
            render(item, out);
            if let Kind::Array(_, len) = layout.kind {
                write!(out, r#", "minItems":{len},"maxItems":{len}"#).unwrap();
            }
            out.push('}');
        }
        Kind::Record(fields) => object(fields.iter().map(|(name, field)| (*name, field)), out),
        Kind::Union(cases) => {
            out.push_str(r#"{"oneOf":["#);
            for (i, (name, payload)) in cases.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some(body) = payload {
                    object(core::iter::once((*name, body)), out);
                } else {
                    write!(out, r#"{{"const":"{}"}}"#, json_escape(name)).unwrap();
                }
            }
            out.push_str("]}");
        }
    }
}

fn object<'a, 'b: 'a>(fields: impl Iterator<Item = (&'b str, &'a Layout<'b>)>, out: &mut String) {
    let mut required = String::new();
    out.push_str(r#"{"type":"object","properties":{"#);
    for (i, (name, item)) in fields.enumerate() {
        if i > 0 {
            out.push(',');
            required.push(',');
        }
        let key = format!(r#""{}""#, json_escape(name));
        required.push_str(&key);
        out.push_str(&key);
        out.push(':');
        render(item, out);
    }
    write!(
        out,
        r#"}},"required":[{required}],"additionalProperties":false}}"#
    )
    .unwrap();
}
