//! Schema-driven JSON ↔ AXI message bodies, without IPC headers or handle transfer.
//!
//! Use [`encode`] and [`decode`] for a single validated [`Document`], or reuse
//! a [`Codec`] for repeated calls or imported types. Protocol and method names
//! are local to the document. The same operations work on either [`Part`].
//!
//! ```
//! use axon_axi::{dynamic::{encode, decode, Part}, parse_and_validate};
//! let doc = parse_and_validate("package p; protocol S { read(len:u32) -> Result<bytes, ()>; }").unwrap();
//! let request = encode(&doc, "S", "read", Part::Arguments, r#"{"len":2}"#).unwrap();
//! assert_eq!(request, 2u64.to_le_bytes());
//! let reply = encode(&doc, "S", "read", Part::Return, r#"{"Ok":[1,2]}"#).unwrap();
//! assert_eq!(decode(&doc, "S", "read", Part::Return, &reply).unwrap(), r#"{"Ok":[1,2]}"#);
//! ```
//!
//! Arguments and structs are exact objects (no arguments: `{}`). Returns are
//! bare values. Unit, omitted returns and absent options use `null`; present
//! options use the inner value. Bytes, vectors and arrays are arrays; maps
//! require string keys. Enum cases are `"Case"` or `{"Case":{"field":value}}`;
//! results are `{"Ok":value}` or `{"Err":value}`. Handles, slots, channels and
//! resources are u32 table **indices**. For IPC, use [`Codec::encode_with_handles`]
//! and [`Codec::decode_with_handles`] with the actual attachment count. The
//! transport owns the entries; the codec neither grants nor transfers rights.
//!
//! Wire: little-endian 8-byte scalar slots (zero-padded); records concatenate
//! fields in declaration order. A union is a u32 tag then the largest payload
//! width, zero-filled (enum ordinal, Ok/Err = 0/1, absent/present = 0/1).
//! The fixed section and each tail are padded to 8 bytes. Descriptors store
//! absolute u32 offset and u32 **byte** length. A vector/map tail holds the
//! fixed slots of its elements/key-value pairs, then nested tails follow in
//! traversal order. Decoding requires this canonical layout and exact schema.
//!
//! Both directions limit message size to [`MAX_BYTES`] per representation,
//! JSON values (including individual bytes) to [`MAX_VALUES`], and nesting to
//! [`MAX_DEPTH`]. Recursive types, zero-width vector elements, nullable option
//! payloads and non-string map keys are unsupported.

mod method;
pub use method::MethodCodec;
mod evolution;
pub use evolution::{Revision, Transcoder};
mod json;
mod layout;
mod schema;
mod wire;
pub(crate) use json::quoted;
pub use json::split_json;

use crate::{Document, message::Handles};
use alloc::{string::String, vec::Vec};
use layout::Layout;

/// Maximum bytes in one JSON text or one wire body.
pub const MAX_BYTES: usize = 16 * 1024;
/// Maximum number of JSON values, including the root and containers.
pub const MAX_VALUES: usize = 512;
/// Maximum nesting of JSON values and resolved schema nodes.
pub const MAX_DEPTH: usize = crate::MAX_TYPE_DEPTH;

/// Which half of a method signature describes this body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Arguments,
    Return,
}

/// Failure to resolve a signature or convert a complete message body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    UnknownProtocol,
    UnknownMethod,
    UnknownType,
    InvalidSchema,
    InvalidJson,
    TypeMismatch,
    NumberOutOfRange,
    InvalidWire,
    LimitExceeded,
}

type Result<T> = core::result::Result<T, Error>;

/// Encode a JSON message body for a method with no external type references.
pub fn encode(
    doc: &Document,
    protocol: &str,
    method: &str,
    part: Part,
    json: &str,
) -> Result<Vec<u8>> {
    Codec::new(doc, &[], protocol, method, part)?.encode(json)
}

/// Decode a wire message body for a method with no external type references.
pub fn decode(
    doc: &Document,
    protocol: &str,
    method: &str,
    part: Part,
    wire: &[u8],
) -> Result<String> {
    Codec::new(doc, &[], protocol, method, part)?.decode(wire)
}

/// Reusable resolved layout for one method's arguments or return value.
pub struct Codec<'a>(Layout<'a>);

impl<'a> Codec<'a> {
    /// Resolve a standalone payload such as a typed event carried inside `bytes`.
    pub fn for_type(doc: &'a Document, imports: &[&'a Document], name: &str) -> Result<Self> {
        layout::resolve_type(doc, imports, name).map(Self)
    }

    /// Resolve one side of a method from validated documents. Supply imported
    /// documents by reference, e.g. `&[&realm]` for `axon.sysgraph.Graph.snapshot`.
    /// Qualified names resolve only through declared, version-matched imports.
    pub fn new(
        doc: &'a Document,
        imports: &[&'a Document],
        protocol: &str,
        method: &str,
        part: Part,
    ) -> Result<Self> {
        let protocol = doc
            .protocols
            .iter()
            .find(|p| p.name == protocol)
            .ok_or(Error::UnknownProtocol)?;
        let method = protocol
            .methods
            .iter()
            .find(|m| m.name == method)
            .ok_or(Error::UnknownMethod)?;
        Ok(Self(layout::resolve(doc, imports, method, part)?))
    }

    /// Validate one complete JSON value and encode it in schema field order.
    pub fn encode(&self, json: &str) -> Result<Vec<u8>> {
        wire::encode(&self.0, &json::parse(json)?, Handles::Unchecked)
    }

    /// Require the active indices to reference every entry in `0..count`
    /// exactly once, in any order. At most 64 attachments are allowed.
    pub fn encode_with_handles(&self, json: &str, count: usize) -> Result<Vec<u8>> {
        let handles = Handles::checked(count)?;
        wire::encode(&self.0, &json::parse(json)?, handles)
    }

    /// Decode an exact wire body to compact JSON. Rejects trailing data.
    pub fn decode(&self, wire: &[u8]) -> Result<String> {
        wire::decode(&self.0, wire, Handles::Unchecked)
    }

    /// Decode with the same attachment checks as [`Self::encode_with_handles`].
    pub fn decode_with_handles(&self, wire: &[u8], count: usize) -> Result<String> {
        wire::decode(&self.0, wire, Handles::checked(count)?)
    }
}
