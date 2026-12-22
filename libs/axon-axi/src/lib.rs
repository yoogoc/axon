#![no_std]
extern crate alloc;

pub mod dynamic;
pub mod message;
use alloc::{format, string::String, vec::Vec};
pub use message::Message;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub package: String,
    pub package_version: u16,
    pub imports: Vec<Import>,
    pub types: Vec<TypeDecl>,
    pub protocols: Vec<Protocol>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    pub path: String,
    pub version: u16,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolSchema {
    pub package: String,
    pub version: u16,
    pub protocol: String,
    pub id: u64,
    pub docs: Option<String>,
    pub imports: Vec<Import>,
    pub types: Vec<TypeDecl>,
    pub methods: Vec<MethodSchema>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSchema {
    pub name: String,
    pub docs: Option<String>,
    pub arguments: Vec<Field>,
    pub result: Option<String>,
    pub annotations: Vec<Annotation>,
}

fn write_json_escaped(out: &mut impl core::fmt::Write, value: &str) -> core::fmt::Result {
    for ch in value.chars() {
        match ch {
            '"' => out.write_str("\\\"")?,
            '\\' => out.write_str("\\\\")?,
            '\n' => out.write_str("\\n")?,
            '\r' => out.write_str("\\r")?,
            '\t' => out.write_str("\\t")?,
            ch if ch < ' ' => write!(out, "\\u{:04x}", ch as u32)?,
            ch => out.write_char(ch)?,
        }
    }
    Ok(())
}

fn json_escape(value: &str) -> String {
    let mut escaped = String::new();
    write_json_escaped(&mut escaped, value).unwrap();
    escaped
}

impl Document {
    pub fn describe_id(&self, id: u64) -> Option<ProtocolSchema> {
        self.protocols
            .iter()
            .find(|item| item.id == id)
            .and_then(|item| self.describe(&item.name))
    }
    /// Render a stable Markdown description of this protocol schema.
    pub fn to_markdown(&self, protocol: &str) -> Option<String> {
        let schema = self.describe(protocol)?;
        let mut output = format!("# {}\n\nProtocol ID: `{}`\n\n", schema.protocol, schema.id);
        if let Some(docs) = schema.docs {
            output.push_str(&format!("{docs}\n\n"));
        }
        for method in schema.methods {
            output.push_str(&format!("## {}\n\n", method.name));
            if let Some(docs) = method.docs {
                output.push_str(&format!("{docs}\n\n"));
            }
            if !method.arguments.is_empty() {
                output.push_str("Arguments:\n");
                for argument in method.arguments {
                    output.push_str(&format!("- `{}`: `{}`\n", argument.name, argument.ty));
                }
                output.push('\n');
            }
            if let Some(result) = method.result {
                output.push_str(&format!("Returns: `{}`\n\n", result));
            }
        }
        Some(output)
    }
    /// Generate a minimal no_std Rust trait surface for one protocol.
    pub fn generate_rust(&self, protocol: &str) -> Option<String> {
        let protocol = self.protocols.iter().find(|item| item.name == protocol)?;
        let mut output = String::new();
        if let Some(docs) = &protocol.docs {
            for line in docs.split('\n') {
                output.push_str(&format!("/// {line}\n"));
            }
        }
        output.push_str(&format!("pub trait {}Server {{\n", protocol.name));
        for method in &protocol.methods {
            if let Some(docs) = &method.docs {
                for line in docs.split('\n') {
                    output.push_str(&format!("    /// {line}\n"));
                }
            }
            output.push_str("    fn ");
            output.push_str(&method.name);
            output.push('(');
            for (index, argument) in method.arguments.iter().enumerate() {
                if index != 0 {
                    output.push_str(", ");
                }
                output.push_str(&argument.name);
                output.push_str(": &[");
                output.push_str(&argument.ty);
                output.push(']');
            }
            output.push(')');
            if let Some(result) = &method.result {
                output.push_str(" -> ");
                output.push_str(result);
            }
            output.push_str(";\n");
        }
        output.push_str("}\n\n");
        output.push_str(&format!(
            "pub struct {}Client<S> {{\n    pub slot: S,\n}}\n",
            protocol.name
        ));
        Some(output)
    }
    /// Protocol catalog. Each method's inputSchema and outputSchema can be
    /// extracted independently, without resolving external JSON references.
    pub fn to_json_schema(&self, protocol: &str) -> Option<String> {
        self.json_schema_with_imports(protocol, &[]).ok()
    }
    pub fn json_schema_with_imports(
        &self,
        protocol: &str,
        imports: &[&Document],
    ) -> Result<String, dynamic::Error> {
        use dynamic::{Codec, Error, Part};
        let schema = self.describe(protocol).ok_or(Error::UnknownProtocol)?;
        let mut output = format!(
            "{{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"title\":\"{}\",\"protocol_id\":{},\"methods\":[",
            json_escape(&schema.protocol),
            schema.id
        );
        for (index, method) in schema.methods.iter().enumerate() {
            if index != 0 {
                output.push(',');
            }
            output.push_str(&format!(
                "{{\"name\":\"{}\",\"arguments\":[",
                json_escape(&method.name)
            ));
            for (field_index, field) in method.arguments.iter().enumerate() {
                if field_index != 0 {
                    output.push(',');
                }
                output.push_str(&format!(
                    "{{\"name\":\"{}\",\"type\":\"{}\"}}",
                    json_escape(&field.name),
                    json_escape(&field.ty)
                ));
            }
            output.push(']');
            if let Some(result) = &method.result {
                output.push_str(&format!(",\"result\":\"{}\"", json_escape(result)));
            }
            if let Some(docs) = &method.docs {
                output.push_str(&format!(r#","description":"{}""#, json_escape(docs)));
            }
            for (key, part) in [
                ("inputSchema", Part::Arguments),
                ("outputSchema", Part::Return),
            ] {
                let codec = Codec::new(self, imports, protocol, &method.name, part)?;
                output.push_str(&format!(",\"{key}\":"));
                output.push_str(&codec.json_schema());
            }
            output.push('}');
        }
        output.push_str("]}");
        Ok(output)
    }
    pub fn describe(&self, protocol: &str) -> Option<ProtocolSchema> {
        self.protocols
            .iter()
            .find(|item| item.name == protocol)
            .map(|item| ProtocolSchema {
                package: self.package.clone(),
                version: self.package_version,
                protocol: item.name.clone(),
                id: item.id,
                docs: item.docs.clone(),
                imports: self.imports.clone(),
                types: self.types.clone(),
                methods: item
                    .methods
                    .iter()
                    .map(|method| MethodSchema {
                        name: method.name.clone(),
                        docs: method.docs.clone(),
                        arguments: method.arguments.clone(),
                        result: method.result.clone(),
                        annotations: method.annotations.clone(),
                    })
                    .collect(),
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeDecl {
    Struct {
        name: String,
        fields: Vec<Field>,
    },
    Enum {
        name: String,
        variants: Vec<Variant>,
    },
    Resource {
        name: String,
        base: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant {
    pub name: String,
    pub fields: Vec<Field>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Protocol {
    pub name: String,
    pub docs: Option<String>,
    pub methods: Vec<Method>,
    pub id: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Method {
    pub name: String,
    pub arguments: Vec<Field>,
    pub result: Option<String>,
    pub annotations: Vec<Annotation>,
    pub docs: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Annotation {
    Effect(String),
    Idempotent,
    RequiresApproval,
    Deprecated(String),
    Since(u16),
    Cost { cpu: u32, io: u32 },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub ty: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeExpr {
    pub name: String,
    pub arguments: Vec<TypeExpr>,
    /// Outer dimension. For a multidimensional array, `name` is `"[]"` and
    /// the sole argument retains the inner dimensions.
    pub array_len: Option<usize>,
}
impl TypeExpr {
    /// Return the fixed-width slot size used by the AXI wire encoder.
    pub fn wire_size(&self) -> Option<usize> {
        let element = match self.name.as_str() {
            "bool" | "u8" | "u16" | "u32" | "u64" | "i8" | "i16" | "i32" | "i64" | "f32"
            | "f64" | "handle" | "string" | "bytes" | "vec" | "map" | "channel" | "slot" => 8,
            "option" => self.arguments.first()?.wire_size()?.checked_add(4)?,
            "Result" if self.arguments.len() == 2 => 4,
            "[]" => self.arguments.first()?.wire_size()?,
            _ => return None,
        };
        element.checked_mul(self.array_len.unwrap_or(1))
    }

    /// Return the fixed section size and aligned tail size for a value.
    /// Variable values are represented by an `(offset, len)` descriptor.
    pub fn wire_layout(&self, tail_len: usize) -> Option<(usize, usize)> {
        let fixed = self.wire_size()?;
        let tail = match self.name.as_str() {
            "string" | "bytes" | "vec" | "map" => tail_len,
            "option" | "Result" => tail_len,
            _ if self.array_len.is_some() => tail_len,
            _ => 0,
        };
        Some((fixed, tail.checked_add(7)? & !7))
    }

    /// Compute a struct's fixed section from its declared fields.
    pub fn struct_wire_size(fields: &[Field]) -> Option<usize> {
        fields.iter().try_fold(0usize, |size, field| {
            parse_type(&field.ty).ok()?.wire_size()?.checked_add(size)
        })
    }

    /// Encode a sequence of fixed-width struct fields in declaration order.
    pub fn encode_struct(fields: &[Field], values: &[&[u8]]) -> Result<Vec<u8>, ParseError> {
        if fields.len() != values.len() {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        let mut output = Vec::new();
        for (field, value) in fields.iter().zip(values) {
            let ty = parse_type(&field.ty)?;
            output.extend_from_slice(&ty.encode_wire(value)?);
        }
        Ok(output)
    }

    /// Decode fixed-width struct fields in declaration order.
    pub fn decode_struct(fields: &[Field], encoded: &[u8]) -> Result<Vec<Vec<u8>>, ParseError> {
        let mut offset = 0usize;
        let mut values = Vec::new();
        for field in fields {
            let ty = parse_type(&field.ty)?;
            let size = ty.wire_size().ok_or(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            })?;
            let end = offset.checked_add(size).ok_or(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            })?;
            if end > encoded.len() {
                return Err(ParseError {
                    position: Position { line: 1, column: 1 },
                    kind: ErrorKind::UnexpectedToken,
                });
            }
            values.push(ty.decode_wire(&encoded[offset..end])?);
            offset = end;
        }
        if offset != encoded.len() {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok(values)
    }

    /// Encode an option as a presence tag followed by its fixed-width payload.
    pub fn encode_option(value: Option<&[u8]>, width: usize) -> Result<Vec<u8>, ParseError> {
        let mut output = Vec::with_capacity(width + 4);
        output.extend_from_slice(&(value.is_some() as u32).to_le_bytes());
        if let Some(value) = value {
            if value.len() != width {
                return Err(ParseError {
                    position: Position { line: 1, column: 1 },
                    kind: ErrorKind::UnexpectedToken,
                });
            }
            output.extend_from_slice(value);
        } else {
            output.resize(width + 4, 0);
        }
        Ok(output)
    }

    /// Decode an option presence tag and fixed-width payload.
    pub fn decode_option(encoded: &[u8], width: usize) -> Result<Option<Vec<u8>>, ParseError> {
        if encoded.len() != width + 4 {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        match u32::from_le_bytes(encoded[..4].try_into().unwrap()) {
            0 => Ok(None),
            1 => Ok(Some(encoded[4..].to_vec())),
            _ => Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            }),
        }
    }

    /// Encode a Result with a tag (`0` = Ok, `1` = Err) and fixed payload.
    pub fn encode_result(ok: bool, value: &[u8], width: usize) -> Result<Vec<u8>, ParseError> {
        Self::encode_enum(u32::from(!ok), value, width)
    }

    /// Decode a tagged Result payload.
    pub fn decode_result(encoded: &[u8], width: usize) -> Result<(bool, Vec<u8>), ParseError> {
        if encoded.len() != width + 4 {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        let tag = u32::from_le_bytes(encoded[..4].try_into().unwrap());
        if tag > 1 {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok((tag == 0, encoded[4..].to_vec()))
    }

    /// Encode an enum tag and fixed-width payload.
    pub fn encode_enum(tag: u32, payload: &[u8], width: usize) -> Result<Vec<u8>, ParseError> {
        if payload.len() != width {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        let mut output = Vec::with_capacity(width + 4);
        output.extend_from_slice(&tag.to_le_bytes());
        output.extend_from_slice(payload);
        Ok(output)
    }

    /// Decode an enum tag and fixed-width payload.
    pub fn decode_enum(encoded: &[u8], width: usize) -> Result<(u32, Vec<u8>), ParseError> {
        if encoded.len() != width + 4 {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok((
            u32::from_le_bytes(encoded[..4].try_into().unwrap()),
            encoded[4..].to_vec(),
        ))
    }

    /// Decode an enum payload only when its tag is within the declared variant count.
    pub fn decode_enum_checked(
        encoded: &[u8],
        width: usize,
        variants: usize,
    ) -> Result<(u32, Vec<u8>), ParseError> {
        let (tag, payload) = Self::decode_enum(encoded, width)?;
        if (tag as usize) >= variants {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok((tag, payload))
    }

    /// Encode a handle-table index as a little-endian 32-bit value.
    pub fn encode_handle_index(index: u32) -> [u8; 4] {
        index.to_le_bytes()
    }

    /// Decode a handle-table index from the wire representation.
    pub fn decode_handle_index(bytes: &[u8]) -> Result<u32, ParseError> {
        let raw: [u8; 4] = bytes.try_into().map_err(|_| ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        Ok(u32::from_le_bytes(raw))
    }

    /// Encode a variable value as an aligned `(offset, len)` descriptor plus tail.
    pub fn encode_value(&self, value: &[u8]) -> Result<Vec<u8>, ParseError> {
        let (fixed, tail) = self.wire_layout(value.len()).ok_or(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        if tail == 0
            && (self.array_len.is_some()
                || !matches!(self.name.as_str(), "bytes" | "string" | "vec" | "map"))
        {
            return self.encode_wire(value);
        }
        let mut encoded = Vec::with_capacity(fixed + tail);
        encoded.extend_from_slice(&(fixed as u32).to_le_bytes());
        encoded.extend_from_slice(&(value.len() as u32).to_le_bytes());
        encoded.extend_from_slice(value);
        encoded.resize(fixed + tail, 0);
        Ok(encoded)
    }

    /// Decode a variable value from an aligned descriptor and tail.
    pub fn decode_value(&self, encoded: &[u8]) -> Result<Vec<u8>, ParseError> {
        let fixed = self.wire_size().ok_or(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        if encoded.len() < fixed || fixed < 8 {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        let offset = u32::from_le_bytes(encoded[..4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(encoded[4..8].try_into().unwrap()) as usize;
        let end = offset.checked_add(len).ok_or(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        if offset < fixed || end > encoded.len() {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok(encoded[offset..end].to_vec())
    }

    /// Encode one fixed-width value. Variable-length values use an 8-byte
    /// descriptor in the fixed section; their tail is supplied by the caller.
    pub fn encode_wire(&self, value: &[u8]) -> Result<Vec<u8>, ParseError> {
        let size = self.wire_size().ok_or(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        if value.len() != size {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok(value.to_vec())
    }

    /// Decode one fixed-width value, rejecting truncated or oversized input.
    pub fn decode_wire(&self, fixed: &[u8]) -> Result<Vec<u8>, ParseError> {
        let size = self.wire_size().ok_or(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        })?;
        if fixed.len() != size {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::UnexpectedToken,
            });
        }
        Ok(fixed.to_vec())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub position: Position,
    pub kind: ErrorKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    UnexpectedEnd,
    UnexpectedToken,
    DuplicateDeclaration,
    InvalidVersion,
}
pub fn check_compatibility(baseline: &Document, current: &Document) -> Result<(), ParseError> {
    check_compatibility_detailed(baseline, current).map_err(|(kind, _)| ParseError {
        position: Position { line: 1, column: 1 },
        kind,
    })
}

/// Compare validated documents, naming the first incompatible declaration for CI.
/// A new major version starts a new contract, but cannot rename the package.
pub fn check_compatibility_detailed(
    baseline: &Document,
    current: &Document,
) -> Result<(), (ErrorKind, String)> {
    use ErrorKind::{DuplicateDeclaration as Removed, InvalidVersion, UnexpectedToken as Changed};
    if baseline.package != current.package {
        return Err((
            Changed,
            format!(
                "package {} renamed to {}",
                baseline.package, current.package
            ),
        ));
    }
    if current.package_version < baseline.package_version {
        return Err((
            InvalidVersion,
            format!(
                "major version decreased from {} to {}",
                baseline.package_version, current.package_version
            ),
        ));
    }
    if current.package_version > baseline.package_version {
        return Ok(());
    }
    for import in &baseline.imports {
        if !current.imports.contains(import) {
            return Err((
                Changed,
                format!(
                    "removed or changed import {}@{}",
                    import.path, import.version
                ),
            ));
        }
    }
    for old_type in &baseline.types {
        let name = type_name(old_type);
        let new_type = current
            .types
            .iter()
            .find(|item| type_name(item) == name)
            .ok_or_else(|| (Removed, format!("removed type {name}")))?;
        if !compatible_type(old_type, new_type) {
            return Err((Changed, format!("incompatible layout of type {name}")));
        }
    }
    for old_protocol in &baseline.protocols {
        let name = &old_protocol.name;
        let new_protocol = current
            .protocols
            .iter()
            .find(|p| p.name == *name)
            .ok_or_else(|| (Removed, format!("removed protocol {name}")))?;
        // Method ordinals are positional: insertions before existing methods are breaking.
        for (index, old) in old_protocol.methods.iter().enumerate() {
            let new = new_protocol
                .methods
                .get(index)
                .filter(|m| m.name == old.name)
                .ok_or_else(|| {
                    (
                        Removed,
                        format!("removed or reordered method {name}.{}", old.name),
                    )
                })?;
            if old.arguments != new.arguments || old.result != new.result {
                return Err((Changed, format!("changed signature of {name}.{}", old.name)));
            }
        }
    }
    Ok(())
}
pub fn validate(document: &Document) -> Result<(), ParseError> {
    if document.package_version == 0 {
        return Err(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::InvalidVersion,
        });
    }
    for (index, left) in document.imports.iter().enumerate() {
        if document.imports[index + 1..]
            .iter()
            .any(|right| right.path == left.path)
        {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::DuplicateDeclaration,
            });
        }
    }
    for declaration in &document.types {
        let fields = match declaration {
            TypeDecl::Struct { fields, .. } => fields,
            TypeDecl::Enum { variants, .. } => {
                for (index, variant) in variants.iter().enumerate() {
                    if variants[..index].iter().any(|v| v.name == variant.name) {
                        return Err(ParseError {
                            position: Position { line: 1, column: 1 },
                            kind: ErrorKind::DuplicateDeclaration,
                        });
                    }
                    validate_fields(&variant.fields)?;
                }
                continue;
            }
            TypeDecl::Resource { base, .. } => {
                if let Some(base) = base {
                    validate_type_expr(&parse_type(base)?)?;
                }
                continue;
            }
        };
        validate_fields(fields)?;
    }
    for (index, left) in document.types.iter().enumerate() {
        let left_name = type_name(left);
        if document.types[index + 1..]
            .iter()
            .any(|right| type_name(right) == left_name)
        {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::DuplicateDeclaration,
            });
        }
    }
    for protocol in &document.protocols {
        for method in &protocol.methods {
            validate_fields(&method.arguments)?;
            if let Some(result) = &method.result {
                validate_type_expr(&parse_type(result)?)?;
            }
            for annotation in &method.annotations {
                if let Annotation::Effect(effect) = annotation
                    && !matches!(effect.as_str(), "read" | "write" | "destructive")
                {
                    return Err(ParseError {
                        position: Position { line: 1, column: 1 },
                        kind: ErrorKind::UnexpectedToken,
                    });
                }
            }
        }
    }
    for (index, left) in document.protocols.iter().enumerate() {
        if document.protocols[index + 1..]
            .iter()
            .any(|right| right.name == left.name)
        {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::DuplicateDeclaration,
            });
        }
        for (method_index, method) in left.methods.iter().enumerate() {
            if left.methods[method_index + 1..]
                .iter()
                .any(|other| other.name == method.name)
            {
                return Err(ParseError {
                    position: Position { line: 1, column: 1 },
                    kind: ErrorKind::DuplicateDeclaration,
                });
            }
        }
    }
    Ok(())
}

fn compatible_type(old: &TypeDecl, new: &TypeDecl) -> bool {
    match (old, new) {
        (
            TypeDecl::Struct {
                fields: old_fields, ..
            },
            TypeDecl::Struct {
                fields: new_fields, ..
            },
        ) => {
            old_fields.iter().zip(new_fields).all(|(a, b)| a == b)
                && new_fields.len() >= old_fields.len()
        }
        (
            TypeDecl::Enum {
                variants: old_variants,
                ..
            },
            TypeDecl::Enum {
                variants: new_variants,
                ..
            },
        ) => {
            old_variants
                .iter()
                .zip(new_variants)
                .all(|(old, new)| old == new)
                && new_variants.len() >= old_variants.len()
        }
        (TypeDecl::Resource { base: a, .. }, TypeDecl::Resource { base: b, .. }) => a == b,
        _ => false,
    }
}
fn validate_fields(fields: &[Field]) -> Result<(), ParseError> {
    for (index, field) in fields.iter().enumerate() {
        if fields[index + 1..]
            .iter()
            .any(|other| other.name == field.name)
        {
            return Err(ParseError {
                position: Position { line: 1, column: 1 },
                kind: ErrorKind::DuplicateDeclaration,
            });
        }
        validate_type_expr(&parse_type(&field.ty)?)?;
    }
    Ok(())
}

fn validate_type_expr(ty: &TypeExpr) -> Result<(), ParseError> {
    let primitive = matches!(
        ty.name.as_str(),
        "()" | "bool"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "string"
            | "bytes"
    );
    let generic = matches!(
        ty.name.as_str(),
        "vec" | "option" | "handle" | "channel" | "slot" | "Result" | "map" | "[]"
    );
    if !primitive
        && !generic
        && !ty
            .name
            .rsplit('.')
            .next()
            .and_then(|name| name.chars().next())
            .is_some_and(|c| c.is_ascii_uppercase())
    {
        return Err(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        });
    }
    let expected = match ty.name.as_str() {
        "map" | "Result" | "channel" => 2,
        "vec" | "option" | "handle" | "slot" | "[]" => 1,
        _ => 0,
    };
    if ty.arguments.len() != expected {
        return Err(ParseError {
            position: Position { line: 1, column: 1 },
            kind: ErrorKind::UnexpectedToken,
        });
    }
    for argument in &ty.arguments {
        validate_type_expr(argument)?;
    }
    Ok(())
}
fn type_name(declaration: &TypeDecl) -> &str {
    match declaration {
        TypeDecl::Struct { name, .. }
        | TypeDecl::Enum { name, .. }
        | TypeDecl::Resource { name, .. } => name,
    }
}

pub fn parse_and_validate(source: &str) -> Result<Document, ParseError> {
    let document = parse(source)?;
    validate(&document)?;
    Ok(document)
}
pub fn parse_type(source: &str) -> Result<TypeExpr, ParseError> {
    let mut lexer = Lexer {
        source,
        offset: 0,
        line: 1,
        column: 1,
    };
    let ty = parse_type_expr(&mut lexer)?;
    skip_ws(&mut lexer);
    if lexer.offset != source.len() {
        return Err(ParseError {
            position: lexer.position(),
            kind: ErrorKind::UnexpectedToken,
        });
    }
    Ok(ty)
}

// Keep the full spelling (including nested array dimensions) in the schema,
// but don't treat whitespace or comments as wire format changes.
fn type_text(l: &mut Lexer<'_>) -> Result<String, ParseError> {
    let mut cursor = l.clone();
    parse_type_expr(l)?;
    let mut text = String::new();
    while cursor.offset < l.offset {
        skip_ws(&mut cursor);
        if cursor.offset >= l.offset {
            break;
        }
        let byte = peek(&cursor).unwrap();
        text.push(byte as char);
        if byte == b',' {
            text.push(' ');
        }
        cursor.advance();
    }
    Ok(text)
}

const MAX_TYPE_DEPTH: usize = 16;

fn parse_type_expr(l: &mut Lexer<'_>) -> Result<TypeExpr, ParseError> {
    parse_type_at(l, 0)
}

fn parse_type_at(l: &mut Lexer<'_>, depth: usize) -> Result<TypeExpr, ParseError> {
    if depth >= MAX_TYPE_DEPTH {
        return Err(ParseError {
            position: l.position(),
            kind: ErrorKind::UnexpectedToken,
        });
    }
    skip_ws(l);
    if peek(l) == Some(b'(') {
        l.advance();
        skip_ws(l);
        consume(l, b')')?;
        return Ok(TypeExpr {
            name: "()".into(),
            arguments: Vec::new(),
            array_len: None,
        });
    }
    if peek(l) == Some(b'[') {
        l.advance();
        let element = parse_type_at(l, depth + 1)?;
        skip_ws(l);
        consume(l, b';')?;
        skip_ws(l);
        let position = l.position();
        let length = word(l, position)?.parse().map_err(|_| ParseError {
            position,
            kind: ErrorKind::UnexpectedToken,
        })?;
        skip_ws(l);
        consume(l, b']')?;
        return Ok(if element.array_len.is_some() {
            TypeExpr {
                name: "[]".into(),
                arguments: alloc::vec![element],
                array_len: Some(length),
            }
        } else {
            TypeExpr {
                array_len: Some(length),
                ..element
            }
        });
    }
    let position = l.position();
    let name = type_word(l, position)?.into();
    let mut arguments = Vec::new();
    skip_ws(l);
    if peek(l) == Some(b'<') {
        l.advance();
        loop {
            arguments.push(parse_type_at(l, depth + 1)?);
            skip_ws(l);
            if peek(l) == Some(b',') {
                l.advance();
            } else {
                break;
            }
        }
        consume(l, b'>')?;
    }
    Ok(TypeExpr {
        name,
        arguments,
        array_len: None,
    })
}
fn type_word<'a>(l: &mut Lexer<'a>, p: Position) -> Result<&'a str, ParseError> {
    let start = l.offset;
    while let Some(byte) = peek(l) {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.' {
            l.advance();
        } else {
            break;
        }
    }
    if start == l.offset {
        Err(ParseError {
            position: p,
            kind: ErrorKind::UnexpectedToken,
        })
    } else {
        Ok(&l.source[start..l.offset])
    }
}

/// AXI protocol ID: XXH3-64 of `package.Protocol@major` in UTF-8.
/// Use the low 32 bits for the IPC message header's protocol field.
pub fn protocol_id(package: &str, protocol: &str, version: u16) -> u64 {
    xxhash_rust::const_xxh3::xxh3_64(format!("{package}.{protocol}@{version}").as_bytes())
}

pub fn parse(source: &str) -> Result<Document, ParseError> {
    let mut lexer = Lexer {
        source,
        offset: 0,
        line: 1,
        column: 1,
    };
    let package = expect_package(&mut lexer)?;
    skip_ws(&mut lexer);
    let package_version = if peek(&lexer) == Some(b'@') {
        lexer.advance();
        let version_position = lexer.position();
        word(&mut lexer, version_position)?
            .parse()
            .map_err(|_| ParseError {
                position: version_position,
                kind: ErrorKind::UnexpectedToken,
            })?
    } else {
        1
    };
    skip_ws(&mut lexer);
    consume(&mut lexer, b';')?;
    skip_ws(&mut lexer);
    let mut imports = Vec::new();
    while starts_with(&lexer, "import") {
        let import_position = lexer.position();
        expect_word(&mut lexer, "import", import_position)?;
        skip_ws(&mut lexer);
        let path_position = lexer.position();
        let path = word(&mut lexer, path_position)?.into();
        skip_ws(&mut lexer);
        let version = parse_version(&mut lexer)?;
        skip_ws(&mut lexer);
        consume(&mut lexer, b';')?;
        skip_ws(&mut lexer);
        imports.push(Import { path, version });
    }
    let mut types = Vec::new();
    let mut protocols = Vec::new();
    while lexer.offset < source.len() {
        let docs = parse_doc_comment(&mut lexer);
        let position = lexer.position();
        let kind = word(&mut lexer, position)?;
        skip_ws(&mut lexer);
        let name_position = lexer.position();
        let name: String = word(&mut lexer, name_position)?.into();
        skip_ws(&mut lexer);
        if kind != "protocol" {
            let declaration = match kind {
                "resource" => {
                    let base = if peek(&lexer) == Some(b':') {
                        lexer.advance();
                        skip_ws(&mut lexer);
                        Some(type_text(&mut lexer)?)
                    } else {
                        None
                    };
                    skip_ws(&mut lexer);
                    consume(&mut lexer, b';')?;
                    TypeDecl::Resource { name, base }
                }
                "enum" => {
                    consume(&mut lexer, b'{')?;
                    let variants = parse_enum_variants(&mut lexer)?;
                    consume(&mut lexer, b'}')?;
                    TypeDecl::Enum { name, variants }
                }
                "struct" => {
                    consume(&mut lexer, b'{')?;
                    let fields = parse_fields(&mut lexer)?;
                    consume(&mut lexer, b'}')?;
                    TypeDecl::Struct { name, fields }
                }
                _ => {
                    return Err(ParseError {
                        position,
                        kind: ErrorKind::UnexpectedToken,
                    });
                }
            };
            types.push(declaration);
            skip_ws(&mut lexer);
            continue;
        }
        let id = protocol_id(&package, &name, package_version);
        consume(&mut lexer, b'{')?;
        let mut methods = Vec::new();
        loop {
            skip_ws(&mut lexer);
            if peek(&lexer) == Some(b'}') {
                lexer.advance();
                break;
            }
            let method_start = lexer.position();
            let docs = parse_doc_comment(&mut lexer);
            let annotations = parse_annotations(&mut lexer)?;
            skip_ws(&mut lexer);
            let method_name = word(&mut lexer, method_start)?.into();
            skip_ws(&mut lexer);
            consume(&mut lexer, b'(')?;
            let arguments = parse_fields_until(&mut lexer, b')')?;
            consume(&mut lexer, b')')?;
            skip_ws(&mut lexer);
            let result = if peek(&lexer) == Some(b'-') {
                lexer.advance();
                consume(&mut lexer, b'>')?;
                skip_ws(&mut lexer);
                Some(type_text(&mut lexer)?)
            } else {
                None
            };
            skip_ws(&mut lexer);
            consume(&mut lexer, b';')?;
            methods.push(Method {
                name: method_name,
                arguments,
                result,
                annotations,
                docs,
            });
        }
        protocols.push(Protocol {
            name,
            docs,
            methods,
            id,
        });
        skip_ws(&mut lexer);
    }
    Ok(Document {
        package,
        package_version,
        imports,
        types,
        protocols,
    })
}

#[derive(Clone)]
struct Lexer<'a> {
    source: &'a str,
    offset: usize,
    line: usize,
    column: usize,
}
impl Lexer<'_> {
    fn position(&self) -> Position {
        Position {
            line: self.line,
            column: self.column,
        }
    }
    fn advance(&mut self) {
        if self.offset < self.source.len() {
            self.offset += 1;
            self.column += 1;
        }
    }
}
fn expect_package(l: &mut Lexer<'_>) -> Result<String, ParseError> {
    skip_ws(l);
    let p = l.position();
    expect_word(l, "package", p)?;
    skip_ws(l);
    Ok(word(l, l.position())?.into())
}
fn parse_version(l: &mut Lexer<'_>) -> Result<u16, ParseError> {
    if peek(l) != Some(b'@') {
        return Ok(1);
    }
    l.advance();
    let position = l.position();
    word(l, position)?.parse().map_err(|_| ParseError {
        position,
        kind: ErrorKind::UnexpectedToken,
    })
}
fn starts_with(l: &Lexer<'_>, word: &str) -> bool {
    l.source[l.offset..].starts_with(word)
}
fn parse_enum_variants(l: &mut Lexer<'_>) -> Result<Vec<Variant>, ParseError> {
    let mut variants = Vec::new();
    loop {
        skip_ws(l);
        if peek(l) == Some(b'}') {
            break;
        }
        let position = l.position();
        let name = word(l, position)?.into();
        skip_ws(l);
        let fields = if peek(l) == Some(b'(') {
            l.advance();
            let fields = parse_variant_tuple(l)?;
            consume(l, b')')?;
            fields
        } else if peek(l) == Some(b'{') {
            l.advance();
            let fields = parse_fields_until(l, b'}')?;
            consume(l, b'}')?;
            fields
        } else {
            Vec::new()
        };
        variants.push(Variant { name, fields });
        skip_ws(l);
        if peek(l) == Some(b',') {
            l.advance();
        } else if peek(l) != Some(b'}') {
            consume(l, b';')?;
        }
    }
    Ok(variants)
}
// Named and positional payloads share the same field-based wire layout.
// Decide once per tuple so mixed syntax is rejected rather than reinterpreted.
fn parse_variant_tuple(l: &mut Lexer<'_>) -> Result<Vec<Field>, ParseError> {
    skip_ws(l);
    let mut look = l.clone();
    if word(&mut look, l.position()).is_ok() {
        skip_ws(&mut look);
        if peek(&look) == Some(b':') {
            return parse_fields_until(l, b')');
        }
    }
    let mut fields = Vec::new();
    while peek(l) != Some(b')') {
        fields.push(Field {
            name: format!("_{}", fields.len()),
            ty: type_text(l)?,
        });
        skip_ws(l);
        if peek(l) != Some(b',') {
            break;
        }
        l.advance();
        skip_ws(l);
    }
    Ok(fields)
}
fn parse_fields_until(l: &mut Lexer<'_>, end: u8) -> Result<Vec<Field>, ParseError> {
    let mut fields = Vec::new();
    loop {
        skip_ws(l);
        if peek(l) == Some(end) {
            break;
        }
        let position = l.position();
        let name = word(l, position)?.into();
        skip_ws(l);
        consume(l, b':')?;
        skip_ws(l);
        let ty = type_text(l)?;
        fields.push(Field { name, ty });
        skip_ws(l);
        if peek(l) == Some(b',') {
            l.advance();
        } else {
            break;
        }
    }
    Ok(fields)
}
fn parse_fields(l: &mut Lexer<'_>) -> Result<Vec<Field>, ParseError> {
    let mut fields = Vec::new();
    loop {
        skip_ws(l);
        if peek(l) == Some(b'}') {
            break;
        }
        let position = l.position();
        let name = word(l, position)?.into();
        skip_ws(l);
        consume(l, b':')?;
        skip_ws(l);
        let ty = type_text(l)?;
        fields.push(Field { name, ty });
        skip_ws(l);
        if peek(l) == Some(b',') || peek(l) == Some(b';') {
            l.advance();
        } else if peek(l) != Some(b'}') {
            consume(l, b';')?;
        }
    }
    Ok(fields)
}

fn parse_doc_comment(l: &mut Lexer<'_>) -> Option<String> {
    skip_ws(l);
    let mut docs: Option<String> = None;
    while l.source[l.offset..].starts_with("///") {
        l.offset += 3;
        l.column += 3;
        let start = l.offset;
        while peek(l).is_some_and(|b| b != b'\n') {
            l.advance();
        }
        if let Some(text) = &mut docs {
            text.push('\n');
        }
        docs.get_or_insert_with(String::new)
            .push_str(l.source[start..l.offset].trim());
        skip_ws(l);
    }
    docs
}
fn parse_annotations(l: &mut Lexer<'_>) -> Result<Vec<Annotation>, ParseError> {
    let mut annotations = Vec::new();
    loop {
        skip_ws(l);
        if peek(l) != Some(b'@') {
            return Ok(annotations);
        }
        l.advance();
        let position = l.position();
        let name = word(l, position)?;
        match name {
            "idempotent" => annotations.push(Annotation::Idempotent),
            "requires_approval" => annotations.push(Annotation::RequiresApproval),
            "deprecated" => {
                let value = parse_annotation_string(l)?;
                annotations.push(Annotation::Deprecated(value));
            }
            "since" => {
                let value = parse_annotation_u16(l)?;
                annotations.push(Annotation::Since(value));
            }
            "cost" => {
                skip_ws(l);
                consume(l, b'(')?;
                let cpu = parse_named_u32(l, "cpu")?;
                skip_ws(l);
                consume(l, b',')?;
                let io = parse_named_u32(l, "io")?;
                skip_ws(l);
                consume(l, b')')?;
                annotations.push(Annotation::Cost { cpu, io });
            }
            "effect" => {
                skip_ws(l);
                consume(l, b'(')?;
                skip_ws(l);
                let value = word(l, l.position())?.into();
                skip_ws(l);
                consume(l, b')')?;
                annotations.push(Annotation::Effect(value));
            }
            _ => {
                return Err(ParseError {
                    position,
                    kind: ErrorKind::UnexpectedToken,
                });
            }
        }
    }
}

fn parse_annotation_string(l: &mut Lexer<'_>) -> Result<String, ParseError> {
    skip_ws(l);
    consume(l, b'(')?;
    skip_ws(l);
    let value = if peek(l) == Some(b'"') {
        let (text, consumed) = dynamic::quoted(&l.source[l.offset..]).map_err(|_| ParseError {
            position: l.position(),
            kind: ErrorKind::UnexpectedToken,
        })?;
        l.offset += consumed;
        l.column += consumed;
        text
    } else {
        // Keep existing unquoted @deprecated(old) declarations valid.
        word(l, l.position())?.into()
    };
    skip_ws(l);
    consume(l, b')')?;
    Ok(value)
}
fn parse_annotation_u16(l: &mut Lexer<'_>) -> Result<u16, ParseError> {
    skip_ws(l);
    consume(l, b'(')?;
    skip_ws(l);
    let position = l.position();
    let value = word(l, position)?.parse().map_err(|_| ParseError {
        position,
        kind: ErrorKind::UnexpectedToken,
    })?;
    skip_ws(l);
    consume(l, b')')?;
    Ok(value)
}
fn parse_named_u32(l: &mut Lexer<'_>, expected: &str) -> Result<u32, ParseError> {
    skip_ws(l);
    let position = l.position();
    expect_word(l, expected, position)?;
    skip_ws(l);
    consume(l, b'=')?;
    skip_ws(l);
    word(l, l.position())?.parse().map_err(|_| ParseError {
        position,
        kind: ErrorKind::UnexpectedToken,
    })
}

fn expect_word(l: &mut Lexer<'_>, expected: &str, p: Position) -> Result<(), ParseError> {
    if word(l, p)? == expected {
        Ok(())
    } else {
        Err(ParseError {
            position: p,
            kind: ErrorKind::UnexpectedToken,
        })
    }
}
fn word<'a>(l: &mut Lexer<'a>, p: Position) -> Result<&'a str, ParseError> {
    let start = l.offset;
    while let Some(&b) = l.source.as_bytes().get(l.offset) {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
            l.advance();
        } else {
            break;
        }
    }
    if start == l.offset {
        Err(ParseError {
            position: p,
            kind: if start == l.source.len() {
                ErrorKind::UnexpectedEnd
            } else {
                ErrorKind::UnexpectedToken
            },
        })
    } else {
        Ok(&l.source[start..l.offset])
    }
}
fn consume(l: &mut Lexer<'_>, expected: u8) -> Result<(), ParseError> {
    if peek(l) == Some(expected) {
        l.advance();
        Ok(())
    } else {
        Err(ParseError {
            position: l.position(),
            kind: if l.offset == l.source.len() {
                ErrorKind::UnexpectedEnd
            } else {
                ErrorKind::UnexpectedToken
            },
        })
    }
}
fn peek(l: &Lexer<'_>) -> Option<u8> {
    l.source.as_bytes().get(l.offset).copied()
}
fn skip_ws(l: &mut Lexer<'_>) {
    loop {
        while let Some(b) = peek(l) {
            if b.is_ascii_whitespace() {
                if b == b'\n' {
                    l.line += 1;
                    l.column = 1;
                    l.offset += 1;
                } else {
                    l.advance();
                }
            } else {
                break;
            }
        }
        if peek(l) == Some(b'/')
            && l.source.as_bytes().get(l.offset + 1) == Some(&b'/')
            && l.source.as_bytes().get(l.offset + 2) != Some(&b'/')
        {
            while peek(l).is_some_and(|b| b != b'\n') {
                l.advance();
            }
            continue;
        }
        if peek(l) == Some(b'/') && l.source.as_bytes().get(l.offset + 1) == Some(&b'*') {
            l.advance();
            l.advance();
            while let Some(b) = peek(l) {
                l.advance();
                if b == b'*' && peek(l) == Some(b'/') {
                    l.advance();
                    break;
                }
                if b == b'\n' {
                    l.line += 1;
                    l.column = 1;
                }
            }
            continue;
        }
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn document_describes_protocol_schema() {
        let document =
            parse("package axon.net @1; protocol Socket { @effect(read) local_addr() -> Result; }")
                .unwrap();
        let schema = document.describe("Socket").unwrap();
        assert_eq!(schema.package, "axon.net");
        assert_eq!(schema.version, 1);
        assert_eq!(schema.protocol, "Socket");
        assert_eq!(schema.methods[0].name, "local_addr");
        assert!(document.describe("Missing").is_none());
    }
    #[test]
    fn reflection_retains_imports_types_and_multiline_docs() {
        let doc = parse_and_validate(
            "package axon.test; import other @2;
            struct Answer { value: u32 }
            /// 示例
            /// Second line
            protocol P {
                /// Read
                /// the answer.
                @effect(read) get() -> Answer;
            }",
        )
        .unwrap();
        let schema = doc.describe_id(protocol_id("axon.test", "P", 1)).unwrap();
        assert_eq!(schema.docs.as_deref(), Some("示例\nSecond line"));
        assert_eq!(schema.methods[0].docs.as_deref(), Some("Read\nthe answer."));
        assert_eq!(schema.imports, doc.imports);
        assert_eq!(schema.types, doc.types);
        assert!(doc.to_markdown("P").unwrap().contains("Read\nthe answer."));
        assert!(
            doc.generate_rust("P")
                .unwrap()
                .contains("/// Read\n    /// the answer.")
        );
    }

    #[test]
    fn compatibility_rejects_removed_method() {
        let baseline = parse("package p @1; protocol S { ping(); }").unwrap();
        let current = parse("package p @1; protocol S { pong(); }").unwrap();
        assert_eq!(
            check_compatibility(&baseline, &current).unwrap_err().kind,
            ErrorKind::DuplicateDeclaration
        );
    }

    #[test]
    fn compatibility_requires_append_only_changes_within_a_major_version() {
        let base = parse_and_validate(
            "package p @2; struct A { x:u32, y:u32 } protocol S { run(a:A) -> u32; stop(); }",
        )
        .unwrap();
        let added = parse_and_validate(
            "package p @2; struct A { x:u32, y:u32, z:bytes } protocol S { run(a:A) -> u32; stop(); extra(); }",
        ).unwrap();
        assert_eq!(check_compatibility(&base, &added), Ok(()));
        for source in [
            "package p @2; struct A { x:u64, y:u32 } protocol S { run(a:A) -> u32; stop(); }",
            "package p @2; struct A { y:u32, x:u32 } protocol S { run(a:A) -> u32; stop(); }",
            "package p @2; struct A { x:u32, y:u32 } protocol S { stop(); run(a:A) -> u32; }",
            "package p @2; struct A { x:u32, y:u32 } protocol S { run(a:u8) -> u32; stop(); }",
            "package p @2; struct A { x:u32, y:u32 } protocol S { run(a:A) -> u64; stop(); }",
            "package p @2; struct A { x:u32, y:u32 }",
            "package p @1;",
            "package other @3;",
        ] {
            let current = parse_and_validate(source).unwrap();
            assert!(check_compatibility(&base, &current).is_err(), "{source}");
        }
        let next = parse_and_validate("package p @3; protocol S { replacement(); }").unwrap();
        assert_eq!(check_compatibility(&base, &next), Ok(()));
    }

    #[test]
    fn compatibility_accepts_unchanged_protocol() {
        let baseline = parse("package p @1; protocol S { ping(value: u32) -> Result; }").unwrap();
        let current =
            parse("package p @1; protocol S { ping(value: u32) -> Result; extra(); }").unwrap();
        assert_eq!(check_compatibility(&baseline, &current), Ok(()));
    }

    #[test]
    fn parser_retains_protocol_methods_and_fields() {
        assert_eq!(
            parse(
                "package axon.net @2; import axon.common @1; protocol Socket { @effect(write) @idempotent connect(addr: SocketAddr, timeout_ms: u32) -> Result; local_addr(); }"
            ),
            Ok(Document {
                package: "axon.net".into(),
                package_version: 2,
                imports: vec![Import {
                    path: "axon.common".into(),
                    version: 1,
                }],
                types: Vec::new(),
                protocols: vec![Protocol {
                    name: "Socket".into(),
                    docs: None,
                    id: protocol_id("axon.net", "Socket", 2),
                    methods: vec![
                        Method {
                            name: "connect".into(),
                            arguments: vec![
                                Field {
                                    name: "addr".into(),
                                    ty: "SocketAddr".into()
                                },
                                Field {
                                    name: "timeout_ms".into(),
                                    ty: "u32".into()
                                }
                            ],
                            result: Some("Result".into()),
                            annotations: vec![
                                Annotation::Effect("write".into()),
                                Annotation::Idempotent,
                            ],
                            docs: None
                        },
                        Method {
                            name: "local_addr".into(),
                            arguments: Vec::new(),
                            result: None,
                            annotations: Vec::new(),
                            docs: None
                        }
                    ]
                }]
            })
        );
    }
    #[test]
    fn parser_retains_extended_method_annotations() {
        let document = parse("package net; protocol P { @requires_approval @deprecated(old) @since(2) @cost(cpu=3, io=5) run(); }").unwrap();
        assert_eq!(
            document.protocols[0].methods[0].annotations,
            vec![
                Annotation::RequiresApproval,
                Annotation::Deprecated("old".into()),
                Annotation::Since(2),
                Annotation::Cost { cpu: 3, io: 5 },
            ]
        );
    }
    #[test]
    fn wire_encoder_and_decoder_validate_fixed_width_values() {
        let ty = parse_type("u32").unwrap();
        assert_eq!(ty.encode_wire(&[1; 8]).unwrap(), vec![1; 8]);
        assert!(ty.encode_wire(&[1, 2]).is_err());
        assert_eq!(ty.decode_wire(&[4; 8]).unwrap(), vec![4; 8]);
    }

    #[test]
    fn wire_layout_aligns_variable_tails_to_eight_bytes() {
        let ty = parse_type("bytes").unwrap();
        assert_eq!(ty.wire_layout(9), Some((8, 16)));
        assert_eq!(ty.wire_layout(0), Some((8, 0)));
    }

    #[test]
    fn array_layout_preserves_dimensions_and_checks_overflow() {
        assert_eq!(parse_type("[u8;4]").unwrap().wire_size(), Some(32));
        let nested = parse_type("[[u16;3];2]").unwrap();
        validate_type_expr(&nested).unwrap();
        assert_eq!(nested.wire_size(), Some(48));
        let large = parse_type(&format!("[u8;{}]", usize::MAX)).unwrap();
        assert_eq!(large.wire_size(), None);
        assert_eq!(parse_type("bytes").unwrap().wire_layout(usize::MAX), None);
    }

    #[test]
    fn variable_wire_values_round_trip_with_aligned_tail() {
        let ty = parse_type("bytes").unwrap();
        let encoded = ty.encode_value(b"hello").unwrap();
        assert_eq!(encoded.len(), 16);
        assert_eq!(ty.decode_value(&encoded).unwrap(), b"hello");
        let empty = ty.encode_value(b"").unwrap();
        assert_eq!(empty, 8u64.to_le_bytes());
        assert!(ty.decode_value(&empty).unwrap().is_empty());
    }

    #[test]
    fn compatibility_allows_appending_enum_variants() {
        let baseline = parse_and_validate("package net; enum E { A, B }").unwrap();
        let current = parse_and_validate("package net; enum E { A, B, C }").unwrap();
        assert!(check_compatibility(&baseline, &current).is_ok());
    }

    #[test]
    fn compatibility_rejects_reordered_enum_variants() {
        let baseline = parse_and_validate("package net; enum E { A, B }").unwrap();
        let current = parse_and_validate("package net; enum E { B, A }").unwrap();
        assert!(check_compatibility(&baseline, &current).is_err());
    }

    #[test]
    fn handle_indices_use_little_endian_wire_encoding() {
        let bytes = TypeExpr::encode_handle_index(0x1234_5678);
        assert_eq!(bytes, [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(TypeExpr::decode_handle_index(&bytes).unwrap(), 0x1234_5678);
        assert!(TypeExpr::decode_handle_index(&bytes[..3]).is_err());
    }

    #[test]
    fn document_renders_markdown_schema() {
        let document = parse("package net; protocol P { ping(value: u32) -> u32; }").unwrap();
        let markdown = document.to_markdown("P").unwrap();
        assert!(markdown.contains("# P"));
        assert!(markdown.contains("`value`: `u32`"));
    }

    #[test]
    fn document_renders_json_schema() {
        let document = parse("package net; protocol P { ping(value: u32) -> u32; }").unwrap();
        let schema = document.to_json_schema("P").unwrap();
        assert!(schema.contains("\"title\":\"P\""));
        assert!(schema.contains("\"type\":\"u32\""));
    }

    #[test]
    fn document_generates_rust_protocol_surface() {
        let document = parse("package net; protocol P { ping(value: u32) -> u32; }").unwrap();
        let rust = document.generate_rust("P").unwrap();
        assert!(rust.contains("trait PServer"));
        assert!(rust.contains("struct PClient<S>"));
    }

    #[test]
    fn struct_wire_values_round_trip_in_field_order() {
        let fields = vec![
            Field {
                name: "a".into(),
                ty: "u32".into(),
            },
            Field {
                name: "b".into(),
                ty: "u64".into(),
            },
        ];
        let encoded = TypeExpr::encode_struct(&fields, &[&[1; 8], &[2; 8]]).unwrap();
        assert_eq!(TypeExpr::struct_wire_size(&fields), Some(16));
        assert_eq!(
            TypeExpr::decode_struct(&fields, &encoded).unwrap(),
            vec![vec![1; 8], vec![2; 8]]
        );
    }

    #[test]
    fn option_and_result_wire_tags_round_trip() {
        assert_eq!(
            TypeExpr::decode_option(&TypeExpr::encode_option(None, 8).unwrap(), 8).unwrap(),
            None
        );
        let some = TypeExpr::encode_option(Some(&[7; 8]), 8).unwrap();
        assert_eq!(TypeExpr::decode_option(&some, 8).unwrap(), Some(vec![7; 8]));
        for (ok, tag) in [(true, 0u32), (false, 1)] {
            let result = TypeExpr::encode_result(ok, &[9; 8], 8).unwrap();
            assert_eq!(&result[..4], &tag.to_le_bytes());
            assert_eq!(
                TypeExpr::decode_result(&result, 8).unwrap(),
                (ok, vec![9; 8])
            );
        }
    }

    #[test]
    fn enum_wire_tag_and_payload_round_trip() {
        let encoded = TypeExpr::encode_enum(3, &[5; 8], 8).unwrap();
        assert_eq!(TypeExpr::decode_enum(&encoded, 8).unwrap(), (3, vec![5; 8]));
        assert!(TypeExpr::encode_enum(1, &[0; 4], 8).is_err());
    }

    #[test]
    fn json_schema_escapes_string_fields() {
        assert_eq!(json_escape("a\"b"), "a\\\"b");
        assert_eq!(json_escape("line\n"), "line\\n");
        assert_eq!(json_escape("雪\0"), "雪\\u0000");
    }

    #[test]
    fn rust_generation_preserves_method_docs() {
        let document = parse("package net; protocol P { /// ping docs\n ping(); }").unwrap();
        assert!(
            document
                .generate_rust("P")
                .unwrap()
                .contains("/// ping docs")
        );
    }

    #[test]
    fn enum_wire_rejects_unknown_variant_tags() {
        let encoded = TypeExpr::encode_enum(2, &[0; 8], 8).unwrap();
        assert!(TypeExpr::decode_enum_checked(&encoded, 8, 2).is_err());
        assert_eq!(TypeExpr::decode_enum_checked(&encoded, 8, 3).unwrap().0, 2);
    }

    #[test]
    fn signatures_preserve_nested_types_but_ignore_formatting() {
        let schema = parse_and_validate(
            "package p; enum Ip { V4(addr: [u8; 4]) }
             struct Args { values: map<string, vec<Ip>> }
             resource Stream: channel<Args, Ip>;
             protocol P { call(s: option<slot<P>>) -> Result<(), Error>; }",
        )
        .unwrap();
        let compact = parse_and_validate(
            "package p; enum Ip { V4(addr:[u8;4]) }
             struct Args { values:map<string,vec<Ip>> }
             resource Stream:channel<Args,Ip>;
             protocol P { call(s:option<slot<P>>) -> Result< (), /* reason */ Error >; }",
        )
        .unwrap();
        assert_eq!(schema, compact);
        assert_eq!(
            schema.protocols[0].methods[0].result.as_deref(),
            Some("Result<(), Error>")
        );
    }

    #[test]
    fn excessive_type_nesting_is_rejected_before_recursing() {
        let deep = format!("{}u8{}", "vec<".repeat(4096), ">".repeat(4096));
        assert!(parse_type(&deep).is_err());
        assert!(parse(&format!("package p; protocol S {{ get() -> {deep}; }}")).is_err());
    }

    #[test]
    fn invalid_signatures_fail_validation() {
        for item in [
            "resource S: channel<Op>;",
            "enum E { A, A }",
            "protocol P { run(a: u32, a: u32); }",
            "protocol P { run(a: vec<u32, u32>); }",
            "protocol P { run() -> Result<u32>; }",
            "protocol P { run() -> bool<u8>; }",
        ] {
            assert!(
                parse_and_validate(&format!("package p; {item}")).is_err(),
                "{item}"
            );
        }
    }

    #[test]
    fn parser_retains_generic_and_array_types() {
        let document =
            parse("package net; struct Message { values: vec<string>, key: [u8;4] }").unwrap();
        assert_eq!(
            document.types,
            vec![TypeDecl::Struct {
                name: "Message".into(),
                fields: vec![
                    Field {
                        name: "values".into(),
                        ty: "vec<string>".into()
                    },
                    Field {
                        name: "key".into(),
                        ty: "[u8;4]".into()
                    }
                ]
            }]
        );
    }
    #[test]
    fn parser_retains_resource_declarations() {
        let document = parse("package net; resource Stream : channel;").unwrap();
        assert_eq!(
            document.types,
            vec![TypeDecl::Resource {
                name: "Stream".into(),
                base: Some("channel".into())
            }]
        );
    }
    #[test]
    fn parser_retains_doc_comments() {
        let document = parse("package net; protocol P { /// opens a stream\n run(); }").unwrap();
        assert_eq!(
            document.protocols[0].methods[0].docs.as_deref(),
            Some("opens a stream")
        );
    }
    #[test]
    fn parser_builds_structured_type_expressions() {
        assert_eq!(
            parse_type("Result<vec<string>, [u8; 4]>").unwrap(),
            TypeExpr {
                name: "Result".into(),
                arguments: vec![
                    TypeExpr {
                        name: "vec".into(),
                        arguments: vec![TypeExpr {
                            name: "string".into(),
                            arguments: Vec::new(),
                            array_len: None
                        }],
                        array_len: None
                    },
                    TypeExpr {
                        name: "u8".into(),
                        arguments: Vec::new(),
                        array_len: Some(4)
                    },
                ],
                array_len: None,
            }
        );
    }
    #[test]
    fn parser_retains_enum_variant_payloads() {
        let document = parse("package net; enum Ip { V4(ip: bytes), Empty }").unwrap();
        assert_eq!(
            document.types,
            vec![TypeDecl::Enum {
                name: "Ip".into(),
                variants: vec![
                    Variant {
                        name: "V4".into(),
                        fields: vec![Field {
                            name: "ip".into(),
                            ty: "bytes".into()
                        }]
                    },
                    Variant {
                        name: "Empty".into(),
                        fields: Vec::new()
                    }
                ]
            }]
        );
    }
    #[test]
    fn parser_retains_generic_resource_base() {
        let document = parse("package net; resource Stream : channel<IoOp, IoDone>;").unwrap();
        assert_eq!(
            document.types,
            vec![TypeDecl::Resource {
                name: "Stream".into(),
                base: Some("channel<IoOp, IoDone>".into())
            }]
        );
    }
    #[test]
    fn parser_skips_block_comments() {
        assert!(parse("/* header */ package net; /* body */ protocol P {}").is_ok());
    }
    #[test]
    fn validator_rejects_duplicate_declarations() {
        let document = parse("package net; protocol P {} protocol P {}").unwrap();
        assert_eq!(
            validate(&document).unwrap_err().kind,
            ErrorKind::DuplicateDeclaration
        );
    }
    #[test]
    fn parse_and_validate_rejects_duplicate_protocols() {
        assert_eq!(
            parse_and_validate("package net; protocol P {} protocol P {}")
                .unwrap_err()
                .kind,
            ErrorKind::DuplicateDeclaration
        );
    }
    #[test]
    fn parser_assigns_stable_protocol_id() {
        let document = parse("package net; protocol P {}").unwrap();
        assert_eq!(document.protocols[0].id, protocol_id("net", "P", 1));
        assert_eq!(
            protocol_id("axon.net", "Socket", 1),
            xxhash_rust::const_xxh3::xxh3_64(b"axon.net.Socket@1")
        );
    }
    #[test]
    fn protocol_id_changes_with_package_version() {
        let v1 = protocol_id("net", "P", 1);
        let v2 = protocol_id("net", "P", 2);
        assert_ne!(v1, v2);
    }
    #[test]
    fn validator_rejects_unknown_effect() {
        let document = parse("package net; protocol P { @effect(other) run(); }").unwrap();
        assert_eq!(
            validate(&document).unwrap_err().kind,
            ErrorKind::UnexpectedToken
        );
    }
    #[test]
    fn validator_rejects_zero_package_version() {
        let document = Document {
            package: "net".into(),
            package_version: 0,
            imports: Vec::new(),
            types: Vec::new(),
            protocols: Vec::new(),
        };
        assert_eq!(
            validate(&document).unwrap_err().kind,
            ErrorKind::InvalidVersion
        );
    }
    #[test]
    fn package_parser_reports_position() {
        let e = parse("pack").unwrap_err();
        assert_eq!(e.position, Position { line: 1, column: 1 });
    }
}
