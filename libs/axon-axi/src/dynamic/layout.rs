//! Resolve strings once, outside collection loops. Limit expanded nodes as
//! well as depth: even an acyclic set of type aliases can expand exponentially.
use super::{Error, MAX_BYTES, MAX_DEPTH, MAX_VALUES, Part, Result};
use crate::{
    Document, Field, Method, TypeDecl, TypeExpr, parse_type, type_name, validate_type_expr,
};
use alloc::{boxed::Box, vec, vec::Vec};

pub(super) struct Layout<'a> {
    pub width: usize,
    pub kind: Kind<'a>,
}

pub(super) enum Kind<'a> {
    Unit,
    Bool,
    Unsigned(usize),
    Signed(usize),
    F32,
    F64,
    Index,
    String,
    Bytes,
    Array(Box<Layout<'a>>, usize),
    Vector(Box<Layout<'a>>),
    Map(Box<Layout<'a>>),
    Option(Box<Layout<'a>>),
    Record(Vec<(&'a str, Layout<'a>)>),
    // None is a bare enum name. Some(Unit) is a tagged null (e.g. Ok(())).
    Union(Vec<(&'a str, Option<Layout<'a>>)>),
}

fn checked(width: usize) -> Result<usize> {
    if width <= MAX_BYTES {
        Ok(width)
    } else {
        Err(Error::LimitExceeded)
    }
}

pub(super) fn resolve<'a>(
    doc: &'a Document,
    imports: &[&'a Document],
    method: &'a Method,
    part: Part,
) -> Result<Layout<'a>> {
    let mut builder = Builder { imports, left: 256 };
    match part {
        Part::Arguments => builder.record(doc, &method.arguments, 0),
        Part::Return => builder.parse(doc, method.result.as_deref().unwrap_or("()"), 0),
    }
}

pub(super) fn resolve_type<'a>(
    doc: &'a Document,
    imports: &[&'a Document],
    name: &str,
) -> Result<Layout<'a>> {
    Builder { imports, left: 256 }.parse(doc, name, 0)
}

struct Builder<'a, 'i> {
    imports: &'i [&'a Document],
    left: usize,
}

impl<'a> Builder<'a, '_> {
    fn node(&mut self, depth: usize) -> Result<()> {
        if depth >= MAX_DEPTH || self.left == 0 {
            return Err(Error::LimitExceeded);
        }
        self.left -= 1;
        Ok(())
    }

    fn record(
        &mut self,
        doc: &'a Document,
        fields: &'a [Field],
        depth: usize,
    ) -> Result<Layout<'a>> {
        self.node(depth)?;
        let mut members = Vec::new();
        let mut width = 0;
        for field in fields {
            let layout = self.parse(doc, &field.ty, depth + 1)?;
            width = checked(width + layout.width)?;
            members.push((field.name.as_str(), layout));
        }
        Ok(Layout {
            width,
            kind: Kind::Record(members),
        })
    }

    fn parse(&mut self, doc: &'a Document, text: &str, depth: usize) -> Result<Layout<'a>> {
        if text.len() > 256 {
            return Err(Error::LimitExceeded);
        }
        let ty = parse_type(text).map_err(|_| Error::InvalidSchema)?;
        validate_type_expr(&ty).map_err(|_| Error::InvalidSchema)?;
        self.build(doc, ty, depth)
    }

    fn build(&mut self, doc: &'a Document, mut ty: TypeExpr, depth: usize) -> Result<Layout<'a>> {
        self.node(depth)?;
        if let Some(len) = ty.array_len.take() {
            if len >= MAX_VALUES {
                return Err(Error::LimitExceeded);
            }
            let inner = if ty.name == "[]" {
                ty.arguments.remove(0)
            } else {
                ty
            };
            let item = self.build(doc, inner, depth + 1)?;
            return Ok(Layout {
                width: checked(item.width * len)?,
                kind: Kind::Array(Box::new(item), len),
            });
        }
        let mut width = ty.wire_size().unwrap_or(8);
        // Argument counts were checked by validate_type_expr above.
        let mut args = ty.arguments.into_iter();
        let kind = match ty.name.as_str() {
            "()" => {
                width = 0;
                Kind::Unit
            }
            "bool" => Kind::Bool,
            "u8" => Kind::Unsigned(1),
            "u16" => Kind::Unsigned(2),
            "u32" => Kind::Unsigned(4),
            "u64" => Kind::Unsigned(8),
            "i8" => Kind::Signed(1),
            "i16" => Kind::Signed(2),
            "i32" => Kind::Signed(4),
            "i64" => Kind::Signed(8),
            "f32" => Kind::F32,
            "f64" => Kind::F64,
            "string" => Kind::String,
            "bytes" => Kind::Bytes,
            "handle" | "channel" | "slot" => Kind::Index,
            "vec" => {
                let item = self.build(doc, args.next().unwrap(), depth + 1)?;
                if item.width == 0 {
                    return Err(Error::InvalidSchema);
                }
                Kind::Vector(Box::new(item))
            }
            "map" => {
                let key = args.next().unwrap();
                if key.name != "string" || key.array_len.is_some() {
                    return Err(Error::InvalidSchema);
                }
                Kind::Map(Box::new(self.build(
                    doc,
                    args.next().unwrap(),
                    depth + 1,
                )?))
            }
            "option" => {
                let item = self.build(doc, args.next().unwrap(), depth + 1)?;
                if matches!(item.kind, Kind::Unit | Kind::Option(_)) {
                    return Err(Error::InvalidSchema);
                }
                width = checked(4 + item.width)?;
                Kind::Option(Box::new(item))
            }
            "Result" => {
                let ok = self.build(doc, args.next().unwrap(), depth + 1)?;
                let err = self.build(doc, args.next().unwrap(), depth + 1)?;
                width = checked(4 + ok.width.max(err.width))?;
                Kind::Union(vec![("Ok", Some(ok)), ("Err", Some(err))])
            }
            name => {
                let (doc, name) = if let Some((package, local)) = name.rsplit_once('.') {
                    let import = doc
                        .imports
                        .iter()
                        .find(|i| i.path == package)
                        .ok_or(Error::UnknownType)?;
                    let imported = self
                        .imports
                        .iter()
                        .copied()
                        .find(|d| d.package == package && d.package_version == import.version)
                        .ok_or(Error::UnknownType)?;
                    (imported, local)
                } else {
                    (doc, name)
                };
                match doc
                    .types
                    .iter()
                    .find(|t| type_name(t) == name)
                    .ok_or(Error::UnknownType)?
                {
                    TypeDecl::Resource { .. } => Kind::Index,
                    TypeDecl::Struct { fields, .. } => return self.record(doc, fields, depth),
                    TypeDecl::Enum { variants, .. } => {
                        if variants.is_empty() {
                            return Err(Error::InvalidSchema);
                        }
                        let mut cases = Vec::new();
                        width = 4;
                        for variant in variants {
                            let payload = if variant.fields.is_empty() {
                                self.node(depth + 1)?;
                                None
                            } else {
                                let record = self.record(doc, &variant.fields, depth + 1)?;
                                width = checked(width.max(4 + record.width))?;
                                Some(record)
                            };
                            cases.push((variant.name.as_str(), payload));
                        }
                        Kind::Union(cases)
                    }
                }
            }
        };
        Ok(Layout { width, kind })
    }
}
