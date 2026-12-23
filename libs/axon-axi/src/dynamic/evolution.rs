//! Explicit schema evolution. A protocol ID only identifies a major version:
//! a shorter packet is not proof of an older layout. Never retry malformed
//! frames against progressively older schemas.
use super::{
    Codec, Error, MAX_VALUES, Part, Result,
    json::{self, Json},
    layout::{Kind, Layout},
    wire,
};
use crate::{Document, check_compatibility};
use alloc::{borrow::Cow, string::String, vec, vec::Vec};

/// One validated schema snapshot, including the documents used for imports.
#[derive(Clone, Copy)]
pub struct Revision<'a> {
    pub document: &'a Document,
    pub imports: &'a [&'a Document],
}
impl<'a> From<&'a Document> for Revision<'a> {
    fn from(document: &'a Document) -> Self {
        Self {
            document,
            imports: &[],
        }
    }
}

/// Translates between known, append-compatible revisions of a method body.
/// No attachments are moved. Missing non-optional indices cannot be defaulted.
pub struct Transcoder<'a> {
    source: Codec<'a>,
    target: Codec<'a>,
}

fn compatible(a: &Document, b: &Document) -> Result<()> {
    if a.package_version != b.package_version
        || (check_compatibility(a, b).is_err() && check_compatibility(b, a).is_err())
    {
        return Err(Error::InvalidSchema);
    }
    Ok(())
}

impl<'a> Transcoder<'a> {
    pub fn new(
        from: Revision<'a>,
        to: Revision<'a>,
        protocol: &str,
        method: &str,
        part: Part,
    ) -> Result<Self> {
        compatible(from.document, to.document)?;
        for imported in from.imports {
            if let Some(other) = to.imports.iter().find(|other| {
                other.package == imported.package
                    && other.package_version == imported.package_version
            }) {
                compatible(imported, other)?;
            }
        }
        let resolve =
            |rev: Revision<'a>| Codec::new(rev.document, rev.imports, protocol, method, part);
        Ok(Self {
            source: resolve(from)?,
            target: resolve(to)?,
        })
    }

    /// Return a canonical destination body suitable for `Message::decode`.
    /// Validate the entire source first, even tails the receiver will skip.
    pub fn transcode(&self, body: &[u8]) -> Result<Vec<u8>> {
        let text = self.source.decode(body)?;
        let mut value = json::parse(&text)?;
        let mut left = MAX_VALUES;
        project(&self.target.0, &mut value, &mut left)?;
        wire::encode(&self.target.0, &value, crate::message::Handles::Unchecked)
    }

    pub fn decode(&self, body: &[u8]) -> Result<String> {
        self.target.decode(&self.transcode(body)?)
    }
}

fn charge(left: &mut usize) -> Result<()> {
    *left = left.checked_sub(1).ok_or(Error::LimitExceeded)?;
    Ok(())
}

// Every source record is already in declaration order. Compatibility guarantees
// the common prefix, including nested records under collections and variants.
fn project<'a>(layout: &Layout<'a>, value: &mut Json<'a>, left: &mut usize) -> Result<()> {
    if let Kind::Option(inner) = &layout.kind
        && !matches!(value, Json::Null)
    {
        return project(inner, value, left);
    }
    charge(left)?;
    match (&layout.kind, value) {
        (Kind::Record(fields), Json::Object(members)) => {
            members.truncate(fields.len());
            for (i, (name, field)) in fields.iter().enumerate() {
                if let Some((key, item)) = members.get_mut(i) {
                    if key != name {
                        return Err(Error::InvalidSchema);
                    }
                    project(field, item, left)?;
                } else {
                    members.push((Cow::Borrowed(name), default_value(field, left)?));
                }
            }
        }
        (Kind::Union(cases), Json::Object(members)) => {
            let (key, item) = members.first_mut().ok_or(Error::InvalidSchema)?;
            let inner = cases
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, case)| case.as_ref())
                .ok_or(Error::TypeMismatch)?;
            project(inner, item, left)?;
        }
        (Kind::Bytes, Json::Array(bytes)) => {
            *left = left.checked_sub(bytes.len()).ok_or(Error::LimitExceeded)?;
        }
        (Kind::Array(item, _) | Kind::Vector(item), Json::Array(values)) => {
            for v in values {
                project(item, v, left)?;
            }
        }
        (Kind::Map(item), Json::Object(members)) => {
            for (_, v) in members {
                project(item, v, left)?;
            }
        }
        _ => (), // The destination wire encoder checks scalars and unit variants.
    }
    Ok(())
}

fn default_value<'a>(layout: &Layout<'a>, left: &mut usize) -> Result<Json<'a>> {
    charge(left)?;
    Ok(match &layout.kind {
        Kind::Index => return Err(Error::InvalidSchema),
        Kind::Unit | Kind::Option(_) => Json::Null,
        Kind::Bool => Json::Bool(false),
        Kind::Unsigned(_) | Kind::Signed(_) | Kind::F32 | Kind::F64 => Json::Number("0"),
        Kind::String => Json::String(Cow::Borrowed("")),
        Kind::Bytes | Kind::Vector(_) => Json::Array(Vec::new()),
        Kind::Map(_) => Json::Object(Vec::new()),
        Kind::Array(item, n) => {
            if *n > *left {
                return Err(Error::LimitExceeded);
            }
            Json::Array(
                (0..*n)
                    .map(|_| default_value(item, left))
                    .collect::<Result<_>>()?,
            )
        }
        Kind::Record(fields) => {
            let mut members = Vec::new();
            for &(name, ref field) in fields {
                members.push((Cow::Borrowed(name), default_value(field, left)?));
            }
            Json::Object(members)
        }
        Kind::Union(cases) => {
            let (name, payload) = cases.first().ok_or(Error::InvalidSchema)?;
            let key = Cow::Borrowed(*name);
            match payload {
                Some(inner) => Json::Object(vec![(key, default_value(inner, left)?)]),
                None => Json::String(key),
            }
        }
    })
}
