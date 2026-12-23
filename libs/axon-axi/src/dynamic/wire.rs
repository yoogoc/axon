use super::{
    Error::{InvalidWire, LimitExceeded, NumberOutOfRange, TypeMismatch},
    MAX_BYTES, MAX_VALUES, Result,
    json::{Json, Output},
    layout::{Kind, Layout},
};
use crate::{TypeExpr, message::Handles};
use alloc::{string::String, vec, vec::Vec};
use core::fmt::Write;

// Layout widths and frame sizes are capped at MAX_BYTES, and counts at
// MAX_VALUES. Every fixed region is reserved/checked before visiting children.
fn aligned(size: usize) -> usize {
    (size + 7) & !7
}

pub(super) fn encode(layout: &Layout<'_>, json: &Json<'_>, handles: Handles) -> Result<Vec<u8>> {
    let mut encoder = Encoder {
        bytes: vec![0; aligned(layout.width)],
        handles,
    };
    encoder.value(layout, json, 0)?;
    encoder.handles.finish()?;
    Ok(encoder.bytes)
}

struct Encoder {
    bytes: Vec<u8>,
    handles: Handles,
}

impl Encoder {
    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn reserve(&mut self, at: usize, len: usize) -> Result<usize> {
        let offset = self.bytes.len();
        if len > MAX_BYTES - offset {
            return Err(LimitExceeded);
        }
        self.put(at, &(offset as u32).to_le_bytes());
        self.put(at + 4, &(len as u32).to_le_bytes());
        self.bytes.resize(offset + aligned(len), 0);
        Ok(offset)
    }

    fn string(&mut self, at: usize, text: &str) -> Result<()> {
        let offset = self.reserve(at, text.len())?;
        self.put(offset, text.as_bytes());
        Ok(())
    }

    fn value(&mut self, layout: &Layout<'_>, json: &Json<'_>, at: usize) -> Result<()> {
        match (&layout.kind, json) {
            (Kind::Unit, Json::Null) => (),
            (Kind::Bool, Json::Bool(b)) => self.bytes[at] = u8::from(*b),
            (Kind::Unsigned(n), _) => {
                let value = json.number::<u64>()?;
                if value > u64::MAX >> (8 * (8 - n)) {
                    return Err(NumberOutOfRange);
                }
                self.put(at, &value.to_le_bytes());
            }
            (Kind::Signed(n), _) => {
                let value = json.number::<i64>()?;
                let max = i64::MAX >> (8 * (8 - n));
                if !(!max..=max).contains(&value) {
                    return Err(NumberOutOfRange);
                }
                self.put(at, &value.to_le_bytes()[..*n]);
            }
            (Kind::F32, _) => {
                let value = json.number::<f32>()?;
                if !value.is_finite() {
                    return Err(NumberOutOfRange);
                }
                self.put(at, &value.to_le_bytes());
            }
            (Kind::F64, _) => {
                let value = json.number::<f64>()?;
                if !value.is_finite() {
                    return Err(NumberOutOfRange);
                }
                self.put(at, &value.to_le_bytes());
            }
            (Kind::Index, _) => {
                let index = json.number()?;
                self.handles.take(index)?;
                self.put(at, &TypeExpr::encode_handle_index(index));
            }
            (Kind::String, Json::String(text)) => self.string(at, text)?,
            (Kind::Bytes, Json::Array(bytes)) => {
                let offset = self.reserve(at, bytes.len())?;
                for (dst, byte) in self.bytes[offset..].iter_mut().zip(bytes) {
                    *dst = byte.number()?;
                }
            }
            (Kind::Option(_), Json::Null) => (),
            (Kind::Option(inner), _) => {
                self.bytes[at] = 1;
                self.value(inner, json, at + 4)?;
            }
            (Kind::Record(fields), Json::Object(members)) if fields.len() == members.len() => {
                let mut pos = at;
                for (name, field) in fields {
                    let (_, value) = members
                        .iter()
                        .find(|(key, _)| key == name)
                        .ok_or(TypeMismatch)?;
                    self.value(field, value, pos)?;
                    pos += field.width;
                }
            }
            (Kind::Union(variants), _) => {
                let (name, payload) = match json {
                    Json::String(name) => (name, None),
                    Json::Object(members) if members.len() == 1 => {
                        (&members[0].0, Some(&members[0].1))
                    }
                    _ => return Err(TypeMismatch),
                };
                let tag = variants
                    .iter()
                    .position(|(key, _)| key == name)
                    .ok_or(TypeMismatch)?;
                self.put(at, &(tag as u32).to_le_bytes());
                match (&variants[tag].1, payload) {
                    (Some(inner), Some(value)) => self.value(inner, value, at + 4)?,
                    (None, None) => (),
                    _ => return Err(TypeMismatch),
                }
            }
            (Kind::Array(item, _) | Kind::Vector(item), Json::Array(items)) => {
                let mut pos = match layout.kind {
                    Kind::Array(_, n) if items.len() != n => return Err(TypeMismatch),
                    Kind::Array(..) => at,
                    _ => self.reserve(at, items.len() * item.width)?,
                };
                for value in items {
                    self.value(item, value, pos)?;
                    pos += item.width;
                }
            }
            (Kind::Map(item), Json::Object(members)) => {
                let mut pos = self.reserve(at, members.len() * (8 + item.width))?;
                for (key, value) in members {
                    self.string(pos, key)?;
                    self.value(item, value, pos + 8)?;
                    pos += 8 + item.width;
                }
            }
            _ => return Err(TypeMismatch),
        }
        Ok(())
    }
}

pub(super) fn decode(layout: &Layout<'_>, wire: &[u8], handles: Handles) -> Result<String> {
    if wire.len() > MAX_BYTES {
        return Err(LimitExceeded);
    }
    let mut decoder = Decoder {
        wire,
        next: 0,
        out: Output::default(),
        left: MAX_VALUES,
        handles,
    };
    let fixed = decoder.region(layout.width)?;
    decoder.value(layout, fixed)?;
    if decoder.next != wire.len() {
        return Err(InvalidWire);
    }
    decoder.handles.finish()?;
    Ok(decoder.out.0)
}

fn zero(padding: &[u8]) -> Result<()> {
    if padding.iter().any(|b| *b != 0) {
        return Err(InvalidWire);
    }
    Ok(())
}

fn word(bytes: &[u8]) -> Result<usize> {
    Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| InvalidWire)?) as usize)
}

struct Decoder<'a> {
    wire: &'a [u8],
    next: usize,
    out: Output,
    left: usize,
    handles: Handles,
}

impl<'a> Decoder<'a> {
    fn region(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.wire.len() - self.next {
            return Err(InvalidWire);
        }
        let start = self.next;
        self.next += aligned(len);
        zero(self.wire.get(start + len..self.next).ok_or(InvalidWire)?)?;
        Ok(&self.wire[start..start + len])
    }

    // A single forward cursor also rules out overlaps, repeated references,
    // gaps and cycles. No allocation depends on an unchecked length.
    fn tail(&mut self, descriptor: &[u8]) -> Result<&'a [u8]> {
        if word(&descriptor[..4])? != self.next {
            return Err(InvalidWire);
        }
        self.region(word(&descriptor[4..])?)
    }

    fn string(&mut self, descriptor: &[u8]) -> Result<&'a str> {
        let text = core::str::from_utf8(self.tail(descriptor)?).map_err(|_| InvalidWire)?;
        self.out.quoted(text)?;
        Ok(text)
    }

    fn sequence(&mut self, item: &Layout<'_>, mut slots: &[u8], count: usize) -> Result<()> {
        if count > self.left {
            return Err(LimitExceeded);
        }
        self.out.write_char('[')?;
        for i in 0..count {
            if i != 0 {
                self.out.write_char(',')?;
            }
            self.value(item, &slots[..item.width])?;
            slots = &slots[item.width..];
        }
        self.out.write_char(']')?;
        Ok(())
    }

    fn value(&mut self, layout: &Layout<'_>, fixed: &[u8]) -> Result<()> {
        if let Kind::Option(inner) = &layout.kind {
            match word(&fixed[..4])? {
                0 => zero(&fixed[4..])?,
                1 => return self.value(inner, &fixed[4..]),
                _ => return Err(InvalidWire),
            }
        }
        self.left = self.left.checked_sub(1).ok_or(LimitExceeded)?;
        match &layout.kind {
            Kind::Unit | Kind::Option(_) => self.out.write_str("null")?,
            Kind::Bool => {
                zero(&fixed[1..])?;
                self.out.write_str(match fixed[0] {
                    0 => "false",
                    1 => "true",
                    _ => return Err(InvalidWire),
                })?;
            }
            Kind::Unsigned(n) | Kind::Signed(n) => {
                zero(&fixed[*n..])?;
                let bits = u64::from_le_bytes(fixed.try_into().map_err(|_| InvalidWire)?);
                if matches!(layout.kind, Kind::Signed(_)) {
                    let shift = (8 - n) * 8;
                    write!(self.out, "{}", ((bits << shift) as i64) >> shift)?;
                } else {
                    write!(self.out, "{bits}")?;
                }
            }
            Kind::F32 => {
                zero(&fixed[4..])?;
                let value = f32::from_bits(word(&fixed[..4])? as u32);
                if !value.is_finite() {
                    return Err(InvalidWire);
                }
                write!(self.out, "{value:?}")?;
            }
            Kind::F64 => {
                let value = f64::from_le_bytes(fixed.try_into().map_err(|_| InvalidWire)?);
                if !value.is_finite() {
                    return Err(InvalidWire);
                }
                write!(self.out, "{value:?}")?;
            }
            Kind::Index => {
                zero(&fixed[4..])?;
                let index = TypeExpr::decode_handle_index(&fixed[..4]).map_err(|_| InvalidWire)?;
                self.handles.take(index)?;
                write!(self.out, "{index}")?;
            }
            Kind::String => {
                self.string(fixed)?;
            }
            Kind::Bytes => {
                let bytes = self.tail(fixed)?;
                self.left = self.left.checked_sub(bytes.len()).ok_or(LimitExceeded)?;
                self.out.write_char('[')?;
                for (i, byte) in bytes.iter().enumerate() {
                    if i != 0 {
                        self.out.write_char(',')?;
                    }
                    write!(self.out, "{byte}")?;
                }
                self.out.write_char(']')?;
            }
            Kind::Record(fields) => {
                self.out.write_char('{')?;
                let mut slots = fixed;
                for (i, (name, field)) in fields.iter().enumerate() {
                    if i != 0 {
                        self.out.write_char(',')?;
                    }
                    self.out.quoted(name)?;
                    self.out.write_char(':')?;
                    self.value(field, &slots[..field.width])?;
                    slots = &slots[field.width..];
                }
                self.out.write_char('}')?;
            }
            Kind::Union(variants) => {
                let (name, inner) = variants.get(word(&fixed[..4])?).ok_or(InvalidWire)?;
                if let Some(inner) = inner {
                    zero(&fixed[4 + inner.width..])?;
                    self.out.write_char('{')?;
                    self.out.quoted(name)?;
                    self.out.write_char(':')?;
                    self.value(inner, &fixed[4..4 + inner.width])?;
                    self.out.write_char('}')?;
                } else {
                    zero(&fixed[4..])?;
                    self.out.quoted(name)?;
                }
            }
            Kind::Array(item, n) => self.sequence(item, fixed, *n)?,
            Kind::Vector(item) => {
                let slots = self.tail(fixed)?;
                if !slots.len().is_multiple_of(item.width) {
                    return Err(InvalidWire);
                }
                self.sequence(item, slots, slots.len() / item.width)?;
            }
            Kind::Map(item) => {
                let slots = self.tail(fixed)?;
                let width = 8 + item.width;
                if !slots.len().is_multiple_of(width) {
                    return Err(InvalidWire);
                }
                let mut keys = Vec::new();
                self.out.write_char('{')?;
                for pair in slots.chunks_exact(width) {
                    if !keys.is_empty() {
                        self.out.write_char(',')?;
                    }
                    let key = self.string(&pair[..8])?;
                    if keys.contains(&key) {
                        return Err(InvalidWire);
                    }
                    keys.push(key);
                    self.out.write_char(':')?;
                    self.value(item, &pair[8..])?;
                }
                self.out.write_char('}')?;
            }
        }
        Ok(())
    }
}
